//! `recs eval`: how good are the recommendations? (DESIGN.md section 12.)
//!
//! Replays the recent past. The library is rolled back to a cutoff some days ago
//! (plays after it are forgotten, scenes added after it don't exist yet), the ranker
//! runs as of then, and its lists are scored against what was actually watched:
//!
//! - **For You**: did the scenes first played after the cutoff rank near the top?
//! - **Up next**: for each pair of scenes played back to back after the cutoff, where
//!   did the second rank in the first one's Related list?
//!
//! Both come with naive baselines, so a number means something. Plus, from recs's
//! own log, how often what it showed was tapped and finished.
//!
//! Known leaks, all small: o-counts and ratings can't be rolled back (Stash keeps no
//! history of ratings), so scenes played both before and after the cutoff keep theirs;
//! dislikes and "less of" are today's.

use std::collections::HashMap;
use std::fmt::Write;

use serde::Serialize;
use sqlx::PgPool;
use time::OffsetDateTime;

use crate::features::Snapshot;
use crate::ranker::{self, Activity, Context, Params, Ranker};

/// Up next pairs replayed at most, most recent first.
const MAX_PAIRS: usize = 1000;

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// The "top of the list" cutoff: what fits on a screen or two.
    pub k: usize,
    /// How long a list is ranked.
    pub list_len: usize,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct HomeEval {
    /// Scenes first played after the cutoff that existed before it.
    pub holdout: usize,
    /// Scenes For You could have offered at the cutoff.
    pub candidates: usize,
    /// Share of the holdout in the top k.
    pub recall_at_k: f64,
    /// Share of the holdout anywhere in the list.
    pub recall_at_list: f64,
    /// Mean of 1 / rank over the holdout (0 when missing).
    pub mrr: f64,
    /// The same top-k share for "newest first".
    pub newest_recall_at_k: f64,
    /// The expected top-k share for a random order.
    pub random_recall_at_k: f64,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct NextEval {
    /// Back-to-back plays of two different scenes after the cutoff.
    pub pairs: usize,
    pub hit_at_k: f64,
    pub hit_at_list: f64,
    pub mrr: f64,
    pub random_hit_at_k: f64,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Replay {
    #[serde(with = "time::serde::rfc3339")]
    pub cutoff: OffsetDateTime,
    pub home: HomeEval,
    pub next: NextEval,
}

/// The library as it stood at `cutoff`.
pub fn rolled_back(full: &Snapshot, params: &Params, cutoff: OffsetDateTime) -> Snapshot {
    let mut snap = full.clone();
    for s in &mut snap.scenes {
        if s.created_at >= cutoff {
            s.duration = None; // not added yet: nothing can offer it
        }
        let before: Vec<OffsetDateTime> = s.plays.iter().copied().filter(|&t| t < cutoff).collect();
        let total = s.plays.len();
        let after = total - before.len();
        if after > 0 && before.is_empty() {
            // First played after the cutoff: unwatched, as far as the ranker knows.
            s.play_count = 0;
            s.play_duration = 0.0;
            s.resume_time = 0.0;
            s.o_counter = 0;
            s.rating100 = None;
            s.last_played_at = None;
        } else if after > 0 {
            s.play_duration *= before.len() as f32 / total as f32;
            s.play_count = before.len() as i32;
            s.resume_time = 0.0;
            s.last_played_at = before.last().copied();
        }
        s.plays = before;
    }
    snap.cowatch = crate::cowatch::build(&snap.scenes, params, None);
    snap
}

/// Replays the window after `cutoff` against `full`, the library as it is now.
pub fn replay(
    full: &Snapshot,
    today: &Activity,
    params: &Params,
    cutoff: OffsetDateTime,
    opts: Options,
) -> Replay {
    let past = rolled_back(full, params, cutoff);
    // What recs itself recorded is left out, apart from today's explicit feedback.
    let activity = Activity {
        disliked: today.disliked.clone(),
        less_of: today.less_of.clone(),
        ..Default::default()
    };
    let ctx = Context {
        snap: &past,
        params,
        activity: &activity,
        now: cutoff,
        seed: 7,
        explain: false,
        hide_vr: false,
    };
    let ranker = ranker::current();
    Replay {
        cutoff,
        home: eval_home(full, &ctx, &ranker, opts),
        next: eval_next(full, &ctx, &ranker, opts),
    }
}

fn eval_home(full: &Snapshot, ctx: &Context, ranker: &dyn Ranker, opts: Options) -> HomeEval {
    let past = ctx.snap;
    let first_played_after = |row: usize| {
        let s = &full.scenes[row];
        s.plays.first().is_some_and(|&t| t >= ctx.now)
    };
    let holdout: Vec<i32> = (0..past.scenes.len())
        .filter(|&r| {
            first_played_after(r)
                && past.scenes[r].has_file()
                && !ctx.activity.disliked.contains(&past.scenes[r].id)
        })
        .map(|r| past.scenes[r].id)
        .collect();
    let mut candidates: Vec<usize> = (0..past.scenes.len())
        .filter(|&r| {
            let s = &past.scenes[r];
            s.has_file()
                && s.play_count == 0
                && s.play_duration <= 0.0
                && !ctx.activity.disliked.contains(&s.id)
        })
        .collect();
    if holdout.is_empty() || candidates.is_empty() {
        return HomeEval {
            candidates: candidates.len(),
            ..Default::default()
        };
    }

    let list: Vec<i32> = ranker
        .home(ctx, opts.list_len)
        .into_iter()
        .map(|r| r.scene_id)
        .collect();
    let rank: HashMap<i32, usize> = list
        .iter()
        .enumerate()
        .map(|(i, &id)| (id, i + 1))
        .collect();
    let n = holdout.len() as f64;
    let share = |within: usize| {
        holdout
            .iter()
            .filter(|id| rank.get(id).is_some_and(|&r| r <= within))
            .count() as f64
            / n
    };
    let mrr = holdout
        .iter()
        .map(|id| rank.get(id).map_or(0.0, |&r| 1.0 / r as f64))
        .sum::<f64>()
        / n;

    candidates.sort_by(|&a, &b| {
        past.scenes[b]
            .created_at
            .cmp(&past.scenes[a].created_at)
            .then(a.cmp(&b))
    });
    let newest: Vec<i32> = candidates
        .iter()
        .take(opts.k)
        .map(|&r| past.scenes[r].id)
        .collect();
    let newest_hits = holdout.iter().filter(|id| newest.contains(id)).count();

    HomeEval {
        holdout: holdout.len(),
        candidates: candidates.len(),
        recall_at_k: share(opts.k),
        recall_at_list: share(usize::MAX),
        mrr,
        newest_recall_at_k: newest_hits as f64 / n,
        random_recall_at_k: (opts.k as f64 / candidates.len() as f64).min(1.0),
    }
}

fn eval_next(full: &Snapshot, ctx: &Context, ranker: &dyn Ranker, opts: Options) -> NextEval {
    let p = ctx.params;
    let mut plays: Vec<(OffsetDateTime, usize)> = full
        .scenes
        .iter()
        .enumerate()
        .flat_map(|(row, s)| s.plays.iter().map(move |&t| (t, row)))
        .filter(|&(t, _)| t >= ctx.now)
        .collect();
    plays.sort_unstable();
    let gap = time::Duration::minutes(p.cowatch_session_gap_mins);
    // Both scenes must have existed at the cutoff, or nothing could have ranked them.
    let existed = |row: usize| ctx.snap.scenes[row].has_file();
    let mut pairs: Vec<(i32, i32)> = plays
        .windows(2)
        .filter(|w| {
            w[1].0 - w[0].0 <= gap && w[0].1 != w[1].1 && existed(w[0].1) && existed(w[1].1)
        })
        .map(|w| (full.scenes[w[0].1].id, full.scenes[w[1].1].id))
        .collect();
    pairs.reverse();
    pairs.truncate(MAX_PAIRS);
    if pairs.is_empty() {
        return NextEval::default();
    }

    let mut hits_k = 0;
    let mut hits_list = 0;
    let mut rr = 0.0;
    for &(a, b) in &pairs {
        let Ok(list) = ranker.related(ctx, a, opts.list_len) else {
            continue; // nothing to go on for this seed: a miss
        };
        if let Some(i) = list.iter().position(|r| r.scene_id == b) {
            hits_list += 1;
            if i < opts.k {
                hits_k += 1;
            }
            rr += 1.0 / (i + 1) as f64;
        }
    }
    let n = pairs.len() as f64;
    let playable = ctx.snap.scenes.iter().filter(|s| s.has_file()).count();
    NextEval {
        pairs: pairs.len(),
        hit_at_k: hits_k as f64 / n,
        hit_at_list: hits_list as f64 / n,
        mrr: rr / n,
        random_hit_at_k: (opts.k as f64 / playable.saturating_sub(1).max(1) as f64).min(1.0),
    }
}

/// What recs showed, by surface, since `since`: seen, tapped, and tapped then finished
/// (played for at least 80% of its length in total).
#[derive(Debug, Serialize, Clone, PartialEq, sqlx::FromRow)]
pub struct SurfaceStats {
    pub surface: String,
    pub seen: i64,
    /// Every tap, including "Queue all" on cards that never came on screen.
    pub clicked: i64,
    /// Taps on cards that were seen: the tap rate is this over `seen`.
    pub seen_clicked: i64,
    pub finished: i64,
}

/// Taps on seen cards, by position in the list (1–5, 6–10, 11–20, 21+), over every surface.
#[derive(Debug, Serialize, Clone, PartialEq, sqlx::FromRow)]
pub struct PositionStats {
    pub positions: String,
    pub seen: i64,
    pub clicked: i64,
}

#[derive(Debug, Serialize)]
pub struct Impressions {
    pub surfaces: Vec<SurfaceStats>,
    pub positions: Vec<PositionStats>,
}

pub async fn impressions(pool: &PgPool, since: OffsetDateTime) -> anyhow::Result<Impressions> {
    let surfaces = sqlx::query_as(
        "SELECT q.surface,
                count(*) FILTER (WHERE i.seen_at IS NOT NULL) AS seen,
                count(*) FILTER (WHERE i.clicked_at IS NOT NULL) AS clicked,
                count(*) FILTER (WHERE i.clicked_at IS NOT NULL AND i.seen_at IS NOT NULL)
                  AS seen_clicked,
                count(*) FILTER (WHERE i.clicked_at IS NOT NULL AND s.duration > 0
                                   AND s.play_duration >= 0.8 * s.duration) AS finished
         FROM queue q
         JOIN queue_item i ON i.queue_id = q.id
         LEFT JOIN scene s ON s.id = i.scene_id
         WHERE q.created_at >= $1
         GROUP BY q.surface ORDER BY seen DESC, q.surface",
    )
    .bind(since)
    .fetch_all(pool)
    .await?;
    let positions = sqlx::query_as(
        "SELECT CASE WHEN i.position < 5 THEN '1-5' WHEN i.position < 10 THEN '6-10'
                     WHEN i.position < 20 THEN '11-20' ELSE '21+' END AS positions,
                count(*) FILTER (WHERE i.seen_at IS NOT NULL) AS seen,
                count(*) FILTER (WHERE i.seen_at IS NOT NULL AND i.clicked_at IS NOT NULL)
                  AS clicked
         FROM queue q JOIN queue_item i ON i.queue_id = q.id
         WHERE q.created_at >= $1
         GROUP BY 1 ORDER BY min(i.position)",
    )
    .bind(since)
    .fetch_all(pool)
    .await?;
    Ok(Impressions {
        surfaces,
        positions,
    })
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub holdout_days: i64,
    pub k: usize,
    /// With default parameters.
    pub default: Replay,
    /// With the `--set` overrides, when there are any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with_overrides: Option<Replay>,
    pub impressions: Impressions,
}

fn pct(v: f64) -> String {
    format!("{:.1}%", v * 100.0)
}

pub fn print(r: &Report) -> String {
    let mut out = String::new();
    let cols: Vec<(&str, &Replay)> = std::iter::once(("default", &r.default))
        .chain(r.with_overrides.as_ref().map(|o| ("--set", o)))
        .collect();
    let row = |out: &mut String, label: &str, f: &dyn Fn(&Replay) -> String| {
        let _ = write!(out, "  {label:<34}");
        for (_, rep) in &cols {
            let _ = write!(out, "{:>12}", f(rep));
        }
        out.push('\n');
    };
    let k = r.k;
    let _ = writeln!(
        out,
        "Replaying the last {} days (cutoff {}).\n",
        r.holdout_days,
        r.default.cutoff.date()
    );
    let _ = write!(out, "  {:<34}", "");
    for (name, _) in &cols {
        let _ = write!(out, "{name:>12}");
    }
    out.push('\n');

    let _ = writeln!(out, "For You: scenes first watched after the cutoff");
    row(&mut out, "scenes to find", &|x| x.home.holdout.to_string());
    if r.default.home.holdout == 0 {
        let _ = writeln!(
            out,
            "  (nothing new was watched in the window: try a longer --days)"
        );
    } else {
        row(&mut out, &format!("found in the top {k}"), &|x| {
            pct(x.home.recall_at_k)
        });
        row(&mut out, "found anywhere in the list", &|x| {
            pct(x.home.recall_at_list)
        });
        row(&mut out, "mean reciprocal rank", &|x| {
            format!("{:.3}", x.home.mrr)
        });
        row(&mut out, &format!("  newest first: top {k}"), &|x| {
            pct(x.home.newest_recall_at_k)
        });
        row(&mut out, &format!("  random order: top {k}"), &|x| {
            pct(x.home.random_recall_at_k)
        });
    }

    let _ = writeln!(out, "\nUp next: scenes watched back to back");
    row(&mut out, "pairs", &|x| x.next.pairs.to_string());
    if r.default.next.pairs == 0 {
        let _ = writeln!(out, "  (no back-to-back plays in the window)");
    } else {
        row(&mut out, &format!("next scene in the top {k}"), &|x| {
            pct(x.next.hit_at_k)
        });
        row(&mut out, "anywhere in the list", &|x| {
            pct(x.next.hit_at_list)
        });
        row(&mut out, "mean reciprocal rank", &|x| {
            format!("{:.3}", x.next.mrr)
        });
        row(&mut out, &format!("  random order: top {k}"), &|x| {
            pct(x.next.random_hit_at_k)
        });
    }

    let _ = writeln!(out, "\nWhat recs showed in the window");
    if r.impressions.surfaces.is_empty() {
        let _ = writeln!(out, "  (nothing recorded yet)");
    }
    for s in &r.impressions.surfaces {
        let rate = |n: i64, of: i64| {
            if of > 0 {
                pct(n as f64 / of as f64)
            } else {
                "-".into()
            }
        };
        let _ = writeln!(
            out,
            "  {:<10} {:>7} seen  {:>6} tapped ({:>6} of seen)  {:>6} finished ({:>6} of taps)",
            s.surface,
            s.seen,
            s.clicked,
            rate(s.seen_clicked, s.seen),
            s.finished,
            rate(s.finished, s.clicked),
        );
    }
    if !r.impressions.positions.is_empty() {
        let _ = writeln!(out, "  tap rate by position:");
        for p in &r.impressions.positions {
            let rate = if p.seen > 0 {
                pct(p.clicked as f64 / p.seen as f64)
            } else {
                "-".into()
            };
            let _ = writeln!(
                out,
                "    {:<6} {:>7} seen  {:>7}",
                p.positions, p.seen, rate
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::FeatureKind::{Performer as P, Tag as T};
    use crate::features::tests::snapshot;

    fn day(d: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::days(d)
    }

    /// Performer 1 on 1..=4, tag 2 on 11..=20. 1 and 2 liked long ago; 3 discovered
    /// recently, straight after 1. Scene 4 was added after the cutoff.
    fn library() -> Snapshot {
        let mut links = vec![];
        for id in 1..=4 {
            links.push((id, P, 1));
            links.push((id, T, 1));
        }
        for id in 11..=20 {
            links.push((id, T, 2));
        }
        links.push((21, T, 2));
        links.push((21, T, 1));
        let mut s = snapshot(21, &links, &[]);
        let mut play = |id: i32, t: OffsetDateTime, completion: f32| {
            let r = s.row_of[&id];
            let sc = &mut s.scenes[r];
            sc.plays.push(t);
            sc.play_count += 1;
            sc.play_duration += 600.0 * completion;
            sc.last_played_at = Some(t);
        };
        play(1, day(10), 1.0);
        play(2, day(11), 1.0);
        play(1, day(95), 1.0);
        play(3, day(95) + time::Duration::minutes(20), 1.0);
        let r = s.row_of[&4];
        s.scenes[r].created_at = day(96);
        s
    }

    #[test]
    fn rolling_back_forgets_later_plays_and_scenes() {
        let s = library();
        let past = rolled_back(&s, &Params::default(), day(90));
        let get = |id: i32| &past.scenes[past.row_of[&id]];
        assert_eq!(get(3).play_count, 0, "first played after the cutoff");
        assert!(get(3).plays.is_empty() && get(3).last_played_at.is_none());
        assert_eq!(get(1).play_count, 1, "the later play is forgotten");
        assert_eq!(get(1).last_played_at, Some(day(10)));
        assert!(!get(4).has_file(), "added after the cutoff");
    }

    #[test]
    fn replay_finds_what_was_watched_next() {
        let s = library();
        let opts = Options { k: 3, list_len: 50 };
        let r = replay(&s, &Activity::default(), &Params::default(), day(90), opts);
        assert_eq!(r.home.holdout, 1, "scene 3");
        assert_eq!(r.home.recall_at_k, 1.0, "{r:?}");
        assert!(r.home.mrr > 0.3);
        assert!(r.home.random_recall_at_k < 0.3);
        assert_eq!(r.next.pairs, 1, "1 then 3");
        assert_eq!(r.next.hit_at_k, 1.0, "{r:?}");
    }

    #[test]
    fn an_empty_window_reports_nothing_to_find() {
        let s = library();
        let opts = Options { k: 3, list_len: 50 };
        let r = replay(&s, &Activity::default(), &Params::default(), day(200), opts);
        assert_eq!(r.home.holdout, 0);
        assert_eq!(r.next, NextEval::default());
    }
}
