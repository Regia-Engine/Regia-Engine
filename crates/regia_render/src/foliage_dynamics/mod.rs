// SPDX-License-Identifier: MPL-2.0
//! Foliage dynamics data (`docs/specs/141-foliage-dynamics.md` § 3, § 11.2, ADR-10974): the
//! plant source document `.plantdyn.ron` v1 ([`PlantDynSource`]), the cooked modal model
//! `.plantdyn.bin` v1 ([`PlantDynamics`]), the preset table ([`FOLIAGE_PRESETS`]) and the pose
//! reconstruction a CPU mirror and the bounds tests use ([`PlantDynamics::pose`]).
//!
//! The cook that writes the model is `regia_asset_pipeline::plant_dynamics` (editor-side); this
//! module holds only what the runtime reads. A plant with `B` bones has `2B` joint angles (two
//! bending angles per joint about the axes perpendicular to the rest bone); the cooked model keeps
//! the lowest `K ≤ 16` mass-normalized modes of the coupled hierarchy, their angle and tip
//! displacement shapes, the wind projections for up to four sample points, the modal participation
//! factors for base excitation (§ 5.7) and the static residual of the truncated modes, so the
//! displayed angles are `α(b) = Σ φ_k(b) q_k + Σ_s R_b,s F_s` (§ 3.3).
//!
//! The camera wind volumes on the GPU ([`WindFieldGpu`], § 5.2, ADR-11450) are in `wind_volume`.
//!
//! The run time (ADR-10994): [`runtime`] (the T1 modal integration, bone reconstruction and tick
//! interpolation, the CPU mirror of the GPU passes), [`gpu`] (the modal step and bone pass on the
//! device), `contact_gpu` ([`FoliageContactGpu`]: the device plant test of contact detection over a
//! [`PusherGrid`], ADR-12339; [`FoliageBoneContactGpu`]: the bone capsule test after it, ADR-12365), [`t0`] (the stateless analytic tier and its event ring), [`tiers`] (the
//! [`FoliageDynamics`] component, budgets, promotion and the counters), [`system`] (the ECS system that
//! writes each plant's bones as its mesh's joint palette) and [`config`]
//! (`config/foliage.ron` v1).
//!
//! Original code (spec 141 § 17; ADR-10974, ADR-10994).

mod bounds;
mod bounds_gpu;
mod contact_gpu;
mod cooked;
pub mod field_sway;
mod pose;
mod presets;
pub(crate) mod shadow_drift;
mod source;
mod wind_volume;

pub mod blowdown;
pub mod config;
pub mod contact;
pub mod gpu;
pub mod probe;
pub mod runtime;
pub mod system;
pub mod t0;
pub mod tiers;
pub mod weather;

