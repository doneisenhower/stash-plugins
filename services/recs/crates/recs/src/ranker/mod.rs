//! Ranking (DESIGN.md section 7). Nothing outside this module knows how ranking works.

pub mod content_v1;
pub mod mmr;

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::features::{FeatureKind, Snapshot};

pub type SceneId = i32;

#[derive(Debug, Clone, Serialize)]
pub struct Ranked {
    pub scene_id: SceneId,
    pub score: f32,
    pub reasons: Vec<String>,
    pub is_explore: bool,
    /// Filled when `Context::explain` is set. Produced while scoring, never recomputed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<ScoreBreakdown>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScoreBreakdown {
    /// Each term of the score, by name, as it entered the sum (penalties negative).
    pub terms: Vec<(&'static str, f32)>,
    /// The sum of the terms, before diversification.
    pub relevance: f32,
    /// Relevance scaled to 0–1 within the candidate pool, as MMR saw it.
    pub relevance_norm: f32,
    /// MMR's similarity penalty when this item was picked: max cosine to earlier picks.
    pub max_sim_to_picked: f32,
    /// Shared features that drove the score, largest first.
    pub contributions: Vec<Contribution>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Contribution {
    pub kind: FeatureKind,
    pub name: String,
    pub value: f32,
}

#[derive(Debug, thiserror::Error)]
pub enum RankError {
    #[error("scene {0} is not in the mirror")]
    UnknownScene(SceneId),
    #[error("scene {0} has no tags, performers or studio, so nothing is similar to it")]
    NoFeatures(SceneId),
}

/// What recs itself has recorded, loaded per request rather than baked into the
/// snapshot, so a dislike counts on the next request instead of after a rebuild.
#[derive(Debug, Clone, Default)]
pub struct Activity {
    pub disliked: HashSet<SceneId>,
    /// Times each scene was seen without a click within the fatigue window.
    pub unclicked_views: HashMap<SceneId, u32>,
    /// Scenes that have ever been on screen.
    pub seen: HashSet<SceneId>,
}

/// Everything a ranker may read. Ranking never reads the clock or a global RNG.
pub struct Context<'a> {
    pub snap: &'a Snapshot,
    pub params: &'a Params,
    pub activity: &'a Activity,
    pub now: OffsetDateTime,
    pub seed: u64,
    pub explain: bool,
    /// Leave VR scenes out: the browser isn't a headset.
    pub hide_vr: bool,
}

impl Context<'_> {
    /// Whether a scene can be offered at all: it has a file, and isn't VR when VR is hidden.
    pub fn shows(&self, s: &crate::features::SceneInfo) -> bool {
        s.has_file() && !(self.hide_vr && s.vr)
    }
}

/// A row on the For You page, ranked in one go like any queue.
#[derive(Debug, Clone, Serialize)]
pub struct Shelf {
    /// `continue`, `because` or `again`.
    pub surface: &'static str,
    pub title: String,
    pub seed_scene: Option<SceneId>,
    pub items: Vec<Ranked>,
}

pub trait Ranker: Send + Sync {
    fn version(&self) -> &'static str;
    /// The For You feed. Never empty while the library has a playable scene.
    fn home(&self, ctx: &Context, n: usize) -> Vec<Ranked>;
    /// The shelves above the feed, in display order. Empty shelves are left out.
    fn shelves(&self, ctx: &Context, n: usize) -> Vec<Shelf>;
    fn related(&self, ctx: &Context, seed: SceneId, n: usize) -> Result<Vec<Ranked>, RankError>;
}

