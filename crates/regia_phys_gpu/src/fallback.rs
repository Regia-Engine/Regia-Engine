// SPDX-License-Identifier: MPL-2.0
//! CPU fallback stepping, awake-set isolation, GPU↔CPU pose handoff, and per-frame accounting
//! for tier-1 GPU physics (`docs/specs/146-gpu-physics.md` § 7, ADR-15690, ADR-15780).

use regia_phys_core::World;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};

use crate::error::GpuPhysicsError;
use crate::guard::GpuPhysicsMode;
use crate::layout::{GpuQuat, GpuVec4, SlotOwnership, SoaHostBuffers};

/// Outcome of stepping one frame of tier-1 physics (GPU or CPU fallback).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameStepOutcome {
    /// Execution path that ran for this frame.
    pub mode: GpuPhysicsMode,
    /// Number of GPU integrate compute dispatches recorded in this frame (`0` in CPU mode).
    pub gpu_integrate_dispatches: u32,
    /// Number of tagged bodies stepped by `regia_phys_core` in `Mode::Fast` (`0` in GPU mode).
    pub cpu_stepped_bodies: u32,
    /// Number of tagged bodies stepped by both paths in the same frame (invariant: always `0`).
    pub double_stepped_bodies: u32,
}

/// Cumulative per-tier frame execution and readback counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TierFrameStats {
    /// Total frames stepped through [`crate::GpuPhysicsTier`].
    pub frame_index: u64,
    /// Total GPU integrate compute dispatches across all frames.
    pub gpu_integrate_dispatches: u64,
    /// GPU integrate dispatches recorded on the most recent frame.
    pub last_frame_gpu_dispatches: u32,
    /// Total frames stepped on the CPU `regia_phys_core` fallback path.
    pub cpu_steps: u64,
    /// CPU fallback steps recorded on the most recent frame (`0` or `1`).
    pub last_frame_cpu_steps: u32,
    /// Total tagged bodies stepped by the CPU fallback path across all frames.
    pub cpu_stepped_bodies: u64,
    /// Total bodies ever stepped by both GPU and CPU in the same frame (always `0`).
    pub double_stepped_bodies: u64,
    /// Total completed GPU↔CPU mode transitions.
    pub mode_switches: u64,
    /// Total GPU→CPU pose/SoA staging readback copies issued by the device (0 on steady draw).
    pub pose_readback_copies: u64,
}

/// Counts how many GPU-simulated tagged live bodies are currently awake in `world`'s CPU solver
/// awake set (CPU-coupled kinematic obstacles stay owned by the CPU world and are excluded).
#[must_use]
pub fn count_awake_tagged(host: &SoaHostBuffers, world: &World) -> usize {
    let mut awake = 0usize;
    for (slot, key) in host.side_table.slots().iter().enumerate() {
        if host.slot_ownership(slot as u32) != Some(SlotOwnership::GpuTier) {
            continue;
        }
        if world.body_generation(key.id) == Some(key.generation) && world.is_awake(key.id) {
            awake += 1;
        }
    }
    awake
}

/// Removes all live GPU-simulated tagged bodies from `world`'s CPU awake set (moving them to
/// `DISABLED_SET`) so the CPU solver does not double-step them while GPU mode owns their
/// simulation. CPU-coupled kinematic obstacles remain enabled in `world`.
///
/// Body IDs, generations, shapes, and mass data in `world` remain untouched.
pub fn disable_tagged_in_world(host: &SoaHostBuffers, world: &mut World) -> u32 {
    let mut disabled = 0u32;
    for (slot, key) in host.side_table.slots().iter().enumerate() {
        if host.slot_ownership(slot as u32) != Some(SlotOwnership::GpuTier) {
            continue;
        }
        if world.body_generation(key.id) == Some(key.generation)
            && world.is_body_enabled(key.id)
            && world.disable_body(key.id)
        {
            disabled += 1;
        }
    }
    disabled
}

