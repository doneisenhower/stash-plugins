//! Library health and makeup: counts of scenes matching filters, from one batched
//! GraphQL request.
//!
//! `findScenes` with `per_page: 0` returns only the count (and, if asked, total size),
//! so each part is a cheap SQL count. These change slowly, so they are refreshed on
//! their own interval rather than on every scrape.

use serde_json::{Value, json};
use time::macros::format_description;
use time::{Duration, OffsetDateTime};

use crate::expo::{Kind, MetricSet};
use crate::stash::{Client, StashError, Transport, num};

/// What a scene can lack, as Stash's `is_missing` filter names it.
pub const MISSING: [&str; 7] = [
    "cover",
    "phash",
    "studio",
    "performers",
    "tags",
    "title",
    "date",
];

/// Stash's resolution buckets, labelled the way people say them.
pub const RESOLUTIONS: [(&str, &str); 14] = [
    ("VERY_LOW", "144p"),
    ("LOW", "240p"),
    ("R360P", "360p"),
    ("STANDARD", "480p"),
    ("WEB_HD", "540p"),
    ("STANDARD_HD", "720p"),
    ("FULL_HD", "1080p"),
    ("QUAD_HD", "1440p"),
    ("FOUR_K", "4k"),
    ("FIVE_K", "5k"),
    ("SIX_K", "6k"),
    ("SEVEN_K", "7k"),
    ("EIGHT_K", "8k"),
    ("HUGE", "huge"),
];

/// Video codecs as ffprobe names them; anything else is counted as "other".
pub const CODECS: [&str; 10] = [
    "h264",
    "hevc",
    "av1",
    "vp9",
    "vp8",
    "mpeg4",
    "mpeg2video",
    "vc1",
    "wmv3",
    "prores",
];

