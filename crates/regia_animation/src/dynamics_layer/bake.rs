// SPDX-License-Identifier: MPL-2.0
//! Animation layer stack evaluation, deterministic baking of dynamics layers to ordinary keys,
//! layer flattening (`InDestKeys`, `UnionKeys`, `AllFrames`), and canonical bake byte hashing
//! (ADR-14316).

use std::collections::BTreeSet;

use regia_phys_core::float::{canonical, det_clamp, det_max, det_max_f64};
use regia_phys_core::linalg::Quaternion;
use serde::{Deserialize, Serialize};

use crate::clip::{AnimationClip, JointTrack, TrackCurve};
use crate::pose::Pose;
use crate::skeleton::Skeleton;

use super::shape_guess::{
    anim_quat, anim_vec3, phys_quat, phys_vec3, strict_lerp, strict_sample_clip, strict_slerp,
};
use super::sim::{DynamicsWorldState, preview_gizmos};
use super::types::{
    BakeOptions, DynamicsBodyKind, DynamicsGizmo, DynamicsLayerError, DynamicsLayerSpec, FlattenMode,
    LayerBlendMode,
};

/// A standard keyframe layer in an [`AnimLayerStack`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeyframeLayer {
    /// Keyed animation tracks on this layer.
    pub clip: AnimationClip,
}

/// A physics dynamics layer in an [`AnimLayerStack`].
///
/// When `enabled` is false, `DynamicsLayer::world` is always `None` and evaluating the layer
/// costs nothing.
#[derive(Clone, Debug)]
pub struct DynamicsLayer {
    /// Authored specification (settings, bodies, articulations, wind fields, joints).
    pub spec: DynamicsLayerSpec,
    /// Independent physics world instance (`None` whenever disabled or not yet stepped).
    world: Option<DynamicsWorldState>,
    /// Accumulated runtime time for fixed-step stepping during live playback.
    accumulator: f32,
}

impl PartialEq for DynamicsLayer {
    fn eq(&self, other: &Self) -> bool {
        self.spec == other.spec
    }
}

impl DynamicsLayer {
    /// Create a new dynamics layer from `spec` with no allocated physics world.
    #[must_use]
    pub fn new(spec: DynamicsLayerSpec) -> Self {
        Self {
            spec,
            world: None,
            accumulator: 0.0,
        }
    }

    /// True if this layer currently holds an instantiated `regia_phys_core::World`.
    #[must_use]
    pub fn has_world(&self) -> bool {
        self.world.is_some()
    }

    /// Borrow the active physics world state if instantiated.
    #[must_use]
    pub fn world_state(&self) -> Option<&DynamicsWorldState> {
        self.world.as_ref()
    }

    /// Drop any active physics world and reset the fixed-step accumulator.
    pub fn reset_world(&mut self) {
        self.world = None;
        self.accumulator = 0.0;
    }

    /// Step this layer deterministically over `delta_secs` using its fixed step (`1 / step_hz`).
    ///
    /// If `enabled` is false, drops any live world immediately and leaves `pose` untouched.
    pub fn step_runtime(
        &mut self,
        enabled: bool,
        weight: f32,
        blend_mode: LayerBlendMode,
        skeleton: &Skeleton,
        pose: &mut Pose,
        delta_secs: f32,
    ) -> Result<(), DynamicsLayerError> {
        if !enabled {
            self.reset_world();
            return Ok(());
        }
        let _span = tracing::debug_span!("dynamics_layer_runtime").entered();
        let dt = self.spec.settings.fixed_dt();
        if self.world.is_none() {
            self.world = Some(DynamicsWorldState::build(&self.spec, skeleton, pose)?);
            self.accumulator = 0.0;
        }
        let input = pose.clone();
        if delta_secs.is_finite() && delta_secs > 0.0 {
            // Clamp huge frame hiccups to at most 8 fixed steps to avoid spiral of death.
            let clamped = if delta_secs > dt * 8.0 {
                dt * 8.0
            } else {
                delta_secs
            };
            self.accumulator += clamped;
        }
        if let Some(world) = self.world.as_mut() {
            let mut stepped = false;
            while self.accumulator + 1e-6 >= dt {
                self.accumulator = det_max(self.accumulator - dt, 0.0);
                world.step_once(skeleton, &input, pose, weight, blend_mode);
                stepped = true;
            }
            if !stepped {
                let globals = super::shape_guess::strict_rig_transforms(skeleton, &input);
                world.write_pose(skeleton, &input, &globals, pose, weight, blend_mode);
            }
        }
        Ok(())
    }

