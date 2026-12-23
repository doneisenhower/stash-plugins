//! Queues, play links and events (DESIGN.md sections 6, 8 and 9).
//!
//! Ranking happens once per queue; paging reads the stored rows, so a list never
//! reshuffles or repeats while scrolling. Every stored row is also the impression log.

use std::collections::{HashMap, HashSet};

use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::features::{FeatureKind, Snapshot};
use crate::ranker::{self, Activity, Context, Params, RankError, Ranked, Ranker};
use crate::stash::Stash;

/// Scenes per play link (DESIGN.md section 9).
pub const PLAY_LIMIT: usize = 50;
/// Longest Stash queue `enqueue` builds, so the URL stays a sane length.
pub const QUEUE_URL_LIMIT: usize = 200;
/// Events per batch.
pub const MAX_EVENTS: usize = 500;

#[derive(Debug, Serialize)]
pub struct Item {
    pub position: i32,
    pub scene_id: i32,
    pub title: Option<String>,
    pub duration: Option<f32>,
    pub height: Option<i32>,
    pub studio: Option<String>,
    pub performers: Vec<String>,
    /// The most specific tags, offered as "less of" choices.
    pub tags: Vec<String>,
    pub resume_time: f32,
    pub reasons: Vec<String>,
    pub is_explore: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct QueuePage {
    pub queue_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub total: i64,
    pub next_offset: Option<i32>,
    pub items: Vec<Item>,
}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error(transparent)]
    Rank(#[from] RankError),
    #[error("queue {0} not found")]
    NotFound(Uuid),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<sqlx::Error> for QueueError {
    fn from(e: sqlx::Error) -> Self {
        QueueError::Other(e.into())
    }
}

/// How a queue is ranked, beyond its size.
#[derive(Debug, Clone, Copy, Default)]
pub struct RankOptions {
    /// Keep each item's score breakdown.
    pub explain: bool,
    /// Leave VR scenes out (the browser isn't a headset).
    pub hide_vr: bool,
}

/// Ranks related scenes for `seed`, stores them as a queue, and returns the first page.
pub async fn create_related(
    pool: &PgPool,
    snap: &Snapshot,
    params: &Params,
    seed_scene: i32,
    limit: usize,
    page: usize,
    opts: RankOptions,
) -> Result<QueuePage, QueueError> {
    let ranker = ranker::current();
    let now = OffsetDateTime::now_utc();
    let seed: u64 = rand::rng().random();
    let activity = load_activity(pool, params, now).await?;
    let ctx = Context {
        snap,
        params,
        activity: &activity,
        now,
        seed,
        explain: opts.explain,
        hide_vr: opts.hide_vr,
    };
    let started = std::time::Instant::now();
    let ranked = ranker.related(&ctx, seed_scene, limit)?;
    crate::metrics::METRICS.ranked("related", started.elapsed(), ranked.len());
    let id = store(
        pool,
        "related",
        Some(seed_scene),
        ranker.version(),
        now,
        seed,
        limit,
        &ranked,
    )
    .await?;
    let mut first = read_page(pool, snap, id, 0, page).await?;
    first.surface = Some("related".into());
    first.title = Some("Up next".into());
    Ok(first)
}

/// Dislikes, fatigue and what has been on screen, as of `now`. Read per request, so a
/// dislike counts on the next request rather than after a snapshot rebuild.
pub async fn load_activity(
    pool: &PgPool,
    params: &Params,
    now: OffsetDateTime,
) -> anyhow::Result<Activity> {
    let disliked: Vec<i32> = sqlx::query_scalar("SELECT scene_id FROM feedback WHERE value = -1")
        .fetch_all(pool)
        .await?;
    let since = now - time::Duration::days(params.fatigue_days);
    let views: Vec<(i32, i64)> = sqlx::query_as(
        "SELECT scene_id, count(*) FROM queue_item
         WHERE seen_at >= $1 AND clicked_at IS NULL GROUP BY scene_id",
    )
    .bind(since)
    .fetch_all(pool)
    .await?;
    let seen: Vec<i32> =
        sqlx::query_scalar("SELECT DISTINCT scene_id FROM queue_item WHERE seen_at IS NOT NULL")
            .fetch_all(pool)
            .await?;
    let less_of = load_less_of(pool)
        .await?
        .into_iter()
        .map(|l| (l.kind, l.name))
        .collect();
    Ok(Activity {
        less_of,
        disliked: disliked.into_iter().collect(),
        unclicked_views: views
            .into_iter()
            .map(|(id, n)| (id, u32::try_from(n).unwrap_or(u32::MAX)))
            .collect::<HashMap<_, _>>(),
        seen: seen.into_iter().collect(),
    })
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct LessOf {
    #[sqlx(try_from = "String")]
    pub kind: FeatureKind,
    pub name: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Everything marked "less of", newest first.
pub async fn load_less_of(pool: &PgPool) -> anyhow::Result<Vec<LessOf>> {
    Ok(
        sqlx::query_as("SELECT kind, name, created_at FROM less_of ORDER BY created_at DESC")
            .fetch_all(pool)
            .await?,
    )
}

#[derive(Debug, Serialize)]
pub struct Home {
    pub shelves: Vec<QueuePage>,
    pub feed: QueuePage,
}

/// Builds the For You page: each shelf and the feed become a stored queue, so every
/// row can be played and paged like any other (DESIGN.md section 8, `POST /v1/home`).
pub async fn create_home(
    pool: &PgPool,
    snap: &Snapshot,
    params: &Params,
    feed_len: usize,
    feed_page: usize,
    shelf_len: usize,
    opts: RankOptions,
) -> Result<Home, QueueError> {
    let ranker = ranker::current();
    let now = OffsetDateTime::now_utc();
    let seed: u64 = rand::rng().random();
    let activity = load_activity(pool, params, now).await?;
    let ctx = Context {
        snap,
        params,
        activity: &activity,
        now,
        seed,
        explain: opts.explain,
        hide_vr: opts.hide_vr,
    };
    let started = std::time::Instant::now();
    let shelves = ranker.shelves(&ctx, shelf_len);
    let feed = ranker.home(&ctx, feed_len);
    let rank_ms = started.elapsed().as_millis() as u64;
    crate::metrics::METRICS.ranked(
        "home",
        started.elapsed(),
        feed.len() + shelves.iter().map(|s| s.items.len()).sum::<usize>(),
    );

    let mut pages = Vec::with_capacity(shelves.len());
    for shelf in shelves {
        let id = store(
            pool,
            shelf.surface,
            shelf.seed_scene,
            ranker.version(),
            now,
            seed,
            shelf_len,
            &shelf.items,
        )
        .await?;
        let mut page = read_page(pool, snap, id, 0, shelf_len).await?;
        page.surface = Some(shelf.surface.into());
        page.title = Some(shelf.title);
        pages.push(page);
    }
    let id = store(
        pool,
        "home",
        None,
        ranker.version(),
        now,
        seed,
        feed_len,
        &feed,
    )
    .await?;
    let mut first = read_page(pool, snap, id, 0, feed_page).await?;
    first.surface = Some("home".into());
    first.title = Some("For You".into());
    debug!(
        rank_ms,
        shelves = pages.len(),
        feed = first.total,
        disliked = activity.disliked.len(),
        "home built"
    );
    Ok(Home {
        shelves: pages,
        feed: first,
    })
}

#[allow(clippy::too_many_arguments)]
async fn store(
    pool: &PgPool,
    surface: &str,
    seed_scene: Option<i32>,
    version: &str,
    now: OffsetDateTime,
    seed: u64,
    n: usize,
    ranked: &[Ranked],
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await?;
    let params = json!({
        "now": now.format(&time::format_description::well_known::Rfc3339)?,
        "seed": seed.to_string(),
        "n": n,
    });
    sqlx::query(
        "INSERT INTO queue (id, surface, seed_scene_id, ranker_version, params) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(surface)
    .bind(seed_scene)
    .bind(version)
    .bind(params)
    .execute(&mut *tx)
    .await?;
    let positions: Vec<i32> = (0..ranked.len() as i32).collect();
    let scenes: Vec<i32> = ranked.iter().map(|r| r.scene_id).collect();
    let scores: Vec<f32> = ranked.iter().map(|r| r.score).collect();
    let explore: Vec<bool> = ranked.iter().map(|r| r.is_explore).collect();
    let reasons: Vec<Value> = ranked.iter().map(|r| json!(r.reasons)).collect();
    let breakdowns: Vec<Option<Value>> = ranked
        .iter()
        .map(|r| {
            r.breakdown
                .as_ref()
                .and_then(|b| serde_json::to_value(b).ok())
        })
        .collect();
    sqlx::query(
        "INSERT INTO queue_item (queue_id, position, scene_id, score, is_explore, reasons, breakdown)
         SELECT $1, * FROM UNNEST($2::int[], $3::int[], $4::real[], $5::bool[], $6::jsonb[], $7::jsonb[])",
    )
    .bind(id)
    .bind(&positions)
    .bind(&scenes)
    .bind(&scores)
    .bind(&explore)
    .bind(&reasons)
    .bind(&breakdowns)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

#[derive(sqlx::FromRow)]
struct Row {
    position: i32,
    scene_id: i32,
    is_explore: bool,
    reasons: Value,
    breakdown: Option<Value>,
}

/// A page of a stored queue. Scenes deleted since the queue was built are dropped,
/// and positions stay as stored, so paging is stable.
pub async fn read_page(
    pool: &PgPool,
    snap: &Snapshot,
    id: Uuid,
    offset: i32,
    limit: usize,
) -> Result<QueuePage, QueueError> {
    let total: Option<i64> = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM queue_item WHERE queue_id = $1) FROM queue WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let total = total.ok_or(QueueError::NotFound(id))?;
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT position, scene_id, is_explore, reasons, breakdown FROM queue_item
         WHERE queue_id = $1 AND position >= $2 ORDER BY position LIMIT $3",
    )
    .bind(id)
    .bind(offset.max(0))
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    let next_offset = rows
        .last()
        .map(|r| r.position + 1)
        .filter(|&n| i64::from(n) < total && rows.len() == limit);
    let items = rows
        .into_iter()
        .filter_map(|r| {
            let (row, s) = snap.scene(r.scene_id)?;
            Some(Item {
                position: r.position,
                scene_id: r.scene_id,
                title: s.title.clone(),
                duration: s.duration,
                height: s.height,
                studio: s.studio.clone(),
                performers: s.performers.clone(),
                tags: snap.top_tags(row, 3),
                resume_time: s.resume_time,
                reasons: serde_json::from_value(r.reasons).unwrap_or_default(),
                is_explore: r.is_explore,
                breakdown: r.breakdown,
            })
        })
        .collect();
    Ok(QueuePage {
        queue_id: id,
        surface: None,
        title: None,
        total,
        next_offset,
        items,
    })
}

#[derive(Debug, Serialize, PartialEq)]
pub struct PlayLink {
    /// Relative URL into Stash's scene page, or None if nothing is playable.
    pub url: Option<String>,
    pub count: usize,
    /// Scenes left out because they no longer exist.
    pub dropped: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A playable link for the queue from `position` on (DESIGN.md section 8, `POST /v1/play`).
pub async fn play(
    pool: &PgPool,
    snap: &Snapshot,
    stash: Option<&Stash>,
    id: Uuid,
    position: i32,
) -> Result<PlayLink, QueueError> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM queue WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await?;
    if !exists {
        return Err(QueueError::NotFound(id));
    }
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT scene_id FROM queue_item WHERE queue_id = $1 AND position >= $2 ORDER BY position LIMIT $3",
    )
    .bind(id)
    .bind(position.max(0))
    .bind((PLAY_LIMIT * 4) as i64)
    .fetch_all(pool)
    .await?;
    // The click is an event too; the first one wins.
    sqlx::query("UPDATE queue_item SET clicked_at = COALESCE(clicked_at, now()) WHERE queue_id = $1 AND position = $2")
        .bind(id)
        .bind(position)
        .execute(pool)
        .await?;

    let wanted = dedupe_in_mirror(&ids, snap, PLAY_LIMIT);
    let confirmed = match stash {
        Some(st) => match st.existing_scenes(&wanted).await {
            Ok(c) => c,
            Err(e) => {
                // Stash is down: the mirror is the best we have.
                warn!(error = %e, "could not confirm scenes with Stash; using the mirror");
                wanted.clone()
            }
        },
        None => wanted.clone(),
    };
    let dropped = ids.len().min(PLAY_LIMIT).saturating_sub(confirmed.len());
    debug!(queue = %id, position, count = confirmed.len(), dropped, "play link");
    Ok(link(&confirmed, dropped))
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Enqueued {
    /// The whole Stash queue to put in the URL, current scenes first.
    pub scene_ids: Vec<i32>,
    pub added: usize,
    /// Scenes left out because they no longer exist (from either list).
    pub dropped: usize,
    /// With `Place::Next`: how many places after the playing scene the first addition
    /// landed (1 = plays next). None if it stays where it already was, behind it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plays_in: Option<usize>,
}

/// Where `enqueue` puts the additions.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    /// After the whole queue.
    #[default]
    End,
    /// Right after the playing scene and the scenes the person queued by hand that
    /// directly follow it, so what they queue plays next, in the order they queued it.
    /// Whatever was there before follows the additions.
    Next,
}

/// What to add from a recs queue.
#[derive(Debug, Clone, Copy)]
pub enum Pick<'a> {
    /// These rows, in this order. Queueing them counts as a click.
    Positions(&'a [i32]),
    /// The rest of the queue: the rows after the playing scene if it is in this queue,
    /// otherwise all of them. Switching what plays next; not a click on any one scene.
    Rest,
}

/// Where the queue is and what to do with it, from the browser.
#[derive(Debug, Clone, Copy)]
pub struct Playing<'a> {
    /// The Stash queue the browser is playing (its `qs` parameters), or the scene alone.
    pub current: &'a [i32],
    /// Index of the playing scene in `current`. Missing or out of range: the last one.
    pub index: Option<usize>,
    /// Scenes the person queued by hand this session (`Place::Next` only).
    pub picked: &'a [i32],
    pub place: Place,
}

impl Playing<'_> {
    fn index(&self) -> usize {
        self.index
            .filter(|i| *i < self.current.len())
            .unwrap_or(self.current.len().saturating_sub(1))
    }

    fn scene(&self) -> Option<i32> {
        self.current.get(self.index()).copied()
    }
}

