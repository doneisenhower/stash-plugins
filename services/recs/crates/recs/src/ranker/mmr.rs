//! Maximal marginal relevance (DESIGN.md section 7, "Selection").

use crate::features::Snapshot;

pub struct Pick {
    /// Index into the candidate list.
    pub candidate: usize,
    /// Relevance scaled to 0–1 by the pool's maximum.
    pub relevance_norm: f32,
    /// Max cosine to items picked before this one.
    pub max_sim_to_picked: f32,
}

/// Greedily picks up to `n` of `candidates` (scene row, relevance), trading relevance
/// against similarity to what is already picked:
/// `lambda * relevance_norm - (1 - lambda) * max_sim_to_picked`.
pub fn select(snap: &Snapshot, candidates: &[(usize, f32)], n: usize, lambda: f32) -> Vec<Pick> {
    select_capped(snap, candidates, n, lambda, None)
}

/// Like [`select`], but at most `cap` picks may share a group. `groups[i]` is
/// candidate i's group; `None` means uncapped.
pub fn select_capped(
    snap: &Snapshot,
    candidates: &[(usize, f32)],
    n: usize,
    lambda: f32,
    groups: Option<(&[Option<usize>], usize)>,
) -> Vec<Pick> {
    let mut group_count: std::collections::HashMap<usize, usize> = Default::default();
    let max_rel = candidates.iter().map(|c| c.1).fold(0.0f32, f32::max);
    let norm: Vec<f32> = candidates
        .iter()
        .map(|c| {
            if max_rel > 0.0 {
                (c.1 / max_rel).max(0.0)
            } else {
                0.0
            }
        })
        .collect();
    let mut max_sim = vec![0.0f32; candidates.len()];
    let mut taken = vec![false; candidates.len()];
    let mut picks = Vec::with_capacity(n.min(candidates.len()));
    while picks.len() < n {
        let full = |i: usize| {
            groups.is_some_and(|(g, cap)| {
                g[i].is_some_and(|g| group_count.get(&g).copied().unwrap_or(0) >= cap)
            })
        };
        let best = (0..candidates.len())
            .filter(|&i| !taken[i] && !full(i))
            .map(|i| (i, lambda * norm[i] - (1.0 - lambda) * max_sim[i]))
            // Ties go to the earlier (more relevant) candidate.
            .fold(None::<(usize, f32)>, |acc, x| match acc {
                Some(a) if a.1 >= x.1 => Some(a),
                _ => Some(x),
            });
        let Some((i, _)) = best else { break };
        taken[i] = true;
        if let Some(g) = groups.and_then(|(g, _)| g[i]) {
            *group_count.entry(g).or_default() += 1;
        }
        picks.push(Pick {
            candidate: i,
            relevance_norm: norm[i],
            max_sim_to_picked: max_sim[i],
        });
        let row = candidates[i].0;
        for j in 0..candidates.len() {
            if !taken[j] {
                max_sim[j] = max_sim[j].max(snap.cos(row, candidates[j].0));
            }
        }
    }
    picks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::FeatureKind::Tag as T;
    use crate::features::tests::snapshot;

    #[test]
    fn diversifies_near_duplicates() {
        // Rows 0 and 1 are identical; row 2 is different but slightly less relevant.
        let s = snapshot(
            6,
            &[
                (1, T, 1),
                (2, T, 1),
                (3, T, 2),
                (4, T, 2),
                (5, T, 3),
                (6, T, 3),
            ],
            &[],
        );
        let cands = [(0, 1.0), (1, 0.99), (2, 0.9)];
        let order: Vec<usize> = select(&s, &cands, 3, 0.75)
            .iter()
            .map(|p| p.candidate)
            .collect();
        assert_eq!(order, vec![0, 2, 1]);
        // With lambda 1 it is pure relevance.
        let order: Vec<usize> = select(&s, &cands, 3, 1.0)
            .iter()
            .map(|p| p.candidate)
            .collect();
        assert_eq!(order, vec![0, 1, 2]);
    }

    #[test]
    fn caps_picks_per_group() {
        let s = snapshot(4, &[(1, T, 1), (2, T, 2), (3, T, 3), (4, T, 4)], &[]);
        let cands = [(0, 1.0), (1, 0.9), (2, 0.8), (3, 0.1)];
        let groups = [Some(7), Some(7), Some(7), None];
        let order: Vec<usize> = select_capped(&s, &cands, 4, 1.0, Some((&groups, 2)))
            .iter()
            .map(|p| p.candidate)
            .collect();
        assert_eq!(order, vec![0, 1, 3], "third pick from group 7 is refused");
    }

    #[test]
    fn handles_short_and_empty_pools() {
        let s = snapshot(2, &[(1, T, 1), (2, T, 1)], &[]);
        assert!(select(&s, &[], 5, 0.75).is_empty());
        assert_eq!(select(&s, &[(0, 0.5)], 5, 0.75).len(), 1);
    }
}
