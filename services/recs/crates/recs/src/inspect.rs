//! Reports behind `recs explain`, `recs scene` and the /debug routes, so the CLI and
//! the browser always show the same numbers (DESIGN.md section 10).

use std::fmt::Write as _;

use serde::Serialize;
use time::OffsetDateTime;

use crate::features::{Column, Dropped, FeatureKind, SceneInfo, Snapshot};
use crate::ranker::{self, Activity, Context, Params, RankError, Ranked, Ranker};

#[derive(Serialize)]
pub struct SceneSummary {
    pub id: i32,
    pub title: Option<String>,
    pub duration: Option<f32>,
    pub height: Option<i32>,
    pub studio: Option<String>,
    pub performers: Vec<String>,
    pub tags: Vec<String>,
    pub play_count: i32,
    pub o_counter: i32,
    pub rating100: Option<i16>,
}

impl From<&SceneInfo> for SceneSummary {
    fn from(s: &SceneInfo) -> Self {
        Self {
            id: s.id,
            title: s.title.clone(),
            duration: s.duration,
            height: s.height,
            studio: s.studio.clone(),
            performers: s.performers.clone(),
            tags: s.tags.clone(),
            play_count: s.play_count,
            o_counter: s.o_counter,
            rating100: s.rating100,
        }
    }
}

#[derive(Serialize)]
pub struct RelatedReport {
    pub ranker: &'static str,
    pub seed: SceneSummary,
    pub params: Params,
    pub items: Vec<RelatedItem>,
}

#[derive(Serialize)]
pub struct RelatedItem {
    pub position: usize,
    #[serde(flatten)]
    pub ranked: Ranked,
    pub scene: SceneSummary,
}

pub fn related(
    snap: &Snapshot,
    params: &Params,
    activity: &Activity,
    seed: i32,
    n: usize,
    hide_vr: bool,
) -> Result<RelatedReport, RankError> {
    let ranker = ranker::current();
    let ctx = Context {
        snap,
        params,
        activity,
        now: OffsetDateTime::now_utc(),
        seed: 0,
        explain: true,
        hide_vr,
    };
    let ranked = ranker.related(&ctx, seed, n)?;
    let (_, seed_info) = snap.scene(seed).ok_or(RankError::UnknownScene(seed))?;
    Ok(RelatedReport {
        ranker: ranker.version(),
        seed: seed_info.into(),
        params: params.clone(),
        items: ranked
            .into_iter()
            .enumerate()
            .map(|(position, r)| {
                let scene = snap
                    .scene(r.scene_id)
                    .map(|(_, s)| s.into())
                    .expect("ranked scenes exist");
                RelatedItem {
                    position,
                    ranked: r,
                    scene,
                }
            })
            .collect(),
    })
}

#[derive(Serialize)]
pub struct HomeReport {
    pub ranker: &'static str,
    pub params: Params,
    pub taste: TasteReport,
    pub shelves: Vec<ShelfReport>,
    pub feed: Vec<RelatedItem>,
    pub rank_ms: u64,
}

#[derive(Serialize)]
pub struct TasteReport {
    /// Scenes with a non-zero engagement weight, and how many are liked (positive).
    pub weighted: usize,
    pub liked: usize,
    pub disliked: usize,
    pub fatigued: usize,
    /// The most liked scenes, compared one by one with every candidate.
    pub anchors: Vec<Anchor>,
    /// The profile's strongest features.
    pub profile: Vec<ProfileEntry>,
}

#[derive(Serialize)]
pub struct Anchor {
    pub scene_id: i32,
    pub title: Option<String>,
    pub weight: f32,
}

#[derive(Serialize)]
pub struct ProfileEntry {
    pub kind: FeatureKind,
    pub name: String,
    pub weight: f32,
}

#[derive(Serialize)]
pub struct ShelfReport {
    pub surface: &'static str,
    pub title: String,
    pub items: Vec<RelatedItem>,
}

