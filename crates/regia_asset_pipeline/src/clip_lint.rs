// SPDX-License-Identifier: MPL-2.0
//! Source and cooked clip diagnostics (ADR-8549).
//!
//! The check uses the glTF importer's split plan and the same channel classes that importer
//! keeps. It reports split ranges before [`regia_animation::clip::AnimationClip::slice`] clamps
//! them, finite and zero source rotations, unit cooked rotations, skeleton and morph
//! compatibility, and opt-in loop and root-motion tolerances.
//!
//! Unsupported-target rows follow [`crate::clip_lint::AnimationDelivery`]. A later plain-node
//! importer flips [`crate::clip_lint::AnimationDelivery::plain_node_transform`] and does not need
//! a second lint. The linter never
//! resamples, retargets, or rewrites source or cooked bytes. C-08 owns required clip names; this
//! module checks validity only.
//!
//! Quaternion policy follows the importer in `gltf_anim`: a finite, non-zero source rotation is
//! normalized on import (glTF 2.0 rotation and Appendix C). A zero-length quaternion is not safe
//! to normalize. Cubic in- and out-tangents are derivatives, not rotations. Cooked keys are
//! already imported, so a cooked rotation must be finite, non-zero, and unit.

use std::collections::BTreeSet;
use std::path::Path;

use gltf::animation::util::ReadOutputs;
use gltf::animation::{Interpolation, Property};
use regia_animation::clip::{AnimationClip, RootMotionMode, TrackCurve};
use regia_animation::cooked::load_cooked_clip;
use regia_core::math::{Quat, Vec3};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::content_lint::{ContentBudget, ContentError, ContentLimits};
use crate::gltf_anim::{ClipOptions, ClipRange, GltfAnimSettings, PlannedClip, SplitPlan, split_plan};
use crate::open_gltf_bounded;

const ZERO_LEN2: f32 = 1e-20;
const UNIT_EPSILON: f32 = 1e-3;
const RANGE_END_SLOP: f32 = 1e-4;
const RANGE_START_SLOP: f32 = 1e-6;
const FUZZ_KEY_CAP: usize = 64;
const DEFAULT_MAX_CHANNELS: usize = 100_000;
const DEFAULT_MAX_KEYS: usize = 4_000_000;
const DEFAULT_MAX_FINDINGS: usize = 10_000;

/// Which animation targets the importer will deliver.
///
/// The default matches today's importer: joint transforms and morph weights are delivered,
/// and a transform on a node that is not a skin joint is not. Recording stays complete either
/// way. Only [`ClipChannelRecord::supported`] and `clip_unsupported_target` change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnimationDelivery {
    /// TRS channels whose node is a skin joint.
    pub joint_transform: bool,
    /// Morph-weight channels.
    pub morph_weights: bool,
    /// TRS channels on nodes that are not skin joints.
    pub plain_node_transform: bool,
}

impl AnimationDelivery {
    /// Joint and morph delivery, with plain-node transforms off.
    #[must_use]
    pub const fn importer_default() -> Self {
        Self {
            joint_transform: true,
            morph_weights: true,
            plain_node_transform: false,
        }
    }
}

impl Default for AnimationDelivery {
    fn default() -> Self {
        Self::importer_default()
    }
}

/// Optional overlay for [`AnimationDelivery`]. Absent fields keep the importer default.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeliveryPatch {
    /// Replaces [`AnimationDelivery::joint_transform`] when set.
    pub joint_transform: Option<bool>,
    /// Replaces [`AnimationDelivery::morph_weights`] when set.
    pub morph_weights: Option<bool>,
    /// Replaces [`AnimationDelivery::plain_node_transform`] when set.
    pub plain_node_transform: Option<bool>,
}

impl DeliveryPatch {
    fn apply(self, base: AnimationDelivery) -> AnimationDelivery {
        AnimationDelivery {
            joint_transform: self.joint_transform.unwrap_or(base.joint_transform),
            morph_weights: self.morph_weights.unwrap_or(base.morph_weights),
            plain_node_transform: self.plain_node_transform.unwrap_or(base.plain_node_transform),
        }
    }
}

/// One authored class of clips, with optional loop and root-motion tolerances.
///
/// A tolerance of `None`, or a non-finite or negative tolerance, does not check that class.
/// The linter does not change keys to satisfy a tolerance.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipClassPolicy {
    /// Class label stored for the caller. It is not a rule id.
    pub class_name: String,
    /// Clip names this class covers. Match is exact against the planned clip name.
    pub clips: Vec<String>,
    /// Maximum radians between the first and last rotation values. `None` skips the check.
    pub loop_rotation_radians: Option<f32>,
    /// Maximum metres between the first and last translation values. `None` skips the check.
    pub root_motion_metres: Option<f32>,
}

/// Which clip and channel a call examines.
///
/// `None` examines every clip or channel. A set filter drops the other rows from the report
/// and from the work counters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipSelection {
    /// Planned clip name, or the glTF animation name.
    pub clip: Option<String>,
    /// Channel index in that animation, or track order in a cooked clip.
    pub channel: Option<usize>,
}

/// Budgets, delivery, split ranges, and opt-in class tolerances for one lint.
#[derive(Clone, Debug)]
pub struct ClipLintSettings {
    /// Importer capabilities. Unsupported targets stay in [`ClipLintReport::channels`].
    pub delivery: AnimationDelivery,
    /// File-wide split ranges. Same naming rules as the importer.
    pub ranges: Vec<ClipRange>,
    /// Per-animation rename, skip, and ranges. Same rules as the importer.
    pub clips: Vec<ClipOptions>,
    /// Opt-in loop and root-motion classes.
    pub classes: Vec<ClipClassPolicy>,
    /// Clip and channel filter.
    pub selection: ClipSelection,
    /// Maximum channels examined. Past this the call is [`ClipLintError`], not a short report.
    pub max_channels: usize,
    /// Maximum input and output samples admitted.
    pub max_keys: usize,
    /// Maximum findings. Past this the call is an error.
    pub max_findings: usize,
    /// When set, a joint index at or past this count is `clip_skeleton_incompatible`.
    pub joint_count: Option<u32>,
    /// When set, a morph target index at or past this count is `clip_morph_incompatible`.
    pub morph_target_count: Option<u32>,
    /// Root-motion mode the importer would tag. `None` does not check source root motion.
    pub root_motion: RootMotionMode,
}

