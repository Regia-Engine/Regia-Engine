// SPDX-License-Identifier: MPL-2.0
//! Saved material-quality scheme: which quality level is selected, and which render tier each
//! level compiles (ADR-10496 (5), ADR-15812).
//!
//! The default is two branches. High and medium compile `DesktopHigh`. Low and lowest compile
//! `MobileLow`. A scene file stores the scheme in its `resources` map under
//! [`MATERIAL_QUALITY_SCHEME_TYPE_PATH`]. Replacing the scheme validates the next document
//! first, so a refusal leaves the previous scheme in place.

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_render::{GraphRecord, MaterialQualityLevel, RenderGraphNode};
use serde::{Deserialize, Serialize};

use crate::compile::{compile_unvalidated_with_tier, tier_overrides};
use crate::format::{MaterialGraph, valid_switch_tier};

/// Document version of [`MaterialQualityScheme`]. A newer version is refused.
pub const SCHEME_FORMAT_VERSION: u32 = 1;

/// Type path of [`MaterialQualityScheme`] in a scene file's `resources` map.
pub const MATERIAL_QUALITY_SCHEME_TYPE_PATH: &str = "regia_matgraph::quality::MaterialQualityScheme";

/// Quality level names, best first: `high`, `medium`, `low`, `lowest`.
pub const QUALITY_LEVEL_NAMES: [&str; 4] = ["high", "medium", "low", "lowest"];

/// Render tier the default scheme uses for high and medium.
pub const HIGH_BRANCH_TIER: &str = "DesktopHigh";

/// Render tier the default scheme uses for low and lowest.
pub const LOW_BRANCH_TIER: &str = "MobileLow";

/// One quality level's compile preview: the level, the tier it selects, and that tier's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityLevelPreview {
    /// `high`, `medium`, `low`, or `lowest`.
    pub level: String,
    /// Render tier ([`crate::format::SWITCH_TIER_NAMES`]) this level compiles.
    pub tier: String,
    /// Pipeline key of `tier` with no instance overrides.
    pub key: u64,
}

/// A saved quality scheme could not be read or applied.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum QualitySchemeError {
    /// The document is not the scheme's RON.
    #[error("material quality scheme: {0}")]
    Ron(String),
    /// `format_version` is newer than [`SCHEME_FORMAT_VERSION`].
    #[error("material quality scheme v{found} is newer than this engine (v{SCHEME_FORMAT_VERSION})")]
    NewerVersion {
        /// Version in the document.
        found: u32,
    },
    /// Not one of [`QUALITY_LEVEL_NAMES`].
    #[error("unknown quality level `{0}`")]
    UnknownLevel(String),
    /// Not one of [`crate::format::SWITCH_TIER_NAMES`].
    #[error("unknown render tier `{0}`")]
    UnknownTier(String),
    /// A preview compile failed.
    #[error("material quality scheme preview: {0}")]
    Compile(String),
}

/// Which quality level is selected, and which render tier each level compiles.
///
/// High and medium default to [`HIGH_BRANCH_TIER`]. Low and lowest default to
/// [`LOW_BRANCH_TIER`].
#[derive(Resource, Clone, Debug, PartialEq, Eq, Reflect, Serialize, Deserialize)]
#[reflect(Resource, Default)]
pub struct MaterialQualityScheme {
    /// [`SCHEME_FORMAT_VERSION`]. A newer document is refused.
    pub format_version: u32,
    /// Selected level: `high`, `medium`, `low`, or `lowest`.
    pub selected: String,
    /// Render tier for `high`.
    pub high: String,
    /// Render tier for `medium`.
    pub medium: String,
    /// Render tier for `low`.
    pub low: String,
    /// Render tier for `lowest`.
    pub lowest: String,
}

impl Default for MaterialQualityScheme {
    fn default() -> Self {
        Self {
            format_version: SCHEME_FORMAT_VERSION,
            selected: "high".to_string(),
            high: HIGH_BRANCH_TIER.to_string(),
            medium: HIGH_BRANCH_TIER.to_string(),
            low: LOW_BRANCH_TIER.to_string(),
            lowest: LOW_BRANCH_TIER.to_string(),
        }
    }
}

