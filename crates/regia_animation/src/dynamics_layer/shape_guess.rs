// SPDX-License-Identifier: MPL-2.0
//! Strict scalar FK helpers, articulation chain validation, and automatic link-shape guessing
//! from a [`Skeleton`]'s bind pose (ADR-14316).
//!
//! Every transform composition in this module uses `regia_phys_core::linalg` (`Vec3`,
//! `Quaternion`, `Transform`, `sqrt`) and `DetMath` by UFCS so x86_64 and aarch64 produce
//! bit-identical transforms without platform-specific SIMD rounding.

use regia_phys_core::det_math::{DetMath, PinnedLibm};
use regia_phys_core::float::{det_clamp, det_max};
use regia_phys_core::linalg::{Mat3, Quaternion, TINY_SQ, Transform, Vec3, sqrt};

use crate::clip::{AnimationClip, TrackCurve};
use crate::pose::Pose;
use crate::skeleton::Skeleton;

use super::types::{
    ArticulationLinkSpec, ArticulationSpec, AxisMotion, DynamicsBodyProps, DynamicsLayerError, DynamicsShape,
    DynamicsSwingType, JointDriveConfig, LocalFrame,
};

/// Convert a `[f32; 3]` array to `regia_phys_core::linalg::Vec3`.
#[inline]
#[must_use]
pub fn vec3_from_array(a: [f32; 3]) -> Vec3 {
    Vec3::new(a[0], a[1], a[2])
}