/// The merged queue before checks: `current` with `additions` in their place. Scenes
/// already queued after the insert point move up to it (the dedupe keeps the first);
/// ones already played or already lined up stay where they are.
pub fn place(playing: &Playing, additions: &[i32]) -> Vec<i32> {
    let current = playing.current;
    let at = match playing.place {
        Place::End => current.len(),
        Place::Next if current.is_empty() => 0,
        Place::Next => {
            let picked: HashSet<i32> = playing.picked.iter().copied().collect();
            let mut at = playing.index() + 1;
            while at < current.len() && picked.contains(&current[at]) {
                at += 1;
            }
            at
        }
    };
    current[..at]
        .iter()
        .chain(additions)
        .chain(&current[at..])
        .copied()
        .collect()
}

/// Adds rows of a recs queue to the Stash queue the browser is playing. Stash loads a
/// queue with `findScenes(ids:)`, which fails on any missing ID, so the whole list is
/// checked, not just the additions.
pub async fn enqueue(
    pool: &PgPool,
    snap: &Snapshot,
    stash: Option<&Stash>,
    id: Uuid,
    pick: Pick<'_>,
    playing: &Playing<'_>,
) -> Result<Enqueued, QueueError> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM queue WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await?;
    if !exists {
        return Err(QueueError::NotFound(id));
    }
    let additions: Vec<i32> = match pick {
        Pick::Positions(positions) => {
            let rows: Vec<(i32, i32)> = sqlx::query_as(
                "SELECT position, scene_id FROM queue_item WHERE queue_id = $1 AND position = ANY($2)",
            )
            .bind(id)
            .bind(positions)
            .fetch_all(pool)
            .await?;
            // Queueing a scene is a click: the first one wins.
            sqlx::query(
                "UPDATE queue_item SET clicked_at = COALESCE(clicked_at, now())
                 WHERE queue_id = $1 AND position = ANY($2)",
            )
            .bind(id)
            .bind(positions)
            .execute(pool)
            .await?;
            // Keep the order the browser asked for.
            positions
                .iter()
                .filter_map(|p| rows.iter().find(|r| r.0 == *p).map(|r| r.1))
                .collect()
        }
        Pick::Rest => {
            let rows: Vec<(i32, i32)> = sqlx::query_as(
                "SELECT position, scene_id FROM queue_item WHERE queue_id = $1 ORDER BY position",
            )
            .bind(id)
            .fetch_all(pool)
            .await?;
            let after = playing
                .scene()
                .and_then(|s| rows.iter().find(|r| r.1 == s))
                .map(|r| r.0);
            rows.into_iter()
                .filter(|r| after.is_none_or(|a| r.0 > a))
                .map(|r| r.1)
                .collect()
        }
    };

    let merged = place(playing, &additions);
    let wanted = dedupe_in_mirror(&merged, snap, QUEUE_URL_LIMIT);
    let confirmed = match stash {
        Some(st) => match st.existing_scenes(&wanted).await {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "could not confirm scenes with Stash; using the mirror");
                wanted.clone()
            }
        },
        None => wanted.clone(),
    };
    let before: HashSet<i32> = playing.current.iter().copied().collect();
    let added = confirmed.iter().filter(|id| !before.contains(id)).count();
    let unique: HashSet<i32> = merged.iter().copied().collect();
    let dropped = unique
        .len()
        .min(QUEUE_URL_LIMIT)
        .saturating_sub(confirmed.len());
    let plays_in = match (playing.place, playing.scene(), additions.first()) {
        (Place::Next, Some(now), Some(first)) => {
            let at = |x: i32| confirmed.iter().position(|c| *c == x);
            match (at(now), at(*first)) {
                (Some(n), Some(f)) if f > n => Some(f - n),
                _ => None,
            }
        }
        _ => None,
    };
    debug!(queue = %id, added, dropped, total = confirmed.len(), "enqueue");
    Ok(Enqueued {
        scene_ids: confirmed,
        added,
        dropped,
        plays_in,
    })
}