/// Fields a caller may change. `None` keeps the current value. The previous scheme stays when
/// the result is invalid.
pub struct SchemeEdit<'a> {
    /// Replacement selected level.
    pub selected: Option<&'a str>,
    /// Replacement tier for `high`.
    pub high: Option<&'a str>,
    /// Replacement tier for `medium`.
    pub medium: Option<&'a str>,
    /// Replacement tier for `low`.
    pub low: Option<&'a str>,
    /// Replacement tier for `lowest`.
    pub lowest: Option<&'a str>,
}

impl MaterialQualityScheme {
    /// Canonical RON of this scheme.
    ///
    /// # Errors
    ///
    /// RON could not encode the scheme.
    pub fn to_ron(&self) -> Result<String, QualitySchemeError> {
        ron::ser::to_string(self).map_err(|err| QualitySchemeError::Ron(err.to_string()))
    }

    /// Reads a scheme document.
    ///
    /// # Errors
    ///
    /// [`QualitySchemeError`] when the text is not a scheme, the version is newer, or a level
    /// or tier name is unknown.
    pub fn from_ron(text: &str) -> Result<Self, QualitySchemeError> {
        let scheme: Self = ron::from_str(text).map_err(|err| QualitySchemeError::Ron(err.to_string()))?;
        scheme.validate()?;
        Ok(scheme)
    }

    /// Replaces `self` with `text` only after `text` validates.
    ///
    /// # Errors
    ///
    /// [`QualitySchemeError`]. `self` is unchanged.
    pub fn replace_from_ron(&mut self, text: &str) -> Result<(), QualitySchemeError> {
        let next = Self::from_ron(text)?;
        *self = next;
        Ok(())
    }

