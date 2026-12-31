// SPDX-License-Identifier: MPL-2.0
//! Motion database files (`docs/specs/52-motion-matching.md` § 4): the `.motiondb.ron` source an
//! author writes, and the cooked payload a cook step stores in a `.fckd` file.
//!
//! The source names joints and clips; [`MotionDatabaseSource::build`] resolves them against a
//! skeleton and a clip lookup, builds the database and bakes the tags, spans, end trims and
//! distance-matched flags.
//!
//! The cooked payload is postcard, little-endian, with `format_version` (a `u32`) as its first
//! field, then the resolved schema, clip ranges, frame refs, per-frame tags / bias / flags, raw
//! features, per-dimension mean and scale, the k-d tree arrays, tag counts, warnings and a
//! sample of 16 normalized rows; a 64-bit FNV-1a hash of all of that follows as the last eight
//! bytes. Normalized features are not stored: the loader recomputes them with the build's own
//! `(raw − mean) · scale` code (no fused operations, so bit-exact), then checks the hash and
//! the stored sample rows. Any mismatch is [`MotionMatchError::CorruptDatabase`].
//!
//! Version 2 (ADR-2858) adds the optional contact-label settings and the contact and phase
//! group weights (default 0). A version-1 source is a valid version-2 source with neither, so
//! [`migrate_motiondb`] only rewrites the version; a version-1 cooked payload still loads (its
//! schema has no contacts) and gives the same database bit for bit.
//!
//! Cooked version 3 (ADR-7817) adds the optional arrays of spec 52 § 4 after the k-d tree: the
//! arc-length arrays of each distance-matched clip (cumulative ground distance and neighbor
//! ground speed per frame) and the per-frame clip speed. The runtime reads them when present
//! and computes the same values when absent (the clip speeds at load, from the stored raw
//! features; the arc lengths on first use, from the clips).
//!
//! Cooked version 4 (ADR-13933) adds the indices of clips a cook stored arc lengths for even
//! when they are not distance-matched (a host named them before cook). A version-3 payload
//! loads as version 4 with that list empty. [`migrate_cooked_motiondb`] rewrites version 1, 2
//! or 3 at version 4. Arc lengths that need the clips stay absent until
//! [`MotionDatabase::bake_arc_lengths`] or [`MotionDatabase::bake_named_distance_clips`].
//!
//! Source version 3 (ADR-15797) adds optional per-clip named custom feature channels
//! ([`EntrySource::custom_features`]: scalar or vector values, each with a weight). A version-1
//! or version-2 source is a valid version-3 source with no custom feature channels, so
//! [`migrate_motiondb`] rewrites `format_version` to 3; `motiondb-cooked` stays version 4.

// Source: the layout is this engine's own (spec 52 § 4); FNV-1a is Fowler, Noll and Vo's public
// domain hash. Original code; nothing ported.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::kd::KdParts;
use super::warp::ArcLengthArrays;
use super::{
    BuildWarning, ClipAnnotation, ClipRange, ContactSettings, CustomChannelSchema, FeatureSchema,
    FeatureWeights, Fnv1a, FrameMeta, FrameRef, KdTree, MAX_DIMENSIONS, MAX_GROUP_WEIGHT, MAX_TAGS,
    MirrorTable, MotionDatabase, MotionEntry, MotionMatchError, NormalizationMode, PoseJoint, SampleWeights,
    Span, SpanKind, TagTable, normalization_with_custom_dev, normalize_in_place,
};
use crate::clip::AnimationClip;
use crate::skeleton::Skeleton;

/// The `.motiondb.ron` source format version. Version 2 (ADR-2858) adds contact settings and
/// contact/phase weights; version 3 (ADR-15797) adds optional per-clip custom feature channels.
pub const MOTIONDB_FORMAT_VERSION: u32 = 3;

/// Maximum number of floats in one [`CustomFeatureValue::Vector`] channel.
pub const MAX_CUSTOM_FEATURE_DIMS: usize = 64;

/// The cooked motion-database payload version (distinct from the cooked container's version).
/// Version 3 (ADR-7817) adds the optional arc-length and clip-speed arrays. Version 4
/// (ADR-13933) adds the host distance-clip indices beside those arrays. Version 5 (ADR-15976) adds
/// the optional custom feature channel descriptors after the body.
pub const COOKED_MOTIONDB_VERSION: u32 = 5;

/// Normalized rows the cooked payload stores to verify the loader's recomputation.
const SAMPLE_ROWS: usize = 16;

fn default_forward() -> [f32; 3] {
    [0.0, 0.0, 1.0]
}

fn default_trajectory_times() -> Vec<f32> {
    super::DEFAULT_TRAJECTORY_TIMES.to_vec()
}

fn default_sample_rate() -> f32 {
    super::DEFAULT_SAMPLE_RATE
}

fn one() -> f32 {
    1.0
}

fn zero() -> f32 {
    0.0
}

fn yes() -> bool {
    true
}

/// Normalization mode as written in the source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NormalizationSource {
    /// [`NormalizationMode::GroupDeviation`].
    #[default]
    GroupDeviation,
    /// [`NormalizationMode::PerDimension`].
    PerDimension,
    /// [`NormalizationMode::None`].
    None,
}

impl From<NormalizationSource> for NormalizationMode {
    fn from(value: NormalizationSource) -> Self {
        match value {
            NormalizationSource::GroupDeviation => NormalizationMode::GroupDeviation,
            NormalizationSource::PerDimension => NormalizationMode::PerDimension,
            NormalizationSource::None => NormalizationMode::None,
        }
    }
}

/// Group weights as written in the source (each defaults to 1).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeightsSource {
    /// Root velocity.
    #[serde(default = "one")]
    pub root_velocity: f32,
    /// Future trajectory positions.
    #[serde(default = "one")]
    pub trajectory_position: f32,
    /// Future facing directions.
    #[serde(default = "one")]
    pub trajectory_direction: f32,
    /// Foot positions.
    #[serde(default = "one")]
    pub foot_position: f32,
    /// Foot velocities.
    #[serde(default = "one")]
    pub foot_velocity: f32,
    /// Past positions.
    #[serde(default = "one")]
    pub trajectory_history: f32,
    /// Extra joint positions.
    #[serde(default = "one")]
    pub pose_position: f32,
    /// Extra joint velocities.
    #[serde(default = "one")]
    pub pose_velocity: f32,
    /// Foot contact labels (v2; default 0).
    #[serde(default = "zero")]
    pub foot_contact: f32,
    /// Foot gait phase (v2; default 0).
    #[serde(default = "zero")]
    pub foot_phase: f32,
}

impl Default for WeightsSource {
    fn default() -> Self {
        let w = FeatureWeights::default();
        Self {
            root_velocity: w.root_velocity,
            trajectory_position: w.trajectory_position,
            trajectory_direction: w.trajectory_direction,
            foot_position: w.foot_position,
            foot_velocity: w.foot_velocity,
            trajectory_history: w.trajectory_history,
            pose_position: w.pose_position,
            pose_velocity: w.pose_velocity,
            foot_contact: w.foot_contact,
            foot_phase: w.foot_phase,
        }
    }
}

