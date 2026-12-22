//! `content-v1`: content-based ranking (DESIGN.md section 7).

use std::cmp::Ordering;

use super::{Context, Contribution, RankError, Ranked, Ranker, SceneId, ScoreBreakdown, mmr};
use crate::features::{FeatureKind, Snapshot};

pub struct ContentV1;

impl Ranker for ContentV1 {
    fn version(&self) -> &'static str {
        "content-v1"
    }

    /// `seed_weight * cos(v, seed) + profile_weight * cos(v, profile)`, minus a small
    /// penalty for played scenes, then MMR. The profile term arrives with M4.
    fn related(&self, ctx: &Context, seed: SceneId, n: usize) -> Result<Vec<Ranked>, RankError> {
        let snap = ctx.snap;
        let p = ctx.params;
        let (seed_row, _) = snap.scene(seed).ok_or(RankError::UnknownScene(seed))?;
        if snap.row(seed_row).nnz() == 0 {
            return Err(RankError::NoFeatures(seed));
        }
        let seed_dense = snap.dense(seed_row);
        let seed_cos = snap.scores_against(&seed_dense);

        let mut cands: Vec<Cand> = Vec::new();
        for (row, &sc) in seed_cos.iter().enumerate() {
            let s = &snap.scenes[row];
            if row == seed_row || sc <= 0.0 || !s.has_file() || snap.disliked.contains(&s.id) {
                continue;
            }
            let mut terms = vec![("seed_cos", p.related_seed_weight * sc)];
            if s.play_count > 0 {
                terms.push(("played_penalty", -p.related_played_penalty));
            }
            let relevance = terms.iter().map(|t| t.1).sum();
            cands.push(Cand {
                row,
                relevance,
                terms,
            });
        }
        top_k(&mut cands, p.mmr_pool);

        let pool: Vec<(usize, f32)> = cands.iter().map(|c| (c.row, c.relevance)).collect();
        let picks = mmr::select(snap, &pool, n, p.mmr_lambda);
        Ok(picks
            .into_iter()
            .map(|pick| {
                let c = &cands[pick.candidate];
                let contributions = shared_features(snap, c.row, &seed_dense);
                Ranked {
                    scene_id: snap.scenes[c.row].id,
                    score: c.relevance,
                    reasons: reasons(&contributions),
                    is_explore: false,
                    breakdown: ctx.explain.then(|| ScoreBreakdown {
                        terms: c.terms.clone(),
                        relevance: c.relevance,
                        relevance_norm: pick.relevance_norm,
                        max_sim_to_picked: pick.max_sim_to_picked,
                        contributions,
                    }),
                }
            })
            .collect())
    }
}