    /// Applies `edit` only when the result validates.
    ///
    /// # Errors
    ///
    /// [`QualitySchemeError`]. `self` is unchanged.
    pub fn apply_edit(&mut self, edit: SchemeEdit<'_>) -> Result<(), QualitySchemeError> {
        let mut next = self.clone();
        if let Some(selected) = edit.selected {
            next.selected = selected.to_string();
        }
        if let Some(high) = edit.high {
            next.high = high.to_string();
        }
        if let Some(medium) = edit.medium {
            next.medium = medium.to_string();
        }
        if let Some(low) = edit.low {
            next.low = low.to_string();
        }
        if let Some(lowest) = edit.lowest {
            next.lowest = lowest.to_string();
        }
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Refuses a newer document, an unknown selected level, or an unknown tier.
    ///
    /// # Errors
    ///
    /// [`QualitySchemeError`].
    pub fn validate(&self) -> Result<(), QualitySchemeError> {
        if self.format_version > SCHEME_FORMAT_VERSION {
            return Err(QualitySchemeError::NewerVersion {
                found: self.format_version,
            });
        }
        if !is_quality_level(&self.selected) {
            return Err(QualitySchemeError::UnknownLevel(self.selected.clone()));
        }
        for tier in [&self.high, &self.medium, &self.low, &self.lowest] {
            if !valid_switch_tier(tier) {
                return Err(QualitySchemeError::UnknownTier(tier.clone()));
            }
        }
        Ok(())
    }

    /// The render tier `level` compiles.
    ///
    /// # Errors
    ///
    /// [`QualitySchemeError::UnknownLevel`].
    pub fn tier_for_level(&self, level: &str) -> Result<&str, QualitySchemeError> {
        match level {
            "high" => Ok(self.high.as_str()),
            "medium" => Ok(self.medium.as_str()),
            "low" => Ok(self.low.as_str()),
            "lowest" => Ok(self.lowest.as_str()),
            _ => Err(QualitySchemeError::UnknownLevel(level.to_string())),
        }
    }

    /// The tier and pipeline key of each quality level, with no instance overrides.
    ///
    /// # Errors
    ///
    /// [`QualitySchemeError`] when this scheme is invalid or a tier does not compile.
    pub fn preview_level_keys(
        &self,
        graph: &MaterialGraph,
    ) -> Result<Vec<QualityLevelPreview>, QualitySchemeError> {
        self.validate()?;
        let empty = BTreeMap::new();
        let mut out = Vec::with_capacity(QUALITY_LEVEL_NAMES.len());
        for level in QUALITY_LEVEL_NAMES {
            let tier = self.tier_for_level(level)?.to_string();
            let compiled = compile_unvalidated_with_tier(graph, &empty, Some(tier.as_str()))
                .map_err(|err| QualitySchemeError::Compile(err.to_string()))?;
            out.push(QualityLevelPreview {
                level: level.to_string(),
                tier,
                key: compiled.key,
            });
        }
        Ok(out)
    }

    /// Switch overrides for `level` (instance `switches` win, then the level's tier).
    ///
    /// # Errors
    ///
    /// [`QualitySchemeError`] or the compiler's unknown-tier error, mapped to
    /// [`QualitySchemeError::Compile`].
    pub fn switches_for_level(
        &self,
        graph: &MaterialGraph,
        switches: &BTreeMap<String, bool>,
        level: &str,
    ) -> Result<BTreeMap<String, bool>, QualitySchemeError> {
        let tier = self.tier_for_level(level)?;
        tier_overrides(graph, switches, Some(tier))
            .map_err(|err| QualitySchemeError::Compile(err.to_string()))
    }
}

/// Whether `name` is one of [`QUALITY_LEVEL_NAMES`] (exact, lowercase).
#[must_use]
pub fn is_quality_level(name: &str) -> bool {
    QUALITY_LEVEL_NAMES.contains(&name)
}

/// Inserts the default scheme when the world has none, and registers the scene-file hook when
/// [`regia_scene::spawn::SceneResourceHooks`] is already on the world.
pub fn register_material_quality_scheme(world: &mut World) {
    world.init_resource::<MaterialQualityScheme>();
    if let Some(mut hooks) = world.get_resource_mut::<regia_scene::spawn::SceneResourceHooks>() {
        hooks.register::<MaterialQualityScheme>();
    }
}

/// Reads `ron` and inserts it only when it validates. A refusal leaves the world's scheme
/// (or its absence) as it was.
///
/// # Errors
///
/// [`QualitySchemeError`].
pub fn apply_saved_scheme(world: &mut World, ron: &str) -> Result<(), QualitySchemeError> {
    let next = MaterialQualityScheme::from_ron(ron)?;
    world.insert_resource(next);
    Ok(())
}

/// A render-graph node that runs `high` for [`MaterialQualityLevel::High`] and
/// [`MaterialQualityLevel::Medium`], and `low` for [`MaterialQualityLevel::Low`] and
/// [`MaterialQualityLevel::Lowest`].
///
/// `pipelines` is `quality-branch-high` or `quality-branch-low`, so a caller can see which
/// branch was built without recording the node.
#[must_use]
pub fn quality_level_branch_node(
    level: MaterialQualityLevel,
    high: GraphRecord,
    low: GraphRecord,
) -> RenderGraphNode {
    let high_branch = matches!(level, MaterialQualityLevel::High | MaterialQualityLevel::Medium);
    RenderGraphNode {
        id: "material-quality-branch".to_string(),
        inputs: Vec::new(),
        outputs: Vec::new(),
        slot: None,
        pipelines: vec![if high_branch {
            "quality-branch-high"
        } else {
            "quality-branch-low"
        }],
        record: if high_branch { high } else { low },
    }
}

#[cfg(test)]
mod tests {
    use regia_render::{GraphRecord, MaterialQualityLevel};
    use regia_scene::format::SceneFile;

    use super::*;