impl From<WeightsSource> for FeatureWeights {
    fn from(w: WeightsSource) -> Self {
        FeatureWeights {
            root_velocity: w.root_velocity,
            trajectory_position: w.trajectory_position,
            trajectory_direction: w.trajectory_direction,
            foot_position: w.foot_position,
            foot_velocity: w.foot_velocity,
            trajectory_history: w.trajectory_history,
            pose_position: w.pose_position,
            pose_velocity: w.pose_velocity,
            foot_contact: w.foot_contact,
            foot_phase: w.foot_phase,
        }
    }
}

/// An extra pose joint, by name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PoseJointSource {
    /// Joint name.
    pub joint: String,
    /// Position feature (default true).
    #[serde(default = "yes")]
    pub position: bool,
    /// Velocity feature (default true).
    #[serde(default = "yes")]
    pub velocity: bool,
    /// Weight (default 1).
    #[serde(default = "one")]
    pub weight: f32,
}

/// Per-sample weights as written in the source.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SampleWeightsSource {
    /// One per trajectory time (empty = all 1).
    #[serde(default)]
    pub trajectory: Vec<f32>,
    /// One per history time (empty = all 1).
    #[serde(default)]
    pub history: Vec<f32>,
}

/// The schema as written in the source: joints by name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SchemaSource {
    /// The root (character-frame) joint.
    pub root_joint: String,
    /// The root's local forward axis (default `(0, 0, 1)`).
    #[serde(default = "default_forward")]
    pub forward: [f32; 3],
    /// Foot joints.
    #[serde(default)]
    pub feet: Vec<String>,
    /// Future sample times, seconds.
    #[serde(default = "default_trajectory_times")]
    pub trajectory_times: Vec<f32>,
    /// Past sample times, seconds.
    #[serde(default)]
    pub history_times: Vec<f32>,
    /// Frames per second (default 30).
    #[serde(default = "default_sample_rate")]
    pub sample_rate: f32,
    /// Group weights.
    #[serde(default)]
    pub weights: WeightsSource,
    /// Normalization mode.
    #[serde(default)]
    pub normalization: NormalizationSource,
    /// Extra pose joints.
    #[serde(default)]
    pub pose_joints: Vec<PoseJointSource>,
    /// Per-sample weights.
    #[serde(default)]
    pub sample_weights: SampleWeightsSource,
    /// Foot contact labels and gait phase (v2; `None` = neither group).
    #[serde(default)]
    pub contacts: Option<ContactSettings>,
}

/// A span kind as written in the source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanKindSource {
    /// Played through, never a jump target.
    PassThrough,
    /// Not indexed.
    Unindexed,
    /// Added to the cost as a jump target, `[-100, 100]`.
    LandingBias(f32),
    /// Tag names ORed into the frames' tags.
    Tag(Vec<String>),
}

/// A span as written in the source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpanSource {
    /// What it does.
    pub kind: SpanKindSource,
    /// Half-open `[start, end)`, clip seconds.
    pub range: (f32, f32),
}

/// Value of a named custom feature channel on a clip entry (`.motiondb.ron` v3, ADR-15797).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomFeatureValue {
    /// A single scalar value (1 dimension).
    Scalar(f32),
    /// A fixed-length vector value (1..=[`MAX_CUSTOM_FEATURE_DIMS`] finite floats).
    Vector(Vec<f32>),
}

impl CustomFeatureValue {
    /// Number of scalar dimensions carried by this value.
    #[must_use]
    pub fn dimensions(&self) -> usize {
        match self {
            Self::Scalar(_) => 1,
            Self::Vector(values) => values.len(),
        }
    }
}

/// One named custom feature channel attached to a clip entry (`.motiondb.ron` v3, ADR-15797).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomFeatureChannel {
    /// Channel name (non-empty, unique within the clip entry).
    pub name: String,
    /// Scalar or vector feature value.
    pub value: CustomFeatureValue,
    /// Relative search weight (default `1.0`, finite, in `0.0..=MAX_GROUP_WEIGHT`).
    #[serde(default = "one")]
    pub weight: f32,
}

/// One clip entry as written in the source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EntrySource {
    /// Clip asset path.
    pub clip: String,
    /// The clip loops.
    #[serde(default)]
    pub looping: bool,
    /// Tag names of every frame.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Add the entry a second time mirrored (needs [`MotionDatabaseSource::mirror_pairs`];
    /// without them the build fails with [`MotionMatchError::NoMirrorTable`]).
    #[serde(default)]
    pub mirrored: bool,
    /// Seconds at the start and end that are not jump targets (still played and sampled).
    #[serde(default)]
    pub trim: (f32, f32),
    /// Spans over clip time.
    #[serde(default)]
    pub spans: Vec<SpanSource>,
    /// A stop, pivot or landing played by distance (the player's distance matching).
    #[serde(default)]
    pub distance_matched: bool,
    /// Optional named custom feature channels for this clip (v3, ADR-15797). Empty by default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_features: Vec<CustomFeatureChannel>,
}

/// A `.motiondb.ron` file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MotionDatabaseSource {
    /// [`MOTIONDB_FORMAT_VERSION`].
    #[serde(default)]
    pub format_version: u32,
    /// Skeleton asset path.
    pub skeleton: String,
    /// The schema.
    pub schema: SchemaSource,
    /// Tag names, in bit order (at most 32).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Left/right joint name pairs for mirrored entries (lateral axis X).
    #[serde(default)]
    pub mirror_pairs: Vec<(String, String)>,
    /// Clip entries, in database order.
    pub entries: Vec<EntrySource>,
}

/// `from` versions of the registered `.motiondb.ron` migrations (v1 → v2, v2 → v3).
#[must_use]
pub fn motiondb_migration_sources() -> Vec<u32> {
    vec![1, 2]
}

/// Migrate `.motiondb.ron` text of any supported version to the current one (v1 → v2 adds the
/// optional contact settings and weights; v2 → v3 adds optional per-clip `custom_features`,
/// empty by default, ADR-15797). `regia upgrade-project` calls this.
///
/// # Errors
///
/// The errors of [`MotionDatabaseSource::from_ron_str`] and
/// [`MotionDatabaseSource::to_ron_string`].
pub fn migrate_motiondb(text: &str) -> Result<String, MotionMatchError> {
    MotionDatabaseSource::from_ron_str(text)?.to_ron_string()
}

/// The serde field-list fingerprint of `.motiondb.ron` (for `cargo xtask check-formats`).
#[must_use]
pub fn motiondb_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<MotionDatabaseSource>(),
        serde_field_names::<SchemaSource>(),
        serde_field_names::<WeightsSource>(),
        serde_field_names::<PoseJointSource>(),
        serde_field_names::<SampleWeightsSource>(),
        serde_field_names::<ContactSettings>(),
        serde_field_names::<EntrySource>(),
        serde_field_names::<SpanSource>(),
        serde_field_names::<CustomFeatureChannel>(),
        serde_variant_names::<CustomFeatureValue>(),
    ])
}