impl Default for ClipLintSettings {
    fn default() -> Self {
        Self {
            delivery: AnimationDelivery::importer_default(),
            ranges: Vec::new(),
            clips: Vec::new(),
            classes: Vec::new(),
            selection: ClipSelection::default(),
            max_channels: DEFAULT_MAX_CHANNELS,
            max_keys: DEFAULT_MAX_KEYS,
            max_findings: DEFAULT_MAX_FINDINGS,
            joint_count: None,
            morph_target_count: None,
            root_motion: RootMotionMode::None,
        }
    }
}

impl ClipLintSettings {
    fn anim_settings(&self) -> GltfAnimSettings {
        GltfAnimSettings {
            forward: crate::Forward::Convert,
            scale: 1.0,
            root_motion: self.root_motion,
            ranges: self.ranges.clone(),
            clips: self.clips.clone(),
        }
    }

    fn root_active_for_source(&self) -> bool {
        self.root_motion != RootMotionMode::None
    }
}

/// One glTF range inside an agent `settings` object.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RangeRequest {
    /// Range suffix. Empty uses the importer's `{base}_{index}` name.
    #[serde(default)]
    pub name: String,
    /// Authored start in seconds.
    pub start: f32,
    /// Authored end in seconds.
    pub end: f32,
}

/// One per-animation entry inside an agent `settings` object.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipRequest {
    /// Animation name in the file (`anim_<index>` when the file omits it).
    pub animation: String,
    /// Drop the animation when true.
    #[serde(default)]
    pub skip: bool,
    /// Replacement clip name.
    #[serde(default)]
    pub name: Option<String>,
    /// Ranges that replace the file-wide list for this animation.
    #[serde(default)]
    pub ranges: Vec<RangeRequest>,
}

/// Agent `settings` object for [`crate::clip_lint`]. Unknown fields are refused.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClipLintRequest {
    /// Capability overlay. Omitted fields keep [`AnimationDelivery::importer_default`].
    pub delivery: DeliveryPatch,
    /// File-wide split ranges.
    pub ranges: Vec<RangeRequest>,
    /// Per-animation options.
    pub clips: Vec<ClipRequest>,
    /// Opt-in classes. Empty means no loop or root-motion check.
    pub classes: Vec<ClipClassPolicy>,
    /// Cooked or skin joint limit.
    pub joint_count: Option<u32>,
    /// Morph target limit.
    pub morph_target_count: Option<u32>,
    /// `none`, `xz`, `xyz`, or `yaw`.
    pub root_motion: Option<String>,
    /// Channel budget. Omitted uses the default.
    pub max_channels: Option<usize>,
    /// Key budget. Omitted uses the default.
    pub max_keys: Option<usize>,
    /// Finding budget. Omitted uses the default.
    pub max_findings: Option<usize>,
}

impl ClipLintRequest {
    /// Builds lint settings. `clip` and `channel` are the method's selection arguments.
    ///
    /// # Errors
    /// `root_motion` is set and is not `none`, `xz`, `xyz`, or `yaw`.
    pub fn into_settings(
        self,
        clip: Option<String>,
        channel: Option<usize>,
    ) -> Result<ClipLintSettings, ClipLintError> {
        let root_motion = match self.root_motion.as_deref() {
            None => RootMotionMode::None,
            Some("none") => RootMotionMode::None,
            Some("xz") => RootMotionMode::XZ,
            Some("xyz") => RootMotionMode::XYZ,
            Some("yaw") => RootMotionMode::Yaw,
            Some(other) => {
                return Err(ClipLintError::new(
                    "clip_lint_settings",
                    format!("root_motion `{other}` is not none, xz, xyz, or yaw"),
                ));
            }
        };
        let mut settings = ClipLintSettings {
            delivery: self.delivery.apply(AnimationDelivery::importer_default()),
            ranges: self
                .ranges
                .into_iter()
                .map(|range| ClipRange {
                    name: range.name,
                    start: range.start,
                    end: range.end,
                })
                .collect(),
            clips: self
                .clips
                .into_iter()
                .map(|clip| ClipOptions {
                    animation: clip.animation,
                    skip: clip.skip,
                    name: clip.name,
                    ranges: clip
                        .ranges
                        .into_iter()
                        .map(|range| ClipRange {
                            name: range.name,
                            start: range.start,
                            end: range.end,
                        })
                        .collect(),
                })
                .collect(),
            classes: self.classes,
            selection: ClipSelection { clip, channel },
            joint_count: self.joint_count,
            morph_target_count: self.morph_target_count,
            root_motion,
            ..ClipLintSettings::default()
        };
        if let Some(max_channels) = self.max_channels {
            settings.max_channels = max_channels;
        }
        if let Some(max_keys) = self.max_keys {
            settings.max_keys = max_keys;
        }
        if let Some(max_findings) = self.max_findings {
            settings.max_findings = max_findings;
        }
        Ok(settings)
    }
}

/// One channel the linter saw. Unsupported channels stay in the list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClipChannelRecord {
    /// GlTF animation name, or the cooked clip name.
    pub clip: String,
    /// Channel index in that animation.
    pub channel: usize,
    /// GlTF node, or the cooked joint. Absent when the index does not fit in `u32`.
    pub node: Option<u32>,
    /// `translation`, `rotation`, `scale`, or `weights`.
    pub property: String,
    /// False when [`AnimationDelivery`] does not deliver this target class.
    pub supported: bool,
    /// Input keys read for this channel.
    pub keys: usize,
}

/// One stable finding. `location` always contains `clip/` and `channel/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClipFinding {
    /// Rule id. Lowercase ASCII, digits, and `_`.
    pub code: String,
    /// `clip/{name}/channel/...`.
    pub location: String,
    /// Short explanation. Not a repair.
    pub message: String,
}

/// Admitted work. The same bytes produce the same counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ClipWork {
    /// Channels examined after the selection filter.
    pub channels: usize,
    /// Input and output samples admitted, or fuzz keys parsed.
    pub keys: usize,
    /// Findings kept on a successful report.
    pub findings: usize,
    /// `channels + keys + findings`. Deterministic for one input.
    pub allocations: usize,
}

