// SPDX-License-Identifier: MPL-2.0
//! Animator helpers over a clip's joint keys (ADR-11447): motion trails, the tween
//! (breakdown) key and named selection sets.
//!
//! - **Motion trails.** [`motion_trails`] gives the path of chosen joints over a frame range: at
//!   each frame the clip is sampled over the bind pose ([`evaluate_pose_at`], the same
//!   `AnimationClip::sample_pose` the animation path uses) and composed by the skeleton's forward
//!   kinematics (`Skeleton::globals`). A trail point is therefore the exact joint position, not a
//!   cached approximation. Clip sampling is a pure function of the time (no state machine, no
//!   transition, no inertialization), so frames can be evaluated in any order. [`TrailCache`]
//!   keeps the last result per (revision, clip, joints, range); a key edit bumps the caller's
//!   revision, so the next request evaluates again.
//! - **Tween.** [`tween_joint`] writes a key at the current time on each animated channel of one
//!   joint: the blend of the channel's previous and next keys (translation and scale linear,
//!   rotation `det_slerp`, the deterministic slerp the clip sampler uses). `t` outside `[0, 1]`
//!   overshoots past the neighbor key.
//! - **Pose keys.** [`key_joint`] writes one joint's local transform as keys at a time: each
//!   channel whose sampled value differs gets a key (an existing key within
//!   [`KEY_TIME_EPSILON`] is replaced); a constant channel becomes a keyed one holding its old value
//!   at the clip's start and end, so the rest of the clip plays as before.
//! - **Selection sets.** [`SelectionSets`]: named, colored lists of control names, in memory.
//!
//! Everything here is editor tooling over plain data: nothing runs in a shipping game.

use std::sync::Arc;

use regia_core::math::{Mat4, Quat, Vec3, det_slerp};

use crate::clip::{AnimationClip, JointTrack, RootMotionMode, TrackCurve};
use crate::pose::Pose;
use crate::skeleton::{LocalBind, Skeleton};

/// The most frames one trail request may cover (`to - from + 1`).
pub const MAX_TRAIL_FRAMES: u32 = 10_000;

/// The frame rate used when a clip's `sample_rate` is not a finite positive number.
pub const DEFAULT_TRAIL_FPS: f32 = 30.0;

/// Two key times closer than this (seconds) are the same key: a tween at a keyed time replaces
/// that key, and its neighbors are the keys beyond it.
pub const KEY_TIME_EPSILON: f32 = 1e-4;

/// The tween fraction range: −100 % to 200 % (outside `[0, 1]` overshoots).
pub const TWEEN_RANGE: (f32, f32) = (-1.0, 2.0);

/// The longest selection set name, in characters.
pub const MAX_SET_NAME: usize = 64;

/// Error codes of this module (lowercase ascii; the agent methods report them as `data.reason`).
pub const ANIM_TOOL_ERROR_CODES: [&str; 8] = [
    "bad_range",
    "unknown_joint",
    "no_neighbor_keys",
    "bad_setting",
    "duplicate_set",
    "unknown_set",
    "empty_set",
    "bad_set_name",
];

/// Why an animation tool refused. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimToolError {
    /// One of [`ANIM_TOOL_ERROR_CODES`].
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