    /// Return current viewport gizmos for this layer (empty if `enabled == false` or
    /// `!spec.settings.show_gizmos`).
    #[must_use]
    pub fn gizmos(&self, enabled: bool, skeleton: &Skeleton, pose: &Pose) -> Vec<DynamicsGizmo> {
        if !enabled || !self.spec.settings.show_gizmos {
            return Vec::new();
        }
        match &self.world {
            Some(world) => world.gizmos(&self.spec),
            None => preview_gizmos(&self.spec, skeleton, pose),
        }
    }
}

/// Payload of a single layer in an [`AnimLayerStack`].
#[derive(Clone, Debug, PartialEq)]
pub enum AnimLayerKind {
    /// Keyframe clip layer.
    Keyframe(KeyframeLayer),
    /// Physics dynamics layer (independent `regia_phys_core::World`).
    Dynamics(DynamicsLayer),
}

/// One layer in an [`AnimLayerStack`]. Bottom layers evaluate first; upper layers compose over them.
#[derive(Clone, Debug, PartialEq)]
pub struct AnimLayer {
    /// Layer display name.
    pub name: String,
    /// Enable toggle; disabled layers contribute nothing and own no physics world.
    pub enabled: bool,
    /// Editable toggle (used by editor keying workflows).
    pub editable: bool,
    /// Layer weight in `[0, 1]`.
    pub weight: f32,
    /// How this layer combines with the result of layers below it.
    pub blend_mode: LayerBlendMode,
    /// Layer payload (keyframe or dynamics).
    pub kind: AnimLayerKind,
}

impl AnimLayer {
    /// Create a keyframe layer wrapping `clip`.
    #[must_use]
    pub fn keyframe(name: impl Into<String>, clip: AnimationClip) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            editable: true,
            weight: 1.0,
            blend_mode: LayerBlendMode::Blend,
            kind: AnimLayerKind::Keyframe(KeyframeLayer { clip }),
        }
    }

    /// Create an additive polish keyframe layer wrapping `clip`.
    #[must_use]
    pub fn additive_keyframe(name: impl Into<String>, clip: AnimationClip) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            editable: true,
            weight: 1.0,
            blend_mode: LayerBlendMode::Additive,
            kind: AnimLayerKind::Keyframe(KeyframeLayer { clip }),
        }
    }

    /// Create a dynamics layer from `spec`.
    #[must_use]
    pub fn dynamics(name: impl Into<String>, spec: DynamicsLayerSpec) -> Self {
        Self {
            name: name.into(),
            enabled: true,
            editable: true,
            weight: 1.0,
            blend_mode: LayerBlendMode::Blend,
            kind: AnimLayerKind::Dynamics(DynamicsLayer::new(spec)),
        }
    }

    /// Enable or disable this layer. Disabling a dynamics layer immediately drops its physics world.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled && let AnimLayerKind::Dynamics(dyn_layer) = &mut self.kind {
            dyn_layer.reset_world();
        }
    }

    /// True if this layer is a dynamics layer.
    #[must_use]
    pub fn is_dynamics(&self) -> bool {
        matches!(self.kind, AnimLayerKind::Dynamics(_))
    }

    /// Borrow the dynamics layer payload if this is a dynamics layer.
    #[must_use]
    pub fn as_dynamics(&self) -> Option<&DynamicsLayer> {
        match &self.kind {
            AnimLayerKind::Dynamics(d) => Some(d),
            AnimLayerKind::Keyframe(_) => None,
        }
    }

    /// Mutably borrow the dynamics layer payload if this is a dynamics layer.
    #[must_use]
    pub fn as_dynamics_mut(&mut self) -> Option<&mut DynamicsLayer> {
        match &mut self.kind {
            AnimLayerKind::Dynamics(d) => Some(d),
            AnimLayerKind::Keyframe(_) => None,
        }
    }
}

/// Ordered vertical stack of animation layers (bottom `layers[0]` evaluated first, top last).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnimLayerStack {
    /// Layers from bottom (base) to top (polish).
    pub layers: Vec<AnimLayer>,
}

/// Result of a deterministic bake or flatten operation.
#[derive(Clone, Debug, PartialEq)]
pub struct BakeResult {
    /// The baked animation clip containing ordinary joint key tracks.
    pub clip: AnimationClip,
    /// Number of key frames written per joint track.
    pub key_frame_count: usize,
    /// Number of physics steps simulated across all active dynamics layers.
    pub simulated_steps: u64,
    /// Deterministic 64-bit FNV-1a hash over [`clip_canonical_key_bytes`]`(&clip)`.
    pub canonical_key_hash: u64,
}

impl AnimLayerStack {
    /// Create an empty stack.
    #[must_use]
    pub fn new() -> Self {
        Self { layers: Vec::new() }
    }