/// What the For You page would show now, with the taste behind it.
pub fn home(
    snap: &Snapshot,
    params: &Params,
    activity: &Activity,
    n: usize,
    k: usize,
    hide_vr: bool,
) -> HomeReport {
    use crate::ranker::content_v1::{Taste, engagement};
    let ranker = ranker::current();
    let now = OffsetDateTime::now_utc();
    let ctx = Context {
        snap,
        params,
        activity,
        now,
        seed: 0,
        explain: true,
        hide_vr,
    };
    let started = std::time::Instant::now();
    let shelves = ranker.shelves(&ctx, n.min(20));
    let feed = ranker.home(&ctx, n);
    let rank_ms = started.elapsed().as_millis() as u64;

    let taste = Taste::new(&ctx);
    let weights: Vec<f32> = snap
        .scenes
        .iter()
        .map(|s| engagement(s, activity.disliked.contains(&s.id), now, params))
        .collect();
    let mut profile: Vec<ProfileEntry> = taste
        .profile
        .iter()
        .enumerate()
        .filter(|(_, w)| **w != 0.0)
        .map(|(c, &w)| ProfileEntry {
            kind: snap.columns[c].kind,
            name: snap.columns[c].name.clone(),
            weight: w,
        })
        .collect();
    profile.sort_by(|a, b| b.weight.total_cmp(&a.weight));
    profile.truncate(k);
    let item = |(position, r): (usize, Ranked)| RelatedItem {
        position,
        scene: snap
            .scene(r.scene_id)
            .map(|(_, s)| s.into())
            .expect("ranked scenes exist"),
        ranked: r,
    };
    HomeReport {
        ranker: ranker.version(),
        params: params.clone(),
        taste: TasteReport {
            weighted: weights.iter().filter(|w| **w != 0.0).count(),
            liked: weights.iter().filter(|w| **w > 0.0).count(),
            disliked: activity.disliked.len(),
            fatigued: activity.unclicked_views.len(),
            anchors: taste
                .anchors
                .iter()
                .take(k)
                .map(|&(row, w)| Anchor {
                    scene_id: snap.scenes[row].id,
                    title: snap.scenes[row].title.clone(),
                    weight: w,
                })
                .collect(),
            profile,
        },
        shelves: shelves
            .into_iter()
            .map(|sh| ShelfReport {
                surface: sh.surface,
                title: sh.title,
                items: sh.items.into_iter().enumerate().map(item).collect(),
            })
            .collect(),
        feed: feed.into_iter().enumerate().map(item).collect(),
        rank_ms,
    }
}

#[derive(Serialize)]
pub struct SceneReport {
    pub scene: SceneInfo,
    /// The scene's vector: each feature with its IDF and final weight.
    pub vector: Vec<VectorEntry>,
    /// Display names that are not in the vector (too common, too rare or excluded).
    pub not_in_vector: Vec<String>,
    /// Nearest scenes by cosine, before any ranking rules.
    pub neighbours: Vec<Neighbour>,
}

#[derive(Serialize)]
pub struct VectorEntry {
    pub kind: FeatureKind,
    pub name: String,
    pub df: u32,
    pub idf: f32,
    pub weight: f32,
}

#[derive(Serialize)]
pub struct Neighbour {
    pub scene_id: i32,
    pub title: Option<String>,
    pub cos: f32,
}

pub fn scene(snap: &Snapshot, id: i32, k: usize) -> Result<SceneReport, RankError> {
    let (row, info) = snap.scene(id).ok_or(RankError::UnknownScene(id))?;
    let mut vector: Vec<VectorEntry> = snap
        .row(row)
        .iter()
        .map(|(c, &w)| {
            let Column {
                kind,
                name,
                df,
                idf,
                ..
            } = &snap.columns[c];
            VectorEntry {
                kind: *kind,
                name: name.clone(),
                df: *df,
                idf: *idf,
                weight: w,
            }
        })
        .collect();
    vector.sort_by(|a, b| b.weight.total_cmp(&a.weight));
    let in_vector: std::collections::HashSet<&str> =
        vector.iter().map(|v| v.name.as_str()).collect();
    let not_in_vector = info
        .tags
        .iter()
        .chain(&info.performers)
        .chain(info.studio.iter())
        .filter(|n| !in_vector.contains(n.as_str()))
        .cloned()
        .collect();

    let dense = snap.dense(row);
    let mut near: Vec<(usize, f32)> = snap
        .scores_against(&dense)
        .into_iter()
        .enumerate()
        .filter(|&(r, c)| r != row && c > 0.0)
        .collect();
    near.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let neighbours = near
        .into_iter()
        .take(k)
        .map(|(r, cos)| Neighbour {
            scene_id: snap.scenes[r].id,
            title: snap.scenes[r].title.clone(),
            cos,
        })
        .collect();
    Ok(SceneReport {
        scene: info.clone(),
        vector,
        not_in_vector,
        neighbours,
    })
}

