// SPDX-License-Identifier: MPL-2.0
//! `.plantdyn.ron` v1 (spec 141 § 11.2, `docs/formats/plantdyn.md`): a plant's dynamics source:
//! the mesh it binds, where its skeleton comes from, the preset, the bone and mode budgets, an
//! optional explicit skeleton and per-bone-group overrides. The loader reads `format_version`
//! before the typed parse, refuses unknown fields at any depth and validates the values.

use serde::{Deserialize, Serialize};

use super::{DEFAULT_BONE_BUDGET, MAX_PLANT_BONES, MAX_PLANT_MODES, PlantDynError, foliage_preset};

/// The registry name of the source format (`check-formats`, `regia upgrade-project`).
pub const PLANTDYN_RON_FORMAT: &str = "plantdyn-ron";

/// The current `.plantdyn.ron` version. v1 is the first.
pub const PLANTDYN_RON_FORMAT_VERSION: u32 = 1;

/// The file suffix of a plant dynamics source.
pub const PLANTDYN_RON_SUFFIX: &str = ".plantdyn.ron";

/// Largest `.plantdyn.ron` text the loader reads (a 256-bone skeleton with overrides is ~60 KB).
const MAX_RON_BYTES: usize = 4 << 20;

fn default_bone_budget() -> u32 {
    DEFAULT_BONE_BUDGET
}

fn default_modes() -> u32 {
    MAX_PLANT_MODES as u32
}

fn one() -> f32 {
    1.0
}

/// Where the cook takes the skeleton from (spec 141 § 3.1, in order of preference).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PlantBindingSource {
    /// The plant export's own skeleton (spec 68): its branch axes become bones and the `_WIND` /
    /// `_WIND_PIVOT` attributes (layout 1) bind the vertices.
    PlantExport,
    /// A glTF skin on the imported mesh.
    Skin {
        /// The skin index in the glTF.
        #[serde(default)]
        skin: u32,
    },
    /// The auto-rig of a static mesh (spec 141 § 9.1).
    AutoRig {
        /// The ground point (the lowest vertex cluster when `None`).
        #[serde(default)]
        root: Option<[f32; 3]>,
    },
}

/// One bone of an explicit skeleton (written by the editor or a previous cook). Bones are in
/// parent-first order: a bone's parent has a lower index.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlantSourceBone {
    /// The parent bone, `None` for a root.
    pub parent: Option<u16>,
    /// The branch the bone belongs to (bones of one branch share it; a bone whose parent is on
    /// another branch starts a lateral).
    pub branch: u16,
    /// The joint (base of the bone), object space, meters.
    pub pivot: [f32; 3],
    /// The end of the bone, object space, meters.
    pub tip: [f32; 3],
    /// The section radius, meters.
    pub radius_m: f32,
}

/// Scales applied to a group of bones (spec 141 § 3.2: every value can be overridden per bone
/// group).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlantBoneOverride {
    /// The bones the scales apply to (indices into the cooked skeleton).
    pub bones: Vec<u16>,
    /// Joint stiffness scale.
    #[serde(default = "one")]
    pub stiffness_scale: f32,
    /// Mass scale (wood and leaves).
    #[serde(default = "one")]
    pub mass_scale: f32,
    /// Damping scale (weights the modes by the group's share of their strain energy).
    #[serde(default = "one")]
    pub damping_scale: f32,
    /// Drag area scale.
    #[serde(default = "one")]
    pub drag_scale: f32,
}