impl AnimToolError {
    /// An error with `code` and `message`.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for AnimToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for AnimToolError {}

/// The frame rate trails and frame numbers use for `clip`: its `sample_rate`, or
/// [`DEFAULT_TRAIL_FPS`] when that is not a finite positive number.
#[must_use]
pub fn clip_fps(clip: &AnimationClip) -> f32 {
    if clip.sample_rate.is_finite() && clip.sample_rate > 0.0 {
        clip.sample_rate
    } else {
        DEFAULT_TRAIL_FPS
    }
}

/// The clip time of `frame` at `fps` (`frame / fps`, computed in f64 then rounded once).
#[must_use]
pub fn frame_time(frame: u32, fps: f32) -> f32 {
    (f64::from(frame) / f64::from(fps)) as f32
}

/// Resolves an optional inclusive frame range `[from, to]` against `clip` at `fps`: `from`
/// defaults to `0`, and `to` defaults to the clip's last frame (`round(duration * fps)`).
///
/// Never silently clamps an omitted `to` to [`MAX_TRAIL_FRAMES`] or extends `to` past the clip's
/// end when `from` is larger (ADR-11679).
///
/// # Errors
///
/// `bad_setting` if `fps` is not finite and positive; `bad_range` if the clip's duration is not
/// finite or its last frame overflows `u32` (when `to` is omitted), `from > to`, or
/// `to - from + 1` exceeds [`MAX_TRAIL_FRAMES`].
pub fn resolve_trail_range(
    clip: &AnimationClip,
    fps: f32,
    from: Option<u32>,
    to: Option<u32>,
) -> Result<(u32, u32), AnimToolError> {
    if !(fps.is_finite() && fps > 0.0) {
        return Err(AnimToolError::new(
            "bad_setting",
            format!("fps {fps} is not a finite number above 0"),
        ));
    }
    let from = from.unwrap_or(0);
    let to = match to {
        Some(t) => t,
        None => {
            if !clip.duration.is_finite() {
                return Err(AnimToolError::new(
                    "bad_range",
                    format!("clip {:?} has a non-finite duration", clip.name),
                ));
            }
            let last = (f64::from(clip.duration.max(0.0)) * f64::from(fps)).round();
            if !last.is_finite() || last > f64::from(u32::MAX) {
                return Err(AnimToolError::new(
                    "bad_range",
                    format!(
                        "clip {:?} exceeds {MAX_TRAIL_FRAMES} frames; pass `from` and `to`",
                        clip.name
                    ),
                ));
            }
            last as u32
        }
    };
    if from > to {
        return Err(AnimToolError::new(
            "bad_range",
            format!("from {from} is after to {to}"),
        ));
    }
    if to - from >= MAX_TRAIL_FRAMES {
        return Err(AnimToolError::new(
            "bad_range",
            format!(
                "{} frames asked; a trail covers at most {MAX_TRAIL_FRAMES}",
                u64::from(to - from) + 1
            ),
        ));
    }
    Ok((from, to))
}

/// The pose `clip` gives at `time`: `skeleton`'s bind pose with every joint track sampled over it
/// (`AnimationClip::sample_pose`). `out` is refilled in place.
pub fn evaluate_pose_at(skeleton: &Skeleton, clip: &AnimationClip, time: f32, out: &mut Pose) {
    skeleton.bind_pose_into(out);
    clip.sample_pose(time, out);
}

/// Like [`evaluate_pose_at`], then applies `clip.pin_root_in_place(out, pin_mode)` so the sampled
/// pose matches the runtime evaluator's root-motion-pinned pose (ADR-11679).
pub fn evaluate_pose_at_pinned(
    skeleton: &Skeleton,
    clip: &AnimationClip,
    time: f32,
    pin_mode: RootMotionMode,
    out: &mut Pose,
) {
    evaluate_pose_at(skeleton, clip, time, out);
    clip.pin_root_in_place(out, pin_mode);
}

/// Space and root-motion pinning options for [`motion_trails_with`] (ADR-11679).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TrailSpace {
    /// Transform applied to every joint (`None`: model space).
    pub base: Option<Mat4>,
    /// Root-motion pinning applied before forward kinematics (`RootMotionMode::None`: raw clip
    /// motion, root travel included).
    pub pin: RootMotionMode,
}

/// One point of a motion trail.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrailPoint {
    /// The frame number.
    pub frame: u32,
    /// The clip time of the frame, seconds.
    pub time: f32,
    /// The joint's position at that frame: model space, or `base * model` when a base was given.
    pub position: Vec3,
    /// Whether one of the joint's own tracks has a key within half a frame of this frame.
    pub key: bool,
}

/// The trail of one joint.
#[derive(Clone, Debug, PartialEq)]
pub struct BoneTrail {
    /// The joint index in the skeleton.
    pub joint: u32,
    /// One point per frame, `from` to `to` inclusive.
    pub points: Vec<TrailPoint>,
}

fn curve_has_key_near<T: Copy>(curve: &TrackCurve<T>, time: f32, half_window: f32) -> bool {
    match curve {
        TrackCurve::Static(_) => false,
        TrackCurve::Animated { times, .. } => times.iter().any(|k| (k - time).abs() < half_window),
    }
}

/// Whether `joint` has a key on any of its own animated tracks within `half_window` seconds of
/// `time` (a static track has no keys).
#[must_use]
pub fn joint_has_key_near(clip: &AnimationClip, joint: u32, time: f32, half_window: f32) -> bool {
    clip.tracks.iter().filter(|t| t.joint == joint).any(|t| {
        curve_has_key_near(&t.translations, time, half_window)
            || curve_has_key_near(&t.rotations, time, half_window)
            || curve_has_key_near(&t.scales, time, half_window)
    })
}