    /// Push a layer onto the top of the stack and return its index.
    pub fn push(&mut self, layer: AnimLayer) -> usize {
        let idx = self.layers.len();
        self.layers.push(layer);
        idx
    }

    /// Find a layer index by name.
    #[must_use]
    pub fn find_index(&self, name: &str) -> Option<usize> {
        self.layers.iter().position(|l| l.name == name)
    }

    /// Reset all dynamics worlds in the stack (e.g. after editing specs or seeking to frame 0).
    pub fn reset_all_worlds(&mut self) {
        for layer in &mut self.layers {
            if let AnimLayerKind::Dynamics(d) = &mut layer.kind {
                d.reset_world();
            }
        }
    }

    /// Evaluate the entire stack deterministically from `options.start_frame` through
    /// `options.end_frame` (inclusive), baking every enabled layer up to `top_layer_inclusive`
    /// into ordinary keys.
    ///
    /// Every enabled dynamics layer in `0..=top_layer_inclusive` spins up a fresh
    /// `regia_phys_core::World` in `Mode::Strict` and steps at its own fixed `1 / step_hz` rate
    /// (never frame time). Disabled dynamics layers allocate no world and execute nothing.
    pub fn bake_up_to(
        &self,
        skeleton: &Skeleton,
        top_layer_inclusive: usize,
        options: &BakeOptions,
    ) -> Result<BakeResult, DynamicsLayerError> {
        options.validate()?;
        if top_layer_inclusive >= self.layers.len() {
            return Err(DynamicsLayerError::new(
                "unknown_layer",
                format!(
                    "layer index {top_layer_inclusive} out of range ({})",
                    self.layers.len()
                ),
            ));
        }

        let target_times = collect_bake_times(&self.layers[..=top_layer_inclusive], options, None);
        let (clip, simulated_steps) = evaluate_and_record_clip(
            skeleton,
            &self.layers[..=top_layer_inclusive],
            options,
            &target_times,
        )?;
        let canonical_key_hash = clip_canonical_key_hash(&clip);
        Ok(BakeResult {
            key_frame_count: target_times.len(),
            simulated_steps,
            canonical_key_hash,
            clip,
        })
    }

    /// Deterministically bake the entire stack (all layers from bottom to top, including polish
    /// layers above any dynamics layers) to a single [`AnimationClip`].
    pub fn bake_stack(
        &self,
        skeleton: &Skeleton,
        options: &BakeOptions,
    ) -> Result<BakeResult, DynamicsLayerError> {
        if self.layers.is_empty() {
            return Err(DynamicsLayerError::new(
                "unknown_layer",
                "animation layer stack is empty",
            ));
        }
        self.bake_up_to(skeleton, self.layers.len() - 1, options)
    }

    /// Bake a single dynamics layer at `layer_index` to a regular [`KeyframeLayer`] clip,
    /// evaluating the layers below it as its input, and replace that layer in place.
    ///
    /// The stored layer keeps only its affected joint tracks at full-weight Blend. The returned
    /// result contains the full evaluated prefix for preview clips and composite metrics.
    pub fn bake_dynamics_layer_in_place(
        &mut self,
        skeleton: &Skeleton,
        layer_index: usize,
        options: &BakeOptions,
    ) -> Result<BakeResult, DynamicsLayerError> {
        let Some(layer) = self.layers.get(layer_index) else {
            return Err(DynamicsLayerError::new(
                "unknown_layer",
                format!("no layer at index {layer_index}"),
            ));
        };
        if !layer.is_dynamics() {
            return Err(DynamicsLayerError::new(
                "not_dynamics_layer",
                format!("layer {:?} is not a dynamics layer", layer.name),
            ));
        }
        let owned = affected_joints(skeleton, &self.layers[layer_index..=layer_index]);
        let result = self.bake_up_to(skeleton, layer_index, options)?;
        let mut stored_clip = result.clip.clone();
        stored_clip.tracks.retain(|track| owned.contains(&track.joint));
        let old_name = self.layers[layer_index].name.clone();
        let old_enabled = self.layers[layer_index].enabled;
        self.layers[layer_index] = AnimLayer {
            name: old_name,
            enabled: old_enabled,
            editable: true,
            // The recorded pose already includes the original weight and blend operation.
            weight: 1.0,
            blend_mode: LayerBlendMode::Blend,
            kind: AnimLayerKind::Keyframe(KeyframeLayer { clip: stored_clip }),
        };
        Ok(result)
    }