struct Cand {
    row: usize,
    relevance: f32,
    terms: Vec<(&'static str, f32)>,
}

/// Keeps the `k` most relevant, sorted, ties by scene order for determinism.
fn top_k(cands: &mut Vec<Cand>, k: usize) {
    let by_rel = |a: &Cand, b: &Cand| {
        b.relevance
            .partial_cmp(&a.relevance)
            .unwrap_or(Ordering::Equal)
            .then(a.row.cmp(&b.row))
    };
    if cands.len() > k && k > 0 {
        cands.select_nth_unstable_by(k - 1, by_rel);
        cands.truncate(k);
    }
    cands.sort_unstable_by(by_rel);
}

/// Features the scene shares with `target`, by their share of the dot product.
fn shared_features(snap: &Snapshot, row: usize, target: &[f32]) -> Vec<Contribution> {
    let mut out: Vec<Contribution> = snap
        .row(row)
        .iter()
        .filter(|(c, _)| target[*c] > 0.0)
        .map(|(c, &v)| {
            let col = &snap.columns[c];
            Contribution {
                kind: col.kind,
                name: col.name.clone(),
                value: v * target[c],
            }
        })
        .collect();
    out.sort_by(|a, b| b.value.partial_cmp(&a.value).unwrap_or(Ordering::Equal));
    out
}

/// The top two shared features, in words. Reasons must be true, not decorative.
fn reasons(contributions: &[Contribution]) -> Vec<String> {
    contributions
        .iter()
        .take(2)
        .map(|c| match c.kind {
            FeatureKind::Performer => format!("With {}", c.name),
            FeatureKind::Tag => format!("Tagged {}", c.name),
            FeatureKind::Studio => format!("From {}", c.name),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use super::*;
    use crate::features::FeatureKind::{Performer as P, Studio as S, Tag as T};
    use crate::features::tests::snapshot;
    use crate::ranker::Params;

    fn ctx<'a>(snap: &'a Snapshot, params: &'a Params) -> Context<'a> {
        Context {
            snap,
            params,
            now: OffsetDateTime::UNIX_EPOCH,
            seed: 1,
            explain: true,
        }
    }

    fn library() -> Snapshot {
        // 1 is the seed: performer 1, tags 1 and 2, studio 1.
        // 2 shares performer and a tag; 3 shares a tag; 4 shares only the studio;
        // 5 shares nothing; 6 has no features; 7 is like 2 but has no file.
        let mut s = snapshot(
            8,
            &[
                (1, P, 1),
                (1, T, 1),
                (1, T, 2),
                (1, S, 1),
                (2, P, 1),
                (2, T, 1),
                (3, T, 2),
                (3, T, 3),
                (4, S, 1),
                (4, T, 3),
                (5, T, 4),
                (8, T, 4),
                (7, P, 1),
                (7, T, 1),
            ],
            &[],
        );
        let r7 = s.row_of[&7];
        s.scenes[r7].duration = None;
        s
    }

    #[test]
    fn related_ranks_by_shared_features() {
        let s = library();
        let p = Params::default();
        let got = ContentV1.related(&ctx(&s, &p), 1, 10).unwrap();
        let ids: Vec<i32> = got.iter().map(|r| r.scene_id).collect();
        assert_eq!(
            ids,
            vec![2, 3, 4],
            "excludes seed, unrelated, featureless and fileless scenes"
        );
        assert_eq!(got[0].reasons[0], "With performer1");
        assert!(got.iter().all(|r| r.breakdown.is_some()));
    }

    #[test]
    fn played_scenes_are_penalised_not_excluded() {
        let mut s = library();
        let r2 = s.row_of[&2];
        s.scenes[r2].play_count = 3;
        let p = Params::default()
            .with_overrides(&["related_played_penalty=10".into()])
            .unwrap();
        let got = ContentV1.related(&ctx(&s, &p), 1, 10).unwrap();
        assert_eq!(got.last().unwrap().scene_id, 2);
        let terms = &got.last().unwrap().breakdown.as_ref().unwrap().terms;
        assert!(
            terms
                .iter()
                .any(|t| t.0 == "played_penalty" && t.1 == -10.0)
        );
    }

    #[test]
    fn disliked_scenes_never_appear() {
        let mut s = library();
        s.disliked.insert(2);
        let got = ContentV1
            .related(&ctx(&s, &Params::default()), 1, 10)
            .unwrap();
        assert!(got.iter().all(|r| r.scene_id != 2));
    }

    #[test]
    fn errors_are_explicit() {
        let s = library();
        let p = Params::default();
        assert!(matches!(
            ContentV1.related(&ctx(&s, &p), 99, 5),
            Err(RankError::UnknownScene(99))
        ));
        assert!(matches!(
            ContentV1.related(&ctx(&s, &p), 6, 5),
            Err(RankError::NoFeatures(6))
        ));
    }

    #[test]
    fn breakdown_terms_sum_to_score() {
        let s = library();
        let got = ContentV1
            .related(&ctx(&s, &Params::default()), 1, 10)
            .unwrap();
        for r in got {
            let b = r.breakdown.unwrap();
            let sum: f32 = b.terms.iter().map(|t| t.1).sum();
            assert!((sum - r.score).abs() < 1e-6);
        }
    }
}
