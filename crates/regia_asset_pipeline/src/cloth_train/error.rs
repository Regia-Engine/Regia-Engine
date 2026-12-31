// SPDX-License-Identifier: MPL-2.0
//! Errors of the cloth trainer.

use std::path::PathBuf;

use regia_physics::cloth::learned::LearnedEnergyError;
use regia_physics::cloth::learned::weights::ClothNetError;
use thiserror::Error;

/// Why a cloth training run stopped or was refused.
#[derive(Debug, Error)]
pub enum ClothTrainError {
    /// The dataset manifest is not readable as a manifest of this version.
    #[error("dataset manifest is invalid: {0}")]
    ManifestInvalid(String),
    /// An asset of the manifest has no license tag, or one that does not allow training.
    #[error(
        "dataset asset `{asset}` has the license tag `{license}`; training needs `Regia-owned` or `CC0-1.0`"
    )]
    UnownedData {
        /// Name of the asset in the manifest.
        asset: String,
        /// The tag as written, empty when it is missing.
        license: String,
    },
    /// The manifest names a data set or a checkpoint that must never be used.
    #[error("dataset manifest names `{found}` in `{field}`, which must not be used for training")]
    ForbiddenData {
        /// Where the name stands.
        field: String,
        /// The refused name.
        found: String,
    },
    /// The manifest names an asset the generator does not know.
    #[error("dataset asset `{0}` is not a body, garment or motion this tool can generate")]
    UnknownAsset(String),
    /// A training setting is out of range.
    #[error("cloth training setting is invalid: {0}")]
    ConfigInvalid(String),
    /// The checkpoint is damaged or belongs to another run.
    #[error("cloth training checkpoint is invalid: {0}")]
    CheckpointInvalid(String),
    /// Too many samples in a row had to be rejected.
    #[error("cloth training diverged at step {step}: {rejected} samples in a row were rejected")]
    Diverged {
        /// Optimizer step at which the run stopped.
        step: u64,
        /// Rejected samples since the last accepted one.
        rejected: u32,
    },
    /// The energy refused the data.
    #[error("cloth data was refused: {0}")]
    Cloth(#[from] LearnedEnergyError),
    /// The weights file refused the trained values.
    #[error("cloth model was refused: {0}")]
    Model(#[from] ClothNetError),
    /// A file could not be read or written.
    #[error("cannot access {path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
}

impl ClothTrainError {
    /// Stable error code for tools and scripts.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::ManifestInvalid(_) => "cloth_train_manifest_invalid",
            Self::UnownedData { .. } => "cloth_train_unowned_data",
            Self::ForbiddenData { .. } => "cloth_train_forbidden_data",
            Self::UnknownAsset(_) => "cloth_train_unknown_asset",
            Self::ConfigInvalid(_) => "cloth_train_config_invalid",
            Self::CheckpointInvalid(_) => "cloth_train_checkpoint_invalid",
            Self::Diverged { .. } => "cloth_train_diverged",
            Self::Cloth(_) => "cloth_train_cloth_invalid",
            Self::Model(_) => "cloth_train_model_invalid",
            Self::Io { .. } => "cloth_train_io",
        }
    }
}