pub fn dedupe_in_mirror(ids: &[i32], snap: &Snapshot, limit: usize) -> Vec<i32> {
    let mut seen = HashSet::new();
    ids.iter()
        .copied()
        .filter(|id| snap.scene(*id).is_some() && seen.insert(*id))
        .take(limit)
        .collect()
}

/// Builds the queue URL Stash understands. Never from an empty list: Stash treats an
/// empty ID list as the whole library (DESIGN.md section 4).
pub fn link(ids: &[i32], dropped: usize) -> PlayLink {
    let Some(first) = ids.first() else {
        return PlayLink {
            url: None,
            count: 0,
            dropped,
            message: Some("None of these scenes exist any more.".into()),
        };
    };
    let qs: Vec<String> = ids.iter().map(|id| format!("qs={id}")).collect();
    PlayLink {
        url: Some(format!(
            "/scenes/{first}?{}&autoplay=true&continue=true",
            qs.join("&")
        )),
        count: ids.len(),
        dropped,
        message: None,
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    Seen {
        queue_id: Uuid,
        position: i32,
    },
    Clicked {
        queue_id: Uuid,
        position: i32,
    },
    Disliked {
        scene_id: i32,
    },
    Undisliked {
        scene_id: i32,
    },
    /// Push a studio, performer or tag down everywhere.
    #[serde(rename = "less_of")]
    LessOf {
        kind: FeatureKind,
        name: String,
    },
    #[serde(rename = "undo_less_of")]
    UndoLessOf {
        kind: FeatureKind,
        name: String,
    },
}

impl Event {
    pub fn kind(&self) -> &'static str {
        match self {
            Event::Seen { .. } => "seen",
            Event::Clicked { .. } => "clicked",
            Event::Disliked { .. } => "disliked",
            Event::Undisliked { .. } => "undisliked",
            Event::LessOf { .. } => "less_of",
            Event::UndoLessOf { .. } => "undo_less_of",
        }
    }
}