/// `from` versions the cooked payload loader still reads (`motiondb-cooked` v1 → v2, ADR-2858;
/// v2 → v3, ADR-7817; v3 → v4, ADR-13933; v4 → v5, ADR-15976): [`MotionDatabase::from_cooked_payload`]
/// upgrades a v1 payload in memory (the contact settings absent, the two new group weights zero),
/// loads a v1 or v2 payload without the optional arrays, a v3 payload with an empty host
/// distance-clip list and a v4 payload without custom feature channels, so an old cache loads as
/// the same database. [`migrate_cooked_motiondb`] rewrites any of them at the current version.
/// Cooking writes v5.
#[must_use]
pub fn cooked_motiondb_migration_sources() -> Vec<u32> {
    vec![1, 2, 3, 4]
}

/// Rewrite a cooked motion-database payload of any supported version at
/// [`COOKED_MOTIONDB_VERSION`] (`regia upgrade-project`, ADR-7817, ADR-13933): the same database,
/// plus the per-frame clip-speed array (computed from the stored raw features). The arc-length
/// arrays need the clips, so a payload without them stays without them (the player samples the
/// clips on first use, with the same result); a re-cook, [`MotionDatabase::bake_arc_lengths`] or
/// [`MotionDatabase::bake_named_distance_clips`] adds them. A version-3 payload keeps the arc
/// lengths it stored and gains an empty host distance-clip list. A version-4 payload changes only
/// its version and its hash. A current payload comes back byte for byte.
///
/// # Errors
///
/// The errors of [`MotionDatabase::from_cooked_payload`] and
/// [`MotionDatabase::to_cooked_payload`].
pub fn migrate_cooked_motiondb(payload: &[u8]) -> Result<Vec<u8>, MotionMatchError> {
    // The loader fills a missing clip-speed array from the raw features.
    MotionDatabase::from_cooked_payload(payload)?.to_cooked_payload()
}

/// The serde field-list fingerprint of the cooked database payload (`motiondb-cooked`, for
/// `cargo xtask check-formats`). A cache: a shape change bumps [`COOKED_MOTIONDB_VERSION`] and
/// cooked files are cooked again; the loader also reads the versions in
/// [`cooked_motiondb_migration_sources`] (spec 52 § 4). The custom channel descriptors
/// (`CookedCustomChannel`, ADR-15976) are v5's trailing section, written when there are any.
#[must_use]
pub fn cooked_motiondb_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    join_field_lists(&[
        serde_field_names::<CookedBody<CookedSchema, CookedPathsV4>>(),
        serde_field_names::<CookedSchema>(),
        serde_field_names::<CookedClip>(),
        serde_field_names::<KdParts>(),
        serde_field_names::<CookedPathsV4>(),
        serde_field_names::<CookedArcLengths>(),
        serde_field_names::<CookedCustomChannel>(),
    ])
}

impl MotionDatabaseSource {
    /// Parse `.motiondb.ron` text (a newer or zero `format_version` is refused; an older one is
    /// read as the current version, which only adds optional fields).
    ///
    /// # Errors
    ///
    /// [`MotionMatchError::UnsupportedFormatVersion`] or [`MotionMatchError::BadSource`].
    pub fn from_ron_str(text: &str) -> Result<Self, MotionMatchError> {
        let version = regia_core::version::peek_ron_version(text)
            .map_err(|e| MotionMatchError::BadSource(format!("cannot read format_version: {e}")))?;
        if version == 0 || version > MOTIONDB_FORMAT_VERSION {
            return Err(MotionMatchError::UnsupportedFormatVersion {
                found: version,
                supported: MOTIONDB_FORMAT_VERSION,
            });
        }
        let mut source: MotionDatabaseSource =
            ron::from_str(text).map_err(|e| MotionMatchError::BadSource(e.to_string()))?;
        if version < 3 && source.entries.iter().any(|e| !e.custom_features.is_empty()) {
            return Err(MotionMatchError::BadSource(format!(
                "a v{version} motiondb has `custom_features`, which format version 3 added; \
                 fix its `format_version`"
            )));
        }
        source.validate_custom_features()?;
        source.format_version = MOTIONDB_FORMAT_VERSION;
        Ok(source)
    }

    /// Validate per-clip custom feature channels: non-empty unique names per clip, finite
    /// weights in `0..=MAX_GROUP_WEIGHT`, finite non-empty values capped at
    /// [`MAX_CUSTOM_FEATURE_DIMS`], and consistent scalar/vector shape for any name shared
    /// across entries.
    ///
    /// # Errors
    ///
    /// [`MotionMatchError::BadSource`] naming the offending entry and channel.
    pub fn validate_custom_features(&self) -> Result<(), MotionMatchError> {
        let mut shapes: BTreeMap<&str, (bool, usize)> = BTreeMap::new();
        for (entry_index, entry) in self.entries.iter().enumerate() {
            for (k, channel) in entry.custom_features.iter().enumerate() {
                if channel.name.trim().is_empty() {
                    return Err(MotionMatchError::BadSource(format!(
                        "entry {entry_index}: custom_features[{k}] name must not be empty"
                    )));
                }
                if entry.custom_features[..k]
                    .iter()
                    .any(|other| other.name == channel.name)
                {
                    return Err(MotionMatchError::BadSource(format!(
                        "entry {entry_index}: duplicate custom feature channel {:?}",
                        channel.name
                    )));
                }
                if !(channel.weight.is_finite() && (0.0..=MAX_GROUP_WEIGHT).contains(&channel.weight)) {
                    return Err(MotionMatchError::BadSource(format!(
                        "entry {entry_index} channel {:?}: weight {} must be finite and in 0..={MAX_GROUP_WEIGHT}",
                        channel.name, channel.weight
                    )));
                }
                let shape = match &channel.value {
                    CustomFeatureValue::Scalar(v) => {
                        if !v.is_finite() {
                            return Err(MotionMatchError::BadSource(format!(
                                "entry {entry_index} channel {:?}: scalar value must be finite",
                                channel.name
                            )));
                        }
                        (false, 1usize)
                    }
                    CustomFeatureValue::Vector(values) => {
                        if values.is_empty() || values.len() > MAX_CUSTOM_FEATURE_DIMS {
                            return Err(MotionMatchError::BadSource(format!(
                                "entry {entry_index} channel {:?}: vector length {} must be in 1..={MAX_CUSTOM_FEATURE_DIMS}",
                                channel.name,
                                values.len()
                            )));
                        }
                        if values.iter().any(|v| !v.is_finite()) {
                            return Err(MotionMatchError::BadSource(format!(
                                "entry {entry_index} channel {:?}: vector values must be finite",
                                channel.name
                            )));
                        }
                        (true, values.len())
                    }
                };
                if let Some(&expected) = shapes.get(channel.name.as_str()) {
                    if expected != shape {
                        return Err(MotionMatchError::BadSource(format!(
                            "entry {entry_index} channel {:?}: shape mismatch across clips \
                             (expected {} dims {}, found {} dims {})",
                            channel.name,
                            if expected.0 { "vector" } else { "scalar" },
                            expected.1,
                            if shape.0 { "vector" } else { "scalar" },
                            shape.1
                        )));
                    }
                } else {
                    shapes.insert(channel.name.as_str(), shape);
                }
            }
        }
        Ok(())
    }

    /// Write the source at the current version.
    ///
    /// # Errors
    ///
    /// [`MotionMatchError::BadSource`] when serialization fails.
    pub fn to_ron_string(&self) -> Result<String, MotionMatchError> {
        let mut source = self.clone();
        source.format_version = MOTIONDB_FORMAT_VERSION;
        let pretty = regia_core::ron_pretty();
        ron::ser::to_string_pretty(&source, pretty).map_err(|e| MotionMatchError::BadSource(e.to_string()))
    }