pub use blowdown::{
    BLOWDOWN_SNAPSHOT_MAGIC, BLOWDOWN_SNAPSHOT_VERSION, BlowdownForest, BlowdownForestSnapshot,
    BlowdownForestSummary, BlowdownInstanceSnapshot, BlowdownParams, BlowdownSpecies, DownwashFootprint,
    FoliageBlowdownOverride, FoliageBlowdownState, FoliageForceKind, FoliageForceSource,
    FoliageForceSourceEntry, FoliageForceSources, FoliageFractureRecord, ForceSample, ForestFractureKind,
    ForestInstanceState, MAX_FOLIAGE_FORCE_SOURCES, MAX_PERMANENT_LEAN_RAD, PreparedForceFrame, ShockStamp,
    blowdown_params, lean_xz_to_quat, rankine_hugoniot_wind_and_q,
};
pub use bounds::{
    BoneSphere, ClusterMotionTable, MotionExtras, cull_radius, group_radii, instance_mode_bounds, modal_drift,
};
pub(crate) use bounds_gpu::contract_rows as bounds_contract_rows;
pub use bounds_gpu::{
    BoundsSlot, FoliageBoundsGpu, MAX_BOUNDS_SLOTS, PackedClusterTables, mirror_radius, pack_cluster_tables,
};
pub use config::{
    FOLIAGE_CONFIG_FORMAT, FOLIAGE_CONFIG_FORMAT_VERSION, FOLIAGE_CONFIG_PATH, FoliageConfig,
    FoliageConfigError,
};
pub(crate) use contact_gpu::contract_rows as contact_contract_rows;
pub use contact_gpu::{
    BoneHit, ContactPlantFrame, FoliageBoneContactGpu, FoliageContactForceGpu, FoliageContactGpu,
    MAX_CONTACT_BONES, MAX_CONTACT_PLANTS, MAX_CONTACT_PUSHERS, MAX_NEAR_PUSHERS, NearPushers,
    PUSHER_GRID_DIM, PusherGrid, PusherMotion, mirror_bone_forces, mirror_bone_hits, pack_contact_tables,
    pack_force_tables,
};
pub use cooked::{
    ClusterGroupBounds, PLANTDYN_BIN_FORMAT, PLANTDYN_BIN_FORMAT_VERSION, PLANTDYN_BIN_SUFFIX,
    PLANTDYN_MAGIC, PlantBone, PlantCylinder, PlantDynamics, PlantMode, PlantRuntimeParams, VertexBinding,
    plantdyn_bin_file_version, plantdyn_bin_migration_sources, plantdyn_bin_schema_fingerprint,
};
pub use field_sway::FoliageFieldSway;
pub(crate) use gpu::contract_rows as modal_contract_rows;
pub use pose::{BonePose, perpendicular_axes};
pub use presets::{
    BAND_HIGH_FACTOR, BAND_LOW_FACTOR, FOLIAGE_PRESETS, FoliagePreset, FrequencyBand, foliage_preset,
};
pub use probe::{FoliagePassProbe, FoliagePassRecord};
pub use shadow_drift::{
    ExtractedFoliageShadows, FoliageShadowCounts, FoliageShadowDrift, FoliageShadowInput, FoliageShadowTrack,
    foliage_half_texel_m,
};
pub use source::{
    PLANTDYN_RON_FORMAT, PLANTDYN_RON_FORMAT_VERSION, PLANTDYN_RON_SUFFIX, PlantBindingSource,
    PlantBoneOverride, PlantDynSource, PlantSourceBone, check_plantdyn_ron, plantdyn_ron_migration_sources,
    plantdyn_ron_schema_fingerprint,
};
pub use system::{FoliageBendSample, FoliageDynamicsRuntime, FoliageWeatherEvent};
pub use system::{FoliageClock, FoliageDynamicsPlugin, FoliagePlantModel};
pub(crate) use t0::contract_rows as t0_contract_rows;
pub use tiers::{FoliageDynamics, FoliageDynamicsState};
pub use wind_volume::{WindFieldGpu, WindLevel, WindSlice, WindUpdateReport, WindVolumeConfig};

/// Bones per plant at most (the skinning joint cap, spec 141 § 3.1).
pub const MAX_PLANT_BONES: usize = 256;

/// The default bone budget of a cooked plant (spec 141 § 3.1).
pub const DEFAULT_BONE_BUDGET: u32 = 64;

/// Modes a cooked plant keeps at most (`K_max`, spec 141 § 3.3).
pub const MAX_PLANT_MODES: usize = 16;

/// Wind sample points per plant at most (root, mid trunk, lower crown, upper crown; § 3.3).
pub const MAX_WIND_SAMPLES: usize = 4;

/// Cluster groups per plant at most (spec 141 § 8.1).
pub const MAX_CLUSTER_GROUPS: usize = 8;

/// The parent index of a root bone in the cooked model.
pub const NO_PARENT: u16 = u16::MAX;

/// Why a plant dynamics file was refused. [`PlantDynError::code`] is the stable code agents see.
#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum PlantDynError {
    /// Not a `.plantdyn.bin` (wrong magic) or not a `.plantdyn.ron` document.
    #[error("not a plant dynamics file: {0}")]
    NotAPlant(String),
    /// A version this build does not read.
    #[error("plant dynamics format version {found}, this build reads {expected}")]
    Version {
        /// The file's version.
        found: u32,
        /// The version this build reads.
        expected: u32,
    },
    /// The text does not parse (syntax, a missing or unknown field).
    #[error("plantdyn.ron: {0}")]
    Parse(String),
    /// More bones than [`MAX_PLANT_BONES`].
    #[error("{bones} bones, at most {MAX_PLANT_BONES} per plant")]
    RigTooLarge {
        /// The bone count found.
        bones: usize,
    },
    /// A preset name the table does not have.
    #[error("unknown foliage preset `{0}`")]
    UnknownPreset(String),
    /// A value out of range or an inconsistent count; the message names the field.
    #[error("plant dynamics: {0}")]
    Invalid(String),
}

impl PlantDynError {
    /// The stable error code (`foliage_not_a_plant`, `plantdyn_version`, `plantdyn_parse`,
    /// `foliage_rig_too_large`, `foliage_unknown_preset`, `plantdyn_invalid`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotAPlant(_) => "foliage_not_a_plant",
            Self::Version { .. } => "plantdyn_version",
            Self::Parse(_) => "plantdyn_parse",
            Self::RigTooLarge { .. } => "foliage_rig_too_large",
            Self::UnknownPreset(_) => "foliage_unknown_preset",
            Self::Invalid(_) => "plantdyn_invalid",
        }
    }
}

#[cfg(test)]
mod runtime_tests;
#[cfg(test)]
mod tests;
