//! `content-v1`: content-based ranking (DESIGN.md section 7).

use std::cmp::Ordering;
use std::collections::HashSet;

use rand::SeedableRng;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use time::OffsetDateTime;

use super::{
    Context, Contribution, Params, RankError, Ranked, Ranker, SceneId, ScoreBreakdown, Shelf, mmr,
};
use crate::features::{FeatureKind, SceneInfo, Snapshot};

pub struct ContentV1;

const EXPLORE_REASON: &str = "Something different";

impl Ranker for ContentV1 {
    fn version(&self) -> &'static str {
        "content-v1"
    }

    /// `0.5 * cos(v, profile) + 0.5 * max over anchors(cos(v, v_a) * w_a / w_max) - fatigue`
    /// over unplayed scenes, then MMR, then about 15% exploration spread through the list.
    fn home(&self, ctx: &Context, n: usize) -> Vec<Ranked> {
        let snap = ctx.snap;
        let p = ctx.params;
        let playable = |r: usize| {
            ctx.shows(&snap.scenes[r]) && !ctx.activity.disliked.contains(&snap.scenes[r].id)
        };
        let mut eligible: Vec<usize> = (0..snap.scenes.len())
            .filter(|&r| playable(r) && is_unplayed(&snap.scenes[r]))
            .collect();
        if eligible.is_empty() {
            // Everything has been watched: never show an empty page.
            eligible = (0..snap.scenes.len()).filter(|&r| playable(r)).collect();
        }
        // Exploration and the cold start never offer what was marked "less of".
        let unmarked: Vec<usize> = eligible
            .iter()
            .copied()
            .filter(|&r| ctx.less_of_penalty(&snap.scenes[r]) == 0.0)
            .collect();
        let scorer = Scorer::new(ctx);
        if scorer.is_cold() {
            let pool = if unmarked.is_empty() {
                &eligible
            } else {
                &unmarked
            };
            return cold_start(ctx, pool, n);
        }
        let (taste, anchor_of) = (&scorer.taste, &scorer.anchor_of);

        let mut cands: Vec<Cand> = Vec::new();
        for &row in &eligible {
            if scorer.profile_cos[row] <= 0.0 && scorer.anchor_sim[row] <= 0.0 {
                continue; // nothing in common with anything liked: exploration only
            }
            let terms = scorer.terms(ctx, row);
            let relevance = terms.iter().map(|t| t.1).sum();
            cands.push(Cand {
                row,
                relevance,
                terms,
            });
        }
        // A candidate's group is its nearest anchor, so a cluster of near-identical
        // scenes is capped whichever term ranked it.
        let group = |c: &Cand| anchor_of[c.row];
        let n_explore = ((n as f32) * p.explore_share).round() as usize;
        let cap = ((n as f32 * p.home_anchor_share).ceil() as usize).max(2);
        top_k(&mut cands, usize::MAX);
        let mut per_group: std::collections::HashMap<usize, usize> = Default::default();
        cands.retain(|c| match group(c) {
            Some(g) => {
                let k = per_group.entry(g).or_default();
                *k += 1;
                *k <= cap * 4
            }
            None => true,
        });
        cands.truncate(p.mmr_pool);

        let pool: Vec<(usize, f32)> = cands.iter().map(|c| (c.row, c.relevance)).collect();
        let groups: Vec<Option<usize>> = cands.iter().map(group).collect();
        let picks = mmr::select_capped(
            snap,
            &pool,
            n.saturating_sub(n_explore),
            p.mmr_lambda,
            Some((&groups, cap)),
        );
        let main: Vec<Ranked> = picks
            .into_iter()
            .map(|pick| {
                let c = &cands[pick.candidate];
                let by_anchor = term(&c.terms, "anchor_sim") >= term(&c.terms, "profile_cos");
                let (contributions, reasons) = match anchor_of[c.row] {
                    Some(a) if by_anchor => {
                        let contributions = shared_features(snap, c.row, &snap.dense(a));
                        let mut reasons = vec![format!("Like {}", display_title(&snap.scenes[a]))];
                        reasons.extend(feature_reasons(&contributions).into_iter().take(1));
                        (contributions, reasons)
                    }
                    _ => {
                        let contributions = shared_features(snap, c.row, &taste.profile);
                        let reasons = feature_reasons(&contributions);
                        (contributions, reasons)
                    }
                };
                Ranked {
                    scene_id: snap.scenes[c.row].id,
                    score: c.relevance,
                    reasons,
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
            .collect();

        // Exploration fills the reserved share, and any shortfall in the main list.
        let taken: HashSet<SceneId> = main.iter().map(|r| r.scene_id).collect();
        let rest: Vec<usize> = unmarked
            .iter()
            .copied()
            .filter(|&r| !taken.contains(&snap.scenes[r].id))
            .collect();
        let explore = explore_picks(ctx, &rest, n.saturating_sub(main.len()));
        interleave(main, explore)
    }

    fn shelves(&self, ctx: &Context, n: usize) -> Vec<Shelf> {
        let mut out = Vec::new();
        let cont = continue_watching(ctx, n);
        // The middle shelves don't repeat each other or Continue watching.
        let mut taken: HashSet<SceneId> = cont.iter().map(|r| r.scene_id).collect();
        if !cont.is_empty() {
            out.push(Shelf {
                surface: "continue",
                title: "Continue watching".into(),
                seed_scene: None,
                items: cont,
            });
        }
        if let Some(shelf) = because(ctx, n) {
            out.push(shelf);
        }
        let scorer = Scorer::new(ctx);
        type MiddleShelf = fn(&Context, &Scorer, &HashSet<SceneId>, usize) -> Option<Shelf>;
        let middle: [MiddleShelf; 4] = [new_this_week, more_with, rated_unfinished, quick_ones];
        for make in middle {
            if let Some(shelf) = make(ctx, &scorer, &taken, n) {
                taken.extend(shelf.items.iter().map(|r| r.scene_id));
                out.push(shelf);
            }
        }
        let again = watch_again(ctx, n);
        if !again.is_empty() {
            out.push(Shelf {
                surface: "again",
                title: "Watch again".into(),
                seed_scene: None,
                items: again,
            });
        }
        out
    }

    /// `seed_weight * cos(v, seed) + profile_weight * cos(v, profile)`, minus a small
    /// penalty for played scenes, then MMR.
    fn related(&self, ctx: &Context, seed: SceneId, n: usize) -> Result<Vec<Ranked>, RankError> {
        related_inner(ctx, seed, n, false)
    }
}

/// For You is unplayed scenes only: no rewatches and nothing started.
fn is_unplayed(s: &SceneInfo) -> bool {
    s.play_count == 0 && s.o_counter == 0 && s.resume_time <= 0.0 && s.play_duration <= 0.0
}

fn related_inner(
    ctx: &Context,
    seed: SceneId,
    n: usize,
    unplayed_only: bool,
) -> Result<Vec<Ranked>, RankError> {
    let snap = ctx.snap;
    let p = ctx.params;
    let (seed_row, _) = snap.scene(seed).ok_or(RankError::UnknownScene(seed))?;
    let cowatch: std::collections::HashMap<usize, &crate::cowatch::Neighbour> = snap
        .cowatch
        .get(seed_row)
        .into_iter()
        .flatten()
        .map(|nb| (nb.row, nb))
        .collect();
    if snap.row(seed_row).nnz() == 0 && cowatch.is_empty() {
        return Err(RankError::NoFeatures(seed));
    }
    let taste = Taste::new(ctx);
    let profile_cos = taste
        .has_profile()
        .then(|| snap.scores_against(&taste.profile));
    // Related to a VR scene, VR is what's wanted even when it's otherwise hidden.
    let shows = |s: &SceneInfo| s.has_file() && !(ctx.hide_vr && s.vr && !snap.scenes[seed_row].vr);
    let seed_dense = snap.dense(seed_row);
    let seed_cos = snap.scores_against(&seed_dense);

    let mut cands: Vec<Cand> = Vec::new();
    for (row, &sc) in seed_cos.iter().enumerate() {
        let s = &snap.scenes[row];
        let together = cowatch.get(&row);
        if row == seed_row
            || (sc <= 0.0 && together.is_none())
            || !shows(s)
            || ctx.activity.disliked.contains(&s.id)
            || (unplayed_only && !is_unplayed(s))
        {
            continue;
        }
        let mut terms = vec![("seed_cos", p.related_seed_weight * sc)];
        if let Some(pc) = &profile_cos {
            terms.push(("profile_cos", p.related_profile_weight * pc[row]));
        }
        if let Some(nb) = together {
            terms.push(("cowatch", p.related_cowatch_weight * nb.score));
        }
        if s.play_count > 0 {
            terms.push(("played_penalty", -p.related_played_penalty));
        }
        let less = ctx.less_of_penalty(s);
        if less > 0.0 {
            terms.push(("less_of", -less));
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
            let mut reasons = feature_reasons(&contributions);
            // Said only when it happened in more than one session: a pattern, not a fluke.
            if cowatch.get(&c.row).is_some_and(|nb| nb.sessions >= 2) {
                reasons.insert(0, "Often watched together".into());
                reasons.truncate(2);
            }
            Ranked {
                scene_id: snap.scenes[c.row].id,
                score: c.relevance,
                reasons,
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

// ------------------------------------------------------------------ taste

/// Engagement weight of one scene (DESIGN.md section 7, "Engagement weight per scene").
pub fn engagement(s: &SceneInfo, disliked: bool, now: OffsetDateTime, p: &Params) -> f32 {
    if disliked {
        return p.eng_disliked; // no decay
    }
    let played = s.play_count > 0 || s.play_duration > 0.0;
    let completion = match s.duration {
        Some(d) if d > 0.0 && played => {
            (s.play_duration / (d * s.play_count.max(1) as f32)).min(1.0)
        }
        _ => 0.0,
    };
    let mut w = p.eng_completion * completion;
    w += p.eng_per_o * s.o_counter.clamp(0, p.eng_o_cap) as f32;
    if let Some(r) = s.rating100 {
        w += (f32::from(r) - p.eng_rating_mid) / p.eng_rating_scale;
    }
    if played && completion < p.eng_skip_completion && s.o_counter == 0 && s.rating100.is_none() {
        w -= p.eng_skip_penalty;
    }
    // Rated but never played: no decay. Played with no date: nothing to decay from.
    if let Some(last) = s.last_played_at {
        let days = ((now - last).as_seconds_f32() / 86_400.0).max(0.0);
        w *= 0.5f32.powf(days / p.eng_half_life_days);
    }
    w
}

/// The user's taste at `ctx.now`: a profile vector and the most liked scenes.
pub struct Taste {
    /// `normalize(sum(w_i * v_i))` over every scene with a weight; all zeros if none.
    pub profile: Vec<f32>,
    /// (row, w / w_max), most liked first, only scenes that have features.
    pub anchors: Vec<(usize, f32)>,
}

impl Taste {
    pub fn new(ctx: &Context) -> Self {
        let snap = ctx.snap;
        let mut profile = vec![0.0f32; snap.columns.len()];
        let mut liked: Vec<(usize, f32)> = Vec::new();
        for (row, s) in snap.scenes.iter().enumerate() {
            let disliked = ctx.activity.disliked.contains(&s.id);
            let w = engagement(s, disliked, ctx.now, ctx.params);
            if w == 0.0 || snap.row(row).nnz() == 0 {
                continue;
            }
            for (c, &v) in snap.row(row).iter() {
                profile[c] += w * v;
            }
            if w > 0.0 {
                liked.push((row, w));
            }
        }
        let norm = profile.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 0.0 {
            profile.iter_mut().for_each(|v| *v /= norm);
        }
        liked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        liked.truncate(ctx.params.home_anchors);
        let w_max = liked.first().map_or(1.0, |a| a.1);
        let anchors = liked.into_iter().map(|(r, w)| (r, w / w_max)).collect();
        Self { profile, anchors }
    }

    pub fn has_profile(&self) -> bool {
        self.profile.iter().any(|&v| v != 0.0)
    }

    /// For every scene: `max over anchors(cos(v, v_a) * w_a / w_max)`, and which anchor
    /// gave it. Uses the column index, so it only touches scenes sharing a feature.
    pub fn anchor_scores(&self, snap: &Snapshot) -> (Vec<f32>, Vec<Option<usize>>) {
        let n = snap.scenes.len();
        let mut best = vec![0.0f32; n];
        let mut best_of = vec![None; n];
        let mut acc = vec![0.0f32; n];
        for &(a, w) in &self.anchors {
            snap.for_each_similar(a, &mut acc, |r, cos| {
                let v = cos * w;
                if r != a && v > best[r] {
                    best[r] = v;
                    best_of[r] = Some(a);
                }
            });
        }
        (best, best_of)
    }
}

// ------------------------------------------------------------------ shelves

/// Started and left part-way: resume over 30 s, 5–90% in, most recently played first.
fn continue_watching(ctx: &Context, n: usize) -> Vec<Ranked> {
    let p = ctx.params;
    let mut rows: Vec<&SceneInfo> = ctx
        .snap
        .scenes
        .iter()
        .filter(|s| {
            let Some(d) = s.duration.filter(|&d| d > 0.0) else {
                return false;
            };
            let share = s.resume_time / d;
            ctx.shows(s)
                && s.resume_time > p.continue_min_resume_secs
                && share >= p.continue_min_share
                && share <= p.continue_max_share
                && !ctx.activity.disliked.contains(&s.id)
        })
        .collect();
    rows.sort_by(|a, b| {
        b.last_played_at
            .cmp(&a.last_played_at)
            .then(a.id.cmp(&b.id))
    });
    rows.into_iter()
        .take(n)
        .map(|s| Ranked {
            scene_id: s.id,
            score: 0.0,
            reasons: vec![format!("Resume from {}", clock(s.resume_time))],
            is_explore: false,
            breakdown: None,
        })
        .collect()
}

/// Related to the most recently played scene that was enjoyed, unplayed scenes only.
fn because(ctx: &Context, n: usize) -> Option<Shelf> {
    let snap = ctx.snap;
    let seed = snap
        .scenes
        .iter()
        .enumerate()
        .filter(|(row, s)| {
            s.last_played_at.is_some()
                && ctx.shows(s)
                && snap.row(*row).nnz() > 0
                && engagement(
                    s,
                    ctx.activity.disliked.contains(&s.id),
                    ctx.now,
                    ctx.params,
                ) > 0.0
        })
        .max_by(|a, b| {
            a.1.last_played_at
                .cmp(&b.1.last_played_at)
                .then(b.1.id.cmp(&a.1.id))
        })
        .map(|(_, s)| s)?;
    let items = related_inner(ctx, seed.id, n, true).ok()?;
    (items.len() >= 3).then(|| Shelf {
        surface: "because",
        title: format!("Because you watched {}", display_title(seed)),
        seed_scene: Some(seed.id),
        items,
    })
}

/// Scenes enjoyed most, not played for a while, diversified.
fn watch_again(ctx: &Context, n: usize) -> Vec<Ranked> {
    let snap = ctx.snap;
    let p = ctx.params;
    let cutoff = ctx.now - time::Duration::days(p.again_min_days);
    let mut cands: Vec<(usize, f32)> = snap
        .scenes
        .iter()
        .enumerate()
        .filter(|(_, s)| ctx.shows(s) && s.last_played_at.is_some_and(|t| t < cutoff))
        .filter(|(_, s)| !ctx.activity.disliked.contains(&s.id) && ctx.less_of_penalty(s) == 0.0)
        .map(|(row, s)| (row, engagement(s, false, ctx.now, p)))
        .filter(|&(_, w)| w > 0.0)
        .collect();
    cands.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    cands.truncate(n * 3);
    mmr::select(snap, &cands, n, p.mmr_lambda)
        .into_iter()
        .map(|pick| {
            let (row, w) = cands[pick.candidate];
            let s = &snap.scenes[row];
            let mut reasons = vec![match s.play_count {
                0 | 1 => "Watched once".to_string(),
                k => format!("Watched {k} times"),
            }];
            if let Some(last) = s.last_played_at {
                reasons.push(format!("Last played {}", ago(ctx.now, last)));
            }
            Ranked {
                scene_id: s.id,
                score: w,
                reasons,
                is_explore: false,
                breakdown: ctx.explain.then(|| ScoreBreakdown {
                    terms: vec![("engagement", w)],
                    relevance: w,
                    relevance_norm: pick.relevance_norm,
                    max_sim_to_picked: pick.max_sim_to_picked,
                    contributions: vec![],
                }),
            }
        })
        .collect()
}

/// Home relevance for any scene, shared by the feed and the shelves:
/// `profile_weight * cos(v, profile) + anchor_weight * anchor_sim - fatigue - less_of`.
struct Scorer {
    taste: Taste,
    profile_cos: Vec<f32>,
    anchor_sim: Vec<f32>,
    anchor_of: Vec<Option<usize>>,
}

impl Scorer {
    fn new(ctx: &Context) -> Self {
        let snap = ctx.snap;
        let taste = Taste::new(ctx);
        let n = snap.scenes.len();
        if taste.anchors.is_empty() {
            return Self {
                taste,
                profile_cos: vec![0.0; n],
                anchor_sim: vec![0.0; n],
                anchor_of: vec![None; n],
            };
        }
        let profile_cos = snap.scores_against(&taste.profile);
        let (anchor_sim, anchor_of) = taste.anchor_scores(snap);
        Self {
            taste,
            profile_cos,
            anchor_sim,
            anchor_of,
        }
    }

    /// No history yet.
    fn is_cold(&self) -> bool {
        self.taste.anchors.is_empty()
    }

    fn terms(&self, ctx: &Context, row: usize) -> Vec<(&'static str, f32)> {
        let p = ctx.params;
        let s = &ctx.snap.scenes[row];
        let mut terms = vec![
            ("profile_cos", p.home_profile_weight * self.profile_cos[row]),
            ("anchor_sim", p.home_anchor_weight * self.anchor_sim[row]),
        ];
        let views = ctx
            .activity
            .unclicked_views
            .get(&s.id)
            .copied()
            .unwrap_or(0);
        if views > 0 {
            terms.push((
                "fatigue",
                -p.fatigue_per_view * views.min(p.fatigue_max_views) as f32,
            ));
        }
        let less = ctx.less_of_penalty(s);
        if less > 0.0 {
            terms.push(("less_of", -less));
        }
        terms
    }
}

/// Scenes a middle shelf may offer: shown, not disliked, not on an earlier shelf.
fn shelf_rows<'a>(
    ctx: &'a Context,
    taken: &'a HashSet<SceneId>,
    keep: impl Fn(&SceneInfo) -> bool + 'a,
) -> impl Iterator<Item = usize> + 'a {
    ctx.snap
        .scenes
        .iter()
        .enumerate()
        .filter_map(move |(row, s)| {
            (ctx.shows(s)
                && !ctx.activity.disliked.contains(&s.id)
                && !taken.contains(&s.id)
                && keep(s))
            .then_some(row)
        })
}

/// Ranks `rows` by home relevance (newest first on ties, so a cold start still makes
/// sense), diversifies, and keeps the shelf only if it has enough scenes.
fn ranked_shelf(
    ctx: &Context,
    scorer: &Scorer,
    rows: impl Iterator<Item = usize>,
    n: usize,
    shelf: (&'static str, String),
    reasons: impl Fn(&SceneInfo) -> Vec<String>,
) -> Option<Shelf> {
    let snap = ctx.snap;
    let mut cands: Vec<Cand> = rows
        .map(|row| {
            let terms = scorer.terms(ctx, row);
            Cand {
                row,
                relevance: terms.iter().map(|t| t.1).sum(),
                terms,
            }
        })
        .collect();
    cands.sort_by(|a, b| {
        b.relevance
            .total_cmp(&a.relevance)
            .then(
                snap.scenes[b.row]
                    .created_at
                    .cmp(&snap.scenes[a.row].created_at),
            )
            .then(a.row.cmp(&b.row))
    });
    cands.truncate(n * 3);
    if cands.len() < ctx.params.shelf_min_items {
        return None;
    }
    let pool: Vec<(usize, f32)> = cands.iter().map(|c| (c.row, c.relevance)).collect();
    let items: Vec<Ranked> = mmr::select(snap, &pool, n, ctx.params.mmr_lambda)
        .into_iter()
        .map(|pick| {
            let c = &cands[pick.candidate];
            Ranked {
                scene_id: snap.scenes[c.row].id,
                score: c.relevance,
                reasons: reasons(&snap.scenes[c.row]),
                is_explore: false,
                breakdown: ctx.explain.then(|| ScoreBreakdown {
                    terms: c.terms.clone(),
                    relevance: c.relevance,
                    relevance_norm: pick.relevance_norm,
                    max_sim_to_picked: pick.max_sim_to_picked,
                    contributions: vec![],
                }),
            }
        })
        .collect();
    let (surface, title) = shelf;
    Some(Shelf {
        surface,
        title,
        seed_scene: None,
        items,
    })
}

/// Unplayed scenes added in the last `new_days`.
fn new_this_week(
    ctx: &Context,
    scorer: &Scorer,
    taken: &HashSet<SceneId>,
    n: usize,
) -> Option<Shelf> {
    let since = ctx.now - time::Duration::days(ctx.params.new_days);
    let rows = shelf_rows(ctx, taken, |s| is_unplayed(s) && s.created_at >= since);
    ranked_shelf(ctx, scorer, rows, n, ("new", "New this week".into()), |s| {
        vec![match (ctx.now - s.created_at).whole_days() {
            ..=0 => "Added today".to_string(),
            1 => "Added yesterday".to_string(),
            d => format!("Added {d} days ago"),
        }]
    })
}

/// Unplayed scenes with the performer behind the most liked scenes.
fn more_with(ctx: &Context, scorer: &Scorer, taken: &HashSet<SceneId>, n: usize) -> Option<Shelf> {
    let snap = ctx.snap;
    let mut affinity: std::collections::HashMap<&str, (f32, usize)> = Default::default();
    for &(row, w) in &scorer.taste.anchors {
        for name in &snap.scenes[row].performers {
            let e = affinity.entry(name.as_str()).or_default();
            e.0 += w;
            e.1 += 1;
        }
    }
    let mut ranked: Vec<(&str, f32, usize)> = affinity
        .into_iter()
        .filter(|&(_, (_, liked))| liked >= 2)
        .map(|(name, (w, liked))| (name, w, liked))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
    // The top few, in order: the first with enough unplayed scenes (and not marked
    // "less of") gets the shelf.
    ranked.into_iter().take(3).find_map(|(name, _, liked)| {
        if ctx.activity.less_of.has(FeatureKind::Performer, name) {
            return None;
        }
        let rows = shelf_rows(ctx, taken, |s| {
            is_unplayed(s) && s.performers.iter().any(|p| p == name)
        });
        ranked_shelf(
            ctx,
            scorer,
            rows,
            n,
            ("performer", format!("More with {name}")),
            |_| vec![format!("You liked {liked} of theirs")],
        )
    })
}

/// Short unplayed scenes, for when there isn't much time.
fn quick_ones(ctx: &Context, scorer: &Scorer, taken: &HashSet<SceneId>, n: usize) -> Option<Shelf> {
    let max = ctx.params.short_max_secs;
    let rows = shelf_rows(ctx, taken, |s| {
        is_unplayed(s) && s.duration.is_some_and(|d| (60.0..=max).contains(&d))
    });
    ranked_shelf(ctx, scorer, rows, n, ("short", "Quick ones".into()), |s| {
        let mins = (s.duration.unwrap_or(0.0) / 60.0).round() as u32;
        vec![format!("{} min", mins.max(1))]
    })
}

/// Rated highly but never watched to the end, best rated first.
fn rated_unfinished(
    ctx: &Context,
    scorer: &Scorer,
    taken: &HashSet<SceneId>,
    n: usize,
) -> Option<Shelf> {
    let p = ctx.params;
    let completion = |s: &SceneInfo| match s.duration {
        Some(d) if d > 0.0 => (s.play_duration / (d * s.play_count.max(1) as f32)).min(1.0),
        _ => 0.0,
    };
    let rows: Vec<usize> = shelf_rows(ctx, taken, |s| {
        s.rating100.is_some_and(|r| r >= p.rated_min) && completion(s) < p.rated_max_completion
    })
    .collect();
    let mut shelf = ranked_shelf(
        ctx,
        scorer,
        rows.into_iter(),
        n,
        ("rated", "Rated highly, never finished".into()),
        |s| {
            let r = s.rating100.unwrap_or(0);
            let stars = if r % 20 == 0 {
                format!("{}", r / 20)
            } else {
                format!("{:.1}", f32::from(r) / 20.0)
            };
            let mut out = vec![format!("Rated {stars}/5")];
            let c = completion(s);
            out.push(if c > 0.0 {
                format!("Stopped at {}%", (c * 100.0).round() as u32)
            } else {
                "Not started".into()
            });
            out
        },
    )?;
    // Best rated first; relevance breaks ties.
    let rating = |id: SceneId| ctx.snap.scene(id).and_then(|(_, s)| s.rating100);
    shelf
        .items
        .sort_by_key(|r| std::cmp::Reverse(rating(r.scene_id)));
    Some(shelf)
}

// ------------------------------------------------------------------ selection helpers

/// No history yet: alternate recently added and random scenes. Never empty.
fn cold_start(ctx: &Context, eligible: &[usize], n: usize) -> Vec<Ranked> {
    let snap = ctx.snap;
    let mut newest: Vec<usize> = eligible.to_vec();
    newest.sort_by(|&a, &b| {
        snap.scenes[b]
            .created_at
            .cmp(&snap.scenes[a].created_at)
            .then(a.cmp(&b))
    });
    let mut random: Vec<usize> = eligible.to_vec();
    random.shuffle(&mut StdRng::seed_from_u64(ctx.seed));
    let mut taken = HashSet::new();
    let (mut newest, mut random) = (newest.into_iter(), random.into_iter());
    let mut out = Vec::new();
    while out.len() < n {
        let want_explore = out.len() % 2 == 1;
        let next = |it: &mut std::vec::IntoIter<usize>| it.find(|r| !taken.contains(r));
        let pick = if want_explore {
            next(&mut random).map(|r| (r, true))
        } else {
            next(&mut newest).map(|r| (r, false))
        }
        .or_else(|| next(&mut newest).map(|r| (r, false)))
        .or_else(|| next(&mut random).map(|r| (r, true)));
        let Some((row, explore)) = pick else { break };
        taken.insert(row);
        out.push(Ranked {
            scene_id: snap.scenes[row].id,
            score: 0.0,
            reasons: vec![if explore {
                EXPLORE_REASON.into()
            } else {
                "Recently added".into()
            }],
            is_explore: explore,
            breakdown: ctx.explain.then(|| ScoreBreakdown {
                terms: vec![(if explore { "explore" } else { "recent" }, 0.0)],
                ..Default::default()
            }),
        });
    }
    out
}

/// Random eligible scenes, those never on screen first.
fn explore_picks(ctx: &Context, rest: &[usize], k: usize) -> Vec<Ranked> {
    let snap = ctx.snap;
    let mut rng = StdRng::seed_from_u64(ctx.seed ^ 0x5eed);
    let (mut unseen, mut seen): (Vec<usize>, Vec<usize>) = rest
        .iter()
        .partition(|&&r| !ctx.activity.seen.contains(&snap.scenes[r].id));
    unseen.shuffle(&mut rng);
    seen.shuffle(&mut rng);
    unseen
        .into_iter()
        .chain(seen)
        .take(k)
        .map(|row| Ranked {
            scene_id: snap.scenes[row].id,
            score: 0.0,
            reasons: vec![EXPLORE_REASON.into()],
            is_explore: true,
            breakdown: ctx.explain.then(|| ScoreBreakdown {
                terms: vec![("explore", 0.0)],
                ..Default::default()
            }),
        })
        .collect()
}

/// Spreads `explore` evenly through `main`, never first.
fn interleave(main: Vec<Ranked>, explore: Vec<Ranked>) -> Vec<Ranked> {
    let total = main.len() + explore.len();
    let k = explore.len();
    let slots: HashSet<usize> = (1..=k).map(|i| i * total / (k + 1)).collect();
    let (mut m, mut e) = (main.into_iter(), explore.into_iter());
    let mut out = Vec::with_capacity(total);
    for pos in 0..total {
        let next = if pos > 0 && slots.contains(&pos) {
            e.next().or_else(|| m.next())
        } else {
            m.next().or_else(|| e.next())
        };
        out.extend(next);
    }
    out
}

struct Cand {
    row: usize,
    relevance: f32,
    terms: Vec<(&'static str, f32)>,
}

fn term(terms: &[(&'static str, f32)], name: &str) -> f32 {
    terms.iter().find(|t| t.0 == name).map_or(0.0, |t| t.1)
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
fn feature_reasons(contributions: &[Contribution]) -> Vec<String> {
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

fn display_title(s: &SceneInfo) -> String {
    s.title.clone().unwrap_or_else(|| format!("scene {}", s.id))
}

fn clock(secs: f32) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn ago(now: OffsetDateTime, then: OffsetDateTime) -> String {
    let days = (now - then).whole_days();
    match days {
        ..=44 => format!("{} weeks ago", (days / 7).max(1)),
        45..=364 => format!("{} months ago", (days + 15) / 30),
        _ => match days / 365 {
            1 => "a year ago".into(),
            y => format!("{y} years ago"),
        },
    }
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use super::*;
    use crate::features::FeatureKind::{Performer as P, Studio as S, Tag as T};
    use crate::features::tests::snapshot;
    use crate::ranker::{Activity, Params};

    fn now() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::days(1000)
    }

    fn ctx<'a>(snap: &'a Snapshot, params: &'a Params, activity: &'a Activity) -> Context<'a> {
        Context {
            snap,
            params,
            activity,
            now: now(),
            seed: 1,
            explain: true,
            hide_vr: false,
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

    fn played(s: &mut Snapshot, id: i32, plays: i32, completion: f32, o: i32, days_ago: i64) {
        let r = s.row_of[&id];
        let sc = &mut s.scenes[r];
        sc.play_count = plays;
        sc.play_duration = sc.duration.unwrap_or(600.0) * completion * plays as f32;
        sc.o_counter = o;
        sc.last_played_at = Some(now() - time::Duration::days(days_ago));
    }

    fn ids(v: &[Ranked]) -> Vec<i32> {
        v.iter().map(|r| r.scene_id).collect()
    }

    #[test]
    fn related_ranks_by_shared_features() {
        let s = library();
        let (p, a) = (Params::default(), Activity::default());
        let got = ContentV1.related(&ctx(&s, &p, &a), 1, 10).unwrap();
        assert_eq!(
            ids(&got),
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
        let a = Activity::default();
        let got = ContentV1.related(&ctx(&s, &p, &a), 1, 10).unwrap();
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
        let s = library();
        let a = Activity {
            disliked: [2].into(),
            ..Default::default()
        };
        let got = ContentV1
            .related(&ctx(&s, &Params::default(), &a), 1, 10)
            .unwrap();
        assert!(got.iter().all(|r| r.scene_id != 2));
    }

    #[test]
    fn errors_are_explicit() {
        let s = library();
        let (p, a) = (Params::default(), Activity::default());
        assert!(matches!(
            ContentV1.related(&ctx(&s, &p, &a), 99, 5),
            Err(RankError::UnknownScene(99))
        ));
        assert!(matches!(
            ContentV1.related(&ctx(&s, &p, &a), 6, 5),
            Err(RankError::NoFeatures(6))
        ));
    }

    #[test]
    fn breakdown_terms_sum_to_score() {
        let mut s = library();
        played(&mut s, 4, 1, 1.0, 1, 3);
        let (p, a) = (Params::default(), Activity::default());
        for r in ContentV1.related(&ctx(&s, &p, &a), 1, 10).unwrap() {
            let b = r.breakdown.unwrap();
            let sum: f32 = b.terms.iter().map(|t| t.1).sum();
            assert!((sum - r.score).abs() < 1e-6);
            assert!(
                b.terms.iter().any(|t| t.0 == "profile_cos"),
                "history adds the profile term"
            );
        }
    }

    #[test]
    fn engagement_follows_the_formula() {
        let p = Params::default();
        let mut s = crate::features::tests::info(1);
        assert_eq!(engagement(&s, false, now(), &p), 0.0, "never touched");
        s.play_count = 2;
        s.play_duration = 600.0; // half of two plays of 600 s
        s.last_played_at = Some(now());
        assert!((engagement(&s, false, now(), &p) - 0.3).abs() < 1e-6);
        s.o_counter = 5;
        assert!(
            (engagement(&s, false, now(), &p) - 1.8).abs() < 1e-5,
            "o capped at 3"
        );
        s.last_played_at = Some(now() - time::Duration::days(90));
        assert!(
            (engagement(&s, false, now(), &p) - 0.9).abs() < 1e-4,
            "halves every 90 days"
        );
        let mut skip = crate::features::tests::info(2);
        skip.play_count = 1;
        skip.play_duration = 5.0;
        assert!(
            engagement(&skip, false, now(), &p) < 0.0,
            "abandoned at once"
        );
        let mut rated = crate::features::tests::info(3);
        rated.rating100 = Some(100);
        rated.duration = None;
        assert!(
            (engagement(&rated, false, now(), &p) - 1.0).abs() < 1e-6,
            "rated, unplayed, no file: no decay, no panic"
        );
        assert_eq!(engagement(&rated, true, now(), &p), -1.5);
    }

    /// Two separate tastes: scenes 1-4 share performer 1, scenes 11-14 share tag 9.
    fn two_tastes() -> Snapshot {
        let mut links = vec![];
        for id in 1..=4 {
            links.push((id, P, 1));
            links.push((id, T, id)); // filler so vectors differ
            links.push((id + 20, T, id));
        }
        for id in 11..=14 {
            links.push((id, T, 9));
            links.push((id, S, 2));
        }
        snapshot(30, &links, &[])
    }

    #[test]
    fn home_follows_both_tastes_and_skips_played() {
        let mut s = two_tastes();
        played(&mut s, 1, 2, 1.0, 1, 5);
        played(&mut s, 11, 1, 0.9, 0, 5);
        let (p, a) = (Params::default(), Activity::default());
        let got = ContentV1.home(&ctx(&s, &p, &a), 10);
        let main: Vec<i32> = got
            .iter()
            .filter(|r| !r.is_explore)
            .map(|r| r.scene_id)
            .collect();
        assert!(
            !main.contains(&1) && !main.contains(&11),
            "played scenes are not in For You"
        );
        assert!(
            main.iter().any(|id| (2..=4).contains(id)),
            "taste one: {main:?}"
        );
        assert!(
            main.iter().any(|id| (12..=14).contains(id)),
            "taste two survives via anchors: {main:?}"
        );
        assert!(
            got.iter()
                .filter(|r| r.is_explore)
                .all(|r| r.reasons == [EXPLORE_REASON])
        );
        assert_ne!(
            got.first().map(|r| r.is_explore),
            Some(true),
            "never opens with exploration"
        );
        let liked = got.iter().find(|r| r.scene_id == 2).unwrap();
        assert!(
            liked.reasons[0] == "Like s1" || liked.reasons[0] == "With performer1",
            "{:?}",
            liked.reasons
        );
    }

    #[test]
    fn home_reserves_about_fifteen_percent_for_exploration() {
        let mut s = two_tastes();
        played(&mut s, 1, 2, 1.0, 1, 5);
        let (p, a) = (Params::default(), Activity::default());
        let got = ContentV1.home(&ctx(&s, &p, &a), 20);
        let explore = got.iter().filter(|r| r.is_explore).count();
        assert!(explore >= 3, "{explore} of {}", got.len());
        let unique: HashSet<i32> = ids(&got).into_iter().collect();
        assert_eq!(unique.len(), got.len(), "no duplicates");
    }

    #[test]
    fn fatigue_and_dislikes_push_scenes_down_and_out() {
        let mut s = two_tastes();
        played(&mut s, 1, 2, 1.0, 1, 5);
        let p = Params::default()
            .with_overrides(&["explore_share=0".into()])
            .unwrap();
        let a = Activity::default();
        let top = ContentV1.home(&ctx(&s, &p, &a), 3)[0].scene_id;
        let tired = Activity {
            unclicked_views: [(top, 6)].into(),
            ..Default::default()
        };
        let after = ContentV1.home(&ctx(&s, &p, &tired), 3);
        assert_ne!(
            after[0].scene_id,
            top,
            "fatigued scene drops: {:?}",
            ids(&after)
        );
        let b = after
            .iter()
            .find(|r| r.scene_id == top)
            .and_then(|r| r.breakdown.as_ref());
        if let Some(b) = b {
            assert!(
                b.terms
                    .iter()
                    .any(|t| t.0 == "fatigue" && (t.1 + 0.3).abs() < 1e-6)
            );
        }
        let gone = Activity {
            disliked: [top].into(),
            ..Default::default()
        };
        assert!(
            ContentV1
                .home(&ctx(&s, &p, &gone), 30)
                .iter()
                .all(|r| r.scene_id != top)
        );
    }

    #[test]
    fn one_anchor_cannot_take_over_the_feed() {
        // Scene 1 is loved; scenes 2..=40 are identical clones of it. Scenes 41..=50
        // share a different taste, liked a little.
        let mut links = vec![];
        for id in 1..=40 {
            links.push((id, P, 1));
            links.push((id, S, 1));
        }
        for id in 41..=50 {
            links.push((id, T, 5));
        }
        // 100 scenes, so the clones' features (on 40%) are not dropped as too common.
        let mut s = snapshot(100, &links, &[]);
        played(&mut s, 1, 3, 1.0, 3, 1);
        played(&mut s, 41, 1, 0.5, 0, 1);
        let p = Params::default()
            .with_overrides(&["explore_share=0".into()])
            .unwrap();
        let a = Activity::default();
        let got = ContentV1.home(&ctx(&s, &p, &a), 20);
        let clones = got
            .iter()
            .filter(|r| !r.is_explore && (2..=40).contains(&r.scene_id))
            .count();
        assert_eq!(
            clones,
            2,
            "ranked picks per anchor are capped at max(2, 5% of 20): {:?}",
            ids(&got)
        );
        assert!(got.iter().any(|r| (42..=50).contains(&r.scene_id)));
    }

    #[test]
    fn cold_start_is_never_empty() {
        let s = two_tastes();
        let (p, a) = (Params::default(), Activity::default());
        let got = ContentV1.home(&ctx(&s, &p, &a), 6);
        assert_eq!(got.len(), 6);
        assert_eq!(got[0].reasons, ["Recently added"]);
        assert!(got[1].is_explore);
        let again = ContentV1.home(&ctx(&s, &p, &a), 6);
        assert_eq!(ids(&again), ids(&got), "same seed, same list");
    }

    #[test]
    fn vr_scenes_are_left_out_when_asked_except_next_to_vr() {
        let mut s = two_tastes();
        played(&mut s, 1, 1, 1.0, 1, 2);
        played(&mut s, 11, 3, 1.0, 2, 120);
        let r = s.row_of[&13];
        s.scenes[r].resume_time = 300.0;
        s.scenes[r].last_played_at = Some(now() - time::Duration::days(1));
        // Every scene but the seed of "because" and the 11 it rhymes with is VR: 2..=10, 12.., 13.
        let vr: Vec<i32> = s
            .scenes
            .iter()
            .map(|x| x.id)
            .filter(|&id| id % 2 == 0 || id == 13)
            .collect();
        for &id in &vr {
            let r = s.row_of[&id];
            s.scenes[r].vr = true;
        }
        let (p, a) = (Params::default(), Activity::default());
        let shown = ContentV1.home(&ctx(&s, &p, &a), 30);
        assert!(
            ids(&shown).iter().any(|id| vr.contains(id)),
            "shown by default"
        );

        let hide = Context {
            hide_vr: true,
            ..ctx(&s, &p, &a)
        };
        let feed = ids(&ContentV1.home(&hide, 30));
        assert!(
            !feed.is_empty() && feed.iter().all(|id| !vr.contains(id)),
            "{feed:?}"
        );
        for shelf in ContentV1.shelves(&hide, 10) {
            let got = ids(&shelf.items);
            assert!(
                got.iter().all(|id| !vr.contains(id)),
                "{}: {got:?}",
                shelf.surface
            );
            assert_ne!(shelf.surface, "continue", "the only resumable scene is VR");
        }
        let related = ids(&ContentV1.related(&hide, 1, 20).unwrap());
        assert!(related.iter().all(|id| !vr.contains(id)), "{related:?}");
        // Up next from a VR scene: VR is the point.
        let from_vr = ids(&ContentV1.related(&hide, 2, 20).unwrap());
        assert!(from_vr.iter().any(|id| vr.contains(id)), "{from_vr:?}");
    }

    #[test]
    fn shelves_follow_their_rules() {
        let mut s = two_tastes();
        played(&mut s, 1, 1, 1.0, 1, 2); // most recent enjoyed: drives "because"
        played(&mut s, 11, 3, 1.0, 2, 120); // loved long ago: watch again
        played(&mut s, 12, 1, 0.5, 0, 10); // too recent for watch again
        let r = s.row_of[&13];
        s.scenes[r].resume_time = 300.0; // half of 600 s
        s.scenes[r].last_played_at = Some(now() - time::Duration::days(1));
        let r = s.row_of[&14];
        s.scenes[r].resume_time = 590.0; // 98%: finished, not "continue"
        let (p, a) = (Params::default(), Activity::default());
        let shelves = ContentV1.shelves(&ctx(&s, &p, &a), 10);
        let by = |name: &str| shelves.iter().find(|s| s.surface == name).unwrap();
        assert_eq!(ids(&by("continue").items), vec![13]);
        assert_eq!(by("continue").items[0].reasons, ["Resume from 5:00"]);
        let because = by("because");
        assert_eq!(because.seed_scene, Some(1));
        assert_eq!(because.title, "Because you watched s1");
        let b = ids(&because.items);
        assert!(b.iter().any(|id| (2..=4).contains(id)), "{b:?}");
        assert!(
            b.iter().all(|id| ![1, 11, 12, 13].contains(id)),
            "unplayed only: {b:?}"
        );
        let again = ids(&by("again").items);
        assert!(
            again.contains(&11) && !again.contains(&12) && !again.contains(&1),
            "{again:?}"
        );
        let eleven = by("again").items.iter().find(|r| r.scene_id == 11).unwrap();
        assert_eq!(
            eleven.reasons,
            ["Watched 3 times", "Last played 4 months ago"]
        );
    }

    #[test]
    fn empty_shelves_are_left_out() {
        let s = two_tastes();
        // The fixture's 10-minute scenes would all be "Quick ones".
        let p = Params {
            short_max_secs: 0.0,
            ..Params::default()
        };
        let a = Activity::default();
        assert!(ContentV1.shelves(&ctx(&s, &p, &a), 10).is_empty());
    }

    #[test]
    fn less_of_pushes_down_everywhere_and_is_never_explored() {
        let s = library();
        let p = Params::default();
        let a = Activity::default();
        let before = ContentV1.related(&ctx(&s, &p, &a), 1, 10).unwrap();
        assert_eq!(before[0].scene_id, 2, "{:?}", ids(&before));

        let less = Activity {
            less_of: [(P, "performer1".to_string())].into_iter().collect(),
            ..Default::default()
        };
        let after = ContentV1.related(&ctx(&s, &p, &less), 1, 10).unwrap();
        assert_ne!(after[0].scene_id, 2, "{:?}", ids(&after));
        let two = after
            .iter()
            .find(|r| r.scene_id == 2)
            .expect("pushed down, not hidden");
        let terms = &two.breakdown.as_ref().unwrap().terms;
        assert!(
            terms
                .iter()
                .any(|t| t.0 == "less_of" && (t.1 + 0.5).abs() < 1e-6)
        );

        // No history: the cold start (newest and random) leaves marked scenes out.
        let home = ContentV1.home(&ctx(&s, &p, &less), 10);
        assert!(home.iter().all(|r| r.scene_id != 2 && r.scene_id != 1));
    }

    #[test]
    fn scenes_watched_together_are_related_even_with_nothing_in_common() {
        let mut s = library();
        let p = Params::default();
        // 1 then 5, in two sessions a day apart. 5 shares no feature with 1.
        let day = |d: i64, h: i64| now() - time::Duration::days(d) + time::Duration::hours(h);
        for (id, t) in [
            (1, day(3, 0)),
            (5, day(3, 1)),
            (1, day(2, 0)),
            (5, day(2, 1)),
        ] {
            let r = s.row_of[&id];
            s.scenes[r].plays.push(t);
        }
        for sc in &mut s.scenes {
            sc.plays.sort();
        }
        s.cowatch = crate::cowatch::build(&s.scenes, &p, None);
        let a = Activity::default();
        let got = ContentV1.related(&ctx(&s, &p, &a), 1, 10).unwrap();
        let five = got
            .iter()
            .find(|r| r.scene_id == 5)
            .expect("co-watched scene offered");
        assert_eq!(five.reasons[0], "Often watched together");
    }

    /// Performer 1 on scenes 1..=6, tag 9 on 11..=14; all 10 minutes long.
    fn shelf_library() -> Snapshot {
        let mut links = vec![];
        for id in 1..=6 {
            links.push((id, P, 1));
            links.push((id, T, id));
            links.push((id + 20, T, id));
        }
        for id in 11..=14 {
            links.push((id, T, 9));
        }
        snapshot(30, &links, &[])
    }

    #[test]
    fn new_shelves_follow_their_rules() {
        let mut s = shelf_library();
        played(&mut s, 1, 1, 1.0, 1, 40);
        played(&mut s, 2, 1, 1.0, 1, 40);
        for id in [11, 12, 13] {
            let r = s.row_of[&id];
            s.scenes[r].created_at = now() - time::Duration::days(2);
        }
        for (id, secs) in [(21, 300.0), (22, 420.0), (23, 1800.0), (24, 30.0)] {
            let r = s.row_of[&id];
            s.scenes[r].duration = Some(secs);
        }
        for (id, rating) in [(25, 90), (26, 80), (27, 60)] {
            let r = s.row_of[&id];
            s.scenes[r].rating100 = Some(rating);
        }
        let p = Params::default();
        let a = Activity::default();
        let shelves = ContentV1.shelves(&ctx(&s, &p, &a), 10);
        let by = |name: &str| shelves.iter().find(|s| s.surface == name);

        let new = by("new").expect("new this week");
        let mut got = ids(&new.items);
        got.sort();
        assert_eq!(got, [11, 12, 13]);
        assert_eq!(new.items[0].reasons, ["Added 2 days ago"]);

        let more = by("performer").expect("more with the liked performer");
        assert_eq!(more.title, "More with performer1");
        let mut got = ids(&more.items);
        got.sort();
        assert_eq!(got, [3, 4, 5, 6], "unplayed scenes with them only");
        assert_eq!(more.items[0].reasons, ["You liked 2 of theirs"]);

        let quick = by("short").expect("quick ones");
        let got = ids(&quick.items);
        assert!(got.contains(&21) && got.contains(&22), "{got:?}");
        assert!(
            !got.contains(&23) && !got.contains(&24),
            "too long, or a clip"
        );
        assert!(
            got.iter().all(|id| ![11, 12, 13, 3, 4, 5, 6].contains(id)),
            "no repeats"
        );

        let rated = by("rated");
        assert!(
            rated.is_none(),
            "two highly rated scenes is too few for a shelf"
        );
        let p3 = Params {
            shelf_min_items: 2,
            ..Params::default()
        };
        let shelves = ContentV1.shelves(&ctx(&s, &p3, &a), 10);
        let rated = shelves.iter().find(|s| s.surface == "rated").unwrap();
        assert_eq!(
            ids(&rated.items),
            [25, 26],
            "best rated first; 60 isn't enough"
        );
        assert_eq!(rated.items[0].reasons, ["Rated 4.5/5", "Not started"]);

        let order: Vec<&str> = shelves.iter().map(|s| s.surface).collect();
        let pos = |n: &str| order.iter().position(|s| *s == n).unwrap();
        assert!(pos("new") < pos("performer") && pos("performer") < pos("short"));
    }

    #[test]
    fn more_with_skips_a_performer_marked_less_of() {
        let mut s = shelf_library();
        played(&mut s, 1, 1, 1.0, 1, 40);
        played(&mut s, 2, 1, 1.0, 1, 40);
        let p = Params::default();
        let a = Activity {
            less_of: [(P, "performer1".to_string())].into_iter().collect(),
            ..Default::default()
        };
        let shelves = ContentV1.shelves(&ctx(&s, &p, &a), 10);
        assert!(shelves.iter().all(|s| s.surface != "performer"));
    }

    #[test]
    fn interleave_spreads_and_keeps_everything() {
        let mk = |id, e| Ranked {
            scene_id: id,
            score: 0.0,
            reasons: vec![],
            is_explore: e,
            breakdown: None,
        };
        let out = interleave(
            (1..=8).map(|i| mk(i, false)).collect(),
            (90..92).map(|i| mk(i, true)).collect(),
        );
        assert_eq!(out.len(), 10);
        let pos: Vec<usize> = out
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_explore)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(pos, vec![3, 6]);
    }

    #[test]
    fn human_times() {
        assert_eq!(clock(65.0), "1:05");
        assert_eq!(clock(3725.0), "1:02:05");
        assert_eq!(ago(now(), now() - time::Duration::days(40)), "5 weeks ago");
        assert_eq!(
            ago(now(), now() - time::Duration::days(120)),
            "4 months ago"
        );
        assert_eq!(ago(now(), now() - time::Duration::days(800)), "2 years ago");
    }
}
