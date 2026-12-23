//! One collection: everything `/metrics` shows, gathered from Stash.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::expo::{Kind, MetricSet, render};
use crate::jobs::{JOB_STATUSES, JOBS_QUERY, JobTracker, JobTypes, parse_time};
use crate::library::{self, Count};
use crate::logs::LogTracker;
use crate::stash::{Client, StashError, Transport, list, num, text};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const STATS_QUERY: &str = "query { stats { \
    scene_count scenes_size scenes_duration image_count images_size gallery_count \
    performer_count studio_count group_count tag_count total_o_count \
    total_play_duration total_play_count scenes_played } }";
const VERSION_QUERY: &str = "query { version { version hash } }";
const TAG_QUERY: &str = "query($tf: TagFilterType) { findTags(tag_filter: $tf, filter: {per_page: 1}) \
    { tags { name scene_count(depth: -1) children { name scene_count } } } }";

const STAT_GAUGES: [(&str, &str, &str); 14] = [
    ("scene_count", "stash_scenes", "Number of scenes."),
    (
        "scenes_size",
        "stash_scenes_size_bytes",
        "Total size of scene files.",
    ),
    (
        "scenes_duration",
        "stash_scenes_duration_seconds",
        "Total duration of scenes.",
    ),
    ("image_count", "stash_images", "Number of images."),
    (
        "images_size",
        "stash_images_size_bytes",
        "Total size of image files.",
    ),
    ("gallery_count", "stash_galleries", "Number of galleries."),
    (
        "performer_count",
        "stash_performers",
        "Number of performers.",
    ),
    ("studio_count", "stash_studios", "Number of studios."),
    ("group_count", "stash_groups", "Number of groups."),
    ("tag_count", "stash_tags", "Number of tags."),
    (
        "total_play_count",
        "stash_scene_plays",
        "Total scene play count.",
    ),
    (
        "total_play_duration",
        "stash_scene_play_duration_seconds",
        "Total time spent playing scenes.",
    ),
    (
        "scenes_played",
        "stash_scenes_played",
        "Number of scenes played at least once.",
    ),
    (
        "total_o_count",
        "stash_scene_o_counter",
        "Total O-counter across scenes.",
    ),
];
const HELP_GROUP: &str = "Scenes with a configured parent tag or any of its children.";
const HELP_TAG: &str = "Scenes per child tag of each configured parent tag.";
const HELP_PROGRESS: &str = "Progress (0-1) of running jobs, by job type.";

pub struct Settings {
    pub tag_parents: Vec<String>,
    pub cache_seconds: f64,
    pub job_poll_seconds: f64,
    pub library_seconds: f64,
}

pub struct Exporter<T> {
    pub client: Arc<Client<T>>,
    pub tracker: Option<Arc<JobTracker<T>>>,
    pub logs: Arc<LogTracker<T>>,
    types: Arc<JobTypes>,
    settings: Settings,
    cached: tokio::sync::Mutex<Option<(Instant, String)>>,
    library: tokio::sync::Mutex<Option<(Instant, Vec<Count>)>>,
}

impl<T: Transport> Exporter<T> {
    pub fn new(transport: T, settings: Settings) -> Self {
        let client = Arc::new(Client::new(transport));
        let types = Arc::new(JobTypes::default());
        let tracker = (settings.job_poll_seconds > 0.0)
            .then(|| Arc::new(JobTracker::new(client.clone(), types.clone())));
        Self {
            logs: Arc::new(LogTracker::new(client.clone())),
            client,
            tracker,
            types,
            settings,
            cached: tokio::sync::Mutex::default(),
            library: tokio::sync::Mutex::default(),
        }
    }

    /// The exposition text, reused for `cache_seconds`. Concurrent scrapes wait for one
    /// collection rather than each starting their own.
    pub async fn scrape(&self) -> String {
        let mut cached = self.cached.lock().await;
        if let Some((at, text)) = cached.as_ref()
            && self.settings.cache_seconds > 0.0
            && at.elapsed().as_secs_f64() < self.settings.cache_seconds
        {
            return text.clone();
        }
        let started = Instant::now();
        let ms = self.collect().await;
        let text = render(ms.all());
        tracing::debug!(
            "collected {} series in {:.0} ms",
            text.lines().filter(|l| !l.starts_with('#')).count(),
            started.elapsed().as_secs_f64() * 1000.0
        );
        *cached = Some((Instant::now(), text.clone()));
        text
    }