fn check_range(
    skeleton: &Skeleton,
    joints: &[u32],
    from: u32,
    to: u32,
    fps: f32,
) -> Result<(), AnimToolError> {
    if !(fps.is_finite() && fps > 0.0) {
        return Err(AnimToolError::new(
            "bad_setting",
            format!("fps {fps} is not a finite number above 0"),
        ));
    }
    if from > to {
        return Err(AnimToolError::new(
            "bad_range",
            format!("from {from} is after to {to}"),
        ));
    }
    if to - from >= MAX_TRAIL_FRAMES {
        return Err(AnimToolError::new(
            "bad_range",
            format!(
                "{} frames asked; a trail covers at most {MAX_TRAIL_FRAMES}",
                u64::from(to - from) + 1
            ),
        ));
    }
    if let Some(bad) = joints.iter().find(|j| **j as usize >= skeleton.len()) {
        return Err(AnimToolError::new(
            "unknown_joint",
            format!("joint {bad} is not in the skeleton ({} joints)", skeleton.len()),
        ));
    }
    Ok(())
}

/// The motion trails of `joints` over frames `from..=to` at `fps`: per frame, the clip is
/// evaluated ([`evaluate_pose_at`]) and composed by forward kinematics relative to `base`
/// (identity when `None`). Exact: each point equals the joint translation of
/// `skeleton.globals(&pose, base)` for that frame's pose.
///
/// # Errors
///
/// `bad_setting` for an fps that is not finite and positive; `bad_range` when `from > to` or the
/// range covers more than [`MAX_TRAIL_FRAMES`]; `unknown_joint` for a joint index past the
/// skeleton.
pub fn motion_trails(
    skeleton: &Skeleton,
    clip: &AnimationClip,
    joints: &[u32],
    from: u32,
    to: u32,
    fps: f32,
    base: Option<Mat4>,
) -> Result<Vec<BoneTrail>, AnimToolError> {
    motion_trails_with(
        skeleton,
        clip,
        joints,
        from,
        to,
        fps,
        TrailSpace {
            base,
            pin: RootMotionMode::None,
        },
    )
}

/// Like [`motion_trails`], evaluating in `space` (applying `space.pin` before forward kinematics
/// and `space.base` afterward; ADR-11679).
///
/// # Errors
///
/// `bad_setting` for an fps that is not finite and positive; `bad_range` when `from > to` or the
/// range covers more than [`MAX_TRAIL_FRAMES`]; `unknown_joint` for a joint index past the
/// skeleton.
pub fn motion_trails_with(
    skeleton: &Skeleton,
    clip: &AnimationClip,
    joints: &[u32],
    from: u32,
    to: u32,
    fps: f32,
    space: TrailSpace,
) -> Result<Vec<BoneTrail>, AnimToolError> {
    check_range(skeleton, joints, from, to, fps)?;
    let _span = tracing::info_span!(target: "regia_animation", "motion_trails").entered();
    let frames = (to - from + 1) as usize;
    let mut trails: Vec<BoneTrail> = joints
        .iter()
        .map(|&joint| BoneTrail {
            joint,
            points: Vec::with_capacity(frames),
        })
        .collect();
    let half = 0.5 / fps;
    let mut pose = Pose::default();
    let mut globals = Vec::new();
    for frame in from..=to {
        let time = frame_time(frame, fps);
        evaluate_pose_at_pinned(skeleton, clip, time, space.pin, &mut pose);
        skeleton.globals_into(&pose, space.base, &mut globals);
        for trail in &mut trails {
            let position = globals
                .get(trail.joint as usize)
                .map_or(Vec3::ZERO, |m| m.w_axis.truncate());
            trail.points.push(TrailPoint {
                frame,
                time,
                position,
                key: joint_has_key_near(clip, trail.joint, time, half),
            });
        }
    }
    Ok(trails)
}

