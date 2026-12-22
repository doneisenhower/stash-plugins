//! Mirrors Stash into Postgres. See DESIGN.md section 5.
//!
//! Every job fetches everything it needs from Stash first, then applies it in a
//! single transaction. A failed or interrupted fetch writes nothing, and a
//! dry run is the same transaction rolled back.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::time::Instant;

use anyhow::Context as _;
use clap::ValueEnum;
use serde::Serialize;
use sqlx::pool::PoolConnection;
use sqlx::{PgPool, Postgres, Transaction};
use time::{Duration as TimeDuration, OffsetDateTime};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::config::Config;
use crate::stash::{self, Activity, Page, Stash, StashError, StashScene};

/// Advisory lock key shared by every sync job, in every process ("recssync").
const LOCK_KEY: i64 = 0x7265_6373_7379_6e63;
/// Overlap for the metadata job, so clock skew and slow commits are not missed.
const METADATA_OVERLAP: TimeDuration = TimeDuration::days(1);
/// A full sync refuses to delete more than this share of the mirror at once.
const MAX_DELETE_SHARE: f64 = 0.2;
/// ... unless the number is this small.
const MAX_DELETE_FLOOR: usize = 100;
/// Rows per bulk insert.
const CHUNK: usize = 20_000;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Full,
    Metadata,
    Activity,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Full => "full",
            Kind::Metadata => "metadata",
            Kind::Activity => "activity",
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Stats {
    pub kind: Option<Kind>,
    pub dry_run: bool,
    /// Scenes (or activity rows) received from Stash, after deduping.
    pub fetched: usize,
    /// Stash's reported count, from the first and last page.
    pub reported: Option<(u64, u64)>,
    pub pages: u32,
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub deleted: usize,
    /// Why deletions were skipped, if they were.
    pub deletes_skipped: Option<String>,
    /// Activity rows for scenes not yet in the mirror; the next metadata or full sync adds them.
    pub activity_missing: usize,
    pub fetch_ms: u128,
    pub apply_ms: u128,
    pub duration_ms: u128,
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("another sync is running")]
    Busy,
    #[error(
        "this mirror was built from {mirror}, not {configured}: use a separate DATABASE_URL for each Stash, \
         or run `recs dev reset` to start over"
    )]
    WrongStash { mirror: String, configured: String },
    #[error(transparent)]
    Stash(#[from] StashError),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<sqlx::Error> for SyncError {
    fn from(e: sqlx::Error) -> Self {
        SyncError::Other(e.into())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub dry_run: bool,
    /// Skip the mass-deletion guard. The completeness checks still apply.
    pub allow_mass_delete: bool,
}

/// The session-level advisory lock, held on its own connection for the whole job.
pub struct SyncLock {
    conn: Option<PoolConnection<Postgres>>,
}

impl SyncLock {
    pub async fn try_acquire(pool: &PgPool) -> anyhow::Result<Option<Self>> {
        let mut conn = pool.acquire().await?;
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(LOCK_KEY)
            .fetch_one(&mut *conn)
            .await?;
        Ok(got.then_some(Self { conn: Some(conn) }))
    }

    pub async fn release(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let r = sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(LOCK_KEY)
                .execute(&mut *conn)
                .await;
            if r.is_err() {
                // Closing the session releases the lock too.
                drop(conn.detach());
            }
        }
    }
}

impl Drop for SyncLock {
    fn drop(&mut self) {
        // Never hand a locked session back to the pool: close it instead.
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
        }
    }
}

/// True if any process holds the sync lock.
pub async fn is_running(pool: &PgPool) -> anyhow::Result<bool> {
    let key = LOCK_KEY as u64;
    let (hi, lo) = ((key >> 32) as i64, (key & 0xffff_ffff) as i64);
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_locks
          WHERE locktype = 'advisory' AND classid::bigint = $1 AND objid::bigint = $2 AND granted
            AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
    )
    .bind(hi)
    .bind(lo)
    .fetch_one(pool)
    .await?)
}

/// Takes the lock, runs one job, releases the lock.
pub async fn run(
    pool: &PgPool,
    stash: &Stash,
    cfg: &Config,
    kind: Kind,
    opts: Options,
) -> Result<Stats, SyncError> {
    let lock = SyncLock::try_acquire(pool).await?.ok_or(SyncError::Busy)?;
    let result = run_locked(pool, stash, cfg, kind, opts).await;
    lock.release().await;
    result
}

