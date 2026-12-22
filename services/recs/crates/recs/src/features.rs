//! Item vectors and the in-memory snapshot (DESIGN.md section 7, "Item vectors").
//!
//! A [`Snapshot`] is immutable. [`Store`] swaps a new one in atomically when the
//! mirror changes, so requests keep reading the old one while a rebuild runs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use serde::{Deserialize, Serialize};
use sprs::{CsMat, CsVecView};
use sqlx::PgPool;
use time::OffsetDateTime;
use tracing::{info, warn};

use crate::ranker::Params;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeatureKind {
    Tag,
    Performer,
    Studio,
}

impl TryFrom<String> for FeatureKind {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        Self::parse(&s).ok_or(s)
    }
}

impl FeatureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tag => "tag",
            Self::Performer => "performer",
            Self::Studio => "studio",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "tag" => Some(Self::Tag),
            "performer" => Some(Self::Performer),
            "studio" => Some(Self::Studio),
            _ => None,
        }
    }
}

/// What the ranker and the debug tools know about a scene.
#[derive(Debug, Clone, Serialize)]
pub struct SceneInfo {
    pub id: i32,
    pub title: Option<String>,
    pub duration: Option<f32>,
    pub height: Option<i32>,
    pub created_at: OffsetDateTime,
    pub rating100: Option<i16>,
    pub o_counter: i32,
    pub play_count: i32,
    pub play_duration: f32,
    pub resume_time: f32,
    pub last_played_at: Option<OffsetDateTime>,
    pub studio: Option<String>,
    pub performers: Vec<String>,
    pub tags: Vec<String>,
    /// A VR scene, by its tags or its file (see vr.rs).
    pub vr: bool,
    /// When it was played, from Stash's play history, oldest first.
    pub plays: Vec<OffsetDateTime>,
}

impl SceneInfo {
    pub fn has_file(&self) -> bool {
        self.duration.is_some()
    }
}

/// One column of the item matrix.
#[derive(Debug, Clone, Serialize)]
pub struct Column {
    pub kind: FeatureKind,
    pub id: i32,
    pub name: String,
    pub df: u32,
    pub idf: f32,
}

/// Features left out of the matrix, and why. Shown by `/debug/snapshot`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Dropped {
    /// On more than `max_df_share` of scenes.
    pub too_common: Vec<String>,
    /// On fewer than `min_df` scenes.
    pub too_rare: usize,
    /// Workflow tags from EXCLUDED_TAGS.
    pub excluded: Vec<String>,
}

#[derive(Clone)]
pub struct Snapshot {
    pub built_at: OffsetDateTime,
    pub build_ms: u128,
    pub fingerprint: String,
    /// Feature-building parameters used for this snapshot.
    pub params: Params,
    pub scenes: Vec<SceneInfo>,
    pub row_of: HashMap<i32, usize>,
    /// One L2-normalized row per scene, so a dot product is cosine similarity.
    pub matrix: CsMat<f32>,
    /// The same matrix by column: which scenes have each feature. Lets a sparse row be
    /// scored against every scene by touching only scenes that share a feature.
    pub by_column: CsMat<f32>,
    pub columns: Vec<Column>,
    pub dropped: Dropped,
    pub zero_vectors: usize,
    /// Per row, the scenes often watched in the same session (see cowatch.rs).
    pub cowatch: Vec<Vec<crate::cowatch::Neighbour>>,
}

/// Raw inputs to [`Snapshot::build`], as read from Postgres.
pub struct Inputs {
    pub scenes: Vec<SceneInfo>,
    /// (scene_id, kind, feature_id)
    pub links: Vec<(i32, FeatureKind, i32)>,
    pub names: HashMap<(FeatureKind, i32), String>,
}