    /// Polls the job queue and the log, for the background poller.
    pub async fn poll(&self) {
        if let Some(t) = &self.tracker
            && let Err(e) = t.poll().await
        {
            tracing::debug!("job poll failed: {e}");
        }
        if let Err(e) = self.logs.poll().await {
            tracing::debug!("log poll failed: {e}");
        }
    }

    pub async fn collect(&self) -> MetricSet {
        let started = Instant::now();
        let mut ms = MetricSet::default();
        let up = match self.collect_stash(&mut ms).await {
            Ok(()) => 1.0,
            Err(e) => {
                tracing::error!("collecting from Stash failed: {e}");
                0.0
            }
        };
        if up > 0.0 {
            self.collect_library(&mut ms).await;
            if self.tracker.is_none() {
                // No background poller: read the log now.
                if let Err(e) = self.logs.poll().await {
                    tracing::debug!("log poll failed: {e}");
                }
            }
        }
        let healthy = self.client.healthz().await;
        ms.gauge(
            "stash_up",
            "1 if the last collection from Stash's API succeeded.",
            up,
            &[],
        );
        ms.gauge(
            "stash_healthz_up",
            "1 if Stash's /healthz endpoint answered.",
            if healthy { 1.0 } else { 0.0 },
            &[],
        );
        ms.extend([self.client.latency.metric(), self.client.errors.metric()]);
        if let Some(t) = &self.tracker {
            t.export(&mut ms);
        }
        ms.extend([self.logs.entries.metric()]);
        ms.gauge(
            "stash_exporter_build_info",
            "Exporter version.",
            1.0,
            &[("version", VERSION)],
        );
        ms.gauge(
            "stash_scrape_duration_seconds",
            "Time the exporter took to collect from Stash.",
            started.elapsed().as_secs_f64(),
            &[],
        );
        ms
    }

    async fn collect_stash(&self, ms: &mut MetricSet) -> Result<(), StashError> {
        let stats = self.client.gql("stats", STATS_QUERY, json!({})).await?;
        let stats = stats.get("stats").cloned().unwrap_or(Value::Null);
        let version = self.client.gql("version", VERSION_QUERY, json!({})).await?;
        let version = version.get("version").cloned().unwrap_or(Value::Null);
        for (key, name, help) in STAT_GAUGES {
            ms.gauge(name, help, num(stats.get(key)), &[]);
        }
        ms.gauge(
            "stash_info",
            "Stash version.",
            1.0,
            &[
                ("version", &text(&version, "version")),
                ("hash", &text(&version, "hash")),
            ],
        );
        self.collect_tags(ms).await?;
        self.collect_jobs(ms).await?;
        Ok(())
    }

    async fn collect_tags(&self, ms: &mut MetricSet) -> Result<(), StashError> {
        ms.declare("stash_tag_scenes", Kind::Gauge, HELP_TAG);
        for parent in &self.settings.tag_parents {
            let vars = json!({ "tf": { "name": { "value": parent, "modifier": "EQUALS" } } });
            let data = self.client.gql("tags", TAG_QUERY, vars).await?;
            let tags = data
                .get("findTags")
                .map(|f| list(f, "tags"))
                .unwrap_or_default();
            let Some(tag) = tags.first() else {
                tracing::debug!("parent tag {parent:?} does not exist yet");
                ms.gauge(
                    "stash_tag_group_scenes",
                    HELP_GROUP,
                    0.0,
                    &[("parent", parent)],
                );
                continue;
            };
            ms.gauge(
                "stash_tag_group_scenes",
                HELP_GROUP,
                num(tag.get("scene_count")),
                &[("parent", parent)],
            );
            let mut children = list(tag, "children");
            children.sort_by_key(|c| text(c, "name"));
            for child in children {
                ms.gauge(
                    "stash_tag_scenes",
                    HELP_TAG,
                    num(child.get("scene_count")),
                    &[("parent", parent), ("tag", &text(&child, "name"))],
                );
            }
        }
        Ok(())
    }