/// Convert a `regia_core::math::Vec3` to `regia_phys_core::linalg::Vec3`.
#[inline]
#[must_use]
pub fn phys_vec3(v: regia_core::math::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

/// Convert a `regia_phys_core::linalg::Vec3` to `regia_core::math::Vec3`.
#[inline]
#[must_use]
pub fn anim_vec3(v: Vec3) -> regia_core::math::Vec3 {
    regia_core::math::Vec3::new(v.x, v.y, v.z)
}

/// Convert `[x, y, z, w]` to a normalized `regia_phys_core::linalg::Quaternion`.
#[inline]
#[must_use]
pub fn quat_from_xyzw(q: [f32; 4]) -> Quaternion {
    Quaternion::new(Vec3::new(q[0], q[1], q[2]), q[3]).normalize()
}

/// Convert a `regia_phys_core::linalg::Quaternion` to `[x, y, z, w]`.
#[inline]
#[must_use]
pub fn quat_to_xyzw(q: Quaternion) -> [f32; 4] {
    [q.v.x, q.v.y, q.v.z, q.s]
}

/// Convert a `regia_core::math::Quat` to a normalized `regia_phys_core::linalg::Quaternion`.
#[inline]
#[must_use]
// det-scan: allow(simd_type): convert stored quaternion components without SIMD arithmetic (ADR-14419).
pub fn phys_quat(q: regia_core::math::Quat) -> Quaternion {
    Quaternion::new(Vec3::new(q.x, q.y, q.z), q.w).normalize()
}

/// Convert a `regia_phys_core::linalg::Quaternion` to `regia_core::math::Quat`.
#[inline]
#[must_use]
// det-scan: allow(simd_type): convert stored quaternion components without SIMD arithmetic (ADR-14419).
pub fn anim_quat(q: Quaternion) -> regia_core::math::Quat {
    let q = q.normalize();
    // det-scan: allow(simd_type): convert stored quaternion components without SIMD arithmetic (ADR-14419).
    regia_core::math::Quat::from_xyzw(q.v.x, q.v.y, q.v.z, q.s)
}

/// Convert a [`LocalFrame`] to a `regia_phys_core::linalg::Transform`, scaling its position by `scale`.
#[inline]
#[must_use]
pub fn frame_to_transform(frame: &LocalFrame, scale: f32) -> Transform {
    Transform::new(
        vec3_from_array(frame.position).scale(scale),
        quat_from_xyzw(frame.rotation),
    )
}

/// Compose two rigid transforms `a * b`.
#[inline]
#[must_use]
pub fn mul_transform(a: Transform, b: Transform) -> Transform {
    Transform::new(a.p + a.q.rotate(b.p), a.q.mul_quat(b.q).normalize())
}

/// Invert a rigid transform `a^-1`.
#[inline]
#[must_use]
pub fn inv_transform(a: Transform) -> Transform {
    let q_inv = a.q.conjugate();
    Transform::new(q_inv.rotate(-a.p), q_inv)
}

/// Compute `a^-1 * b`.
#[inline]
#[must_use]
pub fn inv_mul_transform(a: Transform, b: Transform) -> Transform {
    let q_inv = a.q.conjugate();
    Transform::new(q_inv.rotate(b.p - a.p), q_inv.mul_quat(b.q).normalize())
}

/// Deterministic scalar quaternion shortest-path slerp using `DetMath` on [`PinnedLibm`].
#[must_use]
pub fn strict_slerp(a: Quaternion, b: Quaternion, t: f32) -> Quaternion {
    let a = a.normalize();
    let mut b = b.normalize();
    let mut dot = a.v.dot(b.v) + a.s * b.s;
    if dot < 0.0 {
        b = Quaternion::new(-b.v, -b.s);
        dot = -dot;
    }
    let t = det_clamp(t, 0.0, 1.0);
    if dot > 0.999_5 {
        let v = Vec3::new(
            a.v.x + t * (b.v.x - a.v.x),
            a.v.y + t * (b.v.y - a.v.y),
            a.v.z + t * (b.v.z - a.v.z),
        );
        let s = a.s + t * (b.s - a.s);
        return Quaternion::new(v, s).normalize();
    }
    let dot = det_clamp(dot, -1.0, 1.0);
    let theta = DetMath::acos(&PinnedLibm, dot);
    let sin_theta = DetMath::sin(&PinnedLibm, theta);
    if sin_theta.abs() <= 1e-6 {
        return a;
    }
    let w0 = DetMath::sin(&PinnedLibm, (1.0 - t) * theta) / sin_theta;
    let w1 = DetMath::sin(&PinnedLibm, t * theta) / sin_theta;
    let v = Vec3::new(
        w0 * a.v.x + w1 * b.v.x,
        w0 * a.v.y + w1 * b.v.y,
        w0 * a.v.z + w1 * b.v.z,
    );
    let s = w0 * a.s + w1 * b.s;
    Quaternion::new(v, s).normalize()
}

/// Deterministic scalar linear interpolation for `Vec3`.
#[inline]
#[must_use]
pub fn strict_lerp(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    Vec3::new(
        a.x + t * (b.x - a.x),
        a.y + t * (b.y - a.y),
        a.z + t * (b.z - a.z),
    )
}

/// Deterministic shortest-arc rotation aligning unit vector `from` to unit vector `to`.
#[must_use]
pub fn quat_from_two_unit_vectors(from: Vec3, to: Vec3) -> Quaternion {
    let dot = det_clamp(from.dot(to), -1.0, 1.0);
    if dot > 0.999_999 {
        return Quaternion::IDENTITY;
    }
    if dot < -0.999_999 {
        // Pick an orthogonal axis deterministically.
        let mut ortho = Vec3::X.cross(from);
        if ortho.length_squared() <= TINY_SQ {
            ortho = Vec3::Y.cross(from);
        }
        let axis = ortho.normalize();
        return Quaternion::new(axis, 0.0).normalize();
    }
    let cross = from.cross(to);
    let s = sqrt((1.0 + dot) * 2.0);
    let inv_s = 1.0 / s;
    Quaternion::new(cross.scale(inv_s), s * 0.5).normalize()
}

/// Compute rig-space (object-space) rigid transforms for every joint in `skeleton` from `pose`
/// using pure scalar `regia_phys_core::linalg` arithmetic (no platform SIMD).
///
/// Joints in a [`Skeleton`] are topologically sorted (every parent index is strictly smaller
/// than its child index). Uniform scales accumulate as products. With non-uniform scale,
/// parent linear matrices accumulate as `parent * (local_rotation * local_scale)` and multiply
/// child translations before adding the parent position. Rigid orientations remain normalized
/// quaternion products; the returned rigid transform does not carry scale or shear.
#[must_use]
pub fn strict_rig_transforms(skeleton: &Skeleton, pose: &Pose) -> Vec<Transform> {
    let n = skeleton.len().min(pose.len());
    let mut out = vec![Transform::IDENTITY; n];
    let mut scales = vec![Vec3::new(1.0, 1.0, 1.0); n];
    let mut linear = pose
        .scales
        .iter()
        .any(|s| s.x != s.y || s.y != s.z)
        .then(|| vec![Mat3::IDENTITY; n]);
    for i in 0..n {
        let local_t = phys_vec3(pose.translations[i]);
        let local_q = phys_quat(pose.rotations[i]);
        if let Some(parent) = skeleton.parent_of(i)
            && parent < i
        {
            let p_xf = out[parent];
            let p_scale = scales[parent];
            let local_scale = phys_vec3(pose.scales[i]);
            scales[i] = Vec3::new(
                p_scale.x * local_scale.x,
                p_scale.y * local_scale.y,
                p_scale.z * local_scale.z,
            );
            let scaled_t = Vec3::new(
                local_t.x * p_scale.x,
                local_t.y * p_scale.y,
                local_t.z * p_scale.z,
            );
            let translated = if let Some(linear) = &mut linear {
                linear[i] = linear[parent].mul_m(local_q.to_matrix().mul_m(Mat3::diagonal(
                    local_scale.x,
                    local_scale.y,
                    local_scale.z,
                )));
                linear[parent].mul_v(local_t)
            } else {
                p_xf.q.rotate(scaled_t)
            };
            out[i] = Transform::new(p_xf.p + translated, p_xf.q.mul_quat(local_q).normalize());
        } else {
            out[i] = Transform::new(local_t, local_q);
            scales[i] = phys_vec3(pose.scales[i]);
            if let Some(linear) = &mut linear {
                linear[i] = local_q
                    .to_matrix()
                    .mul_m(Mat3::diagonal(scales[i].x, scales[i].y, scales[i].z));
            }
        }
    }
    out
}

/// Deterministic scalar sampling of a `TrackCurve<regia_core::math::Vec3>` at `time`.
fn strict_sample_vec3(curve: &TrackCurve<regia_core::math::Vec3>, time: f32) -> Vec3 {
    match curve {
        TrackCurve::Static(v) => phys_vec3(*v),
        TrackCurve::Animated { times, values, .. } => {
            if times.is_empty() || values.is_empty() {
                return Vec3::ZERO;
            }
            if times.len() == 1 || time <= times[0] {
                return phys_vec3(values[0]);
            }
            let last = times.len() - 1;
            if time >= times[last] {
                return phys_vec3(values[last]);
            }
            let idx = times.partition_point(|&t| t <= time);
            let i0 = idx.saturating_sub(1);
            let i1 = idx.min(last);
            let dt = times[i1] - times[i0];
            if dt <= 1e-12 {
                return phys_vec3(values[i0]);
            }
            let alpha = det_clamp((time - times[i0]) / dt, 0.0, 1.0);
            strict_lerp(phys_vec3(values[i0]), phys_vec3(values[i1]), alpha)
        }
    }
}

/// Deterministic scalar sampling of a `TrackCurve<regia_core::math::Quat>` at `time`.
// det-scan: allow(simd_type): convert stored quaternion components without SIMD arithmetic (ADR-14419).
fn strict_sample_quat(curve: &TrackCurve<regia_core::math::Quat>, time: f32) -> Quaternion {
    match curve {
        TrackCurve::Static(q) => phys_quat(*q),
        TrackCurve::Animated {
            times,
            values,
            exact_rotation,
        } => {
            if times.is_empty() || values.is_empty() {
                return Quaternion::IDENTITY;
            }
            if times.len() == 1 || time <= times[0] {
                return phys_quat(values[0]);
            }
            let last = times.len() - 1;
            if time >= times[last] {
                return phys_quat(values[last]);
            }
            let idx = times.partition_point(|&t| t <= time);
            let i0 = idx.saturating_sub(1);
            let i1 = idx.min(last);
            let dt = times[i1] - times[i0];
            if dt <= 1e-12 {
                return phys_quat(values[i0]);
            }
            let alpha = det_clamp((time - times[i0]) / dt, 0.0, 1.0);
            let qa = phys_quat(values[i0]);
            let qb = phys_quat(values[i1]);
            if *exact_rotation {
                strict_slerp(qa, qb, alpha)
            } else {
                // Scalar shortest-arc nlerp.
                let mut qb = qb;
                let dot = qa.v.dot(qb.v) + qa.s * qb.s;
                if dot < 0.0 {
                    qb = Quaternion::new(-qb.v, -qb.s);
                }
                let v = Vec3::new(
                    qa.v.x + alpha * (qb.v.x - qa.v.x),
                    qa.v.y + alpha * (qb.v.y - qa.v.y),
                    qa.v.z + alpha * (qb.v.z - qa.v.z),
                );
                let s = qa.s + alpha * (qb.s - qa.s);
                Quaternion::new(v, s).normalize()
            }
        }
    }
}

/// Sample `clip` over `skeleton`'s bind pose using strictly scalar arithmetic.
pub fn strict_sample_clip(skeleton: &Skeleton, clip: &AnimationClip, time: f32, out: &mut Pose) {
    skeleton.bind_pose_into(out);
    for track in &clip.tracks {
        let j = track.joint as usize;
        if j >= out.len() {
            continue;
        }
        if track.translations.is_sampleable() {
            out.translations[j] = anim_vec3(strict_sample_vec3(&track.translations, time));
        }
        if track.rotations.is_sampleable() {
            out.rotations[j] = anim_quat(strict_sample_quat(&track.rotations, time));
        }
        if track.scales.is_sampleable() {
            out.scales[j] = anim_vec3(strict_sample_vec3(&track.scales, time));
        }
    }
}

/// Guess a capsule collision shape and local offset for one link of an FK chain from the
/// skeleton's bind pose.
///
/// The capsule segment spans from the joint origin toward its next child joint in the chain. For
/// the tip link (no next child in the chain), the segment continues along the previous link's
/// local direction (or `+Y` for a single-joint chain) with a conservative fallback length.
#[must_use]
pub fn guess_link_shape(
    skeleton: &Skeleton,
    chain_indices: &[usize],
    link_pos: usize,
) -> (DynamicsShape, LocalFrame) {
    let bind = skeleton.bind_pose_pose();
    let globals = strict_rig_transforms(skeleton, &bind);
    let joint_idx = chain_indices[link_pos];
    let j_xf = globals[joint_idx];

    // Vector from this joint to the next link in local joint space.
    let local_seg = if link_pos + 1 < chain_indices.len() {
        let next_xf = globals[chain_indices[link_pos + 1]];
        j_xf.q.inv_rotate(next_xf.p - j_xf.p)
    } else if link_pos > 0 {
        let prev_xf = globals[chain_indices[link_pos - 1]];
        let prev_world_dir = j_xf.p - prev_xf.p;
        j_xf.q.inv_rotate(prev_world_dir).scale(0.75)
    } else {
        Vec3::new(0.0, 0.2, 0.0)
    };

    let seg_len = sqrt(local_seg.length_squared());
    let length = det_max(seg_len, 0.06);
    let radius = det_clamp(length * 0.18, 0.015, 0.15);
    let half_height = det_max(length * 0.5 - radius, 0.01);

    let dir = if seg_len > 1e-5 {
        local_seg.scale(1.0 / seg_len)
    } else {
        Vec3::Y
    };
    // Capsules in `DynamicsShape::Capsule` run along local Y.
    let rot = quat_from_two_unit_vectors(Vec3::Y, dir);
    let mid = dir.scale(length * 0.5);

    (
        DynamicsShape::Capsule { radius, half_height },
        LocalFrame {
            position: mid.to_array(),
            rotation: quat_to_xyzw(rot),
        },
    )
}

/// Build an [`ArticulationSpec`] from an ordered FK chain of joint names on `skeleton`,
/// automatically guessing capsule link shapes from the bind pose.
///
/// # Errors
/// - `bad_chain` if `joint_names` is empty, contains duplicates, names a joint absent from
///   `skeleton`, or is not a descending ancestor-to-descendant chain in `skeleton`.
pub fn build_articulation_from_chain(
    skeleton: &Skeleton,
    name: impl Into<String>,
    joint_names: &[String],
    angular_drive: JointDriveConfig,
) -> Result<ArticulationSpec, DynamicsLayerError> {
    let indices = validate_fk_chain(skeleton, joint_names)?;
    let mut links = Vec::with_capacity(indices.len());
    for (pos, joint_name) in joint_names.iter().enumerate() {
        let (shape, shape_offset) = guess_link_shape(skeleton, &indices, pos);
        links.push(ArticulationLinkSpec {
            joint: joint_name.clone(),
            shape,
            shape_offset,
            props: DynamicsBodyProps::default(),
            twist: AxisMotion::Free,
            swing1: AxisMotion::Free,
            swing2: AxisMotion::Free,
        });
    }
    let spec = ArticulationSpec {
        name: name.into(),
        links,
        angular_drive,
        swing_type: DynamicsSwingType::Cone,
        pin_root: true,
        stabilize_inertia: true,
    };
    spec.validate()?;
    Ok(spec)
}

/// Extend an existing [`ArticulationSpec`] when the user selects a continuation chain whose
/// first joint is already the last link (or any existing link) of `existing`.
///
/// Links already present in `existing` keep their authored shapes and properties; only the new
/// trailing joints receive auto-guessed shapes.
pub fn extend_articulation_chain(
    skeleton: &Skeleton,
    existing: &mut ArticulationSpec,
    extension_joints: &[String],
) -> Result<usize, DynamicsLayerError> {
    if extension_joints.is_empty() {
        return Err(DynamicsLayerError::new(
            "bad_chain",
            "extension chain must not be empty",
        ));
    }
    let last_existing = existing
        .links
        .last()
        .ok_or_else(|| DynamicsLayerError::new("bad_chain", "articulation has no links"))?;
    let start_slice = if extension_joints[0] == last_existing.joint {
        &extension_joints[1..]
    } else {
        extension_joints
    };
    if start_slice.is_empty() {
        return Ok(0);
    }
    let mut combined: Vec<String> = existing.links.iter().map(|l| l.joint.clone()).collect();
    combined.extend(start_slice.iter().cloned());
    let indices = validate_fk_chain(skeleton, &combined)?;
    let old_len = existing.links.len();
    for (pos, joint) in combined.iter().enumerate().take(indices.len()).skip(old_len) {
        let (shape, shape_offset) = guess_link_shape(skeleton, &indices, pos);
        existing.links.push(ArticulationLinkSpec {
            joint: joint.clone(),
            shape,
            shape_offset,
            props: DynamicsBodyProps::default(),
            twist: AxisMotion::Free,
            swing1: AxisMotion::Free,
            swing2: AxisMotion::Free,
        });
    }
    Ok(indices.len() - old_len)
}

/// Resolve and validate that `joint_names` form a strictly descending FK chain in `skeleton`
/// (each joint after the first is a descendant of the previous joint, with no duplicates).
pub fn validate_fk_chain(
    skeleton: &Skeleton,
    joint_names: &[String],
) -> Result<Vec<usize>, DynamicsLayerError> {
    if joint_names.is_empty() {
        return Err(DynamicsLayerError::new(
            "bad_chain",
            "FK chain must contain at least one joint",
        ));
    }
    let mut indices = Vec::with_capacity(joint_names.len());
    for name in joint_names {
        let Some(idx) = skeleton.joint_index(name) else {
            return Err(DynamicsLayerError::new(
                "bad_chain",
                format!("skeleton has no joint {name:?}"),
            ));
        };
        let idx = idx as usize;
        if indices.contains(&idx) {
            return Err(DynamicsLayerError::new(
                "bad_chain",
                format!("duplicate joint {name:?} in FK chain"),
            ));
        }
        if let Some(&prev) = indices.last()
            && !is_descendant_of(skeleton, idx, prev)
        {
            return Err(DynamicsLayerError::new(
                "bad_chain",
                format!(
                    "joint {name:?} is not a descendant of {:?}",
                    skeleton.joint_names[prev]
                ),
            ));
        }
        indices.push(idx);
    }
    Ok(indices)
}

fn is_descendant_of(skeleton: &Skeleton, mut joint: usize, ancestor: usize) -> bool {
    while let Some(parent) = skeleton.parent_of(joint) {
        if parent == ancestor {
            return true;
        }
        joint = parent;
    }
    false
}