impl Snapshot {
    pub fn row(&self, i: usize) -> CsVecView<'_, f32> {
        self.matrix.outer_view(i).expect("row in range")
    }

    /// A scene's `k` most specific tags (highest IDF): the ones worth offering as
    /// "less of" choices. Excluded and too-common tags aren't in the matrix.
    pub fn top_tags(&self, row: usize, k: usize) -> Vec<String> {
        let mut tags: Vec<&Column> = self
            .row(row)
            .iter()
            .map(|(c, _)| &self.columns[c])
            .filter(|c| c.kind == FeatureKind::Tag)
            .collect();
        tags.sort_by(|a, b| b.idf.total_cmp(&a.idf).then(a.name.cmp(&b.name)));
        tags.into_iter().take(k).map(|c| c.name.clone()).collect()
    }

    pub fn scene(&self, id: i32) -> Option<(usize, &SceneInfo)> {
        self.row_of.get(&id).map(|&i| (i, &self.scenes[i]))
    }

    /// Cosine similarity of two scenes, by row.
    pub fn cos(&self, a: usize, b: usize) -> f32 {
        self.row(a).dot(&self.row(b))
    }

    /// The row as a dense vector, for scoring every scene against it.
    pub fn dense(&self, i: usize) -> Vec<f32> {
        let mut v = vec![0.0; self.columns.len()];
        for (c, &x) in self.row(i).iter() {
            v[c] = x;
        }
        v
    }

    /// Calls `f(row, cos)` for every scene sharing a feature with scene `row`, using
    /// the column index. `acc` is scratch space of one slot per scene, left zeroed.
    pub fn for_each_similar(&self, row: usize, acc: &mut [f32], mut f: impl FnMut(usize, f32)) {
        let mut touched: Vec<usize> = Vec::new();
        for (c, &v) in self.row(row).iter() {
            if let Some(col) = self.by_column.outer_view(c) {
                for (r, &w) in col.iter() {
                    if acc[r] == 0.0 {
                        touched.push(r);
                    }
                    acc[r] += v * w;
                }
            }
        }
        for r in touched {
            f(r, acc[r]);
            acc[r] = 0.0;
        }
    }

    /// Dot product of every row with a dense vector.
    pub fn scores_against(&self, dense: &[f32]) -> Vec<f32> {
        self.matrix
            .outer_iterator()
            .map(|row| row.iter().map(|(c, &x)| x * dense[c]).sum())
            .collect()
    }

    pub fn build(
        inputs: Inputs,
        params: &Params,
        excluded_tags: &[String],
        fingerprint: String,
    ) -> Self {
        let t = Instant::now();
        let Inputs {
            mut scenes,
            mut links,
            names,
        } = inputs;
        scenes.sort_by_key(|s| s.id);
        let row_of: HashMap<i32, usize> =
            scenes.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
        links.retain(|(sid, _, _)| row_of.contains_key(sid));
        links.sort_unstable();
        links.dedup();

        let name_of = |k: FeatureKind, id: i32| {
            names
                .get(&(k, id))
                .cloned()
                .unwrap_or_else(|| format!("{k:?} {id}"))
        };

        // Names for display, before anything is dropped.
        for &(sid, kind, fid) in &links {
            let s = &mut scenes[row_of[&sid]];
            match kind {
                FeatureKind::Tag => s.tags.push(name_of(kind, fid)),
                FeatureKind::Performer => s.performers.push(name_of(kind, fid)),
                FeatureKind::Studio => s.studio = Some(name_of(kind, fid)),
            }
        }
        for s in &mut scenes {
            s.vr = s.vr || s.tags.iter().any(|t| crate::vr::tag_is_vr(t));
        }

        let excluded = Excluded::new(excluded_tags);
        let mut df: BTreeMap<(FeatureKind, i32), u32> = BTreeMap::new();
        for &(_, kind, fid) in &links {
            *df.entry((kind, fid)).or_default() += 1;
        }
        let n = scenes.len().max(1) as f64;
        let mut dropped = Dropped::default();
        let mut columns = Vec::new();
        let mut col_of: HashMap<(FeatureKind, i32), usize> = HashMap::new();
        for (&(kind, id), &d) in &df {
            let name = name_of(kind, id);
            if kind == FeatureKind::Tag && excluded.matches(&name) {
                dropped.excluded.push(name);
            } else if f64::from(d) / n > params.max_df_share {
                dropped.too_common.push(name);
            } else if d < params.min_df {
                dropped.too_rare += 1;
            } else {
                col_of.insert((kind, id), columns.len());
                columns.push(Column {
                    kind,
                    id,
                    name,
                    df: d,
                    idf: (n / f64::from(d)).ln() as f32,
                });
            }
        }

        // Rows: binary × IDF per block, L2 per block, block weights, then L2 overall.
        let weight = |k: FeatureKind| match k {
            FeatureKind::Tag => params.weight_tags,
            FeatureKind::Performer => params.weight_performers,
            FeatureKind::Studio => params.weight_studio,
        };
        let mut per_scene: Vec<Vec<usize>> = vec![Vec::new(); scenes.len()];
        for &(sid, kind, fid) in &links {
            if let Some(&c) = col_of.get(&(kind, fid)) {
                per_scene[row_of[&sid]].push(c);
            }
        }
        let mut indptr = Vec::with_capacity(scenes.len() + 1);
        let mut indices = Vec::new();
        let mut data = Vec::new();
        let mut zero_vectors = 0;
        indptr.push(0);
        for cols in &mut per_scene {
            cols.sort_unstable();
            let mut block_norm: HashMap<FeatureKind, f32> = HashMap::new();
            for &c in cols.iter() {
                *block_norm.entry(columns[c].kind).or_default() += columns[c].idf.powi(2);
            }
            let vals: Vec<f32> = cols
                .iter()
                .map(|&c| {
                    let k = columns[c].kind;
                    columns[c].idf / block_norm[&k].sqrt() * weight(k)
                })
                .collect();
            let norm = vals.iter().map(|v| v * v).sum::<f32>().sqrt();
            if norm > 0.0 {
                indices.extend_from_slice(cols);
                data.extend(vals.iter().map(|v| v / norm));
            } else {
                zero_vectors += 1;
            }
            indptr.push(indices.len());
        }
        let matrix = CsMat::new((scenes.len(), columns.len()), indptr, indices, data);
        let by_column = matrix.to_csc();
        let cowatch = crate::cowatch::build(&scenes, params, None);

        Snapshot {
            built_at: OffsetDateTime::now_utc(),
            build_ms: t.elapsed().as_millis(),
            fingerprint,
            params: params.clone(),
            scenes,
            row_of,
            matrix,
            by_column,
            columns,
            dropped,
            zero_vectors,
            cowatch,
        }
    }

    pub async fn load(
        pool: &PgPool,
        params: &Params,
        excluded_tags: &[String],
    ) -> anyhow::Result<Self> {
        let t = Instant::now();
        let fingerprint = fingerprint(pool).await?;
        let rows: Vec<SceneRow> = sqlx::query_as(
            "SELECT id, title, duration, height, created_at, rating100, o_counter, play_count,
                    play_duration, resume_time, last_played_at, vr_file, play_history
             FROM scene ORDER BY id",
        )
        .fetch_all(pool)
        .await?;
        let links: Vec<(i32, String, i32)> =
            sqlx::query_as("SELECT scene_id, kind, feature_id FROM scene_feature")
                .fetch_all(pool)
                .await?;
        let names: Vec<(String, i32, String)> =
            sqlx::query_as("SELECT kind, id, name FROM feature")
                .fetch_all(pool)
                .await?;
        let read_ms = t.elapsed().as_millis();

        let inputs = Inputs {
            scenes: rows.into_iter().map(SceneRow::into_info).collect(),
            links: links
                .into_iter()
                .filter_map(|(s, k, f)| FeatureKind::parse(&k).map(|k| (s, k, f)))
                .collect(),
            names: names
                .into_iter()
                .filter_map(|(k, id, n)| FeatureKind::parse(&k).map(|k| ((k, id), n)))
                .collect(),
        };
        let snap = Self::build(inputs, params, excluded_tags, fingerprint);
        info!(
            scenes = snap.scenes.len(),
            columns = snap.columns.len(),
            nnz = snap.matrix.nnz(),
            zero_vectors = snap.zero_vectors,
            read_ms = read_ms as u64,
            build_ms = snap.build_ms as u64,
            "snapshot built"
        );
        Ok(snap)
    }
}