/// Runs one job. The caller must hold a [`SyncLock`].
pub async fn run_locked(
    pool: &PgPool,
    stash: &Stash,
    cfg: &Config,
    kind: Kind,
    opts: Options,
) -> Result<Stats, SyncError> {
    let started_at = OffsetDateTime::now_utc();
    let t0 = Instant::now();
    let span = info_span!("sync", kind = kind.as_str(), dry_run = opts.dry_run);

    let result = async {
        check_source(pool, stash, opts.dry_run).await?;
        match kind {
            Kind::Full => full(pool, stash, cfg, opts).await,
            Kind::Metadata => metadata(pool, stash, cfg, opts).await,
            Kind::Activity => activity(pool, stash, cfg, opts).await,
        }
    }
    .instrument(span.clone())
    .await;

    let _enter = span.enter();
    match result {
        Ok(mut stats) => {
            stats.kind = Some(kind);
            stats.dry_run = opts.dry_run;
            stats.duration_ms = t0.elapsed().as_millis();
            info!(
                fetched = stats.fetched,
                inserted = stats.inserted,
                updated = stats.updated,
                deleted = stats.deleted,
                deletes_skipped = stats.deletes_skipped.as_deref(),
                ms = stats.duration_ms as u64,
                "sync finished"
            );
            if !opts.dry_run {
                record(pool, kind, started_at, Some(&stats), None).await?;
                crate::metrics::METRICS.sync(kind.as_str(), true, t0.elapsed());
            }
            Ok(stats)
        }
        Err(e) => {
            warn!(error = %e, "sync failed");
            if !opts.dry_run {
                let _ = record(pool, kind, started_at, None, Some(&e.to_string())).await;
                crate::metrics::METRICS.sync(kind.as_str(), false, t0.elapsed());
            }
            Err(e)
        }
    }
}

/// Binds the mirror to one Stash on its first sync, and refuses any other after that.
async fn check_source(pool: &PgPool, stash: &Stash, dry_run: bool) -> Result<(), SyncError> {
    let configured = stash.endpoint().as_str().to_string();
    let mirror: Option<String> =
        sqlx::query_scalar("SELECT value FROM mirror_meta WHERE key = 'stash_endpoint'")
            .fetch_optional(pool)
            .await?;
    match mirror {
        Some(m) if m != configured => Err(SyncError::WrongStash {
            mirror: m,
            configured,
        }),
        Some(_) => Ok(()),
        None => {
            let scenes: i64 = sqlx::query_scalar("SELECT count(*) FROM scene")
                .fetch_one(pool)
                .await?;
            if scenes > 0 {
                // Scenes from before this check existed, or from `dev seed`: source unknown.
                return Err(SyncError::WrongStash {
                    mirror: "an unknown source".into(),
                    configured,
                });
            }
            if !dry_run {
                sqlx::query("INSERT INTO mirror_meta (key, value) VALUES ('stash_endpoint', $1)")
                    .bind(&configured)
                    .execute(pool)
                    .await?;
            }
            Ok(())
        }
    }
}