#[derive(Serialize)]
pub struct SnapshotReport<'a> {
    pub built_at: Option<String>,
    pub build_ms: u128,
    pub scenes: usize,
    pub scenes_without_file: usize,
    pub zero_vectors: usize,
    pub columns: std::collections::BTreeMap<FeatureKind, usize>,
    pub nnz: usize,
    pub dropped: &'a Dropped,
    pub params: &'a Params,
}

pub fn snapshot(snap: &Snapshot) -> SnapshotReport<'_> {
    let mut columns = std::collections::BTreeMap::new();
    for c in &snap.columns {
        *columns.entry(c.kind).or_default() += 1;
    }
    SnapshotReport {
        built_at: snap
            .built_at
            .format(&time::format_description::well_known::Rfc3339)
            .ok(),
        build_ms: snap.build_ms,
        scenes: snap.scenes.len(),
        scenes_without_file: snap.scenes.iter().filter(|s| !s.has_file()).count(),
        zero_vectors: snap.zero_vectors,
        columns,
        nnz: snap.matrix.nnz(),
        dropped: &snap.dropped,
        params: &snap.params,
    }
}

// ---------------------------------------------------------------- terminal output

fn title(t: &Option<String>, width: usize) -> String {
    let t = t.as_deref().unwrap_or("(untitled)");
    if t.chars().count() > width {
        format!("{}…", t.chars().take(width - 1).collect::<String>())
    } else {
        t.to_string()
    }
}

fn names(s: &SceneSummary) -> String {
    let mut parts: Vec<String> = s.performers.clone();
    parts.extend(s.studio.clone());
    parts.extend(s.tags.iter().cloned());
    parts.join(", ")
}

pub fn print_related(r: &RelatedReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "related to {} \"{}\"  [{}]",
        r.seed.id,
        title(&r.seed.title, 60),
        r.ranker
    );
    let _ = writeln!(out, "  features: {}", names(&r.seed));
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{:>4} {:>7} {:>7} {:>7} {:>7} {:>6} {:>6}  {:<38} title",
        "pos", "scene", "score", "seed", "played", "norm", "sim", "reasons"
    );
    for it in &r.items {
        let b = it.ranked.breakdown.as_ref();
        let term = |name: &str| {
            b.and_then(|b| b.terms.iter().find(|t| t.0 == name))
                .map_or(0.0, |t| t.1)
        };
        let _ = writeln!(
            out,
            "{:>4} {:>7} {:>7.3} {:>7.3} {:>7.3} {:>6.3} {:>6.3}  {:<38} {}",
            it.position + 1,
            it.ranked.scene_id,
            it.ranked.score,
            term("seed_cos"),
            term("played_penalty"),
            b.map_or(0.0, |b| b.relevance_norm),
            b.map_or(0.0, |b| b.max_sim_to_picked),
            title(&Some(it.ranked.reasons.join(", ")), 38),
            title(&it.scene.title, 50),
        );
    }
    if r.items.is_empty() {
        let _ = writeln!(out, "  (no related scenes)");
    }
    out
}

