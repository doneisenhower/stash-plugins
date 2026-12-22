//! Local development tools (DESIGN.md section 10). None of this runs in the cluster.
//! Nothing here writes to Stash: recs is read-only. The local Stash fixture is
//! `dev/stash_fixture.py`, outside the recs binary.

use anyhow::bail;
use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng};
use sqlx::PgPool;
use time::{Duration as TimeDuration, OffsetDateTime};
use tracing::info;

use crate::stash::{Activity, Named, StashFile, StashScene};
use crate::sync::{self, Stats};

// ---------------------------------------------------------------- seed

/// Fills the mirror with a synthetic library, for ranking work with no Stash at all.
///
/// The library has hidden tastes: a few clusters of tags and performers that drive
/// which scenes get watched, so ranking has a real signal to find.
pub async fn seed(pool: &PgPool, scenes: usize, seed: u64, force: bool) -> anyhow::Result<Stats> {
    let existing: i64 = sqlx::query_scalar("SELECT count(*) FROM scene")
        .fetch_one(pool)
        .await?;
    if existing > 0 && !force {
        bail!("the mirror already has {existing} scenes; pass --force to replace them");
    }
    let mut rng = StdRng::seed_from_u64(seed);
    let now = OffsetDateTime::now_utc();

    let tags: Vec<Named> = (1..=400).map(|i| named(i, format!("tag-{i:03}"))).collect();
    let performers: Vec<Named> = (1..=3000)
        .map(|i| named(i, format!("performer-{i:04}")))
        .collect();
    let studios: Vec<Named> = (1..=120)
        .map(|i| named(i, format!("studio-{i:03}")))
        .collect();

    // Three tastes, each a handful of tags and performers.
    let tastes: Vec<(Vec<i32>, Vec<i32>)> = (0..3)
        .map(|_| {
            let t = (0..6).map(|_| zipf(&mut rng, tags.len())).collect();
            let p = (0..8).map(|_| zipf(&mut rng, performers.len())).collect();
            (t, p)
        })
        .collect();

    let mut out = Vec::with_capacity(scenes);
    for id in 1..=scenes as i32 {
        let created_at = now - TimeDuration::seconds(rng.random_range(0..3 * 365 * 86_400));
        let duration = rng.random_range(300.0..3600.0);
        let untagged = rng.random_bool(0.05);
        let mut scene_tags: Vec<Named> = Vec::new();
        let mut scene_perfs: Vec<Named> = Vec::new();
        let mut studio = None;
        if !untagged {
            for _ in 0..rng.random_range(3..20) {
                scene_tags.push(tags[zipf(&mut rng, tags.len()) as usize - 1].clone());
            }
            for _ in 0..rng.random_range(0..4) {
                scene_perfs.push(performers[zipf(&mut rng, performers.len()) as usize - 1].clone());
            }
            if rng.random_bool(0.9) {
                studio = Some(studios[zipf(&mut rng, studios.len()) as usize - 1].clone());
            }
        }
        scene_tags.sort_by_key(|n| n.id);
        scene_tags.dedup_by_key(|n| n.id);
        scene_perfs.sort_by_key(|n| n.id);
        scene_perfs.dedup_by_key(|n| n.id);

        // How well the scene matches the best taste decides whether it was watched.
        let affinity = tastes
            .iter()
            .map(|(t, p)| {
                scene_tags.iter().filter(|n| t.contains(&n.id)).count()
                    + 2 * scene_perfs.iter().filter(|n| p.contains(&n.id)).count()
            })
            .max()
            .unwrap_or(0);
        let p_watch = (0.01 + 0.08 * affinity as f64).min(0.7);
        let activity = if rng.random_bool(p_watch) {
            synthetic_activity(&mut rng, now, created_at, duration, affinity)
        } else {
            Activity::default()
        };

        out.push(StashScene {
            id,
            title: Some(format!("Synthetic scene {id}")),
            date: None,
            created_at,
            updated_at: created_at,
            rating100: (activity.play_count.unwrap_or(0) > 0 && rng.random_bool(0.2))
                .then(|| rng.random_range(40..=100)),
            activity,
            files: vec![StashFile {
                basename: None,
                width: None,
                duration: Some(duration),
                height: Some(
                    *[480, 720, 1080, 1080, 2160]
                        .choose(&mut rng)
                        .expect("non-empty"),
                ),
            }],
            studio,
            performers: scene_perfs,
            tags: scene_tags,
        });
    }

    let mut stats = Stats::default();
    let mut tx = pool.begin().await?;
    sqlx::query("TRUNCATE scene, scene_feature, feature, sync_state, mirror_meta")
        .execute(&mut *tx)
        .await?;
    sync::upsert_scenes(&mut tx, &out, &mut stats).await?;
    sync::replace_scene_features(&mut tx, &out).await?;
    tx.commit().await?;
    stats.fetched = out.len();
    info!(scenes = out.len(), seed, "seeded synthetic library");
    Ok(stats)
}

fn named(id: i32, name: String) -> Named {
    Named { id, name }
}

/// A 1-based index with a long-tailed distribution, like real tag usage.
fn zipf(rng: &mut StdRng, n: usize) -> i32 {
    let u: f64 = rng.random_range(0.0..1.0);
    ((n as f64).powf(u)).floor().clamp(1.0, n as f64) as i32
}

fn synthetic_activity(
    rng: &mut StdRng,
    now: OffsetDateTime,
    created_at: OffsetDateTime,
    duration: f64,
    affinity: usize,
) -> Activity {
    let plays = rng.random_range(1..=(1 + affinity.min(4)) as i32);
    let since = (now - created_at).whole_seconds().max(1);
    let mut history: Vec<OffsetDateTime> = (0..plays)
        .map(|_| now - TimeDuration::seconds(rng.random_range(0..since)))
        .collect();
    history.sort();
    let completion = (0.1 + 0.15 * affinity as f64 + rng.random_range(-0.1..0.2)).clamp(0.02, 1.0);
    let os = if affinity >= 3 && rng.random_bool(0.4) {
        rng.random_range(1..=3)
    } else {
        0
    };
    let o_history = history.iter().rev().take(os as usize).copied().collect();
    let resume = if completion < 0.9 && rng.random_bool(0.3) {
        duration * completion
    } else {
        0.0
    };
    Activity {
        o_counter: Some(os),
        play_count: Some(plays),
        play_duration: Some(duration * completion * f64::from(plays)),
        resume_time: Some(resume),
        last_played_at: history.last().copied(),
        play_history: history,
        o_history,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zipf_stays_in_range() {
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..10_000 {
            let v = zipf(&mut rng, 50);
            assert!((1..=50).contains(&v));
        }
    }
}