    async fn jobs(&self) -> Result<Vec<Value>, StashError> {
        if let Some(t) = &self.tracker
            && let Some(snap) = t.latest(3.0 * self.settings.job_poll_seconds)
        {
            return Ok(snap);
        }
        let data = self.client.gql("jobs", JOBS_QUERY, json!({})).await?;
        Ok(list(&data, "jobQueue"))
    }

    async fn collect_jobs(&self, ms: &mut MetricSet) -> Result<(), StashError> {
        let jobs = self.jobs().await?;
        let mut counts = [0.0; JOB_STATUSES.len()];
        let mut oldest_running: f64 = 0.0;
        let now = OffsetDateTime::now_utc().unix_timestamp_nanos() as f64 / 1e9;
        ms.declare("stash_job_progress", Kind::Gauge, HELP_PROGRESS);
        for j in &jobs {
            let status = text(j, "status");
            if let Some(i) = JOB_STATUSES.iter().position(|s| *s == status) {
                counts[i] += 1.0;
            }
            if status == "RUNNING" {
                if let Some(start) = parse_time(&text(j, "startTime")) {
                    oldest_running = oldest_running.max(now - start);
                }
                if let Some(p) = j.get("progress").and_then(Value::as_f64) {
                    let jtype = self.types.name(&text(j, "description"));
                    ms.gauge("stash_job_progress", HELP_PROGRESS, p, &[("type", &jtype)]);
                }
            }
        }
        for (status, n) in JOB_STATUSES.iter().zip(counts) {
            ms.gauge(
                "stash_jobs",
                "Jobs in Stash's queue, by status.",
                n,
                &[("status", &status.to_lowercase())],
            );
        }
        ms.gauge(
            "stash_job_running_seconds",
            "How long the oldest running job has been running.",
            oldest_running,
            &[],
        );
        Ok(())
    }

    /// Refreshes the library counts when they are older than `library_seconds`; keeps
    /// the last good ones if a refresh fails.
    async fn collect_library(&self, ms: &mut MetricSet) {
        let mut cached = self.library.lock().await;
        let stale = cached
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed().as_secs_f64() >= self.settings.library_seconds);
        if stale {
            match library::fetch(&self.client, OffsetDateTime::now_utc()).await {
                Ok(counts) => *cached = Some((Instant::now(), counts)),
                Err(e) => tracing::warn!("library counts failed: {e}"),
            }
        }
        match cached.as_ref() {
            Some((_, counts)) => library::export(ms, counts),
            None => library::declare(ms),
        }
    }
}

/// For tests: the metric of that name.
#[cfg(test)]
fn metric<'a>(ms: &'a MetricSet, name: &str) -> &'a crate::expo::Metric {
    ms.get(name).unwrap_or_else(|| panic!("no metric {name}"))
}

#[cfg(test)]
pub mod tests {
    use std::time::Duration;

    use time::format_description::well_known::Rfc3339;

    use super::*;
    use crate::expo::tests::assert_valid_exposition;
    use crate::stash::fake::Fake;

    pub fn stats() -> Value {
        json!({
            "scene_count": 1200, "scenes_size": 3.5e12, "scenes_duration": 864000.5, "image_count": 50,
            "images_size": 1e9, "gallery_count": 3, "performer_count": 40, "studio_count": 12,
            "group_count": 2, "tag_count": 77, "total_o_count": 5, "total_play_duration": 3600.0,
            "total_play_count": 9, "scenes_played": 4
        })
    }