    /// The schema with joint names resolved against `skeleton`.
    ///
    /// # Errors
    ///
    /// [`MotionMatchError::UnknownJoint`] for a name the skeleton lacks.
    pub fn resolve_schema(&self, skeleton: &Skeleton) -> Result<FeatureSchema, MotionMatchError> {
        let joint = |name: &str| {
            skeleton
                .joint_index(name)
                .ok_or_else(|| MotionMatchError::UnknownJoint(name.to_owned()))
        };
        let s = &self.schema;
        let mut schema = FeatureSchema::new(
            joint(&s.root_joint)?,
            s.feet.iter().map(|f| joint(f)).collect::<Result<_, _>>()?,
        );
        schema.forward = regia_core::math::Vec3::from_array(s.forward);
        schema.trajectory_times = s.trajectory_times.clone();
        schema.history_times = s.history_times.clone();
        schema.sample_rate = s.sample_rate;
        schema.weights = s.weights.into();
        schema.normalization = s.normalization.into();
        schema.sample_weights = SampleWeights {
            trajectory: s.sample_weights.trajectory.clone(),
            history: s.sample_weights.history.clone(),
        };
        schema.contacts = s.contacts;
        schema.pose_joints = s
            .pose_joints
            .iter()
            .map(|p| {
                Ok(PoseJoint {
                    joint: joint(&p.joint)?,
                    position: p.position,
                    velocity: p.velocity,
                    weight: p.weight,
                })
            })
            .collect::<Result<_, MotionMatchError>>()?;
        // Collect unique custom feature channels in deterministic name order; each channel's
        // build-time weight is taken from the first entry that declares it.
        let mut custom_map: BTreeMap<String, CustomChannelSchema> = BTreeMap::new();
        for entry in &self.entries {
            for channel in &entry.custom_features {
                custom_map
                    .entry(channel.name.clone())
                    .or_insert_with(|| match &channel.value {
                        CustomFeatureValue::Scalar(_) => {
                            CustomChannelSchema::scalar(channel.name.clone(), channel.weight)
                        }
                        CustomFeatureValue::Vector(values) => {
                            CustomChannelSchema::vector(channel.name.clone(), values.len(), channel.weight)
                        }
                    });
            }
        }
        schema.custom_channels = custom_map.into_values().collect();
        Ok(schema)
    }

    /// Build the database: resolve the schema, look up every entry's clip with `clips`, build,
    /// then bake the tags, spans and end trims (a trim is a pass-through span at the clip's
    /// ends) and the distance-matched flags.
    ///
    /// # Errors
    ///
    /// [`MotionMatchError::UnknownJoint`], [`MotionMatchError::UnknownClip`],
    /// [`MotionMatchError::NoMirrorTable`], [`MotionMatchError::UnknownTag`],
    /// [`MotionMatchError::BadSpan`] and the errors of [`MotionDatabase::build`].
    pub fn build<'c>(
        &self,
        skeleton: &Skeleton,
        clips: impl Fn(&str) -> Option<&'c AnimationClip>,
    ) -> Result<MotionDatabase, MotionMatchError> {
        self.validate_custom_features()?;
        let schema = self.resolve_schema(skeleton)?;
        let table = TagTable::new(self.tags.clone()).map_err(|e| MotionMatchError::BadSpan {
            entry: 0,
            reason: e.to_string(),
        })?;
        let joint = |name: &str| {
            skeleton
                .joint_index(name)
                .ok_or_else(|| MotionMatchError::UnknownJoint(name.to_owned()))
        };
        let mirror = MirrorTable {
            pairs: self
                .mirror_pairs
                .iter()
                .map(|(a, b)| Ok((joint(a)?, joint(b)?)))
                .collect::<Result<_, MotionMatchError>>()?,
        };
        let mut sources = Vec::with_capacity(self.entries.len());
        let mut annotations = Vec::with_capacity(self.entries.len());
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.mirrored && mirror.pairs.is_empty() {
                return Err(MotionMatchError::NoMirrorTable { entry: index });
            }
            let clip = clips(&entry.clip).ok_or_else(|| MotionMatchError::UnknownClip {
                entry: index,
                clip: entry.clip.clone(),
            })?;
            let tag = |names: &[String]| {
                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                table.mask(&refs).map_err(|_| MotionMatchError::UnknownTag {
                    entry: index,
                    tag: names
                        .iter()
                        .find(|n| table.mask(&[n.as_str()]).is_err())
                        .cloned()
                        .unwrap_or_default(),
                })
            };
            let mut spans = Vec::with_capacity(entry.spans.len() + 2);
            for span in &entry.spans {
                let kind = match &span.kind {
                    SpanKindSource::PassThrough => SpanKind::PassThrough,
                    SpanKindSource::Unindexed => SpanKind::Unindexed,
                    SpanKindSource::LandingBias(b) => SpanKind::LandingBias(*b),
                    SpanKindSource::Tag(names) => SpanKind::Tag(tag(names)?),
                };
                spans.push(Span {
                    start: span.range.0,
                    end: span.range.1,
                    kind,
                });
            }
            let (head, tail) = entry.trim;
            if !(head.is_finite() && tail.is_finite() && head >= 0.0 && tail >= 0.0) {
                return Err(MotionMatchError::BadSpan {
                    entry: index,
                    reason: format!("trim ({head}, {tail}) must be finite and not negative"),
                });
            }
            if head > 0.0 {
                spans.push(Span {
                    start: 0.0,
                    end: head,
                    kind: SpanKind::PassThrough,
                });
            }
            if tail > 0.0 {
                spans.push(Span {
                    start: (clip.duration - tail).max(0.0),
                    end: clip.duration + 1.0,
                    kind: SpanKind::PassThrough,
                });
            }
            let annotation = ClipAnnotation {
                tags: tag(&entry.tags)?,
                spans,
            };
            if entry.mirrored {
                // The mirrored copy is the next range and carries the same tags and spans.
                annotations.push(annotation.clone());
            }
            annotations.push(annotation);
            sources.push(MotionEntry {
                clip,
                looping: entry.looping,
                mirrored: entry.mirrored,
            });
        }
        let mirror = (!mirror.pairs.is_empty()).then_some(&mirror);
        let entry_custom_features: Vec<&[CustomFeatureChannel]> = self
            .entries
            .iter()
            .map(|e| e.custom_features.as_slice())
            .collect();
        let mut database = MotionDatabase::build_entries_with_custom_features(
            skeleton,
            &sources,
            &entry_custom_features,
            schema,
            mirror,
        )?;
        let entry_clips: Vec<&AnimationClip> = sources.iter().map(|s| s.clip).collect();
        let annotated =
            annotations.iter().any(|a| a.tags != 0 || !a.spans.is_empty()) || !table.names().is_empty();
        if annotated {
            database.annotate(table, &annotations).map_err(|e| {
                let entry = match &e {
                    super::TagError::BadSpan { .. } | super::TagError::BadBias { .. } => annotations
                        .iter()
                        .position(|a| super::validate_spans(&a.spans).is_err())
                        .and_then(|range| database.clips.get(range))
                        .map_or(0, |r| r.source),
                    _ => 0,
                };
                MotionMatchError::BadSpan {
                    entry,
                    reason: e.to_string(),
                }
            })?;
        }
        for range in &mut database.clips {
            range.distance_matched = self.entries.get(range.source).is_some_and(|e| e.distance_matched);
        }
        database.bake_arc_lengths_with(skeleton, |entry| entry_clips.get(entry).copied())?;
        Ok(database)
    }
}