/// A finished clip lint. [`Self::rewrote_source`] is always false.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClipLintReport {
    /// Rule rows. Empty is a clean result.
    pub findings: Vec<ClipFinding>,
    /// Every examined channel, including unsupported targets.
    pub channels: Vec<ClipChannelRecord>,
    /// Work counters.
    pub work: ClipWork,
    /// Always false. Resampling, retargeting, and loop edits stay manual.
    pub rewrote_source: bool,
}

/// A clip lint that did not produce a report.
#[derive(Debug)]
pub struct ClipLintError {
    code: &'static str,
    message: String,
}

impl ClipLintError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn limit(what: &str) -> Self {
        Self::new("clip_lint_limit", format!("clip lint limit exceeded: {what}"))
    }

    /// Stable lowercase reason: `clip_lint_limit`, `clip_lint_settings`, `clip_unreadable`,
    /// `content_lint_limit`, `content_lint_cancelled`, `content_lint_changed`, or `gltf_unreadable`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl std::fmt::Display for ClipLintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClipLintError {}

/// Evidence-key suffix so a cache written before clip lint, or before a default-delivery
/// change, is not reused.
#[must_use]
pub(crate) fn evidence_token() -> String {
    let delivery = AnimationDelivery::importer_default();
    format!(
        "clip-lint\njoint={}\nmorph={}\nplain={}",
        u8::from(delivery.joint_transform),
        u8::from(delivery.morph_weights),
        u8::from(delivery.plain_node_transform)
    )
}

/// Lints animations in a glTF or GLB file. Does not write the file.
///
/// # Errors
/// The file cannot be opened, a budget is exceeded, or the caller cancelled.
pub fn lint_gltf_clips(path: &Path, settings: &ClipLintSettings) -> Result<ClipLintReport, ClipLintError> {
    let never = || false;
    let mut budget = ContentBudget::new(ContentLimits::default(), &never);
    lint_gltf_clips_budget(path, settings, &mut budget)
}

/// [`lint_gltf_clips`] with the caller's admission budget.
///
/// # Errors
/// The file cannot be opened, a budget is exceeded, or the caller cancelled.
pub fn lint_gltf_clips_budget(
    path: &Path,
    settings: &ClipLintSettings,
    budget: &mut ContentBudget<'_>,
) -> Result<ClipLintReport, ClipLintError> {
    let (document, buffers) = open_gltf_bounded(path, budget).map_err(map_content)?;
    lint_document(&document, &buffers, settings, budget)
}

/// Source-lint entry: default clip settings under the source's resolved input limits.
pub(crate) fn lint_source_file(
    path: &Path,
    limits: &ContentLimits,
    cancelled: &dyn Fn() -> bool,
) -> Result<ClipLintReport, ClipLintError> {
    let mut budget = ContentBudget::new(limits.clone(), cancelled);
    lint_gltf_clips_budget(path, &ClipLintSettings::default(), &mut budget)
}

/// Lints one cooked clip. Versions the cooked loader accepts stay readable.
///
/// # Errors
/// The bytes are not a cooked clip this loader can read, or a budget is exceeded.
pub fn lint_cooked_clip(bytes: &[u8], settings: &ClipLintSettings) -> Result<ClipLintReport, ClipLintError> {
    let (_header, clip) = load_cooked_clip(bytes).map_err(|error| {
        ClipLintError::new("clip_unreadable", format!("cooked clip is unreadable: {error}"))
    })?;
    lint_loaded_clip(&clip, settings)
}

/// Bounded metadata fuzz. Never panics. Extra bytes are ignored. Missing key bytes are zero.
/// At most 64 keys are parsed. The report is always returned.
#[must_use]
pub fn lint_bounded_metadata(bytes: &[u8]) -> ClipLintReport {
    let mut findings = Vec::new();
    let mut channels = Vec::new();
    let declared = usize::from(bytes.first().copied().unwrap_or(0));
    let key_count = declared.min(FUZZ_KEY_CAP);
    let mut previous: Option<f32> = None;
    if key_count > 0 {
        channels.push(ClipChannelRecord {
            clip: "fuzz".to_owned(),
            channel: 0,
            node: Some(0),
            property: "rotation".to_owned(),
            supported: true,
            keys: key_count,
        });
    }
    for index in 0..key_count {
        let raw = fuzz_key(bytes, index);
        let time = f32_le(&raw, 0);
        let quat = [
            f32_le(&raw, 4),
            f32_le(&raw, 8),
            f32_le(&raw, 12),
            f32_le(&raw, 16),
        ];
        if !time.is_finite() || time < 0.0 || previous.is_some_and(|prev| time <= prev) {
            findings.push(ClipFinding {
                code: "clip_key_sequence".to_owned(),
                location: format!("clip/fuzz/channel/0/key/{index}"),
                message: "fuzz key time is non-finite, negative, or not increasing".to_owned(),
            });
        }
        if let Some(code) = quat_code(quat, false) {
            findings.push(ClipFinding {
                code: code.to_owned(),
                location: format!("clip/fuzz/channel/0/key/{index}"),
                message: "fuzz rotation failed the source quaternion check".to_owned(),
            });
        }
        previous = Some(time);
    }
    finish(channels, findings, key_count)
}

fn lint_document(
    document: &gltf::Document,
    buffers: &[gltf::buffer::Data],
    settings: &ClipLintSettings,
    budget: &mut ContentBudget<'_>,
) -> Result<ClipLintReport, ClipLintError> {
    let joints: BTreeSet<usize> = document
        .skins()
        .flat_map(|skin| skin.joints().map(|node| node.index()))
        .collect();
    let anim = settings.anim_settings();
    let mut acc = Acc::new(settings);
    for animation in document.animations() {
        budget.checkpoint().map_err(map_content)?;
        examine_animation(&mut acc, budget, &animation, buffers, &joints, document, &anim)?;
    }
    Ok(acc.finish())
}

