//! Ranking (DESIGN.md section 7). Nothing outside this module knows how ranking works.

pub mod content_v1;
pub mod mmr;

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

/// Everything a ranker may read. Ranking never reads the clock or a global RNG.
// `now` and `seed` are read by home ranking (decay, fatigue, exploration) from M4.
#[allow(dead_code)]
pub struct Context<'a> {
    pub snap: &'a Snapshot,
    pub params: &'a Params,
    pub now: OffsetDateTime,
    pub seed: u64,
    pub explain: bool,
}

pub trait Ranker: Send + Sync {
    fn version(&self) -> &'static str;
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