// ---- cooked payload -------------------------------------------------------------------------------

/// The version-1 cooked schema (still loaded: no contacts, eight weights).
#[derive(Serialize, Deserialize)]
struct CookedSchemaV1 {
    root_joint: u32,
    forward: [f32; 3],
    feet: Vec<u32>,
    trajectory_times: Vec<f32>,
    history_times: Vec<f32>,
    pose_joints: Vec<(u32, bool, bool, f32)>,
    sample_weights_trajectory: Vec<f32>,
    sample_weights_history: Vec<f32>,
    weights: [f32; 8],
    sample_rate: f32,
    normalization: u8,
}

/// The version-2 cooked schema: version 1 plus ten weights and the contact settings
/// (`height_on`, `height_off`, `speed_on`, `speed_off`, `phase`).
#[derive(Serialize, Deserialize)]
struct CookedSchema {
    root_joint: u32,
    forward: [f32; 3],
    feet: Vec<u32>,
    trajectory_times: Vec<f32>,
    history_times: Vec<f32>,
    pose_joints: Vec<(u32, bool, bool, f32)>,
    sample_weights_trajectory: Vec<f32>,
    sample_weights_history: Vec<f32>,
    weights: [f32; 10],
    sample_rate: f32,
    normalization: u8,
    contacts: Option<(f32, f32, f32, f32, bool)>,
}