    pub fn full_stash() -> Fake {
        let s = Fake::new();
        s.on("stats {", |_, _| Ok(json!({ "stats": stats() })));
        s.on("version {", |_, _| {
            Ok(json!({"version": {"version": "v0.32.0", "hash": "abc123"}}))
        });
        s.on("findTags", |_, v| {
            if v["tf"]["name"]["value"] == "Corrupt" {
                Ok(
                    json!({"findTags": {"tags": [{"name": "Corrupt", "scene_count": 7, "children": [
                        {"name": "Corrupt: unreadable", "scene_count": 2},
                        {"name": "Corrupt: truncated", "scene_count": 5}
                    ]}]}}),
                )
            } else {
                Ok(json!({"findTags": {"tags": []}}))
            }
        });
        let started = (OffsetDateTime::now_utc() - Duration::from_secs(90))
            .format(&Rfc3339)
            .unwrap();
        s.on("jobQueue", move |_, _| {
            Ok(json!({"jobQueue": [
                {"id": "4", "status": "RUNNING", "description": "Scanning...", "progress": 0.25, "startTime": started},
                {"id": "5", "status": "READY", "description": "Generating...", "progress": null, "startTime": null}
            ]}))
        });
        s.on("findScenes", |_, _| {
            Ok(json!({"p0": {"count": 1200, "filesize": 3.5e12}, "p1": {"count": 3}}))
        });
        s.on("logs {", |_, _| Ok(json!({"logs": []})));
        s
    }

    fn settings(parents: &[&str], job_poll: f64) -> Settings {
        Settings {
            tag_parents: parents.iter().map(|p| p.to_string()).collect(),
            cache_seconds: 0.0,
            job_poll_seconds: job_poll,
            library_seconds: 300.0,
        }
    }