/// What [`TrailCache`] keys a result by.
#[derive(Clone, Debug, PartialEq)]
pub struct TrailKey {
    /// The caller's revision counter (bumped by every key edit, its undo and its redo).
    pub revision: u64,
    /// The clip name.
    pub clip: String,
    /// The joints, in request order.
    pub joints: Vec<u32>,
    /// First frame.
    pub from: u32,
    /// Last frame (inclusive).
    pub to: u32,
    /// Frame rate bits (`f32::to_bits`).
    pub fps_bits: u32,
    /// The base matrix's bits, column major (`None`: model space).
    pub base_bits: Option<[u32; 16]>,
}

/// The last motion trail result, reused while the key matches.
#[derive(Clone, Debug, Default)]
pub struct TrailCache {
    entry: Option<(TrailKey, Arc<Vec<BoneTrail>>)>,
    computes: u64,
}

impl TrailCache {
    /// How many times the cache evaluated trails (a hit does not count).
    #[must_use]
    pub fn computes(&self) -> u64 {
        self.computes
    }

    /// Forgets the cached result.
    pub fn clear(&mut self) {
        self.entry = None;
    }

    /// The trails for `key`, evaluated with [`motion_trails`] unless the cached key equals `key`.
    ///
    /// # Errors
    ///
    /// As [`motion_trails`]; a refusal leaves the cache as it was.
    pub fn get_or_compute(
        &mut self,
        key: TrailKey,
        skeleton: &Skeleton,
        clip: &AnimationClip,
        base: Option<Mat4>,
    ) -> Result<Arc<Vec<BoneTrail>>, AnimToolError> {
        if let Some((cached, trails)) = &self.entry
            && *cached == key
        {
            return Ok(Arc::clone(trails));
        }
        let fps = f32::from_bits(key.fps_bits);
        let trails = Arc::new(motion_trails(
            skeleton,
            clip,
            &key.joints,
            key.from,
            key.to,
            fps,
            base,
        )?);
        self.computes += 1;
        self.entry = Some((key, Arc::clone(&trails)));
        Ok(trails)
    }
}

/// The bits of `base` for a [`TrailKey`].
#[must_use]
pub fn base_bits(base: Option<Mat4>) -> Option<[u32; 16]> {
    base.map(|m| m.to_cols_array().map(f32::to_bits))
}

/// The rotation a tween writes: `det_slerp(q0, q1, t)` (shortest arc; `t` outside `[0, 1]`
/// extrapolates along the same arc).
#[must_use]
pub fn tween_rotation(q0: Quat, q1: Quat, t: f32) -> Quat {
    det_slerp(q0, q1, t)
}

/// The vector a tween writes: `a + (b − a) t`.
#[must_use]
pub fn tween_vec3(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    a + (b - a) * t
}

/// The previous and next key indices around `time` on an animated curve: the last key earlier
/// than `time − KEY_TIME_EPSILON` and the first key later than `time + KEY_TIME_EPSILON`.
fn neighbors(times: &[f32], time: f32) -> Option<(usize, usize)> {
    let prev = times.iter().rposition(|k| *k < time - KEY_TIME_EPSILON)?;
    let next = times.iter().position(|k| *k > time + KEY_TIME_EPSILON)?;
    Some((prev, next))
}

/// Writes `value` as a key at `time` on an animated curve: replaces a key within
/// [`KEY_TIME_EPSILON`], otherwise inserts in time order.
fn write_key<T: Copy>(times: &mut Vec<f32>, values: &mut Vec<T>, time: f32, value: T) {
    if let Some(i) = times.iter().position(|k| (k - time).abs() <= KEY_TIME_EPSILON) {
        if let Some(slot) = values.get_mut(i) {
            *slot = value;
        }
        return;
    }
    let at = times.iter().position(|k| *k > time).unwrap_or(times.len());
    times.insert(at, time);
    values.insert(at.min(values.len()), value);
}

fn tween_curve<T: Copy>(curve: &mut TrackCurve<T>, time: f32, blend: impl Fn(T, T) -> T) -> Option<T> {
    let TrackCurve::Animated { times, values, .. } = curve else {
        return None;
    };
    if times.len() != values.len() {
        return None;
    }
    let (prev, next) = neighbors(times, time)?;
    let value = blend(values[prev], values[next]);
    write_key(times, values, time, value);
    Some(value)
}

/// The keys one [`tween_joint`] or [`key_joint`] call wrote (`None`: that channel was left alone;
/// for the tween it is static or lacks a previous or next key, for a pose key it already held the
/// value at that time).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TweenKeys {
    /// The joint index.
    pub joint: u32,
    /// The translation key written.
    pub translation: Option<Vec3>,
    /// The rotation key written.
    pub rotation: Option<Quat>,
    /// The scale key written.
    pub scale: Option<Vec3>,
}