fn examine_animation(
    acc: &mut Acc<'_>,
    budget: &mut ContentBudget<'_>,
    animation: &gltf::Animation<'_>,
    buffers: &[gltf::buffer::Data],
    joints: &BTreeSet<usize>,
    document: &gltf::Document,
    anim: &GltfAnimSettings,
) -> Result<(), ClipLintError> {
    let anim_name = animation_name(animation);
    let plan = split_plan(&anim_name, anim);
    if !animation_selected(&acc.settings.selection, &anim_name, &plan) {
        return Ok(());
    }
    let store_motion = motion_requested(acc.settings, &anim_name, &plan);
    let mut motion = MotionSink::default();
    for (channel_index, channel) in animation.channels().enumerate() {
        if acc
            .settings
            .selection
            .channel
            .is_some_and(|want| want != channel_index)
        {
            continue;
        }
        examine_channel(
            acc,
            budget,
            &ChannelCtx {
                anim_name: &anim_name,
                channel_index,
                joints,
                document,
            },
            &channel,
            buffers,
            store_motion,
            &mut motion,
        )?;
    }
    let rotations = motion.rotations;
    let translations = motion.translations;
    if acc.settings.selection.channel.is_none() {
        range_findings(acc, &anim_name, &plan)?;
    }
    let root_active = acc.settings.root_active_for_source();
    for planned in planned_clips(&plan) {
        if !range_name_selected(&acc.settings.selection, &anim_name, &planned.name) {
            continue;
        }
        apply_classes(
            acc,
            &planned.name,
            &rotations,
            &translations,
            planned.start,
            planned.end,
            root_active,
        )?;
    }
    Ok(())
}

struct MorphShape {
    count: usize,
    consistent: bool,
    has_mesh: bool,
}

fn morph_shape(node: &gltf::Node<'_>) -> MorphShape {
    let Some(mesh) = node.mesh() else {
        return MorphShape {
            count: 0,
            consistent: false,
            has_mesh: false,
        };
    };
    let counts: Vec<usize> = mesh
        .primitives()
        .map(|primitive| primitive.morph_targets().count())
        .collect();
    let first = counts.first().copied().unwrap_or(0);
    let consistent = counts.is_empty() || counts.iter().all(|count| *count == first);
    let weight_len = mesh.weights().map(|weights| weights.len()).unwrap_or(0);
    let count = if counts.is_empty() {
        weight_len
    } else {
        first.max(weight_len)
    };
    MorphShape {
        count,
        consistent,
        has_mesh: true,
    }
}

fn joint_ordinal(document: &gltf::Document, node: usize) -> Option<u32> {
    for skin in document.skins() {
        for (index, joint) in skin.joints().enumerate() {
            if joint.index() == node {
                return u32::try_from(index).ok();
            }
        }
    }
    None
}

struct ChannelCtx<'a> {
    anim_name: &'a str,
    channel_index: usize,
    joints: &'a BTreeSet<usize>,
    document: &'a gltf::Document,
}

#[derive(Default)]
struct MotionSink {
    saw_rotation: bool,
    saw_translation: bool,
    rotations: Vec<(f32, [f32; 4])>,
    translations: Vec<(f32, [f32; 3])>,
}

fn examine_channel(
    acc: &mut Acc<'_>,
    budget: &mut ContentBudget<'_>,
    ctx: &ChannelCtx<'_>,
    channel: &gltf::animation::Channel<'_>,
    buffers: &[gltf::buffer::Data],
    store_motion: bool,
    motion: &mut MotionSink,
) -> Result<(), ClipLintError> {
    budget.checkpoint().map_err(map_content)?;
    let target = channel.target();
    let node = target.node();
    let node_index = node.index();
    let property = target.property();
    let property_name = property_name(property);
    let sampler = channel.sampler();
    let declared_in = sampler.input().count();
    let declared_out = sampler.output().count();
    acc.charge_channel()?;
    acc.charge_keys(declared_in)?;
    acc.charge_keys(declared_out)?;
    let cubic = sampler.interpolation() == Interpolation::CubicSpline;
    let factor = if cubic { 3 } else { 1 };
    let weights = property == Property::MorphTargetWeights;
    let morph = morph_shape(&node);
    let joint = joint_ordinal(ctx.document, node_index);
    let is_joint = ctx.joints.contains(&node_index);
    let supported = channel_supported(property, is_joint, &acc.settings.delivery);
    let kept = channel_kept(property, is_joint, &morph, &acc.settings.delivery);
    let reader = channel.reader(|buffer| buffers.get(buffer.index()).map(|data| data.0.as_slice()));
    let times: Vec<f32> = reader
        .read_inputs()
        .map(|inputs| inputs.take(declared_in.saturating_add(1)).collect::<Vec<f32>>())
        .unwrap_or_default();
    note_times(acc, ctx, &times, declared_in, kept)?;
    note_output_count(acc, ctx, declared_in, declared_out, factor, weights, &morph)?;
    if weights {
        note_morph_compat(acc, ctx, &morph)?;
    }
    if let Some(index) = joint
        && let Some(limit) = acc.settings.joint_count
        && index >= limit
    {
        acc.finding(
            "clip_skeleton_incompatible",
            format!("clip/{}/channel/{}", ctx.anim_name, ctx.channel_index),
            format!("joint {index} is outside the target skeleton of {limit}"),
        )?;
    }
    if !supported {
        acc.finding(
            "clip_unsupported_target",
            format!("clip/{}/channel/{}", ctx.anim_name, ctx.channel_index),
            format!("{property_name} on node {node_index} is outside the importer delivery policy"),
        )?;
    }
    if property == Property::Rotation {
        let values: Vec<[f32; 4]> = match reader.read_outputs() {
            Some(ReadOutputs::Rotations(values)) => {
                values.into_f32().take(declared_out.saturating_add(1)).collect()
            }
            _ => Vec::new(),
        };
        if values.len() != declared_out {
            acc.finding(
                "clip_key_sequence",
                loc_key(ctx.anim_name, ctx.channel_index, 0),
                "rotation output count does not match the accessor",
            )?;
        }
        note_rotations(acc, ctx, &times, &values, cubic)?;
        if store_motion && !motion.saw_rotation {
            motion.saw_rotation = true;
            motion.rotations = rotation_values(&times, &values, cubic);
        }
    } else if property == Property::Translation && store_motion && !motion.saw_translation {
        let values: Vec<[f32; 3]> = match reader.read_outputs() {
            Some(ReadOutputs::Translations(values)) => values.take(declared_out.saturating_add(1)).collect(),
            _ => Vec::new(),
        };
        motion.saw_translation = true;
        motion.translations = translation_values(&times, &values, cubic);
    }
    acc.channels.push(ClipChannelRecord {
        clip: ctx.anim_name.to_owned(),
        channel: ctx.channel_index,
        node: u32::try_from(node_index).ok(),
        property: property_name.to_owned(),
        supported,
        keys: times.len(),
    });
    Ok(())
}