    /// Flatten `layer_index` into the destination layer directly below it (`layer_index - 1`),
    /// turning the combined result (whether dynamics or keyframe) into ordinary keys on the
    /// destination layer and removing `layer_index`.
    ///
    /// Supports non-editable layers and dynamics layers. The stored destination keeps the union
    /// of the two layers' affected joints; the returned result contains the full evaluated prefix.
    pub fn flatten_layer_down(
        &mut self,
        skeleton: &Skeleton,
        layer_index: usize,
        options: &BakeOptions,
    ) -> Result<BakeResult, DynamicsLayerError> {
        options.validate()?;
        if layer_index == 0 || layer_index >= self.layers.len() {
            return Err(DynamicsLayerError::new(
                "cannot_flatten",
                format!("layer index {layer_index} has no destination layer below it"),
            ));
        }
        let dest_index = layer_index - 1;
        let target_times = collect_bake_times(&self.layers[..=layer_index], options, Some(dest_index));
        let (clip, simulated_steps) =
            evaluate_and_record_clip(skeleton, &self.layers[..=layer_index], options, &target_times)?;
        let canonical_key_hash = clip_canonical_key_hash(&clip);

        let owned = affected_joints(skeleton, &self.layers[dest_index..=layer_index]);
        let mut stored_clip = clip.clone();
        stored_clip.tracks.retain(|track| owned.contains(&track.joint));
        let dest_name = self.layers[dest_index].name.clone();
        self.layers[dest_index] = AnimLayer {
            name: dest_name,
            enabled: true,
            editable: true,
            weight: 1.0,
            blend_mode: LayerBlendMode::Blend,
            kind: AnimLayerKind::Keyframe(KeyframeLayer { clip: stored_clip }),
        };
        self.layers.remove(layer_index);

        Ok(BakeResult {
            key_frame_count: target_times.len(),
            simulated_steps,
            canonical_key_hash,
            clip,
        })
    }
}

fn affected_joints(skeleton: &Skeleton, layers: &[AnimLayer]) -> BTreeSet<u32> {
    let mut joints = BTreeSet::new();
    for layer in layers
        .iter()
        .filter(|layer| layer.enabled && det_clamp(layer.weight, 0.0, 1.0) > 0.0)
    {
        match &layer.kind {
            AnimLayerKind::Keyframe(keys) => joints.extend(keys.clip.tracks.iter().map(|track| track.joint)),
            AnimLayerKind::Dynamics(dynamics) => {
                for body in &dynamics.spec.bodies {
                    if body.kind != DynamicsBodyKind::Kinematic
                        && let Some(joint) = skeleton.joint_index(&body.joint)
                    {
                        joints.insert(joint);
                    }
                }
                for articulation in &dynamics.spec.articulations {
                    for link in &articulation.links {
                        if let Some(joint) = skeleton.joint_index(&link.joint) {
                            joints.insert(joint);
                        }
                    }
                }
            }
        }
    }
    joints
}

/// Produce canonical, platform-independent little-endian IEEE-754 bytes for every joint track in
/// `clip` (normalizing `-0.0` to `+0.0` and NaN to canonical NaN via `regia_phys_core::float::canonical`).
///
/// Used by cross-architecture determinism tests (`x86_64` vs `aarch64` under `qemu-aarch64`).
#[must_use]
pub fn clip_canonical_key_bytes(clip: &AnimationClip) -> Vec<u8> {
    let mut out = Vec::new();
    let push_f32 = |buf: &mut Vec<u8>, v: f32| {
        buf.extend_from_slice(&canonical(v).to_bits().to_le_bytes());
    };

    push_f32(&mut out, clip.duration);
    push_f32(&mut out, clip.sample_rate);
    out.extend_from_slice(&(clip.tracks.len() as u32).to_le_bytes());

    let mut sorted_indices: Vec<usize> = (0..clip.tracks.len()).collect();
    sorted_indices.sort_by_key(|&i| clip.tracks[i].joint);

    for idx in sorted_indices {
        let track = &clip.tracks[idx];
        out.extend_from_slice(&track.joint.to_le_bytes());
        write_vec3_curve(&mut out, &track.translations);
        write_quat_curve(&mut out, &track.rotations);
        write_vec3_curve(&mut out, &track.scales);
    }
    out
}