/// Every ranking constant, in one place. All are [default] in DESIGN.md and can be
/// overridden per call (`--set key=value`, `?set=key=value`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Params {
    // Item vectors. Changing these needs a snapshot rebuild.
    pub weight_tags: f32,
    pub weight_performers: f32,
    pub weight_studio: f32,
    /// Drop features on more than this share of scenes.
    pub max_df_share: f64,
    /// Drop features on fewer scenes than this.
    pub min_df: u32,

    // Related.
    pub related_seed_weight: f32,
    pub related_profile_weight: f32,
    /// Subtracted from already-played scenes in Related.
    pub related_played_penalty: f32,

    // Engagement weight per scene (DESIGN.md section 7).
    pub eng_completion: f32,
    pub eng_per_o: f32,
    pub eng_o_cap: i32,
    /// A rating of `eng_rating_mid` adds nothing; each `eng_rating_scale` above adds 1.
    pub eng_rating_mid: f32,
    pub eng_rating_scale: f32,
    /// Subtracted from a scene played but abandoned almost at once, with no o or rating.
    pub eng_skip_penalty: f32,
    pub eng_skip_completion: f32,
    pub eng_half_life_days: f32,
    pub eng_disliked: f32,

    // Home.
    pub home_profile_weight: f32,
    pub home_anchor_weight: f32,
    /// Liked scenes compared one by one, so separate tastes don't blur together.
    pub home_anchors: usize,
    /// At most this share of the feed may be explained by any one anchor, so a big
    /// series of near-identical scenes can't take over.
    pub home_anchor_share: f32,
    pub fatigue_per_view: f32,
    pub fatigue_max_views: u32,
    pub fatigue_days: i64,
    /// Share of feed positions given to exploration.
    pub explore_share: f32,

    // Shelves.
    pub continue_min_resume_secs: f32,
    pub continue_min_share: f32,
    pub continue_max_share: f32,
    /// Watch again only offers scenes last played longer ago than this.
    pub again_min_days: i64,

    // Selection.
    /// Candidates kept for MMR.
    pub mmr_pool: usize,
    /// Weight of relevance against diversity in MMR.
    pub mmr_lambda: f32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            weight_tags: 1.0,
            weight_performers: 1.0,
            weight_studio: 0.5,
            max_df_share: 0.5,
            min_df: 2,
            related_seed_weight: 0.8,
            related_profile_weight: 0.2,
            related_played_penalty: 0.05,
            eng_completion: 0.6,
            eng_per_o: 0.5,
            eng_o_cap: 3,
            eng_rating_mid: 60.0,
            eng_rating_scale: 40.0,
            eng_skip_penalty: 0.3,
            eng_skip_completion: 0.05,
            eng_half_life_days: 90.0,
            eng_disliked: -1.5,
            home_profile_weight: 0.5,
            home_anchor_weight: 0.5,
            home_anchors: 200,
            home_anchor_share: 0.05,
            fatigue_per_view: 0.05,
            fatigue_max_views: 6,
            fatigue_days: 30,
            explore_share: 0.15,
            continue_min_resume_secs: 30.0,
            continue_min_share: 0.05,
            continue_max_share: 0.9,
            again_min_days: 30,
            mmr_pool: 500,
            mmr_lambda: 0.75,
        }
    }
}

impl Params {
    /// Applies `key=value` overrides. Values parse as JSON, so numbers stay numbers.
    pub fn with_overrides(&self, overrides: &[String]) -> anyhow::Result<Params> {
        if overrides.is_empty() {
            return Ok(self.clone());
        }
        let mut v = serde_json::to_value(self)?;
        for o in overrides {
            let (k, val) = o
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("override {o:?} is not key=value"))?;
            if v.get(k).is_none() {
                anyhow::bail!("unknown parameter {k:?}");
            }
            v[k] =
                serde_json::from_str(val).unwrap_or_else(|_| serde_json::Value::String(val.into()));
        }
        Ok(serde_json::from_value(v)?)
    }

    /// True if `other` differs in anything that changes item vectors.
    pub fn features_differ(&self, other: &Params) -> bool {
        (
            self.weight_tags,
            self.weight_performers,
            self.weight_studio,
            self.max_df_share,
            self.min_df,
        ) != (
            other.weight_tags,
            other.weight_performers,
            other.weight_studio,
            other.max_df_share,
            other.min_df,
        )
    }
}

/// The ranker in use. Bump its version whenever ranking behaviour changes.
pub fn current() -> content_v1::ContentV1 {
    content_v1::ContentV1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_parse_and_reject_unknown_keys() {
        let p = Params::default()
            .with_overrides(&["mmr_lambda=0.5".into(), "min_df=3".into()])
            .unwrap();
        assert_eq!(p.mmr_lambda, 0.5);
        assert_eq!(p.min_df, 3);
        let ranking_only = Params::default()
            .with_overrides(&["mmr_lambda=0.1".into()])
            .unwrap();
        assert!(!Params::default().features_differ(&ranking_only));
        assert!(Params::default().features_differ(&p));
        assert!(
            Params::default()
                .with_overrides(&["nope=1".into()])
                .is_err()
        );
        assert!(
            Params::default()
                .with_overrides(&["mmr_lambda".into()])
                .is_err()
        );
    }
}