/// A `.plantdyn.ron` document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlantDynSource {
    /// Always [`PLANTDYN_RON_FORMAT_VERSION`] when written by this build.
    pub format_version: u32,
    /// The mesh the dynamics bind (project-relative path).
    pub mesh: String,
    /// Where the skeleton comes from.
    pub binding: PlantBindingSource,
    /// The preset name ([`super::FOLIAGE_PRESETS`]).
    pub preset: String,
    /// The bone budget (1..=256, default 64). The cook merges short collinear segments to meet
    /// it.
    #[serde(default = "default_bone_budget")]
    pub bone_budget: u32,
    /// Modes kept (1..=16, default 16).
    #[serde(default = "default_modes")]
    pub modes: u32,
    /// An explicit skeleton; empty means the cook derives it from `binding`.
    #[serde(default)]
    pub skeleton: Vec<PlantSourceBone>,
    /// Per-bone-group overrides.
    #[serde(default)]
    pub overrides: Vec<PlantBoneOverride>,
}

impl PlantDynSource {
    /// A document for `mesh` with `binding` and `preset` and every other field at its default.
    pub fn new(mesh: impl Into<String>, binding: PlantBindingSource, preset: impl Into<String>) -> Self {
        Self {
            format_version: PLANTDYN_RON_FORMAT_VERSION,
            mesh: mesh.into(),
            binding,
            preset: preset.into(),
            bone_budget: DEFAULT_BONE_BUDGET,
            modes: MAX_PLANT_MODES as u32,
            skeleton: Vec::new(),
            overrides: Vec::new(),
        }
    }

    /// Parses `.plantdyn.ron` text: the version first (a newer file is refused by its version even
    /// when its body no longer parses), then the typed parse (unknown fields refused), then
    /// [`PlantDynSource::validate`].
    ///
    /// # Errors
    ///
    /// [`PlantDynError`]: `NotAPlant` (no readable `format_version`), `Version`, `Parse`, or a
    /// validation error.
    pub fn from_ron_str(text: &str) -> Result<Self, PlantDynError> {
        let _span = tracing::trace_span!("foliage_dynamics::source_from_ron", bytes = text.len()).entered();
        if text.len() > MAX_RON_BYTES {
            return Err(PlantDynError::Invalid(format!(
                "text is {} bytes, at most {MAX_RON_BYTES}",
                text.len()
            )));
        }
        let version = regia_core::version::peek_ron_version(text).map_err(PlantDynError::NotAPlant)?;
        if version != PLANTDYN_RON_FORMAT_VERSION {
            return Err(PlantDynError::Version {
                found: version,
                expected: PLANTDYN_RON_FORMAT_VERSION,
            });
        }
        let doc: PlantDynSource = ron::from_str(text).map_err(|e| PlantDynError::Parse(e.to_string()))?;
        doc.validate()?;
        Ok(doc)
    }

    /// The canonical text at the current version (fixed field order, every field written). Write,
    /// read, write gives the same bytes.
    ///
    /// # Errors
    ///
    /// [`PlantDynError::Parse`] when serialization fails.
    pub fn to_ron_string(&self) -> Result<String, PlantDynError> {
        let mut doc = self.clone();
        doc.format_version = PLANTDYN_RON_FORMAT_VERSION;
        ron::ser::to_string_pretty(&doc, regia_core::ron_pretty())
            .map_err(|e| PlantDynError::Parse(e.to_string()))
    }