async fn record(
    pool: &PgPool,
    kind: Kind,
    started_at: OffsetDateTime,
    stats: Option<&Stats>,
    error: Option<&str>,
) -> anyhow::Result<()> {
    let ok = stats.is_some();
    let duration = stats.map(|s| s.duration_ms as i64);
    let stats = stats.map(serde_json::to_value).transpose()?;
    sqlx::query(
        "INSERT INTO sync_state (job, last_ok_at, last_started_at, last_duration_ms, last_stats, last_error)
         VALUES ($1, CASE WHEN $2 THEN $3 END, $3, $4, $5, $6)
         ON CONFLICT (job) DO UPDATE SET
           last_ok_at = CASE WHEN $2 THEN $3 ELSE sync_state.last_ok_at END,
           last_started_at = $3,
           last_duration_ms = COALESCE($4, sync_state.last_duration_ms),
           last_stats = COALESCE($5, sync_state.last_stats),
           last_error = $6",
    )
    .bind(kind.as_str())
    .bind(ok)
    .bind(started_at)
    .bind(duration)
    .bind(stats)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn last_ok(pool: &PgPool, kind: Kind) -> anyhow::Result<Option<OffsetDateTime>> {
    Ok(
        sqlx::query_scalar("SELECT last_ok_at FROM sync_state WHERE job = $1")
            .bind(kind.as_str())
            .fetch_optional(pool)
            .await?
            .flatten(),
    )
}

// ---------------------------------------------------------------- jobs

async fn full(
    pool: &PgPool,
    stash: &Stash,
    cfg: &Config,
    opts: Options,
) -> Result<Stats, SyncError> {
    let mut stats = Stats::default();
    let t = Instant::now();
    let fetched = fetch_all(cfg.page_size, |page| {
        stash.scenes_page(None, page, cfg.page_size)
    })
    .await?;
    stats.fetch_ms = t.elapsed().as_millis();
    stats.pages = fetched.pages;
    stats.reported = Some((fetched.first_count, fetched.last_count));
    let scenes = dedupe(fetched.items, |s| s.id);
    stats.fetched = scenes.len();

    let t = Instant::now();
    let mut tx = pool.begin().await?;
    upsert_scenes(&mut tx, &scenes, &mut stats).await?;
    replace_scene_features(&mut tx, &scenes).await?;

    let existing: Vec<i32> = sqlx::query_scalar("SELECT id FROM scene")
        .fetch_all(&mut *tx)
        .await?;
    let seen: HashSet<i32> = scenes.iter().map(|s| s.id).collect();
    match deletions(
        &existing,
        &seen,
        fetched.first_count,
        fetched.last_count,
        opts.allow_mass_delete,
    ) {
        Ok(ids) if !ids.is_empty() => {
            sqlx::query("DELETE FROM scene WHERE id = ANY($1)")
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
            stats.deleted = ids.len();
        }
        Ok(_) => {}
        Err(reason) => {
            warn!(%reason, "skipping deletions");
            stats.deletes_skipped = Some(reason);
        }
    }
    sqlx::query(
        "DELETE FROM feature f WHERE NOT EXISTS
           (SELECT 1 FROM scene_feature sf WHERE sf.kind = f.kind AND sf.feature_id = f.id)",
    )
    .execute(&mut *tx)
    .await?;
    finish(tx, opts).await?;
    stats.apply_ms = t.elapsed().as_millis();
    Ok(stats)
}

async fn metadata(
    pool: &PgPool,
    stash: &Stash,
    cfg: &Config,
    opts: Options,
) -> Result<Stats, SyncError> {
    let since = match (
        last_ok(pool, Kind::Metadata).await?,
        last_ok(pool, Kind::Full).await?,
    ) {
        (None, None) => {
            info!("no previous sync: running a full sync instead");
            return full(pool, stash, cfg, opts).await;
        }
        (a, b) => a.max(b).expect("one is Some") - METADATA_OVERLAP,
    };
    debug!(%since, "metadata sync window");
    let mut stats = Stats::default();
    let t = Instant::now();
    let filter = stash::updated_since_filter(since);
    let fetched = fetch_all(cfg.page_size, |page| {
        stash.scenes_page(Some(filter.clone()), page, cfg.page_size)
    })
    .await?;
    stats.fetch_ms = t.elapsed().as_millis();
    stats.pages = fetched.pages;
    stats.reported = Some((fetched.first_count, fetched.last_count));
    let scenes = dedupe(fetched.items, |s| s.id);
    stats.fetched = scenes.len();

    let t = Instant::now();
    let mut tx = pool.begin().await?;
    upsert_scenes(&mut tx, &scenes, &mut stats).await?;
    replace_scene_features(&mut tx, &scenes).await?;
    finish(tx, opts).await?;
    stats.apply_ms = t.elapsed().as_millis();
    Ok(stats)
}

/// Activity does not move `updated_at` (DESIGN.md section 4), so it has its own job.
async fn activity(
    pool: &PgPool,
    stash: &Stash,
    cfg: &Config,
    opts: Options,
) -> Result<Stats, SyncError> {
    let mut stats = Stats::default();
    let t = Instant::now();
    let filter = stash::activity_filter();
    let fetched = fetch_all(cfg.page_size, |page| {
        stash.activity_page(Some(filter.clone()), page, cfg.page_size)
    })
    .await?;
    stats.fetch_ms = t.elapsed().as_millis();
    stats.pages = fetched.pages;
    stats.reported = Some((fetched.first_count, fetched.last_count));
    let rows = dedupe(fetched.items, |a| a.id);
    stats.fetched = rows.len();

    let t = Instant::now();
    let mut tx = pool.begin().await?;
    for row in &rows {
        let a = ActivityRow::from(&row.activity);
        let res = sqlx::query(
            "UPDATE scene SET o_counter = $2, play_count = $3, play_duration = $4, resume_time = $5,
               last_played_at = $6, play_history = $7, o_history = $8
             WHERE id = $1 AND (o_counter, play_count, play_duration, resume_time, last_played_at,
                                play_history, o_history)
               IS DISTINCT FROM ($2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(row.id)
        .bind(a.o_counter)
        .bind(a.play_count)
        .bind(a.play_duration)
        .bind(a.resume_time)
        .bind(a.last_played_at)
        .bind(&a.play_history)
        .bind(&a.o_history)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() > 0 {
            stats.updated += 1;
        }
    }
    let ids: Vec<i32> = rows.iter().map(|r| r.id).collect();
    let present: i64 = sqlx::query_scalar("SELECT count(*) FROM scene WHERE id = ANY($1)")
        .bind(&ids)
        .fetch_one(&mut *tx)
        .await?;
    stats.activity_missing = ids.len() - present as usize;
    stats.unchanged = present as usize - stats.updated;
    finish(tx, opts).await?;
    stats.apply_ms = t.elapsed().as_millis();
    Ok(stats)
}

async fn finish(tx: Transaction<'_, Postgres>, opts: Options) -> anyhow::Result<()> {
    if opts.dry_run {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(())
}

// ---------------------------------------------------------------- fetching

struct Fetched<T> {
    items: Vec<T>,
    first_count: u64,
    last_count: u64,
    pages: u32,
}

/// Reads every page. Any page error fails the whole fetch, so nothing partial is ever applied.
async fn fetch_all<T, F, Fut>(per_page: u32, mut get: F) -> Result<Fetched<T>, StashError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<Page<T>, StashError>>,
{
    let mut items = Vec::new();
    let mut first_count = None;
    let mut last_count;
    let mut page = 1u32;
    loop {
        let t = Instant::now();
        let p = get(page).await?;
        debug!(
            page,
            got = p.scenes.len(),
            count = p.count,
            ms = t.elapsed().as_millis() as u64,
            "page"
        );
        first_count.get_or_insert(p.count);
        last_count = p.count;
        let got = p.scenes.len();
        items.extend(p.scenes);
        // Stop on a short page, or once Stash's count is reached. The page cap stops a
        // runaway loop if the count keeps growing during the sync.
        let cap = p.count.div_ceil(u64::from(per_page.max(1))) + 2;
        if got < per_page as usize || items.len() as u64 >= p.count || u64::from(page) >= cap {
            break;
        }
        page += 1;
    }
    Ok(Fetched {
        items,
        first_count: first_count.unwrap_or(0),
        last_count,
        pages: page,
    })
}

/// Keeps the last copy of each ID, in first-seen order.
fn dedupe<T>(items: Vec<T>, key: impl Fn(&T) -> i32) -> Vec<T> {
    let mut by_id: BTreeMap<i32, usize> = BTreeMap::new();
    let mut out: Vec<T> = Vec::with_capacity(items.len());
    for item in items {
        match by_id.get(&key(&item)) {
            Some(&i) => out[i] = item,
            None => {
                by_id.insert(key(&item), out.len());
                out.push(item);
            }
        }
    }
    out
}

/// Which mirrored scenes a full sync may delete. Errs, with the reason, when it is
/// not safe to delete anything (DESIGN.md section 5).
pub fn deletions(
    existing: &[i32],
    fetched: &HashSet<i32>,
    first_count: u64,
    last_count: u64,
    allow_mass_delete: bool,
) -> Result<Vec<i32>, String> {
    if first_count != last_count {
        return Err(format!(
            "Stash's count changed during the sync ({first_count} → {last_count})"
        ));
    }
    if fetched.len() as u64 != last_count {
        return Err(format!(
            "fetched {} scenes but Stash reported {last_count}",
            fetched.len()
        ));
    }
    let gone: Vec<i32> = existing
        .iter()
        .copied()
        .filter(|id| !fetched.contains(id))
        .collect();
    let limit = ((existing.len() as f64 * MAX_DELETE_SHARE) as usize).max(MAX_DELETE_FLOOR);
    if !allow_mass_delete && gone.len() > limit {
        return Err(format!(
            "would delete {} of {} scenes, over the limit of {limit}; rerun `recs sync full --allow-mass-delete` if intended",
            gone.len(),
            existing.len()
        ));
    }
    Ok(gone)
}

// ---------------------------------------------------------------- writing

struct ActivityRow {
    o_counter: i32,
    play_count: i32,
    play_duration: f32,
    resume_time: f32,
    last_played_at: Option<OffsetDateTime>,
    play_history: Vec<OffsetDateTime>,
    o_history: Vec<OffsetDateTime>,
}

impl From<&Activity> for ActivityRow {
    fn from(a: &Activity) -> Self {
        Self {
            o_counter: a.o_counter.unwrap_or(0),
            play_count: a.play_count.unwrap_or(0),
            play_duration: a.play_duration.unwrap_or(0.0) as f32,
            resume_time: a.resume_time.unwrap_or(0.0) as f32,
            last_played_at: a.last_played_at,
            play_history: a.play_history.clone(),
            o_history: a.o_history.clone(),
        }
    }
}

pub(crate) async fn upsert_scenes(
    tx: &mut Transaction<'_, Postgres>,
    scenes: &[StashScene],
    stats: &mut Stats,
) -> anyhow::Result<()> {
    for s in scenes {
        let a = ActivityRow::from(&s.activity);
        let file = s.files.first();
        let inserted: Option<bool> = sqlx::query_scalar(
            "INSERT INTO scene (id, title, date, duration, height, studio_id, created_at, updated_at,
               rating100, o_counter, play_count, play_duration, resume_time, last_played_at,
               play_history, o_history, width, vr_file)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)
             ON CONFLICT (id) DO UPDATE SET
               title = EXCLUDED.title, date = EXCLUDED.date, duration = EXCLUDED.duration,
               height = EXCLUDED.height, studio_id = EXCLUDED.studio_id,
               created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at,
               rating100 = EXCLUDED.rating100, o_counter = EXCLUDED.o_counter,
               play_count = EXCLUDED.play_count, play_duration = EXCLUDED.play_duration,
               resume_time = EXCLUDED.resume_time, last_played_at = EXCLUDED.last_played_at,
               play_history = EXCLUDED.play_history, o_history = EXCLUDED.o_history,
               width = EXCLUDED.width, vr_file = EXCLUDED.vr_file
             WHERE (scene.title, scene.date, scene.duration, scene.height, scene.studio_id,
                    scene.created_at, scene.updated_at, scene.rating100, scene.o_counter,
                    scene.play_count, scene.play_duration, scene.resume_time, scene.last_played_at,
                    scene.play_history, scene.o_history, scene.width, scene.vr_file)
               IS DISTINCT FROM
                   (EXCLUDED.title, EXCLUDED.date, EXCLUDED.duration, EXCLUDED.height,
                    EXCLUDED.studio_id, EXCLUDED.created_at, EXCLUDED.updated_at,
                    EXCLUDED.rating100, EXCLUDED.o_counter, EXCLUDED.play_count,
                    EXCLUDED.play_duration, EXCLUDED.resume_time, EXCLUDED.last_played_at,
                    EXCLUDED.play_history, EXCLUDED.o_history, EXCLUDED.width, EXCLUDED.vr_file)
             RETURNING (xmax = 0)",
        )
        .bind(s.id)
        .bind(s.display_title())
        .bind(&s.date)
        .bind(file.and_then(|f| f.duration).map(|d| d as f32))
        .bind(file.and_then(|f| f.height))
        .bind(s.studio.as_ref().map(|st| st.id))
        .bind(s.created_at)
        .bind(s.updated_at)
        .bind(s.rating100.map(|r| r.clamp(0, 100) as i16))
        .bind(a.o_counter)
        .bind(a.play_count)
        .bind(a.play_duration)
        .bind(a.resume_time)
        .bind(a.last_played_at)
        .bind(&a.play_history)
        .bind(&a.o_history)
        .bind(file.and_then(|f| f.width))
        .bind(file.is_some_and(|f| {
            crate::vr::file_looks_vr(f.basename.as_deref(), f.width, f.height)
        }))
        .fetch_optional(&mut **tx)
        .await
        .with_context(|| format!("upserting scene {}", s.id))?;
        match inserted {
            Some(true) => stats.inserted += 1,
            Some(false) => stats.updated += 1,
            None => stats.unchanged += 1,
        }
    }
    Ok(())
}

/// Upserts feature names and rewrites the feature rows of the given scenes.
pub(crate) async fn replace_scene_features(
    tx: &mut Transaction<'_, Postgres>,
    scenes: &[StashScene],
) -> anyhow::Result<()> {
    let mut features: BTreeMap<(&'static str, i32), &str> = BTreeMap::new();
    let mut links: Vec<(i32, &'static str, i32)> = Vec::new();
    for s in scenes {
        for t in &s.tags {
            features.insert(("tag", t.id), &t.name);
            links.push((s.id, "tag", t.id));
        }
        for p in &s.performers {
            features.insert(("performer", p.id), &p.name);
            links.push((s.id, "performer", p.id));
        }
        if let Some(st) = &s.studio {
            features.insert(("studio", st.id), &st.name);
            links.push((s.id, "studio", st.id));
        }
    }
    links.sort_unstable();
    links.dedup();

    let feats: Vec<_> = features.into_iter().collect();
    for chunk in feats.chunks(CHUNK) {
        let kinds: Vec<&str> = chunk.iter().map(|((k, _), _)| *k).collect();
        let ids: Vec<i32> = chunk.iter().map(|((_, id), _)| *id).collect();
        let names: Vec<&str> = chunk.iter().map(|(_, n)| *n).collect();
        sqlx::query(
            "INSERT INTO feature (kind, id, name)
             SELECT * FROM UNNEST($1::text[], $2::int[], $3::text[])
             ON CONFLICT (kind, id) DO UPDATE SET name = EXCLUDED.name
             WHERE feature.name IS DISTINCT FROM EXCLUDED.name",
        )
        .bind(&kinds)
        .bind(&ids)
        .bind(&names)
        .execute(&mut **tx)
        .await
        .context("upserting features")?;
    }

    let scene_ids: Vec<i32> = scenes.iter().map(|s| s.id).collect();
    for chunk in scene_ids.chunks(CHUNK) {
        sqlx::query("DELETE FROM scene_feature WHERE scene_id = ANY($1)")
            .bind(chunk)
            .execute(&mut **tx)
            .await?;
    }
    for chunk in links.chunks(CHUNK) {
        let sids: Vec<i32> = chunk.iter().map(|l| l.0).collect();
        let kinds: Vec<&str> = chunk.iter().map(|l| l.1).collect();
        let fids: Vec<i32> = chunk.iter().map(|l| l.2).collect();
        sqlx::query(
            "INSERT INTO scene_feature (scene_id, kind, feature_id)
             SELECT * FROM UNNEST($1::int[], $2::text[], $3::int[])",
        )
        .bind(&sids)
        .bind(&kinds)
        .bind(&fids)
        .execute(&mut **tx)
        .await
        .context("inserting scene features")?;
    }
    Ok(())
}

// ---------------------------------------------------------------- scheduler

/// Runs a full sync when one is due, otherwise metadata then activity, every interval.
pub async fn scheduler(pool: PgPool, stash: Stash, cfg: Config) {
    let mut tick = tokio::time::interval(cfg.sync_interval());
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if let Err(e) = scheduled_round(&pool, &stash, &cfg).await {
            // Keep serving from the last good data (DESIGN.md section 5).
            warn!(error = %e, "scheduled sync failed");
        }
    }
}

async fn scheduled_round(pool: &PgPool, stash: &Stash, cfg: &Config) -> anyhow::Result<()> {
    let Some(lock) = SyncLock::try_acquire(pool).await? else {
        info!("sync already running elsewhere; skipping this round");
        return Ok(());
    };
    let now = OffsetDateTime::now_utc();
    let full_due = match last_ok(pool, Kind::Full).await? {
        None => true,
        Some(t) => now - t >= cfg.full_sync_interval(),
    };
    let kinds: &[Kind] = if full_due {
        &[Kind::Full]
    } else {
        &[Kind::Metadata, Kind::Activity]
    };
    let mut result = Ok(());
    for &kind in kinds {
        if let Err(e) = run_locked(pool, stash, cfg, kind, Options::default()).await {
            result = Err(anyhow::anyhow!("{} sync: {e}", kind.as_str()));
        }
    }
    lock.release().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[i32]) -> HashSet<i32> {
        ids.iter().copied().collect()
    }

    #[test]
    fn deletes_missing_scenes_when_complete() {
        let got = deletions(&[1, 2, 3], &set(&[1, 3]), 2, 2, false).unwrap();
        assert_eq!(got, vec![2]);
    }

    #[test]
    fn refuses_when_fetch_is_short() {
        // An interrupted or partial fetch must never delete.
        assert!(deletions(&[1, 2, 3], &set(&[1]), 3, 3, false).is_err());
    }

    #[test]
    fn refuses_when_count_moves() {
        assert!(deletions(&[1, 2, 3], &set(&[1, 2]), 3, 2, false).is_err());
    }

    #[test]
    fn refuses_mass_deletion_unless_allowed() {
        let existing: Vec<i32> = (1..=1000).collect();
        let fetched = set(&(1..=500).collect::<Vec<_>>());
        assert!(deletions(&existing, &fetched, 500, 500, false).is_err());
        assert_eq!(
            deletions(&existing, &fetched, 500, 500, true)
                .unwrap()
                .len(),
            500
        );
    }

    #[test]
    fn small_libraries_can_shrink() {
        let existing: Vec<i32> = (1..=50).collect();
        assert_eq!(
            deletions(&existing, &set(&[1]), 1, 1, false).unwrap().len(),
            49
        );
    }

    #[test]
    fn dedupe_keeps_last_copy_in_first_order() {
        let v = dedupe(vec![(1, 'a'), (2, 'b'), (1, 'c')], |x| x.0);
        assert_eq!(v, vec![(1, 'c'), (2, 'b')]);
    }

    #[tokio::test]
    async fn fetch_all_stops_on_count_and_fails_whole_on_error() {
        let pages = |n: u32| async move {
            match n {
                1 => Ok(Page {
                    count: 3,
                    scenes: vec![1, 2],
                }),
                2 => Ok(Page {
                    count: 3,
                    scenes: vec![3],
                }),
                _ => panic!("read past the end"),
            }
        };
        let f = fetch_all(2, pages).await.unwrap();
        assert_eq!(f.items, vec![1, 2, 3]);
        assert_eq!(f.pages, 2);

        let failing = |n: u32| async move {
            match n {
                1 => Ok(Page {
                    count: 3,
                    scenes: vec![1, 2],
                }),
                _ => Err(StashError::Status(502, "bad gateway".into())),
            }
        };
        assert!(fetch_all::<i32, _, _>(2, failing).await.is_err());
    }
}

/// Against real Postgres and a mock Stash. Run with `just test-db` (needs `just up`).
#[cfg(test)]
mod db_tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::routing::post;
    use axum::{Json, Router};
    use clap::Parser;
    use serde_json::{Value, json};
    use sqlx::PgPool;

    use super::*;
    use crate::features::Snapshot;
    use crate::ranker::Params;

    #[derive(Default)]
    struct MockState {
        scenes: Vec<Value>,
        fail_page: Option<u64>,
    }

    type Mock = Arc<Mutex<MockState>>;

    async fn graphql(
        State(m): State<Mock>,
        Json(body): Json<Value>,
    ) -> Result<Json<Value>, axum::http::StatusCode> {
        let m = m.lock().unwrap();
        let vars = &body["variables"];
        let page = vars["filter"]["page"].as_u64().unwrap();
        let per_page = vars["filter"]["per_page"].as_u64().unwrap() as usize;
        if m.fail_page == Some(page) {
            return Err(axum::http::StatusCode::BAD_GATEWAY);
        }
        let f = &vars["scene_filter"];
        let matching: Vec<&Value> = m
            .scenes
            .iter()
            .filter(|s| {
                if f.get("play_count").is_some() {
                    s["play_count"].as_i64() > Some(0)
                        || s["resume_time"].as_f64() > Some(0.0)
                        || s["o_counter"].as_i64() > Some(0)
                } else if let Some(since) = f["updated_at"]["value"].as_str() {
                    let p = |t: &str| {
                        OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339)
                            .unwrap()
                    };
                    p(s["updated_at"].as_str().unwrap()) > p(since)
                } else {
                    true
                }
            })
            .collect();
        let start = (page as usize - 1) * per_page;
        let slice: Vec<&Value> = matching
            .iter()
            .skip(start)
            .take(per_page)
            .copied()
            .collect();
        Ok(Json(
            json!({ "data": { "findScenes": { "count": matching.len(), "scenes": slice } } }),
        ))
    }

    async fn mock_stash(scenes: Vec<Value>) -> (Stash, Mock) {
        let mock: Mock = Arc::new(Mutex::new(MockState {
            scenes,
            fail_page: None,
        }));
        let app = Router::new()
            .route("/graphql", post(graphql))
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (Stash::new(&format!("http://{addr}"), None).unwrap(), mock)
    }

    fn scene(id: i32, updated_at: &str, plays: i32) -> Value {
        json!({
            "id": id.to_string(), "title": format!("s{id}"), "date": null,
            "created_at": "2020-01-01T00:00:00Z", "updated_at": updated_at,
            "rating100": null, "o_counter": 0, "play_count": plays,
            "play_duration": 0.0, "resume_time": 0.0, "last_played_at": null,
            "play_history": [], "o_history": [],
            "files": [{"duration": 60.0, "height": 720}],
            "studio": {"id": "1", "name": "Studio"},
            "performers": [{"id": id.to_string(), "name": format!("p{id}")}],
            "tags": [{"id": "1", "name": "common"}, {"id": (100 + id).to_string(), "name": format!("t{id}")}]
        })
    }

    fn cfg(page_size: u32) -> Config {
        #[derive(Parser)]
        struct T {
            #[command(flatten)]
            c: Config,
        }
        T::parse_from(["test", "--page-size", &page_size.to_string()]).c
    }

    async fn count(pool: &PgPool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    const OLD: &str = "2020-06-01T00:00:00Z";

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn full_sync_mirrors_then_deletes(pool: PgPool) {
        let (stash, mock) = mock_stash((1..=3).map(|i| scene(i, OLD, 0)).collect()).await;
        let s = run(&pool, &stash, &cfg(2), Kind::Full, Options::default())
            .await
            .unwrap();
        assert_eq!((s.inserted, s.pages), (3, 2));
        assert_eq!(count(&pool, "SELECT count(*) FROM scene").await, 3);
        assert_eq!(
            count(&pool, "SELECT count(*) FROM scene_feature").await,
            3 * 4
        );

        mock.lock().unwrap().scenes.remove(1);
        let s = run(&pool, &stash, &cfg(2), Kind::Full, Options::default())
            .await
            .unwrap();
        assert_eq!((s.deleted, s.unchanged), (1, 2));
        assert_eq!(
            count(&pool, "SELECT count(*) FROM scene WHERE id = 2").await,
            0
        );
        // Its own tag and performer are pruned; shared ones stay.
        assert_eq!(
            count(
                &pool,
                "SELECT count(*) FROM feature WHERE name IN ('t2', 'p2')"
            )
            .await,
            0
        );
        assert_eq!(
            count(&pool, "SELECT count(*) FROM feature WHERE name = 'common'").await,
            1
        );
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn vr_files_and_tags_are_recognised(pool: PgPool) {
        let mut scenes: Vec<Value> = (1..=4).map(|i| scene(i, OLD, 0)).collect();
        scenes[0]["files"] = json!([{"duration": 60.0, "width": 1920, "height": 1080, "basename": "Some Scene_180_sbs.mp4"}]);
        scenes[1]["files"] =
            json!([{"duration": 60.0, "width": 5760, "height": 2880, "basename": "plain.mp4"}]);
        scenes[2]["tags"] = json!([{"id": "9", "name": "VR"}]);
        let (stash, mock) = mock_stash(scenes).await;
        run(&pool, &stash, &cfg(10), Kind::Full, Options::default())
            .await
            .unwrap();
        assert_eq!(
            count(&pool, "SELECT count(*) FROM scene WHERE vr_file").await,
            2,
            "by name and by shape"
        );
        assert_eq!(
            count(&pool, "SELECT count(*) FROM scene WHERE width = 5760").await,
            1
        );
        let snap = Snapshot::load(&pool, &Params::default(), &[])
            .await
            .unwrap();
        let vr: Vec<i32> = snap.scenes.iter().filter(|s| s.vr).map(|s| s.id).collect();
        assert_eq!(vr, vec![1, 2, 3], "files, and the VR tag");

        // A renamed file stops being VR at the next sync.
        mock.lock().unwrap().scenes[0]["files"] =
            json!([{"duration": 60.0, "height": 1080, "basename": "renamed.mp4"}]);
        run(&pool, &stash, &cfg(10), Kind::Full, Options::default())
            .await
            .unwrap();
        assert_eq!(
            count(&pool, "SELECT count(*) FROM scene WHERE vr_file").await,
            1
        );
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn interrupted_full_sync_deletes_nothing(pool: PgPool) {
        let (stash, mock) = mock_stash((1..=3).map(|i| scene(i, OLD, 0)).collect()).await;
        run(&pool, &stash, &cfg(1), Kind::Full, Options::default())
            .await
            .unwrap();

        // Scene 3 disappears and page 2 fails midway: nothing may change.
        {
            let mut m = mock.lock().unwrap();
            m.scenes.pop();
            m.fail_page = Some(2);
        }
        assert!(
            run(&pool, &stash, &cfg(1), Kind::Full, Options::default())
                .await
                .is_err()
        );
        assert_eq!(count(&pool, "SELECT count(*) FROM scene").await, 3);
        let err: Option<String> =
            sqlx::query_scalar("SELECT last_error FROM sync_state WHERE job = 'full'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(err.unwrap().contains("502"));
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn activity_arrives_without_updated_at_moving(pool: PgPool) {
        let (stash, mock) = mock_stash((1..=3).map(|i| scene(i, OLD, 0)).collect()).await;
        run(&pool, &stash, &cfg(10), Kind::Full, Options::default())
            .await
            .unwrap();

        // A play: activity changes, updated_at does not (DESIGN.md section 4).
        {
            let mut m = mock.lock().unwrap();
            m.scenes[0]["play_count"] = json!(1);
            m.scenes[0]["play_history"] = json!(["2026-12-20T10:00:00Z"]);
            m.scenes[0]["last_played_at"] = json!("2026-12-20T10:00:00Z");
        }
        let s = run(&pool, &stash, &cfg(10), Kind::Metadata, Options::default())
            .await
            .unwrap();
        assert_eq!(s.fetched, 0, "metadata sync cannot see plays");
        let s = run(&pool, &stash, &cfg(10), Kind::Activity, Options::default())
            .await
            .unwrap();
        assert_eq!((s.fetched, s.updated), (1, 1));
        assert_eq!(
            count(&pool, "SELECT play_count::bigint FROM scene WHERE id = 1").await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT cardinality(play_history)::bigint FROM scene WHERE id = 1"
            )
            .await,
            1
        );

        // Running it again changes nothing.
        let s = run(&pool, &stash, &cfg(10), Kind::Activity, Options::default())
            .await
            .unwrap();
        assert_eq!((s.updated, s.unchanged), (0, 1));
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn dry_run_writes_nothing(pool: PgPool) {
        let (stash, _mock) = mock_stash((1..=3).map(|i| scene(i, OLD, 0)).collect()).await;
        let opts = Options {
            dry_run: true,
            ..Default::default()
        };
        let s = run(&pool, &stash, &cfg(10), Kind::Full, opts)
            .await
            .unwrap();
        assert_eq!(s.inserted, 3);
        assert_eq!(count(&pool, "SELECT count(*) FROM scene").await, 0);
        assert_eq!(count(&pool, "SELECT count(*) FROM sync_state").await, 0);
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn refuses_a_different_stash(pool: PgPool) {
        let (first, _m1) = mock_stash(vec![scene(1, OLD, 0)]).await;
        let (other, _m2) = mock_stash(vec![scene(2, OLD, 0)]).await;
        run(&pool, &first, &cfg(10), Kind::Full, Options::default())
            .await
            .unwrap();
        for kind in [Kind::Full, Kind::Metadata, Kind::Activity] {
            let r = run(&pool, &other, &cfg(10), kind, Options::default()).await;
            assert!(matches!(r, Err(SyncError::WrongStash { .. })), "{kind:?}");
        }
        assert_eq!(
            count(&pool, "SELECT count(*) FROM scene WHERE id = 2").await,
            0
        );
        // The original Stash still syncs.
        run(&pool, &first, &cfg(10), Kind::Metadata, Options::default())
            .await
            .unwrap();
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn overlapping_syncs_are_refused(pool: PgPool) {
        let (stash, _mock) = mock_stash(vec![scene(1, OLD, 0)]).await;
        let held = SyncLock::try_acquire(&pool).await.unwrap().unwrap();
        assert!(is_running(&pool).await.unwrap());
        let r = run(&pool, &stash, &cfg(10), Kind::Full, Options::default()).await;
        assert!(matches!(r, Err(SyncError::Busy)));
        held.release().await;
        assert!(!is_running(&pool).await.unwrap());
        run(&pool, &stash, &cfg(10), Kind::Full, Options::default())
            .await
            .unwrap();
    }
}
