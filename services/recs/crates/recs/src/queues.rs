//! Queues, play links and events (DESIGN.md sections 6, 8 and 9).
//!
//! Ranking happens once per queue; paging reads the stored rows, so a list never
//! reshuffles or repeats while scrolling. Every stored row is also the impression log.

use std::collections::HashSet;

use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::features::Snapshot;
use crate::ranker::{self, Context, Params, RankError, Ranked, Ranker};
use crate::stash::Stash;

/// Scenes per play link (DESIGN.md section 9).
pub const PLAY_LIMIT: usize = 50;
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

/// Ranks related scenes for `seed`, stores them as a queue, and returns the first page.
pub async fn create_related(
    pool: &PgPool,
    snap: &Snapshot,
    params: &Params,
    seed_scene: i32,
    limit: usize,
    page: usize,
    explain: bool,
) -> Result<QueuePage, QueueError> {
    let ranker = ranker::current();
    let now = OffsetDateTime::now_utc();
    let seed: u64 = rand::rng().random();
    let ctx = Context {
        snap,
        params,
        now,
        seed,
        explain,
    };
    let ranked = ranker.related(&ctx, seed_scene, limit)?;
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
            let (_, s) = snap.scene(r.scene_id)?;
            Some(Item {
                position: r.position,
                scene_id: r.scene_id,
                title: s.title.clone(),
                duration: s.duration,
                height: s.height,
                studio: s.studio.clone(),
                performers: s.performers.clone(),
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

/// Unique IDs, in order, that are still in the mirror, at most `limit`.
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
    Seen { queue_id: Uuid, position: i32 },
    Clicked { queue_id: Uuid, position: i32 },
    Disliked { scene_id: i32 },
    Undisliked { scene_id: i32 },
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
        let first = create_related(&pool, &snap, &Params::default(), 1, 50, 2, true)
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
        let q = create_related(&pool, &snap, &Params::default(), 1, 50, 10, false)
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
    async fn events_are_idempotent(pool: PgPool) {
        let snap = library();
        let q = create_related(&pool, &snap, &Params::default(), 1, 50, 10, false)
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