impl TweenKeys {
    /// Whether any channel was written.
    #[must_use]
    pub fn any(&self) -> bool {
        self.translation.is_some() || self.rotation.is_some() || self.scale.is_some()
    }
}

fn tween_track(track: &mut JointTrack, time: f32, t: f32) -> TweenKeys {
    TweenKeys {
        joint: track.joint,
        translation: tween_curve(&mut track.translations, time, |a, b| tween_vec3(a, b, t)),
        rotation: tween_curve(&mut track.rotations, time, |a, b| tween_rotation(a, b, t)),
        scale: tween_curve(&mut track.scales, time, |a, b| tween_vec3(a, b, t)),
    }
}

/// The tween (breakdown): on each animated channel of `joint`'s track that has a key before and
/// a key after `time`, writes a key at `time` blending the two by `t` (0 = the previous key,
/// 1 = the next key; outside `[0, 1]` overshoots). A key already at `time` is replaced.
///
/// # Errors
///
/// `bad_setting` for a `time` or `t` that is not finite, or a `t` outside [`TWEEN_RANGE`];
/// `no_neighbor_keys` when the joint has no track, or no channel has keys on both sides (the
/// clip is then unchanged).
pub fn tween_joint(
    clip: &mut AnimationClip,
    joint: u32,
    time: f32,
    t: f32,
) -> Result<TweenKeys, AnimToolError> {
    check_tween(time, t)?;
    let Some(track) = clip.tracks.iter_mut().find(|tr| tr.joint == joint) else {
        return Err(AnimToolError::new(
            "no_neighbor_keys",
            format!("clip {:?} has no track for joint {joint}", clip.name),
        ));
    };
    let keys = tween_track(track, time, t);
    if !keys.any() {
        return Err(AnimToolError::new(
            "no_neighbor_keys",
            format!("joint {joint} has no channel with a key before and after {time} s"),
        ));
    }
    Ok(keys)
}

/// Checks a tween's `time` and `t`.
///
/// # Errors
///
/// `bad_setting` as [`tween_joint`] describes.
pub fn check_tween(time: f32, t: f32) -> Result<(), AnimToolError> {
    if !time.is_finite() || time < 0.0 {
        return Err(AnimToolError::new(
            "bad_setting",
            format!("time {time} is not a finite number of seconds >= 0"),
        ));
    }
    if !(t.is_finite() && t >= TWEEN_RANGE.0 && t <= TWEEN_RANGE.1) {
        return Err(AnimToolError::new(
            "bad_setting",
            format!(
                "t {t} is outside {}..={} (0 = previous key, 1 = next key)",
                TWEEN_RANGE.0, TWEEN_RANGE.1
            ),
        ));
    }
    Ok(())
}

/// Whether two vectors are bit-identical.
fn same_vec3(a: Vec3, b: Vec3) -> bool {
    a.to_array().map(f32::to_bits) == b.to_array().map(f32::to_bits)
}

/// Whether two quaternions are bit-identical, or bit-identical up to sign (the same rotation).
fn same_rotation(a: Quat, b: Quat) -> bool {
    let bits = |q: Quat| q.to_array().map(f32::to_bits);
    bits(a) == bits(b) || bits(a) == bits(-b)
}

/// Writes `value` on `curve` at `time` unless `sampled` (the curve's value there) already equals
/// it. A static curve first becomes keyed, holding its value at 0 and at `end`. A malformed keyed
/// curve (times and values of different lengths) is left alone.
fn key_curve<T: Copy>(
    curve: &mut TrackCurve<T>,
    time: f32,
    end: f32,
    value: T,
    sampled: T,
    same: impl Fn(T, T) -> bool,
) -> Option<T> {
    if same(sampled, value) {
        return None;
    }
    if let TrackCurve::Static(old) = *curve {
        let mut times = vec![0.0];
        let mut values = vec![old];
        if end > KEY_TIME_EPSILON {
            times.push(end);
            values.push(old);
        }
        *curve = TrackCurve::Animated {
            times,
            values,
            exact_rotation: false,
        };
    }
    let TrackCurve::Animated { times, values, .. } = curve else {
        return None;
    };
    if times.len() != values.len() {
        return None;
    }
    write_key(times, values, time, value);
    Some(value)
}