impl CookedSchemaV1 {
    fn upgrade(self) -> CookedSchema {
        let [rv, tp, td, fp, fv, th, pp, pv] = self.weights;
        CookedSchema {
            root_joint: self.root_joint,
            forward: self.forward,
            feet: self.feet,
            trajectory_times: self.trajectory_times,
            history_times: self.history_times,
            pose_joints: self.pose_joints,
            sample_weights_trajectory: self.sample_weights_trajectory,
            sample_weights_history: self.sample_weights_history,
            weights: [rv, tp, td, fp, fv, th, pp, pv, 0.0, 0.0],
            sample_rate: self.sample_rate,
            normalization: self.normalization,
            contacts: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CookedClip {
    name: String,
    duration: f32,
    looping: bool,
    start: u32,
    frames: u32,
    distance_matched: bool,
    source: u32,
    mirrored: bool,
}

/// The arc-length arrays of one distance-matched clip (cooked v3, ADR-7817).
#[derive(Serialize, Deserialize)]
struct CookedArcLengths {
    clip: u32,
    distances: Vec<f32>,
    speeds: Vec<f32>,
}

/// The optional arrays of cooked v3 (ADR-7817): empty lists mean "not stored".
#[derive(Serialize, Deserialize, Default)]
struct CookedPaths {
    arc_lengths: Vec<CookedArcLengths>,
    clip_speed: Vec<f32>,
}

/// Descriptor of one custom feature channel stored in the trailing section of cooked v5
/// (ADR-15976). The section is left out when the database has no custom channels, so such a payload
/// differs from its v4 form only in the version and the hash.
#[derive(Serialize, Deserialize)]
struct CookedCustomChannel {
    name: String,
    is_vector: bool,
    dims: u32,
    weight: f32,
}

/// The optional arrays of cooked v4 and v5 (ADR-7817, ADR-13933). `host_distance_clips` lists clips
/// that store arc lengths even when `distance_matched` is false. Empty lists mean "not stored".
#[derive(Serialize, Deserialize, Default)]
struct CookedPathsV4 {
    arc_lengths: Vec<CookedArcLengths>,
    clip_speed: Vec<f32>,
    host_distance_clips: Vec<u32>,
}

/// The cooked body; `S` is the schema of the payload's version and `P` its optional arrays
/// (`()` before v3, which postcard writes as nothing, so v1 and v2 bytes are unchanged).
#[derive(Serialize, Deserialize)]
struct CookedBody<S, P> {
    format_version: u32,
    schema: S,
    clips: Vec<CookedClip>,
    frames: Vec<(u32, f32)>,
    tag_names: Vec<String>,
    meta_tags: Vec<u32>,
    meta_bias: Vec<f32>,
    meta_flags: Vec<u8>,
    raw: Vec<f32>,
    mean: Vec<f32>,
    scale: Vec<f32>,
    kd: KdParts,
    paths: P,
    tag_counts: Vec<u32>,
    target_count: u64,
    min_bias: f32,
    warnings: Vec<(u32, u8)>,
    sample_rows: Vec<u32>,
    sample_values: Vec<f32>,
    mirror: Vec<u32>,
}

impl<S, P> CookedBody<S, P> {
    /// The same body at `format_version` with its schema and arrays converted.
    fn convert<S2, P2>(
        self,
        format_version: u32,
        schema: impl FnOnce(S) -> S2,
        paths: impl FnOnce(P) -> P2,
    ) -> CookedBody<S2, P2> {
        CookedBody {
            format_version,
            schema: schema(self.schema),
            clips: self.clips,
            frames: self.frames,
            tag_names: self.tag_names,
            meta_tags: self.meta_tags,
            meta_bias: self.meta_bias,
            meta_flags: self.meta_flags,
            raw: self.raw,
            mean: self.mean,
            scale: self.scale,
            kd: self.kd,
            paths: paths(self.paths),
            tag_counts: self.tag_counts,
            target_count: self.target_count,
            min_bias: self.min_bias,
            warnings: self.warnings,
            sample_rows: self.sample_rows,
            sample_values: self.sample_values,
            mirror: self.mirror,
        }
    }
}

/// Postcard bytes of `body` followed by their FNV-1a hash.
#[cfg(test)]
fn hashed_payload<T: Serialize>(body: &T) -> Result<Vec<u8>, MotionMatchError> {
    let mut bytes = postcard::to_allocvec(body).map_err(|e| corrupt(e.to_string()))?;
    let mut hash = Fnv1a::new();
    hash.write(&bytes);
    bytes.extend_from_slice(&hash.finish().to_le_bytes());
    Ok(bytes)
}

fn normalization_code(mode: NormalizationMode) -> u8 {
    match mode {
        NormalizationMode::GroupDeviation => 0,
        NormalizationMode::PerDimension => 1,
        NormalizationMode::None => 2,
    }
}

fn corrupt(what: impl Into<String>) -> MotionMatchError {
    MotionMatchError::CorruptDatabase(what.into())
}

/// The rows the cooked payload samples: 16 evenly spaced frames (all when fewer).
fn sample_rows(frames: usize) -> Vec<u32> {
    if frames <= SAMPLE_ROWS {
        return (0..frames as u32).collect();
    }
    (0..SAMPLE_ROWS)
        .map(|i| (i * (frames - 1) / (SAMPLE_ROWS - 1)) as u32)
        .collect()
}

impl MotionDatabase {
    fn cooked_body(&self) -> CookedBody<CookedSchema, CookedPathsV4> {
        let s = &self.schema;
        let w = s.weights;
        let dims = self.dimensions();
        let rows = sample_rows(self.frames.len());
        let sample_values = rows
            .iter()
            .flat_map(|&r| {
                self.features[r as usize * dims..(r as usize + 1) * dims]
                    .iter()
                    .copied()
            })
            .collect();
        CookedBody {
            format_version: COOKED_MOTIONDB_VERSION,
            schema: CookedSchema {
                root_joint: s.root_joint,
                forward: s.forward.to_array(),
                feet: s.feet.clone(),
                trajectory_times: s.trajectory_times.clone(),
                history_times: s.history_times.clone(),
                pose_joints: s
                    .pose_joints
                    .iter()
                    .map(|p| (p.joint, p.position, p.velocity, p.weight))
                    .collect(),
                sample_weights_trajectory: s.sample_weights.trajectory.clone(),
                sample_weights_history: s.sample_weights.history.clone(),
                weights: [
                    w.root_velocity,
                    w.trajectory_position,
                    w.trajectory_direction,
                    w.foot_position,
                    w.foot_velocity,
                    w.trajectory_history,
                    w.pose_position,
                    w.pose_velocity,
                    w.foot_contact,
                    w.foot_phase,
                ],
                sample_rate: s.sample_rate,
                normalization: normalization_code(s.normalization),
                contacts: s
                    .contacts
                    .map(|c| (c.height_on, c.height_off, c.speed_on, c.speed_off, c.phase)),
            },
            clips: self
                .clips
                .iter()
                .map(|c| CookedClip {
                    name: c.name.clone(),
                    duration: c.duration,
                    looping: c.looping,
                    start: c.start as u32,
                    frames: c.frames as u32,
                    distance_matched: c.distance_matched,
                    source: c.source as u32,
                    mirrored: c.mirrored,
                })
                .collect(),
            frames: self.frames.iter().map(|f| (f.clip as u32, f.time)).collect(),
            tag_names: self.tags.names().to_vec(),
            meta_tags: self.meta.iter().map(|m| m.tags).collect(),
            meta_bias: self.meta.iter().map(|m| m.bias).collect(),
            meta_flags: self.meta.iter().map(|m| m.flags).collect(),
            raw: self.raw.clone(),
            mean: self.mean.clone(),
            scale: self.scale.clone(),
            kd: self.tree.to_parts(),
            paths: CookedPathsV4 {
                arc_lengths: self
                    .arc_lengths
                    .iter()
                    .enumerate()
                    .filter_map(|(clip, arrays)| {
                        arrays.as_ref().map(|a| CookedArcLengths {
                            clip: clip as u32,
                            distances: a.distances.clone(),
                            speeds: a.speeds.clone(),
                        })
                    })
                    .collect(),
                clip_speed: self.clip_speed.clone(),
                host_distance_clips: self.host_distance_clips.clone(),
            },
            tag_counts: self.tag_counts.to_vec(),
            target_count: self.target_count as u64,
            min_bias: self.min_bias,
            warnings: self
                .warnings
                .iter()
                .map(|w| (w.clip as u32, w.kind.code()))
                .collect(),
            sample_rows: rows,
            sample_values,
            mirror: self.mirror.clone(),
        }
    }

    /// Unhashed cooked bytes: the postcard `CookedBody` followed, when the schema declares custom
    /// feature channels, by the postcard-encoded `Vec<CookedCustomChannel>` tail (ADR-15976).
    fn cooked_unhashed_bytes(&self) -> Result<Vec<u8>, MotionMatchError> {
        let mut bytes = postcard::to_allocvec(&self.cooked_body()).map_err(|e| corrupt(e.to_string()))?;
        if !self.schema.custom_channels.is_empty() {
            let cooked_channels: Vec<CookedCustomChannel> = self
                .schema
                .custom_channels
                .iter()
                .map(|c| CookedCustomChannel {
                    name: c.name.clone(),
                    is_vector: c.is_vector,
                    dims: c.dims as u32,
                    weight: c.weight,
                })
                .collect();
            let tail = postcard::to_allocvec(&cooked_channels).map_err(|e| corrupt(e.to_string()))?;
            bytes.extend_from_slice(&tail);
        }
        Ok(bytes)
    }

    /// The cooked payload (`docs/specs/52-motion-matching.md` § 4): deterministic, so two
    /// builds of the same inputs give the same bytes.
    ///
    /// # Errors
    ///
    /// [`MotionMatchError::CorruptDatabase`] when serialization fails (never for a built
    /// database).
    pub fn to_cooked_payload(&self) -> Result<Vec<u8>, MotionMatchError> {
        let mut bytes = self.cooked_unhashed_bytes()?;
        let mut hash = Fnv1a::new();
        hash.write(&bytes);
        bytes.extend_from_slice(&hash.finish().to_le_bytes());
        Ok(bytes)
    }

    /// The payload in the version-1 layout (eight weights, no contacts, no optional arrays):
    /// what a build before ADR-2858 cooked. Tests only; weights beyond the eight must be zero.
    #[cfg(test)]
    pub(crate) fn to_cooked_payload_v1(&self) -> Result<Vec<u8>, MotionMatchError> {
        let b = self.cooked_body();
        if b.schema.contacts.is_some() {
            return Err(corrupt("a database with contacts has no version-1 layout"));
        }
        let v1 = b.convert(
            1,
            |s| {
                let w = s.weights;
                CookedSchemaV1 {
                    root_joint: s.root_joint,
                    forward: s.forward,
                    feet: s.feet,
                    trajectory_times: s.trajectory_times,
                    history_times: s.history_times,
                    pose_joints: s.pose_joints,
                    sample_weights_trajectory: s.sample_weights_trajectory,
                    sample_weights_history: s.sample_weights_history,
                    weights: [w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]],
                    sample_rate: s.sample_rate,
                    normalization: s.normalization,
                }
            },
            |_| (),
        );
        hashed_payload(&v1)
    }

    /// The payload in the version-2 layout (no optional arrays): what a build before ADR-7817
    /// cooked. Tests only.
    #[cfg(test)]
    pub(crate) fn to_cooked_payload_v2(&self) -> Result<Vec<u8>, MotionMatchError> {
        hashed_payload(&self.cooked_body().convert(2, |s| s, |_| ()))
    }

    /// The payload in the version-3 layout (optional arrays, no host distance-clip list): what a
    /// build before ADR-13933 cooked. Arc lengths of clips that are not distance matched are
    /// dropped. Tests only.
    #[cfg(test)]
    pub(crate) fn to_cooked_payload_v3(&self) -> Result<Vec<u8>, MotionMatchError> {
        let flagged: Vec<bool> = self.clips.iter().map(|clip| clip.distance_matched).collect();
        let v3 = self.cooked_body().convert(
            3,
            |schema| schema,
            |paths| CookedPaths {
                arc_lengths: paths
                    .arc_lengths
                    .into_iter()
                    .filter(|arrays| flagged.get(arrays.clip as usize).copied().unwrap_or(false))
                    .collect(),
                clip_speed: paths.clip_speed,
            },
        );
        hashed_payload(&v3)
    }

    /// The payload in the version-4 layout (no custom feature channels): what a build before the
    /// channels were cooked wrote. Tests only; the database must have no custom channels.
    #[cfg(test)]
    pub(crate) fn to_cooked_payload_v4(&self) -> Result<Vec<u8>, MotionMatchError> {
        if !self.schema.custom_channels.is_empty() {
            return Err(corrupt("a database with custom channels has no version-4 layout"));
        }
        hashed_payload(&self.cooked_body().convert(4, |schema| schema, |paths| paths))
    }

    /// The payload's content hash: 64-bit FNV-1a over the cooked bytes before the hash (the
    /// value a cooked file stores in its last eight bytes).
    pub fn content_hash(&self) -> u64 {
        let mut hash = Fnv1a::new();
        if let Ok(bytes) = self.cooked_unhashed_bytes() {
            hash.write(&bytes);
        }
        hash.finish()
    }

    /// The `format_version` of a cooked payload (after checking its hash).
    ///
    /// # Errors
    ///
    /// [`MotionMatchError::CorruptDatabase`] for a short payload or a hash mismatch.
    pub fn cooked_payload_version(payload: &[u8]) -> Result<u32, MotionMatchError> {
        let body = checked_body(payload)?;
        postcard::take_from_bytes::<u32>(body)
            .map(|(v, _)| v)
            .map_err(|e| corrupt(e.to_string()))
    }

    /// Load a cooked payload: check the hash and the version, rebuild the normalized features
    /// and the tree, and verify the stored sample rows bit for bit.
    ///
    /// # Errors
    ///
    /// [`MotionMatchError::CorruptDatabase`] or [`MotionMatchError::UnsupportedFormatVersion`].
    #[tracing::instrument(target = "regia_animation", name = "motion_matching.load", skip_all)]
    pub fn from_cooked_payload(payload: &[u8]) -> Result<MotionDatabase, MotionMatchError> {
        let version = Self::cooked_payload_version(payload)?;
        let bytes = checked_body(payload)?;
        let (body, custom_channels): (CookedBody<CookedSchema, CookedPathsV4>, Vec<CustomChannelSchema>) =
            match version {
                1 => {
                    let old: CookedBody<CookedSchemaV1, ()> =
                        postcard::from_bytes(bytes).map_err(|e| corrupt(e.to_string()))?;
                    (
                        old.convert(1, CookedSchemaV1::upgrade, |()| CookedPathsV4::default()),
                        Vec::new(),
                    )
                }
                2 => {
                    let old: CookedBody<CookedSchema, ()> =
                        postcard::from_bytes(bytes).map_err(|e| corrupt(e.to_string()))?;
                    (
                        old.convert(2, |schema| schema, |()| CookedPathsV4::default()),
                        Vec::new(),
                    )
                }
                3 => {
                    let old: CookedBody<CookedSchema, CookedPaths> =
                        postcard::from_bytes(bytes).map_err(|e| corrupt(e.to_string()))?;
                    (
                        old.convert(
                            3,
                            |schema| schema,
                            |paths| CookedPathsV4 {
                                arc_lengths: paths.arc_lengths,
                                clip_speed: paths.clip_speed,
                                host_distance_clips: Vec::new(),
                            },
                        ),
                        Vec::new(),
                    )
                }
                4 => {
                    let (old, rest) =
                        postcard::take_from_bytes::<CookedBody<CookedSchema, CookedPathsV4>>(bytes)
                            .map_err(|e| corrupt(e.to_string()))?;
                    if !rest.is_empty() {
                        return Err(corrupt("a version-4 payload has bytes after its body"));
                    }
                    (old, Vec::new())
                }
                COOKED_MOTIONDB_VERSION => {
                    let (body, rest) =
                        postcard::take_from_bytes::<CookedBody<CookedSchema, CookedPathsV4>>(bytes)
                            .map_err(|e| corrupt(e.to_string()))?;
                    let channels = if rest.is_empty() {
                        Vec::new()
                    } else {
                        let (cooked_channels, tail) =
                            postcard::take_from_bytes::<Vec<CookedCustomChannel>>(rest)
                                .map_err(|e| corrupt(e.to_string()))?;
                        if !tail.is_empty() || cooked_channels.is_empty() {
                            return Err(corrupt("invalid trailing custom feature channel section"));
                        }
                        let mut out = Vec::with_capacity(cooked_channels.len());
                        for (i, ch) in cooked_channels.into_iter().enumerate() {
                            if ch.name.trim().is_empty() {
                                return Err(corrupt(format!("custom channel {i} has an empty name")));
                            }
                            if out.iter().any(|o: &CustomChannelSchema| o.name == ch.name) {
                                return Err(corrupt(format!("duplicate custom channel {:?}", ch.name)));
                            }
                            let dims = ch.dims as usize;
                            if dims == 0 || dims > MAX_CUSTOM_FEATURE_DIMS {
                                return Err(corrupt(format!(
                                    "custom channel {:?} has invalid dims {dims}",
                                    ch.name
                                )));
                            }
                            if !ch.is_vector && dims != 1 {
                                return Err(corrupt(format!(
                                    "scalar custom channel {:?} must have dims 1",
                                    ch.name
                                )));
                            }
                            if !(ch.weight.is_finite() && (0.0..=MAX_GROUP_WEIGHT).contains(&ch.weight)) {
                                return Err(corrupt(format!(
                                    "custom channel {:?} has invalid weight {}",
                                    ch.name, ch.weight
                                )));
                            }
                            out.push(CustomChannelSchema {
                                name: ch.name,
                                is_vector: ch.is_vector,
                                dims,
                                weight: ch.weight,
                            });
                        }
                        out
                    };
                    (body, channels)
                }
                found => {
                    return Err(MotionMatchError::UnsupportedFormatVersion {
                        found,
                        supported: COOKED_MOTIONDB_VERSION,
                    });
                }
            };
        let s = body.schema;
        let normalization = match s.normalization {
            0 => NormalizationMode::GroupDeviation,
            1 => NormalizationMode::PerDimension,
            2 => NormalizationMode::None,
            other => return Err(corrupt(format!("normalization code {other}"))),
        };
        let [rv, tp, td, fp, fv, th, pp, pv, fc, fph] = s.weights;
        let contacts =
            s.contacts.map(
                |(height_on, height_off, speed_on, speed_off, phase)| ContactSettings {
                    height_on,
                    height_off,
                    speed_on,
                    speed_off,
                    phase,
                },
            );
        if let Some(c) = &contacts {
            c.validate().map_err(|e| corrupt(e.to_string()))?;
        }
        let schema = FeatureSchema {
            root_joint: s.root_joint,
            forward: regia_core::math::Vec3::from_array(s.forward),
            feet: s.feet,
            trajectory_times: s.trajectory_times,
            sample_rate: s.sample_rate,
            weights: FeatureWeights {
                root_velocity: rv,
                trajectory_position: tp,
                trajectory_direction: td,
                foot_position: fp,
                foot_velocity: fv,
                trajectory_history: th,
                pose_position: pp,
                pose_velocity: pv,
                foot_contact: fc,
                foot_phase: fph,
            },
            history_times: s.history_times,
            pose_joints: s
                .pose_joints
                .into_iter()
                .map(|(joint, position, velocity, weight)| PoseJoint {
                    joint,
                    position,
                    velocity,
                    weight,
                })
                .collect(),
            sample_weights: SampleWeights {
                trajectory: s.sample_weights_trajectory,
                history: s.sample_weights_history,
            },
            normalization,
            contacts,
            custom_channels,
        };
        // The cooked schema never meets `FeatureSchema::validate` (it needs a skeleton), so the
        // rate every exclusion window and history step divides or multiplies by is checked here.
        if !schema.sample_rate.is_finite() || schema.sample_rate <= 0.0 {
            return Err(corrupt("the sample rate is not finite and positive"));
        }
        let dims = schema.dimensions();
        if dims > MAX_DIMENSIONS {
            return Err(corrupt("schema dimensions exceed MAX_DIMENSIONS"));
        }
        let frames = body.frames.len();
        if dims == 0
            || body.raw.len() != frames * dims
            || body.mean.len() != dims
            || body.scale.len() != dims
            || frames == 0
        {
            return Err(corrupt("feature arrays do not match the schema"));
        }
        let clips: Vec<ClipRange> = body
            .clips
            .into_iter()
            .map(|c| ClipRange {
                name: c.name,
                duration: c.duration,
                looping: c.looping,
                start: c.start as usize,
                frames: c.frames as usize,
                distance_matched: c.distance_matched,
                source: c.source as usize,
                mirrored: c.mirrored,
            })
            .collect();
        if clips.iter().any(|c| !c.duration.is_finite() || c.duration < 0.0) {
            return Err(corrupt("a clip range has a non-finite or negative duration"));
        }
        if clips.iter().any(|c| c.mirrored) && body.mirror.is_empty() {
            return Err(corrupt("a mirrored range without a mirror table"));
        }
        if body.mirror.iter().any(|&p| p as usize >= body.mirror.len()) {
            return Err(corrupt("mirror partner out of range"));
        }
        let mut next = 0usize;
        for c in &clips {
            if c.start != next || c.frames == 0 {
                return Err(corrupt("clip ranges are not contiguous"));
            }
            next += c.frames;
        }
        if next != frames {
            return Err(corrupt("clip ranges do not cover the frames"));
        }
        let frame_refs: Vec<FrameRef> = body
            .frames
            .into_iter()
            .map(|(clip, time)| FrameRef {
                clip: clip as usize,
                time,
            })
            .collect();
        if frame_refs
            .iter()
            .any(|f| f.clip >= clips.len() || !f.time.is_finite())
        {
            return Err(corrupt("a frame names a missing clip"));
        }
        let annotated = !body.meta_tags.is_empty();
        if annotated
            && (body.meta_tags.len() != frames
                || body.meta_bias.len() != frames
                || body.meta_flags.len() != frames)
        {
            return Err(corrupt("per-frame tag arrays do not match the frames"));
        }
        let meta: Vec<FrameMeta> = body
            .meta_tags
            .iter()
            .zip(&body.meta_bias)
            .zip(&body.meta_flags)
            .map(|((&tags, &bias), &flags)| FrameMeta { tags, bias, flags })
            .collect();
        let tags = TagTable::new(body.tag_names).map_err(|e| corrupt(e.to_string()))?;
        let mut features = body.raw.clone();
        for values in features.chunks_exact_mut(dims) {
            normalize_in_place(values, &body.mean, &body.scale);
        }
        for (i, &row) in body.sample_rows.iter().enumerate() {
            let row = row as usize;
            let stored = body.sample_values.get(i * dims..(i + 1) * dims);
            let recomputed = features.get(row * dims..(row + 1) * dims);
            let equal = match (stored, recomputed) {
                (Some(a), Some(b)) => a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits()),
                _ => false,
            };
            if !equal {
                return Err(corrupt(format!(
                    "normalized row {row} does not match the stored sample"
                )));
            }
        }
        let tree = KdTree::from_parts(body.kd, features.clone(), dims)
            .ok_or_else(|| corrupt("bad k-d tree arrays"))?;
        let mut tag_counts = [0u32; MAX_TAGS];
        if body.tag_counts.len() != MAX_TAGS {
            return Err(corrupt("tag counts"));
        }
        tag_counts.copy_from_slice(&body.tag_counts);
        let warnings = body
            .warnings
            .into_iter()
            .filter_map(|(clip, code)| BuildWarning::from_code(clip as usize, code))
            .collect();
        let paths = body.paths;
        if paths
            .host_distance_clips
            .iter()
            .any(|index| *index as usize >= clips.len())
        {
            return Err(corrupt("a host distance clip is out of range"));
        }
        if !paths.clip_speed.is_empty()
            && (paths.clip_speed.len() != frames
                || paths.clip_speed.iter().any(|v| !v.is_finite() || *v < 0.0))
        {
            return Err(corrupt("the clip-speed array does not match the frames"));
        }
        let host_distance_clips = paths.host_distance_clips;
        let mut arc_lengths: Vec<Option<ArcLengthArrays>> = Vec::new();
        for cooked in paths.arc_lengths {
            let clip = cooked.clip as usize;
            let allowed = clips
                .get(clip)
                .is_some_and(|range| range.distance_matched || host_distance_clips.contains(&(clip as u32)));
            if !allowed || clip < arc_lengths.len() {
                return Err(corrupt(
                    "arc lengths of a clip that is not distance matched, or out of order",
                ));
            }
            let range = &clips[clip];
            let arrays = ArcLengthArrays {
                distances: cooked.distances,
                speeds: cooked.speeds,
            };
            if !arrays.is_valid(range.frames) {
                return Err(corrupt(format!(
                    "the arc-length arrays of clip {clip} are malformed"
                )));
            }
            arc_lengths.resize(clip, None);
            arc_lengths.push(Some(arrays));
        }
        let custom_dev = if schema.custom_channels.is_empty() {
            Vec::new()
        } else {
            normalization_with_custom_dev(&schema, &body.raw, frames).2
        };
        let mut database = MotionDatabase {
            schema,
            clips,
            frames: frame_refs,
            raw: body.raw,
            features,
            mean: body.mean,
            scale: body.scale,
            tree,
            tags,
            meta,
            min_bias: body.min_bias,
            tag_counts,
            target_count: body.target_count as usize,
            median_jump_cost: std::sync::OnceLock::new(),
            force_brute_force: false,
            warnings,
            mirror: body.mirror,
            clip_speed: paths.clip_speed,
            arc_lengths,
            host_distance_clips,
            custom_dev,
        };
        if database.clip_speed.is_empty() {
            // Not stored (a payload before v3): the same values from the stored raw features.
            database.bake_clip_speeds();
        }
        Ok(database)
    }
}

/// The payload body after checking the trailing hash.
fn checked_body(payload: &[u8]) -> Result<&[u8], MotionMatchError> {
    if payload.len() < 9 {
        return Err(corrupt("payload too short"));
    }
    let (body, tail) = payload.split_at(payload.len() - 8);
    let mut stored = [0u8; 8];
    stored.copy_from_slice(tail);
    let mut hash = Fnv1a::new();
    hash.write(body);
    if hash.finish() != u64::from_le_bytes(stored) {
        return Err(corrupt("content hash mismatch"));
    }
    Ok(body)
}