pub const WINDOWS: [(&str, i64); 3] = [("1d", 1), ("7d", 7), ("30d", 30)];

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Total,
    Missing(&'static str),
    Unorganized,
    Duplicated,
    Resolution(&'static str),
    Codec(&'static str),
    Added(&'static str),
    Played(&'static str),
}

struct Part {
    target: Target,
    filter: Option<String>,
    size: bool,
}

fn parts(now: OffsetDateTime) -> Vec<Part> {
    let fmt = format_description!("[year]-[month]-[day] [hour]:[minute]");
    let mut out = vec![Part {
        target: Target::Total,
        filter: None,
        size: true,
    }];
    for m in MISSING {
        out.push(Part {
            target: Target::Missing(m),
            filter: Some(format!("{{is_missing: \"{m}\"}}")),
            size: false,
        });
    }
    out.push(Part {
        target: Target::Unorganized,
        filter: Some("{organized: false}".into()),
        size: false,
    });
    out.push(Part {
        target: Target::Duplicated,
        filter: Some("{duplicated: {phash: true}}".into()),
        size: false,
    });
    for (value, label) in RESOLUTIONS {
        out.push(Part {
            target: Target::Resolution(label),
            filter: Some(format!(
                "{{resolution: {{value: {value}, modifier: EQUALS}}}}"
            )),
            size: true,
        });
    }
    for c in CODECS {
        out.push(Part {
            target: Target::Codec(c),
            filter: Some(format!(
                "{{video_codec: {{value: \"{c}\", modifier: EQUALS}}}}"
            )),
            size: true,
        });
    }
    for (label, days) in WINDOWS {
        let since = (now - Duration::days(days))
            .format(&fmt)
            .unwrap_or_default();
        for (field, target) in [
            ("created_at", Target::Added(label)),
            ("last_played_at", Target::Played(label)),
        ] {
            out.push(Part {
                target,
                filter: Some(format!(
                    "{{{field}: {{value: \"{since}\", modifier: GREATER_THAN}}}}"
                )),
                size: false,
            });
        }
    }
    out
}

fn field(alias: &str, p: &Part) -> String {
    let filter = p
        .filter
        .as_ref()
        .map(|f| format!("scene_filter: {f}, "))
        .unwrap_or_default();
    let fields = if p.size { "count filesize" } else { "count" };
    format!("{alias}: findScenes({filter}filter: {{per_page: 0}}) {{ {fields} }}")
}

/// One part's result: how many scenes, and their total size if it was asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct Count {
    pub target: Target,
    pub scenes: f64,
    pub bytes: f64,
}

fn read(data: &Value, alias: &str, target: &Target) -> Option<Count> {
    let r = data.get(alias)?;
    Some(Count {
        target: target.clone(),
        scenes: num(r.get("count")),
        bytes: num(r.get("filesize")),
    })
}

/// Runs every part in one request. If Stash rejects the batch (an older Stash without
/// one of the filters, say), runs them one at a time and keeps the ones that work.
pub async fn fetch<T: Transport>(
    client: &Client<T>,
    now: OffsetDateTime,
) -> Result<Vec<Count>, StashError> {
    let parts = parts(now);
    let aliases: Vec<String> = (0..parts.len()).map(|i| format!("p{i}")).collect();
    let body: Vec<String> = parts
        .iter()
        .zip(&aliases)
        .map(|(p, a)| field(a, p))
        .collect();
    let query = format!("query {{ {} }}", body.join(" "));
    match client.gql("library", &query, json!({})).await {
        Ok(data) => Ok(parts
            .iter()
            .zip(&aliases)
            .filter_map(|(p, a)| read(&data, a, &p.target))
            .collect()),
        Err(e) if e.is_graphql() => {
            tracing::warn!("library query rejected ({e}); retrying its parts one by one");
            let mut out = Vec::new();
            for (p, a) in parts.iter().zip(&aliases) {
                let q = format!("query {{ {} }}", field(a, p));
                match client.gql("library", &q, json!({})).await {
                    Ok(data) => out.extend(read(&data, a, &p.target)),
                    Err(e) => tracing::debug!("library part {:?} failed: {e}", p.target),
                }
            }
            if out.is_empty() { Err(e) } else { Ok(out) }
        }
        Err(e) => Err(e),
    }
}

const HELP_MISSING: &str =
    "Scenes missing a cover, phash, studio, performers, tags, title or date.";
const HELP_RES: &str = "Scenes per resolution.";
const HELP_RES_SIZE: &str = "Total size of scene files per resolution.";
const HELP_CODEC: &str = "Scenes per video codec (other: every other codec, or none).";
const HELP_CODEC_SIZE: &str = "Total size of scene files per video codec.";
const HELP_ADDED: &str = "Scenes added to Stash within the window.";
const HELP_PLAYED: &str = "Scenes played within the window.";

/// Lists every library metric, so they are documented even before the first refresh.
pub fn declare(ms: &mut MetricSet) {
    ms.declare("stash_scenes_missing", Kind::Gauge, HELP_MISSING);
    ms.declare(
        "stash_scenes_unorganized",
        Kind::Gauge,
        "Scenes not marked organized.",
    );
    ms.declare(
        "stash_scenes_duplicated",
        Kind::Gauge,
        "Scenes with an exact perceptual-hash duplicate.",
    );
    ms.declare("stash_scenes_by_resolution", Kind::Gauge, HELP_RES);
    ms.declare(
        "stash_scenes_by_resolution_size_bytes",
        Kind::Gauge,
        HELP_RES_SIZE,
    );
    ms.declare("stash_scenes_by_codec", Kind::Gauge, HELP_CODEC);
    ms.declare(
        "stash_scenes_by_codec_size_bytes",
        Kind::Gauge,
        HELP_CODEC_SIZE,
    );
    ms.declare("stash_scenes_added_recently", Kind::Gauge, HELP_ADDED);
    ms.declare("stash_scenes_played_recently", Kind::Gauge, HELP_PLAYED);
}

pub fn export(ms: &mut MetricSet, counts: &[Count]) {
    declare(ms);
    let total = counts.iter().find(|c| c.target == Target::Total);
    let (mut codec_scenes, mut codec_bytes, mut codecs_seen) = (0.0, 0.0, false);
    for c in counts {
        match &c.target {
            Target::Total => {}
            Target::Missing(what) => {
                ms.gauge(
                    "stash_scenes_missing",
                    HELP_MISSING,
                    c.scenes,
                    &[("what", what)],
                );
            }
            Target::Unorganized => {
                ms.gauge(
                    "stash_scenes_unorganized",
                    "Scenes not marked organized.",
                    c.scenes,
                    &[],
                );
            }
            Target::Duplicated => ms.gauge(
                "stash_scenes_duplicated",
                "Scenes with an exact perceptual-hash duplicate.",
                c.scenes,
                &[],
            ),
            Target::Resolution(r) => {
                ms.gauge(
                    "stash_scenes_by_resolution",
                    HELP_RES,
                    c.scenes,
                    &[("resolution", r)],
                );
                ms.gauge(
                    "stash_scenes_by_resolution_size_bytes",
                    HELP_RES_SIZE,
                    c.bytes,
                    &[("resolution", r)],
                );
            }
            Target::Codec(codec) => {
                codecs_seen = true;
                codec_scenes += c.scenes;
                codec_bytes += c.bytes;
                ms.gauge(
                    "stash_scenes_by_codec",
                    HELP_CODEC,
                    c.scenes,
                    &[("codec", codec)],
                );
                ms.gauge(
                    "stash_scenes_by_codec_size_bytes",
                    HELP_CODEC_SIZE,
                    c.bytes,
                    &[("codec", codec)],
                );
            }
            Target::Added(w) => {
                ms.gauge(
                    "stash_scenes_added_recently",
                    HELP_ADDED,
                    c.scenes,
                    &[("window", w)],
                );
            }
            Target::Played(w) => {
                ms.gauge(
                    "stash_scenes_played_recently",
                    HELP_PLAYED,
                    c.scenes,
                    &[("window", w)],
                );
            }
        }
    }
    if let (Some(total), true) = (total, codecs_seen) {
        ms.gauge(
            "stash_scenes_by_codec",
            HELP_CODEC,
            (total.scenes - codec_scenes).max(0.0),
            &[("codec", "other")],
        );
        ms.gauge(
            "stash_scenes_by_codec_size_bytes",
            HELP_CODEC_SIZE,
            (total.bytes - codec_bytes).max(0.0),
            &[("codec", "other")],
        );
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::stash::fake::Fake;

    #[test]
    fn query_parts() {
        let ps = parts(datetime!(2026-12-23 10:30 UTC));
        let q: Vec<String> = ps
            .iter()
            .enumerate()
            .map(|(i, p)| field(&format!("p{i}"), p))
            .collect();
        assert_eq!(
            q[0],
            "p0: findScenes(filter: {per_page: 0}) { count filesize }"
        );
        assert!(q.contains(&"p1: findScenes(scene_filter: {is_missing: \"cover\"}, filter: {per_page: 0}) { count }".to_string()));
        assert!(q.iter().any(
            |f| f.contains("{resolution: {value: FOUR_K, modifier: EQUALS}}")
                && f.ends_with("{ count filesize }")
        ));
        assert!(q.iter().any(|f| {
            f.contains("{created_at: {value: \"2026-12-16 10:30\", modifier: GREATER_THAN}}")
        }));
        assert!(q.iter().any(|f| {
            f.contains("{last_played_at: {value: \"2026-12-22 10:30\", modifier: GREATER_THAN}}")
        }));
    }

    fn answer_all(query: &str) -> Value {
        // Every part answers 2 scenes and 100 bytes; the total is 30 scenes and 5000 bytes.
        let mut data = serde_json::Map::new();
        let mut rest = query;
        while let Some(i) = rest.find(": findScenes(") {
            let alias = rest[..i].rsplit([' ', '{']).next().unwrap().to_string();
            let v = if alias == "p0" {
                json!({"count": 30, "filesize": 5000.0})
            } else {
                json!({"count": 2, "filesize": 100.0})
            };
            data.insert(alias, v);
            rest = &rest[i + 1..];
        }
        Value::Object(data)
    }

    #[tokio::test]
    async fn exports_counts_and_the_other_codecs() {
        let fake = Fake::new();
        fake.on("findScenes", |q, _| Ok(answer_all(q)));
        let client = Client::new(fake.clone());
        let counts = fetch(&client, OffsetDateTime::now_utc()).await.unwrap();
        assert_eq!(fake.count("library"), 1, "one request");
        let mut ms = MetricSet::default();
        export(&mut ms, &counts);
        let g = |n: &str, l: &[(&str, &str)]| ms.get(n).and_then(|m| m.value(l));
        assert_eq!(g("stash_scenes_missing", &[("what", "phash")]), Some(2.0));
        assert_eq!(g("stash_scenes_unorganized", &[]), Some(2.0));
        assert_eq!(
            g(
                "stash_scenes_by_resolution_size_bytes",
                &[("resolution", "1080p")]
            ),
            Some(100.0)
        );
        assert_eq!(
            g("stash_scenes_by_codec", &[("codec", "other")]),
            Some(30.0 - 2.0 * CODECS.len() as f64)
        );
        assert_eq!(
            g("stash_scenes_by_codec_size_bytes", &[("codec", "other")]),
            Some(5000.0 - 100.0 * CODECS.len() as f64)
        );
        assert_eq!(
            g("stash_scenes_added_recently", &[("window", "7d")]),
            Some(2.0)
        );
        assert_eq!(
            g("stash_scenes_played_recently", &[("window", "30d")]),
            Some(2.0)
        );
    }

    #[tokio::test]
    async fn a_rejected_batch_falls_back_to_single_parts() {
        let fake = Fake::new();
        fake.on("findScenes", |q, _| {
            if q.contains("duplicated") {
                return Err(StashError(
                    "library: GraphQL error: unknown field phash".into(),
                ));
            }
            Ok(answer_all(q))
        });
        let client = Client::new(fake.clone());
        let counts = fetch(&client, OffsetDateTime::now_utc()).await.unwrap();
        assert!(counts.iter().all(|c| c.target != Target::Duplicated));
        assert!(counts.iter().any(|c| c.target == Target::Unorganized));
        assert_eq!(
            fake.count("library"),
            1 + parts(OffsetDateTime::now_utc()).len()
        );
    }

    #[tokio::test]
    async fn a_network_error_is_not_retried() {
        let fake = Fake::new(); // no handlers: fails, but not as a GraphQL error
        let client = Client::new(fake.clone());
        assert!(fetch(&client, OffsetDateTime::now_utc()).await.is_err());
        assert_eq!(fake.count("library"), 1);
    }
}