/// Checks a pose key's `time` against a clip of `duration` seconds.
///
/// # Errors
///
/// `bad_setting` for a time that is not finite, below 0 or past `duration` (plus
/// [`KEY_TIME_EPSILON`]).
pub fn check_key_time(time: f32, duration: f32) -> Result<(), AnimToolError> {
    if !(time.is_finite() && time >= 0.0 && time <= duration + KEY_TIME_EPSILON) {
        return Err(AnimToolError::new(
            "bad_setting",
            format!("time {time} is not a number of seconds in 0..={duration} (the clip's length)"),
        ));
    }
    Ok(())
}

/// Keys `joint`'s local transform `value` into `clip` at `time`: each channel whose sampled value
/// at `time` is not already `value` gets a key there (a key within [`KEY_TIME_EPSILON`] is
/// replaced). A constant channel becomes keyed, holding its old value at 0 and at the clip's
/// duration, so the clip away from `time` plays as before. A joint without a track gets one,
/// starting from `bind` (what the clip sampled over the bind pose gives it). A rotation key takes
/// the sign nearest the curve's value there, so interpolation takes the short way.
///
/// # Errors
///
/// `bad_setting` for a time [`check_key_time`] refuses or a value that is not finite; the clip is
/// then unchanged.
pub fn key_joint(
    clip: &mut AnimationClip,
    joint: u32,
    time: f32,
    value: &LocalBind,
    bind: &LocalBind,
) -> Result<TweenKeys, AnimToolError> {
    check_key_time(time, clip.duration)?;
    if !(value.translation.is_finite() && value.rotation.is_finite() && value.scale.is_finite()) {
        return Err(AnimToolError::new(
            "bad_setting",
            format!("joint {joint}'s transform is not finite"),
        ));
    }
    let end = clip.duration;
    let at = clip.tracks.iter().position(|t| t.joint == joint);
    let mut fresh = JointTrack {
        joint,
        translations: TrackCurve::Static(bind.translation),
        rotations: TrackCurve::Static(bind.rotation),
        scales: TrackCurve::Static(bind.scale),
    };
    let track = match at {
        Some(i) => &mut clip.tracks[i],
        None => &mut fresh,
    };
    let sampled_rotation = track.rotations.sample(time);
    let rotation = if sampled_rotation.dot(value.rotation) < 0.0 {
        -value.rotation
    } else {
        value.rotation
    };
    let keys = TweenKeys {
        joint,
        translation: {
            let sampled = track.translations.sample(time);
            key_curve(
                &mut track.translations,
                time,
                end,
                value.translation,
                sampled,
                same_vec3,
            )
        },
        rotation: key_curve(
            &mut track.rotations,
            time,
            end,
            rotation,
            sampled_rotation,
            same_rotation,
        ),
        scale: {
            let sampled = track.scales.sample(time);
            key_curve(&mut track.scales, time, end, value.scale, sampled, same_vec3)
        },
    };
    if at.is_none() && keys.any() {
        let slot = clip
            .tracks
            .iter()
            .position(|t| t.joint > joint)
            .unwrap_or(clip.tracks.len());
        clip.tracks.insert(slot, fresh);
    }
    Ok(keys)
}

/// A named, colored group of controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionSet {
    /// The set's name (unique within its [`SelectionSets`]).
    pub name: String,
    /// The display color, sRGB.
    pub color: [u8; 3],
    /// The control names, in the order given, without duplicates.
    pub controls: Vec<String>,
}

/// The default colors new sets cycle through when none is given (sRGB).
pub const SET_PALETTE: [[u8; 3]; 6] = [
    [230, 159, 0],
    [86, 180, 233],
    [0, 158, 115],
    [240, 228, 66],
    [0, 114, 178],
    [204, 121, 167],
];

/// The selection sets of one rig, in creation order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionSets {
    sets: Vec<SelectionSet>,
}

impl SelectionSets {
    /// Every set, in creation order.
    #[must_use]
    pub fn list(&self) -> &[SelectionSet] {
        &self.sets
    }