/// EXCLUDED_TAGS: exact names, or prefixes ending in `*` (e.g. `qbt:*`). Case-insensitive.
struct Excluded {
    exact: HashSet<String>,
    prefixes: Vec<String>,
}

impl Excluded {
    fn new(patterns: &[String]) -> Self {
        let mut exact = HashSet::new();
        let mut prefixes = Vec::new();
        for p in patterns
            .iter()
            .map(|p| p.trim().to_lowercase())
            .filter(|p| !p.is_empty())
        {
            match p.strip_suffix('*') {
                Some(prefix) => prefixes.push(prefix.to_string()),
                None => {
                    exact.insert(p);
                }
            }
        }
        Self { exact, prefixes }
    }

    fn matches(&self, name: &str) -> bool {
        let n = name.to_lowercase();
        self.exact.contains(&n) || self.prefixes.iter().any(|p| n.starts_with(p.as_str()))
    }
}

#[derive(sqlx::FromRow)]
struct SceneRow {
    id: i32,
    title: Option<String>,
    duration: Option<f32>,
    height: Option<i32>,
    created_at: OffsetDateTime,
    rating100: Option<i16>,
    o_counter: i32,
    play_count: i32,
    play_duration: f32,
    resume_time: f32,
    last_played_at: Option<OffsetDateTime>,
    vr_file: bool,
    play_history: Vec<OffsetDateTime>,
}