pub fn print_home(r: &HomeReport) -> String {
    let mut out = String::new();
    let t = &r.taste;
    let _ = writeln!(
        out,
        "home  [{}]  ranked in {} ms\n  taste: {} weighted scenes, {} liked, {} disliked, {} fatigued",
        r.ranker, r.rank_ms, t.weighted, t.liked, t.disliked, t.fatigued
    );
    let _ = writeln!(out, "\ntop anchors:");
    for a in &t.anchors {
        let _ = writeln!(
            out,
            "  {:>7}  {:.3}  {}",
            a.scene_id,
            a.weight,
            title(&a.title, 60)
        );
    }
    let _ = writeln!(out, "\nprofile:");
    for p in &t.profile {
        let _ = writeln!(
            out,
            "  {:<10} {:<30} {:>7.3}",
            format!("{:?}", p.kind).to_lowercase(),
            title(&Some(p.name.clone()), 30),
            p.weight
        );
    }
    for sh in &r.shelves {
        let _ = writeln!(out, "\n{} ({}):", sh.title, sh.surface);
        for it in sh.items.iter().take(5) {
            let _ = writeln!(
                out,
                "  {:>7}  {:<38} {}",
                it.ranked.scene_id,
                title(&Some(it.ranked.reasons.join(", ")), 38),
                title(&it.scene.title, 50)
            );
        }
    }
    let _ = writeln!(out, "\nFor You:");
    let _ = writeln!(
        out,
        "{:>4} {:>7} {:>7} {:>7} {:>7} {:>7} {:>6}  {:<38} title",
        "pos", "scene", "score", "profile", "anchor", "fatigue", "sim", "reasons"
    );
    for it in &r.feed {
        let b = it.ranked.breakdown.as_ref();
        let term = |name: &str| {
            b.and_then(|b| b.terms.iter().find(|t| t.0 == name))
                .map_or(0.0, |t| t.1)
        };
        let _ = writeln!(
            out,
            "{:>4} {:>7} {:>7.3} {:>7.3} {:>7.3} {:>7.3} {:>6.3}  {:<38} {}",
            it.position + 1,
            it.ranked.scene_id,
            it.ranked.score,
            term("profile_cos"),
            term("anchor_sim"),
            term("fatigue"),
            b.map_or(0.0, |b| b.max_sim_to_picked),
            title(&Some(it.ranked.reasons.join(", ")), 38),
            title(&it.scene.title, 50),
        );
    }
    out
}

pub fn print_scene(r: &SceneReport) -> String {
    let mut out = String::new();
    let s = &r.scene;
    let _ = writeln!(out, "scene {} \"{}\"", s.id, title(&s.title, 70));
    let _ = writeln!(
        out,
        "  duration {}  height {}  plays {}  o {}  rating {}  resume {:.0}s",
        s.duration.map_or("no file".into(), |d| format!("{d:.0}s")),
        s.height.map_or("-".into(), |h| h.to_string()),
        s.play_count,
        s.o_counter,
        s.rating100.map_or("-".into(), |r| r.to_string()),
        s.resume_time,
    );
    let _ = writeln!(out, "\nvector ({} features):", r.vector.len());
    let _ = writeln!(
        out,
        "  {:<10} {:<30} {:>5} {:>6} {:>7}",
        "kind", "name", "df", "idf", "weight"
    );
    for v in &r.vector {
        let _ = writeln!(
            out,
            "  {:<10} {:<30} {:>5} {:>6.2} {:>7.3}",
            format!("{:?}", v.kind).to_lowercase(),
            title(&Some(v.name.clone()), 30),
            v.df,
            v.idf,
            v.weight
        );
    }
    if r.vector.is_empty() {
        let _ = writeln!(
            out,
            "  (zero vector: this scene can only appear through exploration)"
        );
    }
    if !r.not_in_vector.is_empty() {
        let _ = writeln!(out, "  not in vector: {}", r.not_in_vector.join(", "));
    }
    let _ = writeln!(out, "\nnearest by cosine:");
    for n in &r.neighbours {
        let _ = writeln!(
            out,
            "  {:>7}  {:.3}  {}",
            n.scene_id,
            n.cos,
            title(&n.title, 60)
        );
    }
    out
}