    fn requests(ms: &MetricSet) -> Vec<(String, f64)> {
        let mut out: Vec<(String, f64)> = metric(ms, "stash_request_duration_seconds")
            .samples
            .iter()
            .filter(|s| s.suffix == "_count")
            .map(|s| (s.labels[0].1.clone(), s.value))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[tokio::test]
    async fn full_collection() {
        let exp = Exporter::new(full_stash(), settings(&["Corrupt", "Tracker"], 0.0));
        let ms = exp.collect().await;
        let v = |n: &str, l: &[(&str, &str)]| metric(&ms, n).value(l);
        assert_eq!(v("stash_up", &[]), Some(1.0));
        assert_eq!(v("stash_healthz_up", &[]), Some(1.0));
        assert_eq!(v("stash_scenes", &[]), Some(1200.0));
        assert_eq!(v("stash_scenes_size_bytes", &[]), Some(3.5e12));
        assert_eq!(
            v("stash_info", &[("version", "v0.32.0"), ("hash", "abc123")]),
            Some(1.0)
        );
        assert_eq!(
            v("stash_tag_group_scenes", &[("parent", "Corrupt")]),
            Some(7.0)
        );
        assert_eq!(
            v(
                "stash_tag_scenes",
                &[("parent", "Corrupt"), ("tag", "Corrupt: truncated")]
            ),
            Some(5.0)
        );
        assert_eq!(
            v("stash_tag_group_scenes", &[("parent", "Tracker")]),
            Some(0.0),
            "missing parent"
        );
        assert_eq!(v("stash_jobs", &[("status", "running")]), Some(1.0));
        assert_eq!(v("stash_jobs", &[("status", "ready")]), Some(1.0));
        assert_eq!(v("stash_jobs", &[("status", "failed")]), Some(0.0));
        let running = v("stash_job_running_seconds", &[]).unwrap();
        assert!((running - 90.0).abs() < 5.0, "running for {running}");
        assert_eq!(v("stash_job_progress", &[("type", "Scanning")]), Some(0.25));
        assert_eq!(v("stash_scenes_missing", &[("what", "cover")]), Some(3.0));
        assert_eq!(
            v("stash_exporter_build_info", &[("version", VERSION)]),
            Some(1.0)
        );
        assert_eq!(
            requests(&ms),
            [
                ("healthz".to_string(), 1.0),
                ("jobs".into(), 1.0),
                ("library".into(), 1.0),
                ("logs".into(), 1.0),
                ("stats".into(), 1.0),
                ("tags".into(), 2.0),
                ("version".into(), 1.0),
            ]
        );
        assert_valid_exposition(&render(ms.all()));
        // Children come out sorted by name, as before.
        let text = render(ms.all());
        assert!(
            text.find("Corrupt: truncated").unwrap() < text.find("Corrupt: unreadable").unwrap()
        );
    }

    #[tokio::test]
    async fn stash_down() {
        let fake = Fake::new(); // no handlers: every query fails
        *fake.healthy.lock().unwrap() = false;
        let exp = Exporter::new(fake.clone(), settings(&["Corrupt"], 0.0));
        let ms = exp.collect().await;
        assert_eq!(metric(&ms, "stash_up").value(&[]), Some(0.0));
        assert_eq!(metric(&ms, "stash_healthz_up").value(&[]), Some(0.0));
        assert!(ms.get("stash_scenes").is_none());
        assert_eq!(
            metric(&ms, "stash_request_errors_total").value(&[("request", "stats")]),
            Some(1.0)
        );
        assert_eq!(
            fake.count("library"),
            0,
            "no library queries while Stash is down"
        );
        assert_valid_exposition(&render(ms.all()));
    }

    #[tokio::test]
    async fn library_counts_are_cached_and_survive_a_failure() {
        let fake = full_stash();
        let exp = Exporter::new(fake.clone(), settings(&[], 0.0));
        exp.collect().await;
        exp.collect().await;
        assert_eq!(
            fake.count("library"),
            1,
            "refreshed once per library_seconds"
        );
        // Expire the cache and make the refresh fail: the old counts stay.
        *exp.library.lock().await.as_mut().map(|(at, _)| at).unwrap() =
            Instant::now() - Duration::from_secs(301);
        fake.on("findScenes", |_, _| {
            Err(StashError("library: timed out".into()))
        });
        let ms = exp.collect().await;
        assert_eq!(
            metric(&ms, "stash_scenes_missing").value(&[("what", "cover")]),
            Some(3.0)
        );
        assert_eq!(
            metric(&ms, "stash_up").value(&[]),
            Some(1.0),
            "library failures don't mark Stash down"
        );
    }

    #[tokio::test]
    async fn slow_request_lands_in_higher_bucket() {
        let fake = full_stash();
        *fake.delay.lock().unwrap() = Some(("stats".into(), Duration::from_millis(60)));
        let exp = Exporter::new(fake, settings(&["Corrupt"], 0.0));
        let ms = exp.collect().await;
        let bucket = |le: &str| {
            metric(&ms, "stash_request_duration_seconds")
                .samples
                .iter()
                .find(|s| {
                    s.suffix == "_bucket"
                        && s.labels.contains(&("request".into(), "stats".into()))
                        && s.labels.contains(&("le".into(), le.into()))
                })
                .map(|s| s.value)
        };
        assert_eq!(bucket("0.05"), Some(0.0));
        assert_eq!(bucket("0.1"), Some(1.0));
    }

    #[tokio::test]
    async fn uses_the_tracker_snapshot_for_jobs() {
        let fake = full_stash();
        let exp = Exporter::new(fake.clone(), settings(&["Corrupt"], 5.0));
        exp.poll().await;
        let before = fake.count("jobs");
        let ms = exp.collect().await;
        assert_eq!(fake.count("jobs"), before, "no extra jobQueue request");
        assert!(ms.get("stash_job_duration_seconds").is_some());
        assert!(ms.get("stash_jobs_finished_total").is_some());
        assert!(ms.get("stash_job_last_success_timestamp_seconds").is_some());
        assert_eq!(
            metric(&ms, "stash_log_entries_total").value(&[("level", "error")]),
            Some(0.0)
        );
    }

    #[tokio::test]
    async fn scrape_is_cached() {
        let fake = full_stash();
        let mut s = settings(&["Corrupt"], 0.0);
        s.cache_seconds = 60.0;
        let exp = Exporter::new(fake.clone(), s);
        let first = exp.scrape().await;
        assert!(first.contains("stash_scenes 1200\n"));
        let calls = fake.count("stats");
        assert_eq!(exp.scrape().await, first);
        assert_eq!(fake.count("stats"), calls);
    }
}