fn note_times(
    acc: &mut Acc<'_>,
    ctx: &ChannelCtx<'_>,
    times: &[f32],
    declared_in: usize,
    kept: bool,
) -> Result<(), ClipLintError> {
    if times.len() != declared_in {
        acc.finding(
            "clip_key_sequence",
            loc_key(ctx.anim_name, ctx.channel_index, 0),
            "channel input count does not match the accessor",
        )?;
    }
    if times.is_empty() {
        return acc.finding(
            "clip_key_sequence",
            loc_key(ctx.anim_name, ctx.channel_index, 0),
            "channel input times are empty",
        );
    }
    let mut previous = None;
    for (index, time) in times.iter().copied().enumerate() {
        if !time.is_finite() || time < 0.0 || previous.is_some_and(|prev| time <= prev) {
            acc.finding(
                "clip_key_sequence",
                loc_key(ctx.anim_name, ctx.channel_index, index),
                "channel input time is non-finite, negative, or not increasing",
            )?;
        }
        if kept && time.is_finite() {
            acc.duration = acc.duration.max(time);
        }
        previous = Some(time);
    }
    Ok(())
}

fn note_output_count(
    acc: &mut Acc<'_>,
    ctx: &ChannelCtx<'_>,
    declared_in: usize,
    declared_out: usize,
    factor: usize,
    weights: bool,
    morph: &MorphShape,
) -> Result<(), ClipLintError> {
    if weights && (!morph.has_mesh || !morph.consistent || morph.count == 0) {
        return Ok(());
    }
    let multiplier = if weights { morph.count } else { 1 };
    let expected = declared_in
        .checked_mul(factor)
        .and_then(|count| count.checked_mul(multiplier));
    if expected != Some(declared_out) {
        acc.finding(
            "clip_key_sequence",
            loc_key(ctx.anim_name, ctx.channel_index, 0),
            "channel output count does not match its keys",
        )?;
    }
    Ok(())
}

fn note_morph_compat(
    acc: &mut Acc<'_>,
    ctx: &ChannelCtx<'_>,
    morph: &MorphShape,
) -> Result<(), ClipLintError> {
    let past = acc
        .settings
        .morph_target_count
        .is_some_and(|limit| morph.count > usize::try_from(limit).unwrap_or(usize::MAX));
    if !morph.has_mesh || !morph.consistent || morph.count == 0 || past {
        acc.finding(
            "clip_morph_incompatible",
            format!("clip/{}/channel/{}", ctx.anim_name, ctx.channel_index),
            "weights channel does not match the mesh morph targets",
        )?;
    }
    Ok(())
}

fn note_rotations(
    acc: &mut Acc<'_>,
    ctx: &ChannelCtx<'_>,
    times: &[f32],
    values: &[[f32; 4]],
    cubic: bool,
) -> Result<(), ClipLintError> {
    if cubic {
        for (key, _) in times.iter().enumerate() {
            let base = key.saturating_mul(3);
            for slot in [0, 2] {
                if let Some(tangent) = values.get(base + slot)
                    && tangent.iter().any(|component| !component.is_finite())
                {
                    acc.finding(
                        "clip_quaternion_nonfinite",
                        loc_key(ctx.anim_name, ctx.channel_index, key),
                        "cubic rotation tangent is non-finite",
                    )?;
                }
            }
            if let Some(value) = values.get(base + 1)
                && let Some(code) = quat_code(*value, false)
            {
                acc.finding(
                    code,
                    loc_key(ctx.anim_name, ctx.channel_index, key),
                    quat_message(code),
                )?;
            }
        }
        return Ok(());
    }
    for (key, _) in times.iter().enumerate() {
        if let Some(value) = values.get(key)
            && let Some(code) = quat_code(*value, false)
        {
            acc.finding(
                code,
                loc_key(ctx.anim_name, ctx.channel_index, key),
                quat_message(code),
            )?;
        }
    }
    Ok(())
}

fn range_findings(acc: &mut Acc<'_>, anim_name: &str, plan: &SplitPlan) -> Result<(), ClipLintError> {
    let SplitPlan::Ranges(ranges) = plan else {
        return Ok(());
    };
    for planned in ranges {
        if !range_name_selected(&acc.settings.selection, anim_name, &planned.name) {
            continue;
        }
        let (Some(start), Some(end)) = (planned.start, planned.end) else {
            continue;
        };
        if range_out(start, end, acc.duration) {
            acc.finding(
                "clip_range_out_of_range",
                format!("clip/{}/channel/range", planned.name),
                format!(
                    "split {start}..{end} is outside the kept-channel duration {}",
                    acc.duration
                ),
            )?;
        }
    }
    Ok(())
}

fn lint_loaded_clip(
    clip: &AnimationClip,
    settings: &ClipLintSettings,
) -> Result<ClipLintReport, ClipLintError> {
    if settings
        .selection
        .clip
        .as_ref()
        .is_some_and(|name| name != &clip.name)
    {
        return Ok(empty_report());
    }
    let mut acc = Acc::new(settings);
    if !clip.duration.is_finite() && settings.selection.channel.is_none() {
        acc.finding(
            "clip_duration_keys",
            format!("clip/{}/channel/duration", clip.name),
            "cooked clip duration is non-finite",
        )?;
    }
    let mut index = 0usize;
    let mut motion = MotionSink::default();
    let mut max_time = 0.0f32;
    for track in &clip.tracks {
        let selected = settings.selection.channel.is_none_or(|want| want == index);
        if selected {
            examine_joint_track(&mut acc, clip, track, index, &mut max_time, &mut motion)?;
        }
        index += 1;
    }
    for track in &clip.morph_tracks {
        let selected = settings.selection.channel.is_none_or(|want| want == index);
        if selected {
            examine_morph_track(&mut acc, clip, track, index, &mut max_time)?;
        }
        index += 1;
    }
    if settings.selection.channel.is_none() && clip.duration + RANGE_END_SLOP < max_time {
        acc.finding(
            "clip_duration_keys",
            format!("clip/{}/channel/duration", clip.name),
            "cooked duration is shorter than the last key",
        )?;
    }
    let root_active = clip.root_motion.is_some() || settings.root_motion != RootMotionMode::None;
    apply_classes(
        &mut acc,
        &clip.name,
        &motion.rotations,
        &motion.translations,
        None,
        None,
        root_active,
    )?;
    Ok(acc.finish())
}