impl SceneRow {
    fn into_info(self) -> SceneInfo {
        SceneInfo {
            id: self.id,
            title: self.title,
            duration: self.duration,
            height: self.height,
            created_at: self.created_at,
            rating100: self.rating100,
            o_counter: self.o_counter,
            play_count: self.play_count,
            play_duration: self.play_duration,
            resume_time: self.resume_time,
            last_played_at: self.last_played_at,
            studio: None,
            performers: Vec::new(),
            tags: Vec::new(),
            vr: self.vr_file,
            plays: {
                let mut p = self.play_history;
                p.sort_unstable();
                p
            },
        }
    }
}

/// Cheap summary of everything a snapshot depends on. A change means rebuild.
pub async fn fingerprint(pool: &PgPool) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar(
        "SELECT concat_ws('|',
           (SELECT count(*) FROM scene),
           (SELECT max(updated_at) FROM scene),
           (SELECT sum(play_count + o_counter + cardinality(play_history)) FROM scene),
           (SELECT sum(play_duration)::bigint FROM scene),
           (SELECT count(*) FILTER (WHERE vr_file) FROM scene),
           (SELECT sum(resume_time)::bigint FROM scene),
           (SELECT max(last_played_at) FROM scene),
           (SELECT count(*) FROM scene_feature),
           (SELECT count(*) FROM feature),
           (SELECT sum(length(name)) FROM feature))",
    )
    .fetch_one(pool)
    .await?)
}

/// Holds the current snapshot and rebuilds it when the mirror changes.
pub struct Store {
    current: ArcSwapOption<Snapshot>,
    params: Params,
    excluded_tags: Vec<String>,
}

impl Store {
    pub fn new(params: Params, excluded_tags: Vec<String>) -> Self {
        Self {
            current: ArcSwapOption::empty(),
            params,
            excluded_tags,
        }
    }

    pub fn get(&self) -> Option<Arc<Snapshot>> {
        self.current.load_full()
    }

    pub fn params(&self) -> &Params {
        &self.params
    }

    pub fn excluded_tags(&self) -> &[String] {
        &self.excluded_tags
    }

    /// Rebuilds if the fingerprint changed. Returns whether it did.
    pub async fn refresh(&self, pool: &PgPool) -> anyhow::Result<bool> {
        let fp = fingerprint(pool).await?;
        if self.get().is_some_and(|s| s.fingerprint == fp) {
            return Ok(false);
        }
        let t = Instant::now();
        let snap = Snapshot::load(pool, &self.params, &self.excluded_tags).await?;
        crate::metrics::METRICS.snapshot(snap.scenes.len(), snap.columns.len(), t.elapsed());
        self.current.store(Some(Arc::new(snap)));
        Ok(true)
    }