    /// The set named `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&SelectionSet> {
        self.sets.iter().find(|s| s.name == name)
    }

    /// Adds a set. Duplicate control names are dropped (the first one kept); `color` defaults to
    /// the next [`SET_PALETTE`] entry.
    ///
    /// # Errors
    ///
    /// `bad_set_name` for an empty (after trimming) or too long name; `duplicate_set` when a set
    /// of that name exists; `empty_set` for no controls.
    pub fn create(
        &mut self,
        name: &str,
        color: Option<[u8; 3]>,
        controls: &[String],
    ) -> Result<&SelectionSet, AnimToolError> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > MAX_SET_NAME {
            return Err(AnimToolError::new(
                "bad_set_name",
                format!("a set name is 1..={MAX_SET_NAME} characters"),
            ));
        }
        if self.get(name).is_some() {
            return Err(AnimToolError::new(
                "duplicate_set",
                format!("a selection set named {name:?} exists"),
            ));
        }
        let mut unique: Vec<String> = Vec::with_capacity(controls.len());
        for c in controls {
            if !unique.contains(c) {
                unique.push(c.clone());
            }
        }
        if unique.is_empty() {
            return Err(AnimToolError::new(
                "empty_set",
                "a selection set needs at least one control",
            ));
        }
        let color = color.unwrap_or(SET_PALETTE[self.sets.len() % SET_PALETTE.len()]);
        self.sets.push(SelectionSet {
            name: name.to_string(),
            color,
            controls: unique,
        });
        Ok(&self.sets[self.sets.len() - 1])
    }

    /// Removes the set named `name` and returns it.
    ///
    /// # Errors
    ///
    /// `unknown_set`.
    pub fn delete(&mut self, name: &str) -> Result<SelectionSet, AnimToolError> {
        let Some(i) = self.sets.iter().position(|s| s.name == name) else {
            return Err(unknown_set(name));
        };
        Ok(self.sets.remove(i))
    }

    /// The controls of the set named `name` (what selecting it selects).
    ///
    /// # Errors
    ///
    /// `unknown_set`.
    pub fn select(&self, name: &str) -> Result<&[String], AnimToolError> {
        self.get(name)
            .map(|s| s.controls.as_slice())
            .ok_or_else(|| unknown_set(name))
    }
}

