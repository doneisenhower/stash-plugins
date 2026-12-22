//! "Often watched together", from Stash's play history (DESIGN.md section 7).
//!
//! Plays are split into viewing sessions wherever two are further apart than
//! `cowatch_session_gap_mins`. Two different scenes played at most `cowatch_window`
//! steps apart in one session were watched together; nearer counts more (1 / steps).
//! A pair's score is that total over `sqrt(plays_a * plays_b)`, so a scene played
//! constantly doesn't look related to everything.

use std::collections::HashMap;

use time::OffsetDateTime;

use crate::features::SceneInfo;
use crate::ranker::Params;

/// Most neighbours kept per scene.
const MAX_NEIGHBOURS: usize = 50;

/// One neighbour of a scene: its row, the score, and how many sessions had the pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Neighbour {
    pub row: usize,
    pub score: f32,
    pub sessions: u32,
}

/// Per row, its neighbours, best first. Only plays before `before` count, if given.
pub fn build(
    scenes: &[SceneInfo],
    params: &Params,
    before: Option<OffsetDateTime>,
) -> Vec<Vec<Neighbour>> {
    let mut plays: Vec<(OffsetDateTime, usize)> = scenes
        .iter()
        .enumerate()
        .flat_map(|(row, s)| s.plays.iter().map(move |&t| (t, row)))
        .filter(|&(t, _)| before.is_none_or(|b| t < b))
        .collect();
    plays.sort_unstable();
    let gap = time::Duration::minutes(params.cowatch_session_gap_mins);

    let mut n_plays: HashMap<usize, u32> = HashMap::new();
    for &(_, r) in &plays {
        *n_plays.entry(r).or_default() += 1;
    }
    // (a, b) with a < b -> (weight, sessions)
    let mut pairs: HashMap<(usize, usize), (f32, u32)> = HashMap::new();
    let mut start = 0;
    for i in 1..=plays.len() {
        if i < plays.len() && plays[i].0 - plays[i - 1].0 <= gap {
            continue;
        }
        let session = &plays[start..i];
        start = i;
        let mut in_session: HashMap<(usize, usize), f32> = HashMap::new();
        for (x, &(_, a)) in session.iter().enumerate() {
            for (step, &(_, b)) in session[x + 1..]
                .iter()
                .take(params.cowatch_window)
                .enumerate()
            {
                if a == b {
                    continue;
                }
                let key = (a.min(b), a.max(b));
                let w = 1.0 / (step + 1) as f32;
                let e = in_session.entry(key).or_default();
                *e = e.max(w);
            }
        }
        for (key, w) in in_session {
            let e = pairs.entry(key).or_default();
            e.0 += w;
            e.1 += 1;
        }
    }

    let mut out: Vec<Vec<Neighbour>> = vec![Vec::new(); scenes.len()];
    for ((a, b), (w, sessions)) in pairs {
        let norm = (f64::from(n_plays[&a]) * f64::from(n_plays[&b])).sqrt() as f32;
        let score = (w / norm).min(1.0);
        out[a].push(Neighbour {
            row: b,
            score,
            sessions,
        });
        out[b].push(Neighbour {
            row: a,
            score,
            sessions,
        });
    }
    for list in &mut out {
        list.sort_by(|x, y| y.score.total_cmp(&x.score).then(x.row.cmp(&y.row)));
        list.truncate(MAX_NEIGHBOURS);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::tests::info;

    fn at(h: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::hours(h)
    }

    fn scenes(plays: &[(i32, i64)]) -> Vec<SceneInfo> {
        let mut s: Vec<SceneInfo> = (1..=5).map(info).collect();
        for &(id, h) in plays {
            s[id as usize - 1].plays.push(at(h));
        }
        s
    }

    fn score(n: &[Vec<Neighbour>], a: usize, b: usize) -> Option<f32> {
        n[a].iter().find(|x| x.row == b).map(|x| x.score)
    }

    #[test]
    fn plays_in_one_session_are_neighbours_and_gaps_split_sessions() {
        // Session 1: 1, 2, 3 an hour apart. Session 2, a day later: 4, 5.
        let s = scenes(&[(1, 0), (2, 1), (3, 2), (4, 26), (5, 27)]);
        let n = build(&s, &Params::default(), None);
        assert_eq!(score(&n, 0, 1), Some(1.0));
        assert_eq!(score(&n, 0, 2), Some(0.5), "two steps apart counts half");
        assert_eq!(score(&n, 1, 0), Some(1.0), "symmetric");
        assert_eq!(score(&n, 2, 3), None, "different sessions");
        assert_eq!(score(&n, 3, 4), Some(1.0));
    }

    #[test]
    fn a_scene_played_constantly_is_normalised_down() {
        // 1 is played in every session; 2 and 3 only together, once.
        let mut plays = vec![(2, 0), (3, 1), (1, 2)];
        for day in 1..6 {
            plays.push((1, day * 24));
        }
        let n = build(&scenes(&plays), &Params::default(), None);
        assert!(score(&n, 1, 2).unwrap() > score(&n, 1, 0).unwrap());
    }

    #[test]
    fn only_plays_before_the_cutoff_count() {
        let s = scenes(&[(1, 0), (2, 1), (3, 50), (4, 51)]);
        let n = build(&s, &Params::default(), Some(at(10)));
        assert!(score(&n, 0, 1).is_some());
        assert!(n[2].is_empty() && n[3].is_empty());
    }
}