    /// Polls for changes, whether from this process's syncs, the CLI or `dev seed`.
    pub async fn watch(self: Arc<Self>, pool: PgPool, every: Duration) {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(e) = self.refresh(&pool).await {
                warn!(error = %e, "snapshot refresh failed; keeping the previous one");
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn info(id: i32) -> SceneInfo {
        SceneInfo {
            id,
            title: Some(format!("s{id}")),
            duration: Some(600.0),
            height: Some(1080),
            created_at: OffsetDateTime::UNIX_EPOCH,
            rating100: None,
            o_counter: 0,
            play_count: 0,
            play_duration: 0.0,
            resume_time: 0.0,
            last_played_at: None,
            studio: None,
            performers: vec![],
            tags: vec![],
            vr: false,
            plays: vec![],
        }
    }

    /// Scenes 1..=n; `links` as (scene, kind, feature id). Names are "<kind><id>".
    pub fn snapshot(n: i32, links: &[(i32, FeatureKind, i32)], excluded: &[&str]) -> Snapshot {
        let names = links
            .iter()
            .map(|&(_, k, f)| ((k, f), format!("{k:?}{f}").to_lowercase()))
            .collect();
        let inputs = Inputs {
            scenes: (1..=n).map(info).collect(),
            links: links.to_vec(),
            names,
        };
        let excluded: Vec<String> = excluded.iter().map(|s| s.to_string()).collect();
        Snapshot::build(inputs, &Params::default(), &excluded, String::new())
    }

    use FeatureKind::{Performer as P, Studio as S, Tag as T};

    #[test]
    fn rows_are_unit_length_and_cosine_works() {
        let s = snapshot(
            4,
            &[
                (1, T, 1),
                (2, T, 1),
                (1, P, 1),
                (2, P, 1),
                (3, T, 2),
                (4, T, 2),
                (1, S, 1),
                (3, S, 1),
            ],
            &[],
        );
        for i in 0..4 {
            let n: f32 = s.row(i).iter().map(|(_, v)| v * v).sum();
            assert!((n - 1.0).abs() < 1e-5, "row {i} norm {n}");
        }
        assert!(s.cos(0, 1) > 0.8, "same tag and performer");
        assert_eq!(s.cos(1, 2), 0.0, "nothing shared");
        assert!(
            s.cos(0, 2) > 0.0 && s.cos(0, 2) < s.cos(0, 1),
            "studio only, weighted 0.5"
        );
    }

    #[test]
    fn drops_common_rare_and_excluded_features() {
        // Tag 1 is on 3 of 4 scenes (> 50%), tag 2 on one, tag 3 is a workflow tag.
        let s = snapshot(
            4,
            &[
                (1, T, 1),
                (2, T, 1),
                (3, T, 1),
                (1, T, 2),
                (1, T, 3),
                (2, T, 3),
                (3, T, 4),
                (4, T, 4),
            ],
            &["Tag3"],
        );
        let names: Vec<&str> = s.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["tag4"]);
        assert_eq!(s.dropped.too_common, vec!["tag1"]);
        assert_eq!(s.dropped.too_rare, 1);
        assert_eq!(s.dropped.excluded, vec!["tag3"]);
        // Display names keep everything.
        assert_eq!(s.scenes[0].tags.len(), 3);
    }

    #[test]
    fn excluded_tags_match_names_and_prefixes() {
        let e = Excluded::new(&["Corrupt".into(), " qbt:* ".into(), "".into()]);
        assert!(e.matches("corrupt"));
        assert!(e.matches("qbt:SomeTracker"));
        assert!(e.matches("QBT:x"));
        assert!(!e.matches("corrupted"));
        assert!(!e.matches("beach"));
    }

    #[test]
    fn untagged_scenes_get_zero_vectors() {
        // Tag 1 is on 2 of 4 scenes (50%, kept); scenes 3 and 4 have nothing.
        let s = snapshot(4, &[(1, T, 1), (2, T, 1)], &[]);
        assert_eq!(s.zero_vectors, 2);
        assert!(s.cos(0, 1) > 0.99);
        assert_eq!(s.row(2).nnz(), 0);
        assert_eq!(s.cos(0, 2), 0.0);
    }

    #[test]
    fn for_each_similar_matches_cos() {
        let s = snapshot(
            4,
            &[
                (1, T, 1),
                (2, T, 1),
                (2, T, 2),
                (3, T, 2),
                (4, T, 3),
                (1, T, 3),
            ],
            &[],
        );
        let mut acc = vec![0.0; 4];
        let mut seen = Vec::new();
        s.for_each_similar(1, &mut acc, |r, c| {
            assert!((c - s.cos(1, r)).abs() < 1e-6);
            seen.push(r);
        });
        seen.sort();
        assert_eq!(seen, vec![0, 1, 2], "scene 4 shares nothing with scene 2");
        assert!(acc.iter().all(|&v| v == 0.0), "scratch left clean");
    }

    #[test]
    fn scores_against_matches_cos() {
        let s = snapshot(3, &[(1, T, 1), (2, T, 1), (2, T, 2), (3, T, 2)], &[]);
        let d = s.dense(1);
        let all = s.scores_against(&d);
        for (i, &v) in all.iter().enumerate() {
            assert!((v - s.cos(1, i)).abs() < 1e-6);
        }
    }
}