/// Applies a batch of events. Idempotent: the first `seen_at` and `clicked_at` win.
pub async fn record_events(pool: &PgPool, events: &[Event]) -> anyhow::Result<usize> {
    let mut tx = pool.begin().await?;
    for e in events {
        match e {
            Event::Seen { queue_id, position } => {
                sqlx::query("UPDATE queue_item SET seen_at = COALESCE(seen_at, now()) WHERE queue_id = $1 AND position = $2")
                    .bind(queue_id)
                    .bind(position)
                    .execute(&mut *tx)
                    .await?;
            }
            Event::Clicked { queue_id, position } => {
                sqlx::query(
                    "UPDATE queue_item SET clicked_at = COALESCE(clicked_at, now()) WHERE queue_id = $1 AND position = $2",
                )
                .bind(queue_id)
                .bind(position)
                .execute(&mut *tx)
                .await?;
            }
            Event::Disliked { scene_id } => {
                sqlx::query(
                    "INSERT INTO feedback (scene_id, value) VALUES ($1, -1)
                     ON CONFLICT (scene_id) DO UPDATE SET value = -1, created_at = now()",
                )
                .bind(scene_id)
                .execute(&mut *tx)
                .await?;
            }
            Event::Undisliked { scene_id } => {
                sqlx::query("DELETE FROM feedback WHERE scene_id = $1 AND value = -1")
                    .bind(scene_id)
                    .execute(&mut *tx)
                    .await?;
            }
            Event::LessOf { kind, name } => {
                sqlx::query(
                    "INSERT INTO less_of (kind, name) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(kind.as_str())
                .bind(name.chars().take(500).collect::<String>())
                .execute(&mut *tx)
                .await?;
            }
            Event::UndoLessOf { kind, name } => {
                sqlx::query("DELETE FROM less_of WHERE kind = $1 AND name = $2")
                    .bind(kind.as_str())
                    .bind(name)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(events.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::FeatureKind::Tag as T;
    use crate::features::tests::snapshot;

    #[test]
    fn link_never_comes_from_an_empty_list() {
        let l = link(&[], 3);
        assert_eq!(l.url, None);
        assert_eq!(l.dropped, 3);
        assert!(l.message.is_some());
    }

    #[test]
    fn link_lists_every_scene_including_the_first() {
        let l = link(&[3, 1, 4], 0);
        assert_eq!(
            l.url.as_deref(),
            Some("/scenes/3?qs=3&qs=1&qs=4&autoplay=true&continue=true")
        );
        assert_eq!(l.count, 3);
    }

    fn next(current: &[i32], index: usize, picked: &[i32]) -> Vec<i32> {
        let p = Playing {
            current,
            index: Some(index),
            picked,
            place: Place::Next,
        };
        place(&p, &[7])
    }

    #[test]
    fn place_end_appends() {
        let p = Playing {
            current: &[1, 2, 3],
            index: Some(0),
            picked: &[],
            place: Place::End,
        };
        assert_eq!(place(&p, &[7, 8]), vec![1, 2, 3, 7, 8]);
    }

    #[test]
    fn place_next_goes_after_the_playing_scene_and_hand_queued_ones() {
        // Playing 2 (index 1): 1 has played, 3 and 4 were already lined up.
        assert_eq!(next(&[1, 2, 3, 4], 1, &[]), vec![1, 2, 7, 3, 4]);
        // 3 was queued by hand: the new one goes after it, so they play in queued order.
        assert_eq!(next(&[1, 2, 3, 4], 1, &[3, 9]), vec![1, 2, 3, 7, 4]);
        // Only a run right after the playing scene counts; a picked scene further on doesn't.
        assert_eq!(next(&[1, 2, 3, 4], 1, &[4]), vec![1, 2, 7, 3, 4]);
        // At the end of the queue, and with no queue at all.
        assert_eq!(next(&[1, 2], 1, &[]), vec![1, 2, 7]);
        assert_eq!(next(&[], 0, &[]), vec![7]);
        // An index out of range means the last scene.
        assert_eq!(next(&[1, 2], 9, &[]), vec![1, 2, 7]);
    }

    #[test]
    fn dedupes_drops_deleted_and_caps() {
        let s = snapshot(5, &[(1, T, 1), (2, T, 1)], &[]);
        assert_eq!(
            dedupe_in_mirror(&[2, 9, 2, 1, 3, 4, 5], &s, 3),
            vec![2, 1, 3]
        );
    }

    #[test]
    fn events_parse_by_type() {
        let v = serde_json::json!([
            {"type": "seen", "queue_id": "0b9e7c2a-2f3c-4d55-9a0e-1c2b3d4e5f60", "position": 2},
            {"type": "disliked", "scene_id": 7}
        ]);
        let e: Vec<Event> = serde_json::from_value(v).unwrap();
        assert!(matches!(e[1], Event::Disliked { scene_id: 7 }));
        assert!(serde_json::from_value::<Event>(serde_json::json!({"type": "nope"})).is_err());
    }
}

/// Against real Postgres. Run with `just test-db`.
#[cfg(test)]
mod db_tests {
    use sqlx::PgPool;

    use super::*;
    use crate::features::FeatureKind::Tag as T;
    use crate::features::tests::snapshot;

    fn library() -> Snapshot {
        // Scenes 2..=6 all share tag 1 with the seed, scene 1.
        snapshot(
            10,
            &[
                (1, T, 1),
                (2, T, 1),
                (3, T, 1),
                (4, T, 1),
                (5, T, 1),
                (1, T, 2),
                (6, T, 2),
            ],
            &[],
        )
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn queue_pages_are_stable_and_complete(pool: PgPool) {
        let snap = library();
        let first = create_related(
            &pool,
            &snap,
            &Params::default(),
            1,
            50,
            2,
            RankOptions {
                explain: true,
                hide_vr: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(first.total, 5);
        assert_eq!(first.items.len(), 2);
        assert!(first.items[0].breakdown.is_some());
        let mut all: Vec<i32> = first.items.iter().map(|i| i.scene_id).collect();
        let mut next = first.next_offset;
        while let Some(off) = next {
            let p = read_page(&pool, &snap, first.queue_id, off, 2)
                .await
                .unwrap();
            all.extend(p.items.iter().map(|i| i.scene_id));
            next = p.next_offset;
        }
        let unique: HashSet<i32> = all.iter().copied().collect();
        assert_eq!(
            (all.len(), unique.len()),
            (5, 5),
            "no repeats, nothing missing: {all:?}"
        );
        // Reading again gives the same order.
        let again = read_page(&pool, &snap, first.queue_id, 0, 10)
            .await
            .unwrap();
        assert_eq!(
            again.items.iter().map(|i| i.scene_id).collect::<Vec<_>>(),
            all
        );
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn play_skips_deleted_scenes_and_records_the_click(pool: PgPool) {
        let snap = library();
        let q = create_related(
            &pool,
            &snap,
            &Params::default(),
            1,
            50,
            10,
            RankOptions {
                explain: false,
                hide_vr: false,
            },
        )
        .await
        .unwrap();
        // Scene at position 1 disappears from the mirror.
        let gone = q.items[1].scene_id;
        let mut smaller = library();
        smaller.row_of.remove(&gone);
        let l = play(&pool, &smaller, None, q.queue_id, 0).await.unwrap();
        let url = l.url.unwrap();
        assert!(!url.contains(&format!("qs={gone}&")), "{url}");
        assert_eq!((l.count, l.dropped), (4, 1));
        let clicked: Option<OffsetDateTime> = sqlx::query_scalar(
            "SELECT clicked_at FROM queue_item WHERE queue_id = $1 AND position = 0",
        )
        .bind(q.queue_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(clicked.is_some());
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn home_stores_every_shelf_and_the_feed(pool: PgPool) {
        let mut snap = library();
        // Scene 1 was enjoyed yesterday, scene 2 is half watched.
        let now = OffsetDateTime::now_utc();
        let r = snap.row_of[&1];
        snap.scenes[r].play_count = 1;
        snap.scenes[r].play_duration = 600.0;
        snap.scenes[r].o_counter = 1;
        snap.scenes[r].last_played_at = Some(now - time::Duration::days(1));
        let r = snap.row_of[&2];
        snap.scenes[r].resume_time = 300.0;
        snap.scenes[r].last_played_at = Some(now);
        let home = create_home(
            &pool,
            &snap,
            &Params::default(),
            50,
            3,
            10,
            RankOptions {
                explain: true,
                hide_vr: false,
            },
        )
        .await
        .unwrap();
        let surfaces: Vec<&str> = home
            .shelves
            .iter()
            .filter_map(|s| s.surface.as_deref())
            .collect();
        // The fixture's scenes are all 10 minutes: "Quick ones" too.
        assert_eq!(surfaces, vec!["continue", "because", "short"]);
        assert_eq!(home.shelves[0].items[0].scene_id, 2);
        assert_eq!(home.feed.surface.as_deref(), Some("home"));
        assert_eq!(home.feed.items.len(), 3);
        assert!(
            home.feed.items.iter().all(|i| i.scene_id != 1),
            "played scenes stay out of For You"
        );
        // Every shelf is a real queue: it pages and plays.
        let again = read_page(&pool, &snap, home.feed.queue_id, 3, 50)
            .await
            .unwrap();
        assert_eq!(again.items.len() as i64, home.feed.total - 3);
        let link = play(&pool, &snap, None, home.shelves[0].queue_id, 0)
            .await
            .unwrap();
        assert!(link.url.unwrap().starts_with("/scenes/2?"));
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn activity_counts_unclicked_views_and_dislikes(pool: PgPool) {
        let snap = library();
        let p = Params::default();
        for _ in 0..3 {
            let q = create_related(
                &pool,
                &snap,
                &p,
                1,
                50,
                10,
                RankOptions {
                    explain: false,
                    hide_vr: false,
                },
            )
            .await
            .unwrap();
            let pos = q.items.iter().find(|i| i.scene_id == 3).unwrap().position;
            record_events(
                &pool,
                &[Event::Seen {
                    queue_id: q.queue_id,
                    position: pos,
                }],
            )
            .await
            .unwrap();
        }
        let q = create_related(
            &pool,
            &snap,
            &p,
            1,
            50,
            10,
            RankOptions {
                explain: false,
                hide_vr: false,
            },
        )
        .await
        .unwrap();
        let pos = q.items.iter().find(|i| i.scene_id == 4).unwrap().position;
        record_events(
            &pool,
            &[
                Event::Seen {
                    queue_id: q.queue_id,
                    position: pos,
                },
                Event::Clicked {
                    queue_id: q.queue_id,
                    position: pos,
                },
                Event::Disliked { scene_id: 5 },
            ],
        )
        .await
        .unwrap();
        let a = load_activity(&pool, &p, OffsetDateTime::now_utc())
            .await
            .unwrap();
        assert_eq!(a.unclicked_views.get(&3), Some(&3));
        assert_eq!(a.unclicked_views.get(&4), None, "a click clears fatigue");
        assert!(a.seen.contains(&3) && a.seen.contains(&4));
        assert!(a.disliked.contains(&5));
        // Outside the window nothing counts.
        let later = OffsetDateTime::now_utc() + time::Duration::days(31);
        assert!(
            load_activity(&pool, &p, later)
                .await
                .unwrap()
                .unclicked_views
                .is_empty()
        );
        // The dislike applies to the very next ranking, without a snapshot rebuild.
        let q = create_related(
            &pool,
            &snap,
            &p,
            1,
            50,
            10,
            RankOptions {
                explain: false,
                hide_vr: false,
            },
        )
        .await
        .unwrap();
        assert!(q.items.iter().all(|i| i.scene_id != 5));
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn enqueue_appends_checks_and_counts_as_a_click(pool: PgPool) {
        let snap = library();
        let q = create_related(
            &pool,
            &snap,
            &Params::default(),
            1,
            50,
            10,
            RankOptions {
                explain: false,
                hide_vr: false,
            },
        )
        .await
        .unwrap();
        let picks: Vec<i32> = q.items.iter().take(2).map(|i| i.scene_id).collect();
        let positions: Vec<i32> = q.items.iter().take(2).map(|i| i.position).collect();
        // Playing 1 with a queue that holds a scene deleted since (99) and one of the picks.
        let current = vec![1, 99, picks[1]];
        let end = |current| Playing {
            current,
            index: None,
            picked: &[],
            place: Place::End,
        };
        let e = enqueue(
            &pool,
            &snap,
            None,
            q.queue_id,
            Pick::Positions(&positions),
            &end(&current),
        )
        .await
        .unwrap();
        assert_eq!(
            e.scene_ids,
            vec![1, picks[1], picks[0]],
            "current first, no repeats, no missing scenes"
        );
        assert_eq!((e.added, e.dropped), (1, 1));
        let clicked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM queue_item WHERE queue_id = $1 AND clicked_at IS NOT NULL",
        )
        .bind(q.queue_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(clicked, 2);
        // No queue yet: the current scene goes first so playback carries on into the picks.
        let e = enqueue(
            &pool,
            &snap,
            None,
            q.queue_id,
            Pick::Positions(&positions[..1]),
            &end(&[1]),
        )
        .await
        .unwrap();
        assert_eq!(e.scene_ids, vec![1, picks[0]]);
        assert!(matches!(
            enqueue(
                &pool,
                &snap,
                None,
                Uuid::new_v4(),
                Pick::Positions(&[0]),
                &end(&[1])
            )
            .await,
            Err(QueueError::NotFound(_))
        ));
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn enqueue_next_plays_next_and_rest_switches_what_follows(pool: PgPool) {
        let snap = library();
        let q = create_related(
            &pool,
            &snap,
            &Params::default(),
            1,
            50,
            10,
            RankOptions {
                explain: false,
                hide_vr: false,
            },
        )
        .await
        .unwrap();
        let ids: Vec<i32> = q.items.iter().map(|i| i.scene_id).collect();
        assert!(ids.len() >= 3, "the test library has enough similar scenes");
        fn playing<'a>(current: &'a [i32], index: usize, picked: &'a [i32]) -> Playing<'a> {
            Playing {
                current,
                index: Some(index),
                picked,
                place: Place::Next,
            }
        }
        // Playing 1 in a queue of [1, a]: queueing b puts it before a.
        let current = vec![1, ids[0]];
        let pos = [q.items[1].position];
        let e = enqueue(
            &pool,
            &snap,
            None,
            q.queue_id,
            Pick::Positions(&pos),
            &playing(&current, 0, &[]),
        )
        .await
        .unwrap();
        assert_eq!(e.scene_ids, vec![1, ids[1], ids[0]]);
        assert_eq!(e.plays_in, Some(1));
        // Then c, with b marked as queued by hand: c goes after b.
        let pos = [q.items[2].position];
        let e = enqueue(
            &pool,
            &snap,
            None,
            q.queue_id,
            Pick::Positions(&pos),
            &playing(&e.scene_ids, 0, &[ids[1]]),
        )
        .await
        .unwrap();
        assert_eq!(e.scene_ids, vec![1, ids[1], ids[2], ids[0]]);
        assert_eq!(e.plays_in, Some(2));

        // Switching: the whole list goes after the hand-queued scene, the old list after it.
        // The old queue holds a hand-queued scene b, a scene that isn't in the list, then a.
        let other = (2..100)
            .find(|i| snap.scene(*i).is_some() && !ids.contains(i))
            .expect("a scene outside the list");
        let current = vec![1, ids[1], other, ids[0]];
        let e = enqueue(
            &pool,
            &snap,
            None,
            q.queue_id,
            Pick::Rest,
            &playing(&current, 0, &[ids[1]]),
        )
        .await
        .unwrap();
        let mut want = vec![1, ids[1]];
        want.extend(ids.iter().filter(|i| **i != ids[1]));
        want.push(other);
        assert_eq!(
            e.scene_ids, want,
            "b stays first, then the list in order, then the rest of the old queue"
        );
        let clicked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM queue_item WHERE queue_id = $1 AND clicked_at IS NOT NULL",
        )
        .bind(q.queue_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(clicked, 2, "a switch is not a click on every scene");
        // Playing a scene of the list itself: only the scenes after it are added.
        let e = enqueue(
            &pool,
            &snap,
            None,
            q.queue_id,
            Pick::Rest,
            &playing(&[ids[1]], 0, &[]),
        )
        .await
        .unwrap();
        assert_eq!(&e.scene_ids[..], &ids[1..]);
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn less_of_is_recorded_listed_and_undone(pool: PgPool) {
        let ev: Vec<Event> = serde_json::from_value(serde_json::json!([
            {"type": "less_of", "kind": "studio", "name": "Studio A"},
            {"type": "less_of", "kind": "tag", "name": "tag b"},
            {"type": "less_of", "kind": "tag", "name": "tag b"}
        ]))
        .unwrap();
        record_events(&pool, &ev).await.unwrap();
        let listed = load_less_of(&pool).await.unwrap();
        assert_eq!(listed.len(), 2, "repeats are ignored");

        let p = Params::default();
        let a = load_activity(&pool, &p, OffsetDateTime::now_utc())
            .await
            .unwrap();
        let mut scene = crate::features::tests::info(1);
        scene.studio = Some("Studio A".into());
        scene.tags = vec!["tag b".into(), "tag c".into()];
        assert_eq!(a.less_of.matched(&scene), ["Studio A", "tag b"]);

        let undo = Event::UndoLessOf {
            kind: FeatureKind::Tag,
            name: "tag b".into(),
        };
        record_events(&pool, &[undo]).await.unwrap();
        let a = load_activity(&pool, &p, OffsetDateTime::now_utc())
            .await
            .unwrap();
        assert_eq!(a.less_of.matched(&scene), ["Studio A"]);

        let bad = serde_json::json!({"type": "less_of", "kind": "colour", "name": "x"});
        assert!(serde_json::from_value::<Event>(bad).is_err());
    }

    #[ignore = "needs Postgres: just test-db"]
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn events_are_idempotent(pool: PgPool) {
        let snap = library();
        let q = create_related(
            &pool,
            &snap,
            &Params::default(),
            1,
            50,
            10,
            RankOptions {
                explain: false,
                hide_vr: false,
            },
        )
        .await
        .unwrap();
        let seen = Event::Seen {
            queue_id: q.queue_id,
            position: 0,
        };
        record_events(&pool, &[seen]).await.unwrap();
        let first: OffsetDateTime = sqlx::query_scalar(
            "SELECT seen_at FROM queue_item WHERE queue_id = $1 AND position = 0",
        )
        .bind(q.queue_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        record_events(
            &pool,
            &[Event::Seen {
                queue_id: q.queue_id,
                position: 0,
            }],
        )
        .await
        .unwrap();
        let second: OffsetDateTime = sqlx::query_scalar(
            "SELECT seen_at FROM queue_item WHERE queue_id = $1 AND position = 0",
        )
        .bind(q.queue_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(first, second, "the first seen_at wins");

        record_events(
            &pool,
            &[
                Event::Disliked { scene_id: 4 },
                Event::Disliked { scene_id: 4 },
            ],
        )
        .await
        .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM feedback")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1);
        record_events(&pool, &[Event::Undisliked { scene_id: 4 }])
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM feedback")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }
}