/// Re-enables all live GPU-simulated tagged bodies in `world`'s CPU awake set so the `Mode::Fast`
/// CPU fallback steps them with identical body IDs, shapes, and masses.
pub fn enable_tagged_in_world(host: &SoaHostBuffers, world: &mut World) -> u32 {
    let mut enabled = 0u32;
    for (slot, key) in host.side_table.slots().iter().enumerate() {
        if host.slot_ownership(slot as u32) != Some(SlotOwnership::GpuTier) {
            continue;
        }
        if world.body_generation(key.id) == Some(key.generation)
            && !world.is_body_enabled(key.id)
            && world.enable_body(key.id)
        {
            enabled += 1;
        }
    }
    enabled
}

/// Applies GPU-integrated poses and velocities back onto the corresponding GPU-simulated core
/// bodies in `world` during a GPU → CPU mode transition (spec 146 § 7).
///
/// CPU-coupled kinematic obstacles are never overwritten. Stale generations are dropped without
/// mutating recycled bodies. Body IDs, shapes, and masses are untouched (exact IEEE-754 bit
/// identity preserved on the CPU side).
pub fn apply_gpu_poses_to_world(
    host: &mut SoaHostBuffers,
    world: &mut World,
    positions: &[GpuVec4],
    orientations: &[GpuQuat],
    linear_velocities: &[GpuVec4],
    angular_velocities: &[GpuVec4],
) -> u32 {
    let mut applied = 0u32;
    let count = host.side_table.len();
    for slot in 0..count {
        if host.slot_ownership(slot as u32) != Some(SlotOwnership::GpuTier) {
            continue;
        }
        let Some(key) = host.side_table.body_at_slot(slot as u32) else {
            continue;
        };
        if world.body_generation(key.id) != Some(key.generation) {
            host.dropped_stale_records += 1;
            continue;
        }
        let (Some(pos), Some(ori), Some(lin), Some(ang)) = (
            positions.get(slot),
            orientations.get(slot),
            linear_velocities.get(slot),
            angular_velocities.get(slot),
        ) else {
            continue;
        };
        if !world.is_body_enabled(key.id) {
            let _ = world.enable_body(key.id);
        }
        let q_raw = Quaternion::new(Vec3::new(ori.data[0], ori.data[1], ori.data[2]), ori.data[3]);
        let q_norm_sq = q_raw.v.length_squared() + q_raw.s * q_raw.s;
        let q = if q_norm_sq.is_finite() && q_norm_sq > 1e-12 {
            let inv = 1.0 / q_norm_sq.sqrt();
            Quaternion::new(q_raw.v.scale(inv), q_raw.s * inv)
        } else {
            Quaternion::IDENTITY
        };
        let com = Vec3::new(pos.data[0], pos.data[1], pos.data[2]);
        let local_center = world.local_center(key.id);
        let p = com - q.rotate(local_center);
        let v = Vec3::new(lin.data[0], lin.data[1], lin.data[2]);
        // GPU angular velocity is stored in the body frame; convert back to world frame for core.
        let w_body = Vec3::new(ang.data[0], ang.data[1], ang.data[2]);
        let w_world = q.rotate(w_body);
        if p.is_finite() && v.is_finite() && w_world.is_finite() {
            world.set_body_transform(key.id, Transform { p, q }, true);
            world.set_linear_velocity(key.id, v);
            world.set_angular_velocity(key.id, w_world);
            applied += 1;
        }
    }
    applied
}

/// Steps all tagged bodies on the CPU `regia_phys_core` `Mode::Fast` fallback path and refreshes
/// the host SoA pose mirror from `world`.
///
/// # Errors
///
/// Returns [`GpuPhysicsError::BadParams`] if `dt` is not finite or not positive.
pub fn step_cpu_fallback(
    host: &mut SoaHostBuffers,
    world: &mut World,
    dt: f32,
) -> Result<u32, GpuPhysicsError> {
    if !dt.is_finite() || dt <= 0.0 {
        return Err(GpuPhysicsError::BadParams);
    }
    let _span = tracing::info_span!("phys_gpu.cpu_fallback", bodies = host.len()).entered();
    let _ = enable_tagged_in_world(host, world);
    world.step(dt);
    let report = host.sync_from_world(world);
    Ok(report.updated)
}