fn examine_joint_track(
    acc: &mut Acc<'_>,
    clip: &AnimationClip,
    track: &regia_animation::clip::JointTrack,
    index: usize,
    max_time: &mut f32,
    motion: &mut MotionSink,
) -> Result<(), ClipLintError> {
    acc.charge_channel()?;
    acc.charge_keys(curve_key_count(&track.rotations))?;
    acc.charge_keys(curve_key_count(&track.translations))?;
    acc.charge_keys(curve_key_count(&track.scales))?;
    if let Some(limit) = acc.settings.joint_count
        && track.joint >= limit
    {
        acc.finding(
            "clip_skeleton_incompatible",
            format!("clip/{}/channel/{}", clip.name, track.joint),
            format!("joint {} is outside the target skeleton of {limit}", track.joint),
        )?;
    }
    note_curve_times(
        acc,
        &clip.name,
        track.joint as usize,
        &track.rotations,
        max_time,
        true,
    )?;
    note_curve_times(
        acc,
        &clip.name,
        track.joint as usize,
        &track.translations,
        max_time,
        false,
    )?;
    note_curve_times(
        acc,
        &clip.name,
        track.joint as usize,
        &track.scales,
        max_time,
        false,
    )?;
    note_cooked_quats(acc, &clip.name, track.joint, &track.rotations)?;
    if !motion.saw_rotation {
        motion.saw_rotation = true;
        motion.rotations = cooked_quat_samples(&track.rotations);
    }
    if !motion.saw_translation {
        motion.saw_translation = true;
        motion.translations = cooked_vec3_samples(&track.translations);
    }
    let rotation_keys = curve_key_count(&track.rotations);
    acc.channels.push(ClipChannelRecord {
        clip: clip.name.clone(),
        channel: index,
        node: Some(track.joint),
        property: "rotation".to_owned(),
        supported: acc.settings.delivery.joint_transform,
        keys: rotation_keys,
    });
    if !acc.settings.delivery.joint_transform {
        acc.finding(
            "clip_unsupported_target",
            format!("clip/{}/channel/{}", clip.name, track.joint),
            "cooked joint transform is outside the importer delivery policy",
        )?;
    }
    Ok(())
}

fn examine_morph_track(
    acc: &mut Acc<'_>,
    clip: &AnimationClip,
    track: &regia_animation::clip::MorphTrack,
    index: usize,
    max_time: &mut f32,
) -> Result<(), ClipLintError> {
    acc.charge_channel()?;
    let keys = curve_key_count(&track.weights);
    acc.charge_keys(keys)?;
    note_curve_times(acc, &clip.name, index, &track.weights, max_time, false)?;
    let past = acc
        .settings
        .morph_target_count
        .is_some_and(|limit| track.target >= limit);
    if past {
        acc.finding(
            "clip_morph_incompatible",
            format!("clip/{}/channel/morph-{}/key/0", clip.name, track.target),
            format!("morph target {} is outside the target mesh", track.target),
        )?;
    }
    let supported = acc.settings.delivery.morph_weights;
    acc.channels.push(ClipChannelRecord {
        clip: clip.name.clone(),
        channel: index,
        node: track.node.as_ref().map(|node| node.index),
        property: "weights".to_owned(),
        supported,
        keys,
    });
    if !supported {
        acc.finding(
            "clip_unsupported_target",
            format!("clip/{}/channel/morph-{}", clip.name, track.target),
            "cooked morph weights are outside the importer delivery policy",
        )?;
    }
    Ok(())
}

fn note_curve_times<T: Copy>(
    acc: &mut Acc<'_>,
    clip_name: &str,
    channel: usize,
    curve: &TrackCurve<T>,
    max_time: &mut f32,
    rotation: bool,
) -> Result<(), ClipLintError> {
    let TrackCurve::Animated { times, values, .. } = curve else {
        return Ok(());
    };
    if times.len() != values.len() {
        let location = if rotation {
            format!("clip/{clip_name}/channel/{channel}/key/0")
        } else {
            format!("clip/{clip_name}/channel/{channel}")
        };
        acc.finding(
            "clip_duration_keys",
            location,
            "cooked key times and values differ in length",
        )?;
    }
    let mut previous = None;
    for (index, time) in times.iter().copied().enumerate() {
        if time.is_finite() {
            *max_time = max_time.max(time);
        }
        if rotation && (!time.is_finite() || time < 0.0 || previous.is_some_and(|prev| time <= prev)) {
            acc.finding(
                "clip_key_sequence",
                format!("clip/{clip_name}/channel/{channel}/key/{index}"),
                "cooked key time is non-finite, negative, or not increasing",
            )?;
        }
        previous = Some(time);
    }
    Ok(())
}