/// Deterministic 64-bit FNV-1a hash of [`clip_canonical_key_bytes`].
#[must_use]
pub fn clip_canonical_key_hash(clip: &AnimationClip) -> u64 {
    let bytes = clip_canonical_key_bytes(clip);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn write_vec3_curve(out: &mut Vec<u8>, curve: &TrackCurve<regia_core::math::Vec3>) {
    match curve {
        TrackCurve::Static(v) => {
            out.push(0);
            for c in [v.x, v.y, v.z] {
                out.extend_from_slice(&canonical(c).to_bits().to_le_bytes());
            }
        }
        TrackCurve::Animated { times, values, .. } => {
            out.push(1);
            out.extend_from_slice(&(times.len() as u32).to_le_bytes());
            for (&t, v) in times.iter().zip(values) {
                out.extend_from_slice(&canonical(t).to_bits().to_le_bytes());
                for c in [v.x, v.y, v.z] {
                    out.extend_from_slice(&canonical(c).to_bits().to_le_bytes());
                }
            }
        }
    }
}

// det-scan: allow(simd_type): clip storage only; quaternion arithmetic uses scalar Quaternion (ADR-14419).
fn write_quat_curve(out: &mut Vec<u8>, curve: &TrackCurve<regia_core::math::Quat>) {
    match curve {
        TrackCurve::Static(q) => {
            out.push(0);
            let q = canonical_quat_sign(phys_quat(*q));
            for c in [q.v.x, q.v.y, q.v.z, q.s] {
                out.extend_from_slice(&canonical(c).to_bits().to_le_bytes());
            }
        }
        TrackCurve::Animated { times, values, .. } => {
            out.push(1);
            out.extend_from_slice(&(times.len() as u32).to_le_bytes());
            for (&t, q) in times.iter().zip(values) {
                out.extend_from_slice(&canonical(t).to_bits().to_le_bytes());
                let q = canonical_quat_sign(phys_quat(*q));
                for c in [q.v.x, q.v.y, q.v.z, q.s] {
                    out.extend_from_slice(&canonical(c).to_bits().to_le_bytes());
                }
            }
        }
    }
}

fn canonical_quat_sign(q: Quaternion) -> Quaternion {
    if q.s < 0.0
        || (q.s == 0.0 && q.v.x < 0.0)
        || (q.s == 0.0 && q.v.x == 0.0 && q.v.y < 0.0)
        || (q.s == 0.0 && q.v.x == 0.0 && q.v.y == 0.0 && q.v.z < 0.0)
    {
        Quaternion::new(-q.v, -q.s)
    } else {
        q
    }
}

fn frame_to_time(frame: u32, fps: f32) -> f32 {
    (f64::from(frame) / f64::from(fps)) as f32
}

fn collect_clip_key_times(clip: &AnimationClip, t_min: f32, t_max: f32, out: &mut BTreeSet<u32>) {
    let mut insert_time = |t: f32| {
        if t.is_finite() && t >= t_min - 1e-5 && t <= t_max + 1e-5 {
            out.insert(canonical(det_max(t, 0.0)).to_bits());
        }
    };
    for track in &clip.tracks {
        if let TrackCurve::Animated { times, .. } = &track.translations {
            for &t in times {
                insert_time(t);
            }
        }
        if let TrackCurve::Animated { times, .. } = &track.rotations {
            for &t in times {
                insert_time(t);
            }
        }
        if let TrackCurve::Animated { times, .. } = &track.scales {
            for &t in times {
                insert_time(t);
            }
        }
    }
}

fn collect_bake_times(layers: &[AnimLayer], options: &BakeOptions, dest_index: Option<usize>) -> Vec<f32> {
    let t_start = frame_to_time(options.start_frame, options.clip_fps);
    let t_end = frame_to_time(options.end_frame, options.clip_fps);

    let all_frames = |interval: u32, offset: u32| -> Vec<f32> {
        let step = interval.max(1);
        let phase = offset % step;
        let mut times = Vec::new();
        for f in options.start_frame..=options.end_frame {
            if (f - options.start_frame) % step == phase {
                times.push(frame_to_time(f, options.clip_fps));
            }
        }
        if times.is_empty() {
            times.push(t_start);
        }
        times
    };

    match options.mode {
        FlattenMode::AllFrames { interval, offset } => all_frames(interval, offset),
        FlattenMode::InDestKeys => {
            let mut bits = BTreeSet::new();
            if let Some(di) = dest_index
                && let Some(AnimLayerKind::Keyframe(kf)) = layers.get(di).map(|l| &l.kind)
            {
                collect_clip_key_times(&kf.clip, t_start, t_end, &mut bits);
            }
            if bits.is_empty() {
                all_frames(1, 0)
            } else {
                let mut times: Vec<f32> = bits.into_iter().map(f32::from_bits).collect();
                times.sort_by(|a, b| a.total_cmp(b));
                times
            }
        }
        FlattenMode::UnionKeys => {
            let has_dynamics = layers.iter().any(|l| l.enabled && l.is_dynamics());
            if has_dynamics {
                // Dynamics layers produce continuous motion every frame; union with existing keys.
                let mut bits = BTreeSet::new();
                for t in all_frames(1, 0) {
                    bits.insert(canonical(t).to_bits());
                }
                for layer in layers {
                    if let AnimLayerKind::Keyframe(kf) = &layer.kind {
                        collect_clip_key_times(&kf.clip, t_start, t_end, &mut bits);
                    }
                }
                let mut times: Vec<f32> = bits.into_iter().map(f32::from_bits).collect();
                times.sort_by(|a, b| a.total_cmp(b));
                times
            } else {
                let mut bits = BTreeSet::new();
                for layer in layers {
                    if let AnimLayerKind::Keyframe(kf) = &layer.kind {
                        collect_clip_key_times(&kf.clip, t_start, t_end, &mut bits);
                    }
                }
                if bits.is_empty() {
                    all_frames(1, 0)
                } else {
                    let mut times: Vec<f32> = bits.into_iter().map(f32::from_bits).collect();
                    times.sort_by(|a, b| a.total_cmp(b));
                    times
                }
            }
        }
    }
}

/// Per-dynamics-layer runner state during stack baking.
struct DynRunner {
    step_hz: f32,
    next_step: u64,
    world: Option<DynamicsWorldState>,
}

/// Evaluate a slice of layers strictly in bottom-to-top order over `target_times` and record
/// an [`AnimationClip`].
///
/// Each enabled dynamics layer owns its own independent `DynamicsWorldState` stepped at its
/// configured `step_hz` in `Mode::Strict` (never at variable frame time).
fn evaluate_and_record_clip(
    skeleton: &Skeleton,
    layers: &[AnimLayer],
    options: &BakeOptions,
    target_times: &[f32],
) -> Result<(AnimationClip, u64), DynamicsLayerError> {
    let _span = tracing::debug_span!("dynamics_layer_bake").entered();
    let bind = skeleton.bind_pose_pose();
    let n_joints = skeleton.len();
    let t_start = frame_to_time(options.start_frame, options.clip_fps);
    let t_end = frame_to_time(options.end_frame, options.clip_fps);

    // Bound actual solver work independently of output-key density and requested sample rate.
    let mut step_budget = 0.0_f64;
    let duration = det_max_f64(
        f64::from(target_times.last().copied().unwrap_or(t_start)) - f64::from(t_start),
        0.0,
    );
    for layer in layers.iter().filter(|layer| layer.enabled) {
        if let AnimLayerKind::Dynamics(dynamics) = &layer.kind {
            dynamics.spec.settings.validate()?;
            step_budget += (duration * f64::from(dynamics.spec.settings.step_hz) + 1e-4).floor();
        }
    }
    if step_budget > 1_000_000.0 {
        return Err(DynamicsLayerError::new(
            "bad_range",
            "bake exceeds the 1000000 total physics-step limit",
        ));
    }

    let mut runners: Vec<Option<DynRunner>> = layers
        .iter()
        .map(|l| match &l.kind {
            AnimLayerKind::Dynamics(d) if l.enabled => Some(DynRunner {
                step_hz: d.spec.settings.step_hz,
                next_step: 0,
                world: None,
            }),
            _ => None,
        })
        .collect();

    // Pre-initialize each enabled dynamics layer at `t_start` in bottom-to-top order.
    let mut pose_at_start = bind.clone();
    let mut scratch = bind.clone();
    for (i, layer) in layers.iter().enumerate() {
        if !layer.enabled {
            continue;
        }
        match &layer.kind {
            AnimLayerKind::Keyframe(kf) => {
                apply_keyframe_layer(
                    skeleton,
                    &bind,
                    kf,
                    t_start,
                    layer.weight,
                    layer.blend_mode,
                    &mut pose_at_start,
                    &mut scratch,
                );
            }
            AnimLayerKind::Dynamics(d) => {
                let world = DynamicsWorldState::build(&d.spec, skeleton, &pose_at_start)?;
                if let Some(runner) = runners[i].as_mut() {
                    runner.world = Some(world);
                }
            }
        }
    }

    let mut recorded_times: Vec<f32> = Vec::with_capacity(target_times.len());
    let mut recorded_translations: Vec<Vec<regia_core::math::Vec3>> =
        vec![Vec::with_capacity(target_times.len()); n_joints];
    // det-scan: allow(simd_type): clip storage only; quaternion arithmetic uses scalar Quaternion (ADR-14419).
    let mut recorded_rotations: Vec<Vec<regia_core::math::Quat>> =
        vec![Vec::with_capacity(target_times.len()); n_joints];
    let mut recorded_scales: Vec<Vec<regia_core::math::Vec3>> =
        vec![Vec::with_capacity(target_times.len()); n_joints];

    let mut total_steps: u64 = 0;
    let mut current_pose = bind.clone();

    for &t in target_times {
        // Advance every world in chronological order, breaking simultaneous-step ties by
        // layer order. Recording fewer keys cannot expose a future lower-layer pose to a drive.
        loop {
            let elapsed = det_max_f64(f64::from(t) - f64::from(t_start), 0.0);
            let next = runners
                .iter()
                .enumerate()
                .filter_map(|(i, runner)| {
                    let runner = runner.as_ref()?;
                    Some((i, (runner.next_step + 1) as f64 / f64::from(runner.step_hz)))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
            let Some((i, offset)) = next else { break };
            let Some(runner) = runners[i].as_ref() else { break };
            let due = (elapsed * f64::from(runner.step_hz) + 1e-4).floor() as u64;
            if runner.next_step >= due {
                break;
            }
            let step_time = t_start + offset as f32;
            let input = eval_below_at_time(skeleton, &bind, &layers[..i], &runners[..i], step_time);
            if let Some(runner) = runners[i].as_mut()
                && let Some(world) = runner.world.as_mut()
            {
                let mut output = input.clone();
                world.step_once(
                    skeleton,
                    &input,
                    &mut output,
                    layers[i].weight,
                    layers[i].blend_mode,
                );
                runner.next_step += 1;
                total_steps += 1;
            }
        }
        current_pose.clone_from(&bind);
        for (i, layer) in layers.iter().enumerate() {
            if !layer.enabled {
                continue;
            }
            match &layer.kind {
                AnimLayerKind::Keyframe(kf) => {
                    apply_keyframe_layer(
                        skeleton,
                        &bind,
                        kf,
                        t,
                        layer.weight,
                        layer.blend_mode,
                        &mut current_pose,
                        &mut scratch,
                    );
                }
                AnimLayerKind::Dynamics(_) => {
                    if let Some(runner) = runners[i].as_ref()
                        && let Some(world) = runner.world.as_ref()
                    {
                        let input_now = current_pose.clone();
                        let globals = super::shape_guess::strict_rig_transforms(skeleton, &input_now);
                        world.write_pose(
                            skeleton,
                            &input_now,
                            &globals,
                            &mut current_pose,
                            layer.weight,
                            layer.blend_mode,
                        );
                    }
                }
            }
        }

        let key_t = canonical(det_max(t - t_start, 0.0));
        recorded_times.push(key_t);
        for j in 0..n_joints {
            recorded_translations[j].push(current_pose.translations[j]);
            recorded_rotations[j].push(current_pose.rotations[j]);
            recorded_scales[j].push(current_pose.scales[j]);
        }
    }

    let duration = canonical(det_max(t_end - t_start, 0.0));
    let mut clip = AnimationClip::empty(&options.clip_name, duration);
    clip.sample_rate = options.clip_fps;

    for j in 0..n_joints {
        let t_curve = build_vec3_curve(&recorded_times, &recorded_translations[j]);
        let r_curve = build_quat_curve(&recorded_times, &recorded_rotations[j]);
        let s_curve = build_vec3_curve(&recorded_times, &recorded_scales[j]);
        clip.tracks.push(JointTrack {
            joint: j as u32,
            translations: t_curve,
            rotations: r_curve,
            scales: s_curve,
        });
    }

    Ok((clip, total_steps))
}

fn eval_below_at_time(
    skeleton: &Skeleton,
    bind: &Pose,
    below: &[AnimLayer],
    runners_below: &[Option<DynRunner>],
    time: f32,
) -> Pose {
    let mut pose = bind.clone();
    let mut scratch = bind.clone();
    for (idx, layer) in below.iter().enumerate() {
        if !layer.enabled {
            continue;
        }
        match &layer.kind {
            AnimLayerKind::Keyframe(kf) => {
                apply_keyframe_layer(
                    skeleton,
                    bind,
                    kf,
                    time,
                    layer.weight,
                    layer.blend_mode,
                    &mut pose,
                    &mut scratch,
                );
            }
            AnimLayerKind::Dynamics(_) => {
                if let Some(world) = runners_below
                    .get(idx)
                    .and_then(|r| r.as_ref())
                    .and_then(|r| r.world.as_ref())
                {
                    let input = pose.clone();
                    let globals = super::shape_guess::strict_rig_transforms(skeleton, &input);
                    world.write_pose(
                        skeleton,
                        &input,
                        &globals,
                        &mut pose,
                        layer.weight,
                        layer.blend_mode,
                    );
                }
            }
        }
    }
    pose
}

#[allow(clippy::too_many_arguments)]
fn apply_keyframe_layer(
    skeleton: &Skeleton,
    bind: &Pose,
    kf: &KeyframeLayer,
    time: f32,
    weight: f32,
    blend_mode: LayerBlendMode,
    base: &mut Pose,
    scratch: &mut Pose,
) {
    let w = det_clamp(weight, 0.0, 1.0);
    if w <= 0.0 {
        return;
    }
    strict_sample_clip(skeleton, &kf.clip, time, scratch);
    let n = base.len().min(scratch.len()).min(bind.len());

    // Only modify joints that the keyframe layer's clip actually tracks.
    for track in &kf.clip.tracks {
        let j = track.joint as usize;
        if j >= n {
            continue;
        }
        let bt = phys_vec3(base.translations[j]);
        let lt = phys_vec3(scratch.translations[j]);
        let ref_t = phys_vec3(bind.translations[j]);

        let bq = phys_quat(base.rotations[j]);
        let lq = phys_quat(scratch.rotations[j]);
        let ref_q = phys_quat(bind.rotations[j]);

        let bs = phys_vec3(base.scales[j]);
        let ls = phys_vec3(scratch.scales[j]);
        let ref_s = phys_vec3(bind.scales[j]);

        match blend_mode {
            LayerBlendMode::Blend => {
                base.translations[j] = anim_vec3(strict_lerp(bt, lt, w));
                base.rotations[j] = anim_quat(strict_slerp(bq, lq, w));
                base.scales[j] = anim_vec3(strict_lerp(bs, ls, w));
            }
            LayerBlendMode::Additive => {
                let dt = lt - ref_t;
                base.translations[j] = anim_vec3(bt + dt.scale(w));
                let dq = ref_q.inv_mul(lq).normalize();
                let scaled_dq = strict_slerp(Quaternion::IDENTITY, dq, w);
                base.rotations[j] = anim_quat(bq.mul_quat(scaled_dq).normalize());
                let ds = ls - ref_s;
                base.scales[j] = anim_vec3(bs + ds.scale(w));
            }
            LayerBlendMode::Subtractive => {
                let dt = lt - ref_t;
                base.translations[j] = anim_vec3(bt - dt.scale(w));
                let dq = lq.inv_mul(ref_q).normalize();
                let scaled_dq = strict_slerp(Quaternion::IDENTITY, dq, w);
                base.rotations[j] = anim_quat(bq.mul_quat(scaled_dq).normalize());
                let ds = ls - ref_s;
                base.scales[j] = anim_vec3(bs - ds.scale(w));
            }
        }
    }
}

fn build_vec3_curve(times: &[f32], values: &[regia_core::math::Vec3]) -> TrackCurve<regia_core::math::Vec3> {
    if values.is_empty() {
        return TrackCurve::Static(regia_core::math::Vec3::ZERO);
    }
    let first = values[0];
    let is_const = values.iter().all(|v| {
        (v.x - first.x).abs() <= 1e-6 && (v.y - first.y).abs() <= 1e-6 && (v.z - first.z).abs() <= 1e-6
    });
    if is_const || times.len() <= 1 {
        TrackCurve::Static(first)
    } else {
        TrackCurve::Animated {
            times: times.to_vec(),
            values: values.to_vec(),
            exact_rotation: false,
        }
    }
}

// det-scan: allow(simd_type): clip storage only; quaternion arithmetic uses scalar Quaternion (ADR-14419).
fn build_quat_curve(times: &[f32], values: &[regia_core::math::Quat]) -> TrackCurve<regia_core::math::Quat> {
    if values.is_empty() {
        // det-scan: allow(simd_type): clip storage only; quaternion arithmetic uses scalar Quaternion (ADR-14419).
        return TrackCurve::Static(regia_core::math::Quat::IDENTITY);
    }
    let first = canonical_quat_sign(phys_quat(values[0]));
    let is_const = values.iter().all(|q| {
        let q = canonical_quat_sign(phys_quat(*q));
        let dot = (q.v.dot(first.v) + q.s * first.s).abs();
        dot >= 1.0 - 1e-6
    });
    if is_const || times.len() <= 1 {
        TrackCurve::Static(anim_quat(first))
    } else {
        // Canonicalize quaternion hemisphere continuity along the curve.
        let mut out = Vec::with_capacity(values.len());
        let mut prev = first;
        for &q in values {
            let mut cur = phys_quat(q);
            let dot = cur.v.dot(prev.v) + cur.s * prev.s;
            if dot < 0.0 {
                cur = Quaternion::new(-cur.v, -cur.s);
            }
            prev = cur;
            out.push(anim_quat(cur));
        }
        TrackCurve::Animated {
            times: times.to_vec(),
            values: out,
            exact_rotation: false,
        }
    }
}