fn unknown_set(name: &str) -> AnimToolError {
    AnimToolError::new("unknown_set", format!("no selection set named {name:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_key_replaces_or_inserts_in_order() {
        let mut times = vec![0.0, 1.0];
        let mut values = vec![1.0_f32, 2.0];
        write_key(&mut times, &mut values, 0.5, 9.0);
        assert_eq!(times, vec![0.0, 0.5, 1.0]);
        assert_eq!(values, vec![1.0, 9.0, 2.0]);
        write_key(&mut times, &mut values, 0.50005, 7.0);
        assert_eq!(times, vec![0.0, 0.5, 1.0]);
        assert_eq!(values, vec![1.0, 7.0, 2.0]);
    }

    #[test]
    fn neighbors_skip_a_key_at_the_time() {
        let times = [0.0, 0.5, 1.0];
        assert_eq!(neighbors(&times, 0.5), Some((0, 2)));
        assert_eq!(neighbors(&times, 0.25), Some((0, 1)));
        assert_eq!(neighbors(&times, 0.0), None);
        assert_eq!(neighbors(&times, 1.0), None);
    }

    #[test]
    fn selection_sets_refuse_by_code() {
        let mut sets = SelectionSets::default();
        let hand = vec!["hand_l".to_string(), "hand_l".to_string()];
        assert_eq!(sets.create("left", None, &hand).map(|s| s.controls.len()), Ok(1));
        assert_eq!(
            sets.create("left", None, &hand).err().map(|e| e.code),
            Some("duplicate_set")
        );
        assert_eq!(
            sets.create(" ", None, &hand).err().map(|e| e.code),
            Some("bad_set_name")
        );
        assert_eq!(
            sets.create("x", None, &[]).err().map(|e| e.code),
            Some("empty_set")
        );
        assert_eq!(sets.select("nope").err().map(|e| e.code), Some("unknown_set"));
        assert_eq!(sets.delete("left").map(|s| s.name), Ok("left".to_string()));
        assert!(sets.list().is_empty());
    }

    #[test]
    fn resolve_trail_range_refuses_long_default_and_past_end_from() {
        let short = AnimationClip::empty("short", 1.0);
        assert_eq!(resolve_trail_range(&short, 30.0, None, None), Ok((0, 30)));
        assert_eq!(
            resolve_trail_range(&short, 30.0, Some(50), None)
                .err()
                .map(|e| e.code),
            Some("bad_range")
        );
        let long = AnimationClip::empty("long", 400.0);
        assert_eq!(
            resolve_trail_range(&long, 30.0, None, None).err().map(|e| e.code),
            Some("bad_range")
        );
        assert_eq!(
            resolve_trail_range(&long, 30.0, Some(5000), None),
            Ok((5000, 12_000))
        );
        let huge = AnimationClip::empty("huge", 1e9);
        assert_eq!(
            resolve_trail_range(&huge, 30.0, None, None).err().map(|e| e.code),
            Some("bad_range")
        );
        assert_eq!(resolve_trail_range(&huge, 30.0, Some(0), Some(10)), Ok((0, 10)));
    }

    /// A pose key: a constant channel becomes keyed with its old value at the clip's ends, a
    /// keyed channel gains the key, a channel already holding the value is left alone, a joint
    /// without a track gets one in joint order, a negated rotation keeps the short way, and a
    /// bad time changes nothing.
    #[test]
    fn key_joint_keys_changed_channels_and_keeps_the_rest_of_the_clip() {
        let mut clip = AnimationClip::empty("walk", 2.0);
        clip.tracks.push(JointTrack {
            joint: 1,
            translations: TrackCurve::Static(Vec3::X),
            rotations: TrackCurve::Animated {
                times: vec![0.0, 2.0],
                values: vec![Quat::IDENTITY, Quat::IDENTITY],
                exact_rotation: false,
            },
            scales: TrackCurve::Static(Vec3::ONE),
        });
        clip.tracks.push(JointTrack {
            joint: 5,
            translations: TrackCurve::Static(Vec3::ZERO),
            rotations: TrackCurve::Static(Quat::IDENTITY),
            scales: TrackCurve::Static(Vec3::ONE),
        });
        let bind = LocalBind {
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        };
        let turn = Quat::from_rotation_y(0.5);
        let value = LocalBind {
            translation: Vec3::new(1.0, 2.0, 0.0),
            rotation: -turn,
            scale: Vec3::ONE,
        };
        let keys = key_joint(&mut clip, 1, 1.0, &value, &bind).expect("keyed");
        assert_eq!(keys.translation, Some(value.translation));
        assert!(keys.rotation.is_some());
        assert_eq!(keys.scale, None, "the scale already holds the value");
        let track = &clip.tracks[0];
        let TrackCurve::Animated { times, values, .. } = &track.translations else {
            panic!("the constant translation became keyed");
        };
        assert_eq!(times, &vec![0.0, 1.0, 2.0]);
        assert_eq!(values, &vec![Vec3::X, value.translation, Vec3::X]);
        let TrackCurve::Animated { values, .. } = &track.rotations else {
            panic!("rotation stays keyed");
        };
        assert_eq!(values[1], turn, "the key takes the sign nearest the curve");
        assert!(matches!(track.scales, TrackCurve::Static(_)));
        assert_eq!(track.translations.sample(1.0), value.translation);
        assert_eq!(track.translations.sample(0.0), Vec3::X);

        // Keying the same value again writes nothing.
        let again = key_joint(&mut clip, 1, 1.0, &value, &bind).expect("keyed");
        assert!(!again.any());

        // A joint without a track gets one, between joints 1 and 5.
        let keys = key_joint(&mut clip, 3, 0.5, &value, &bind).expect("keyed");
        assert!(keys.translation.is_some() && keys.rotation.is_some());
        assert_eq!(
            clip.tracks.iter().map(|t| t.joint).collect::<Vec<_>>(),
            vec![1, 3, 5]
        );
        // A joint at bind with no track stays without one.
        let unchanged = key_joint(&mut clip, 4, 0.5, &bind, &bind).expect("nothing to key");
        assert!(!unchanged.any());
        assert_eq!(clip.tracks.len(), 3);

        let before = clip.clone();
        for time in [2.5, -1.0, f32::NAN] {
            let e = key_joint(&mut clip, 1, time, &value, &bind).expect_err("bad time");
            assert_eq!(e.code, "bad_setting");
        }
        let bad = LocalBind {
            translation: Vec3::splat(f32::INFINITY),
            ..value
        };
        assert_eq!(
            key_joint(&mut clip, 1, 1.0, &bad, &bind).map_err(|e| e.code),
            Err("bad_setting")
        );
        assert_eq!(clip, before, "a refused key changes nothing");
    }
}