    /// Checks the values: a known preset, budgets in range, at most [`MAX_PLANT_BONES`] bones, a
    /// parent-first skeleton with finite positions and positive radii, overrides that name existing
    /// bones with positive finite scales.
    ///
    /// # Errors
    ///
    /// `UnknownPreset`, `RigTooLarge` or `Invalid` naming the field.
    pub fn validate(&self) -> Result<(), PlantDynError> {
        if foliage_preset(&self.preset).is_none() {
            return Err(PlantDynError::UnknownPreset(self.preset.clone()));
        }
        if self.mesh.is_empty() {
            return Err(PlantDynError::Invalid("`mesh` is empty".into()));
        }
        if !(1..=MAX_PLANT_BONES as u32).contains(&self.bone_budget) {
            return Err(PlantDynError::Invalid(format!(
                "`bone_budget` {} is outside 1..={MAX_PLANT_BONES}",
                self.bone_budget
            )));
        }
        if !(1..=MAX_PLANT_MODES as u32).contains(&self.modes) {
            return Err(PlantDynError::Invalid(format!(
                "`modes` {} is outside 1..={MAX_PLANT_MODES}",
                self.modes
            )));
        }
        if self.skeleton.len() > MAX_PLANT_BONES {
            return Err(PlantDynError::RigTooLarge {
                bones: self.skeleton.len(),
            });
        }
        if let PlantBindingSource::AutoRig { root: Some(r) } = &self.binding
            && r.iter().any(|v| !v.is_finite())
        {
            return Err(PlantDynError::Invalid("`binding.root` is not finite".into()));
        }
        for (i, bone) in self.skeleton.iter().enumerate() {
            if let Some(p) = bone.parent
                && usize::from(p) >= i
            {
                return Err(PlantDynError::Invalid(format!(
                    "`skeleton[{i}].parent` {p} is not an earlier bone"
                )));
            }
            if bone.pivot.iter().chain(&bone.tip).any(|v| !v.is_finite()) {
                return Err(PlantDynError::Invalid(format!(
                    "`skeleton[{i}]` has a non-finite point"
                )));
            }
            let len = (0..3)
                .map(|k| (bone.tip[k] - bone.pivot[k]).powi(2))
                .sum::<f32>()
                .sqrt();
            if len <= 1e-5 {
                return Err(PlantDynError::Invalid(format!("`skeleton[{i}]` has zero length")));
            }
            if !(bone.radius_m.is_finite() && bone.radius_m > 0.0) {
                return Err(PlantDynError::Invalid(format!(
                    "`skeleton[{i}].radius_m` must be positive"
                )));
            }
        }
        for (i, o) in self.overrides.iter().enumerate() {
            for s in [o.stiffness_scale, o.mass_scale, o.damping_scale, o.drag_scale] {
                if !(s.is_finite() && s > 0.0 && s <= 1000.0) {
                    return Err(PlantDynError::Invalid(format!(
                        "`overrides[{i}]` scales must be in (0, 1000]"
                    )));
                }
            }
            if !self.skeleton.is_empty()
                && let Some(b) = o.bones.iter().find(|b| usize::from(**b) >= self.skeleton.len())
            {
                return Err(PlantDynError::Invalid(format!(
                    "`overrides[{i}].bones` names bone {b}, the skeleton has {}",
                    self.skeleton.len()
                )));
            }
            if o.bones.iter().any(|b| usize::from(*b) >= MAX_PLANT_BONES) {
                return Err(PlantDynError::Invalid(format!(
                    "`overrides[{i}].bones` names a bone past {MAX_PLANT_BONES}"
                )));
            }
        }
        Ok(())
    }
}

/// The serde shape of `.plantdyn.ron` (`check-formats` row `plantdyn-ron`).
pub fn plantdyn_ron_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<PlantDynSource>(),
        serde_variant_names::<PlantBindingSource>(),
        serde_variant_shapes::<PlantBindingSource>(),
        serde_field_names::<PlantSourceBone>(),
        serde_field_names::<PlantBoneOverride>(),
    ])
}

/// The `from` versions with a migration step: none (v1 is the first version).
pub fn plantdyn_ron_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The `regia upgrade-project` check of a `.plantdyn.ron` found at version `from`: v1 must load;
/// any other version is `no migrator from plantdyn.ron v<from>`. Nothing is rewritten.
///
/// # Errors
///
/// The refusal message, prefixed with the error code for a v1 file that does not load.
pub fn check_plantdyn_ron(text: &str, from: u32) -> Result<(), String> {
    if from != PLANTDYN_RON_FORMAT_VERSION {
        return Err(format!("no migrator from plantdyn.ron v{from}"));
    }
    PlantDynSource::from_ron_str(text)
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", e.code()))
}