fn note_cooked_quats(
    acc: &mut Acc<'_>,
    clip_name: &str,
    joint: u32,
    curve: &TrackCurve<Quat>,
) -> Result<(), ClipLintError> {
    match curve {
        TrackCurve::Static(value) => {
            if let Some(code) = quat_code(quat_parts(*value), true) {
                acc.finding(
                    code,
                    format!("clip/{clip_name}/channel/{joint}/key/0"),
                    quat_message(code),
                )?;
            }
        }
        TrackCurve::Animated { values, .. } => {
            for (index, value) in values.iter().copied().enumerate() {
                if let Some(code) = quat_code(quat_parts(value), true) {
                    acc.finding(
                        code,
                        format!("clip/{clip_name}/channel/{joint}/key/{index}"),
                        quat_message(code),
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn apply_classes(
    acc: &mut Acc<'_>,
    clip_name: &str,
    rotations: &[(f32, [f32; 4])],
    translations: &[(f32, [f32; 3])],
    start: Option<f32>,
    end: Option<f32>,
    root_active: bool,
) -> Result<(), ClipLintError> {
    for class in &acc.settings.classes {
        if !class.clips.iter().any(|name| name == clip_name) {
            continue;
        }
        if let Some(tolerance) = class.loop_rotation_radians
            && tolerance.is_finite()
            && tolerance >= 0.0
            && let Some((first, last)) = window_ends(rotations, start, end, quat_usable)
            && quat_angle(first, last) > tolerance
        {
            acc.finding(
                "clip_loop_tolerance",
                format!("clip/{clip_name}/channel/loop"),
                format!("class {} loop gap exceeds {tolerance} radians", class.class_name),
            )?;
        }
        if root_active
            && let Some(tolerance) = class.root_motion_metres
            && tolerance.is_finite()
            && tolerance >= 0.0
            && let Some((first, last)) = window_ends(translations, start, end, vec3_usable)
            && vec3_distance(first, last) > tolerance
        {
            acc.finding(
                "clip_root_motion_tolerance",
                format!("clip/{clip_name}/channel/root"),
                format!(
                    "class {} root motion exceeds {tolerance} metres",
                    class.class_name
                ),
            )?;
        }
    }
    Ok(())
}

struct Acc<'a> {
    settings: &'a ClipLintSettings,
    channels: Vec<ClipChannelRecord>,
    findings: Vec<ClipFinding>,
    work_channels: usize,
    work_keys: usize,
    duration: f32,
}

impl<'a> Acc<'a> {
    fn new(settings: &'a ClipLintSettings) -> Self {
        Self {
            settings,
            channels: Vec::new(),
            findings: Vec::new(),
            work_channels: 0,
            work_keys: 0,
            duration: 0.0,
        }
    }

    fn charge_channel(&mut self) -> Result<(), ClipLintError> {
        charge(
            &mut self.work_channels,
            1,
            self.settings.max_channels,
            "max_channels",
        )
    }

    fn charge_keys(&mut self, count: usize) -> Result<(), ClipLintError> {
        charge(&mut self.work_keys, count, self.settings.max_keys, "max_keys")
    }

    fn finding(
        &mut self,
        code: &str,
        location: String,
        message: impl Into<String>,
    ) -> Result<(), ClipLintError> {
        let next = self
            .findings
            .len()
            .checked_add(1)
            .ok_or_else(|| ClipLintError::limit("max_findings"))?;
        if next > self.settings.max_findings {
            return Err(ClipLintError::limit("max_findings"));
        }
        self.findings.push(ClipFinding {
            code: code.to_owned(),
            location,
            message: message.into(),
        });
        Ok(())
    }

    fn finish(self) -> ClipLintReport {
        finish(self.channels, self.findings, self.work_keys)
    }
}

fn charge(counter: &mut usize, amount: usize, max: usize, label: &str) -> Result<(), ClipLintError> {
    let next = counter
        .checked_add(amount)
        .ok_or_else(|| ClipLintError::limit(label))?;
    if next > max {
        return Err(ClipLintError::limit(label));
    }
    *counter = next;
    Ok(())
}

fn finish(channels: Vec<ClipChannelRecord>, findings: Vec<ClipFinding>, keys: usize) -> ClipLintReport {
    let work_channels = channels.len();
    let work_findings = findings.len();
    ClipLintReport {
        findings,
        channels,
        work: ClipWork {
            channels: work_channels,
            keys,
            findings: work_findings,
            allocations: work_channels.saturating_add(keys).saturating_add(work_findings),
        },
        rewrote_source: false,
    }
}

fn empty_report() -> ClipLintReport {
    finish(Vec::new(), Vec::new(), 0)
}

fn animation_name(animation: &gltf::Animation<'_>) -> String {
    animation
        .name()
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("anim_{}", animation.index()))
}

fn animation_selected(selection: &ClipSelection, anim_name: &str, plan: &SplitPlan) -> bool {
    let Some(want) = &selection.clip else {
        return true;
    };
    if want == anim_name {
        return true;
    }
    planned_clips(plan).iter().any(|planned| &planned.name == want)
}

fn range_name_selected(selection: &ClipSelection, anim_name: &str, planned: &str) -> bool {
    match &selection.clip {
        None => true,
        Some(want) => want == anim_name || want == planned,
    }
}

fn planned_clips(plan: &SplitPlan) -> Vec<PlannedClip> {
    match plan {
        SplitPlan::Skip => Vec::new(),
        SplitPlan::Whole(planned) => vec![planned.clone()],
        SplitPlan::Ranges(ranges) => ranges.clone(),
    }
}

fn motion_requested(settings: &ClipLintSettings, anim_name: &str, plan: &SplitPlan) -> bool {
    let planned = planned_clips(plan);
    let names: Vec<&str> = std::iter::once(anim_name)
        .chain(planned.iter().map(|clip| clip.name.as_str()))
        .collect();
    settings.classes.iter().any(|class| {
        let named = class
            .clips
            .iter()
            .any(|clip| names.iter().any(|name| name == clip));
        named && (class.loop_rotation_radians.is_some() || class.root_motion_metres.is_some())
    })
}

fn channel_supported(property: Property, is_joint: bool, delivery: &AnimationDelivery) -> bool {
    match property {
        Property::MorphTargetWeights => delivery.morph_weights,
        Property::Translation | Property::Rotation | Property::Scale => {
            if is_joint {
                delivery.joint_transform
            } else {
                delivery.plain_node_transform
            }
        }
    }
}

fn channel_kept(
    property: Property,
    is_joint: bool,
    morph: &MorphShape,
    delivery: &AnimationDelivery,
) -> bool {
    match property {
        Property::MorphTargetWeights => {
            delivery.morph_weights && morph.has_mesh && morph.consistent && morph.count > 0
        }
        Property::Translation | Property::Rotation | Property::Scale => {
            if is_joint {
                delivery.joint_transform
            } else {
                delivery.plain_node_transform
            }
        }
    }
}

fn property_name(property: Property) -> &'static str {
    match property {
        Property::Translation => "translation",
        Property::Rotation => "rotation",
        Property::Scale => "scale",
        Property::MorphTargetWeights => "weights",
    }
}

fn range_out(start: f32, end: f32, duration: f32) -> bool {
    !start.is_finite()
        || !end.is_finite()
        || start < -RANGE_START_SLOP
        || start > end
        || end > duration + RANGE_END_SLOP
}

fn quat_code(value: [f32; 4], unit: bool) -> Option<&'static str> {
    if value.iter().any(|component| !component.is_finite()) {
        return Some("clip_quaternion_nonfinite");
    }
    let len2 = value.iter().map(|component| component * component).sum::<f32>();
    if len2 < ZERO_LEN2 {
        return Some("clip_quaternion_zero");
    }
    if unit && (len2.sqrt() - 1.0).abs() > UNIT_EPSILON {
        return Some("clip_quaternion_non_unit");
    }
    None
}

fn quat_message(code: &str) -> String {
    match code {
        "clip_quaternion_nonfinite" => "rotation is non-finite".to_owned(),
        "clip_quaternion_zero" => "rotation length is zero and cannot be normalized".to_owned(),
        "clip_quaternion_non_unit" => "cooked rotation is not a unit quaternion".to_owned(),
        _ => "rotation needs review".to_owned(),
    }
}

fn quat_usable(value: &[f32; 4]) -> bool {
    quat_code(*value, false).is_none()
}

fn vec3_usable(value: &[f32; 3]) -> bool {
    value.iter().all(|component| component.is_finite())
}

fn quat_angle(a: [f32; 4], b: [f32; 4]) -> f32 {
    Quat::from_xyzw(a[0], a[1], a[2], a[3]).angle_between(Quat::from_xyzw(b[0], b[1], b[2], b[3]))
}

fn vec3_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let delta = Vec3::new(a[0] - b[0], a[1] - b[1], a[2] - b[2]);
    delta.length()
}

fn window_ends<T: Copy>(
    samples: &[(f32, T)],
    start: Option<f32>,
    end: Option<f32>,
    usable: impl Fn(&T) -> bool,
) -> Option<(T, T)> {
    let mut count = 0usize;
    let mut first: Option<(f32, T)> = None;
    let mut last: Option<(f32, T)> = None;
    for &(time, value) in samples {
        if !time.is_finite() || !usable(&value) {
            continue;
        }
        if start.is_some_and(|start| !start.is_finite() || time < start) {
            continue;
        }
        if end.is_some_and(|end| !end.is_finite() || time > end) {
            continue;
        }
        count += 1;
        match first {
            Some((at, _)) if time >= at => {}
            _ => first = Some((time, value)),
        }
        match last {
            Some((at, _)) if time < at => {}
            _ => last = Some((time, value)),
        }
    }
    if count < 2 {
        return None;
    }
    Some((first?.1, last?.1))
}

fn loc_key(clip: &str, channel: usize, key: usize) -> String {
    format!("clip/{clip}/channel/{channel}/key/{key}")
}

fn rotation_values(times: &[f32], values: &[[f32; 4]], cubic: bool) -> Vec<(f32, [f32; 4])> {
    let mut out = Vec::new();
    for (index, time) in times.iter().copied().enumerate() {
        let slot = if cubic {
            index.saturating_mul(3).saturating_add(1)
        } else {
            index
        };
        if let Some(value) = values.get(slot) {
            out.push((time, *value));
        }
    }
    out
}

fn translation_values(times: &[f32], values: &[[f32; 3]], cubic: bool) -> Vec<(f32, [f32; 3])> {
    let mut out = Vec::new();
    for (index, time) in times.iter().copied().enumerate() {
        let slot = if cubic {
            index.saturating_mul(3).saturating_add(1)
        } else {
            index
        };
        if let Some(value) = values.get(slot) {
            out.push((time, *value));
        }
    }
    out
}

fn curve_key_count<T>(curve: &TrackCurve<T>) -> usize {
    match curve {
        TrackCurve::Static(_) => 1,
        TrackCurve::Animated { times, .. } => times.len(),
    }
}

fn cooked_quat_samples(curve: &TrackCurve<Quat>) -> Vec<(f32, [f32; 4])> {
    match curve {
        TrackCurve::Static(value) => vec![(0.0, quat_parts(*value))],
        TrackCurve::Animated { times, values, .. } => times
            .iter()
            .copied()
            .zip(values.iter().copied().map(quat_parts))
            .collect(),
    }
}

fn cooked_vec3_samples(curve: &TrackCurve<Vec3>) -> Vec<(f32, [f32; 3])> {
    match curve {
        TrackCurve::Static(value) => vec![(0.0, [value.x, value.y, value.z])],
        TrackCurve::Animated { times, values, .. } => times
            .iter()
            .copied()
            .zip(values.iter().map(|value| [value.x, value.y, value.z]))
            .collect(),
    }
}

fn quat_parts(value: Quat) -> [f32; 4] {
    [value.x, value.y, value.z, value.w]
}

fn fuzz_key(bytes: &[u8], index: usize) -> [u8; 20] {
    let start = 1usize.saturating_add(index.saturating_mul(20));
    let mut raw = [0u8; 20];
    if let Some(slice) = bytes.get(start..) {
        let n = slice.len().min(raw.len());
        raw[..n].copy_from_slice(&slice[..n]);
    }
    raw
}

fn f32_le(raw: &[u8; 20], offset: usize) -> f32 {
    let mut buf = [0u8; 4];
    buf.copy_from_slice(&raw[offset..offset + 4]);
    f32::from_le_bytes(buf)
}

fn map_content(error: ContentError) -> ClipLintError {
    let code = match &error {
        ContentError::Limit(_) => "content_lint_limit",
        ContentError::Cancelled => "content_lint_cancelled",
        ContentError::Changed(_) => "content_lint_changed",
        ContentError::Invalid(_) | ContentError::Io(_) => "gltf_unreadable",
    };
    ClipLintError::new(code, error.to_string())
}

/// Parses JSON into `T`. Present so callers can name the settings error in one place.
///
/// # Errors
/// The JSON does not match `T`.
pub fn parse_settings<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, ClipLintError> {
    serde_json::from_value(value).map_err(|error| ClipLintError::new("clip_lint_settings", error.to_string()))
}