    #[test]
    fn kib_material_quality_permutations_scheme_refuses_without_replacing() {
        let mut scheme = MaterialQualityScheme {
            selected: "low".to_string(),
            ..Default::default()
        };
        let before = scheme.clone();
        let err = scheme
            .replace_from_ron(
                r#"(format_version: 1, selected: "nope", high: "DesktopHigh", medium: "DesktopHigh", low: "MobileLow", lowest: "MobileLow")"#,
            )
            .expect_err("unknown level");
        assert!(matches!(err, QualitySchemeError::UnknownLevel(_)), "{err}");
        assert_eq!(scheme, before, "a refused document does not replace the scheme");
        let err = scheme
            .replace_from_ron(
                r#"(format_version: 1, selected: "high", high: "Potato", medium: "DesktopHigh", low: "MobileLow", lowest: "MobileLow")"#,
            )
            .expect_err("unknown tier");
        assert!(matches!(err, QualitySchemeError::UnknownTier(_)), "{err}");
        assert_eq!(scheme, before);
        let err = scheme
            .replace_from_ron(
                r#"(format_version: 9, selected: "high", high: "DesktopHigh", medium: "DesktopHigh", low: "MobileLow", lowest: "MobileLow")"#,
            )
            .expect_err("newer");
        assert!(
            matches!(err, QualitySchemeError::NewerVersion { found: 9 }),
            "{err}"
        );
        assert_eq!(scheme, before);

        let saved = MaterialQualityScheme::default().to_ron().expect("ron");
        scheme.replace_from_ron(&saved).expect("restore");
        assert_eq!(scheme.selected, "high");
        assert_eq!(scheme.tier_for_level("high").expect("high"), HIGH_BRANCH_TIER);
        assert_eq!(scheme.tier_for_level("medium").expect("medium"), HIGH_BRANCH_TIER);
        assert_eq!(scheme.tier_for_level("low").expect("low"), LOW_BRANCH_TIER);
        assert_eq!(scheme.tier_for_level("lowest").expect("lowest"), LOW_BRANCH_TIER);
    }

    #[test]
    fn kib_material_quality_permutations_scene_round_trip() {
        let custom = MaterialQualityScheme {
            format_version: SCHEME_FORMAT_VERSION,
            selected: "low".to_string(),
            high: "DesktopUltra".to_string(),
            medium: "DesktopUltra".to_string(),
            low: "MobileLow".to_string(),
            lowest: "MobileHigh".to_string(),
        };
        let body = custom.to_ron().expect("ron");
        let scene_text = format!(
            "(format_version: 16, entities: [], resources: {{ \"{MATERIAL_QUALITY_SCHEME_TYPE_PATH}\": {body} }})"
        );
        let file = SceneFile::from_ron_str(&scene_text).expect("scene");
        let raw = file
            .resources
            .get(MATERIAL_QUALITY_SCHEME_TYPE_PATH)
            .expect("scheme resource");
        let mut world = World::new();
        world.insert_resource(MaterialQualityScheme::default());
        let err = apply_saved_scheme(
            &mut world,
            r#"(format_version: 1, selected: "sideways", high: "DesktopHigh", medium: "DesktopHigh", low: "MobileLow", lowest: "MobileLow")"#,
        )
        .expect_err("refuse");
        assert!(matches!(err, QualitySchemeError::UnknownLevel(_)), "{err}");
        assert_eq!(
            world.resource::<MaterialQualityScheme>().selected,
            "high",
            "a refused scene document leaves the previous scheme"
        );
        apply_saved_scheme(&mut world, raw.get_ron()).expect("apply scene");
        assert_eq!(*world.resource::<MaterialQualityScheme>(), custom);
        assert_eq!(
            MaterialQualityScheme::type_path(),
            MATERIAL_QUALITY_SCHEME_TYPE_PATH
        );
    }

    #[test]
    fn kib_material_quality_permutations_level_branch() {
        let idle = || Box::new(|_: &mut regia_render::GraphContext<'_>| Ok(())) as GraphRecord;
        let high = quality_level_branch_node(MaterialQualityLevel::High, idle(), idle());
        let medium = quality_level_branch_node(MaterialQualityLevel::Medium, idle(), idle());
        let low = quality_level_branch_node(MaterialQualityLevel::Low, idle(), idle());
        let lowest = quality_level_branch_node(MaterialQualityLevel::Lowest, idle(), idle());
        assert_eq!(high.pipelines, ["quality-branch-high"]);
        assert_eq!(medium.pipelines, ["quality-branch-high"]);
        assert_eq!(low.pipelines, ["quality-branch-low"]);
        assert_eq!(lowest.pipelines, ["quality-branch-low"]);
        assert_eq!(high.id, "material-quality-branch");
    }
}
