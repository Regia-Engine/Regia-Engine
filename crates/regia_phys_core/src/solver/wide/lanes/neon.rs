// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/simd_neon.h and src/contact_solver_wide.inl (W4 gather/scatter), MIT licence.
//! 4-wide NEON backend for `aarch64`, bit-identical to [`super::ScalarW4`].

#![allow(unsafe_code)] // NEON intrinsics are unsafe in Rust core::arch even though aarch64 mandates NEON.

// det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
use core::arch::aarch64::{
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    float32x4_t,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    float64x2_t,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vabsq_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vaddq_f32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vaddq_f64,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vaddq_s32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vaddvq_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vandq_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vbslq_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vceqq_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vcgtq_f32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vcgtq_f64,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vcltq_f32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vcltq_f64,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vcvt_f64_f32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vcvt_high_f64_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vcvtq_f32_s32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vdivq_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vdupq_n_f32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vdupq_n_f64,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vdupq_n_s32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vdupq_n_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vget_high_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vget_high_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vget_lane_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vget_lane_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vget_low_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vget_low_u32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vgetq_lane_u64,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vld1q_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vld1q_s32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vld1q_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vmax_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vmin_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vminvq_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vmulq_f32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vmulq_f64,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vnegq_f32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vnegq_f64,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vorr_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vorrq_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vpmax_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vpmin_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vreinterpret_u32_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vreinterpretq_f32_u32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vreinterpretq_u32_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vreinterpretq_u32_s32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vsqrtq_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vst1q_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vsubq_f32,
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    vsubq_f64,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vzip1q_f32,
    // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
    vzip2q_f32,
};

#[cfg(test)]
// det-scan: allow(simd_type): test-only lane-mask primitive
use core::arch::aarch64::vceqq_s32;

use super::{BodyStateW, BodyVelW, QuatW, SimdWide, Vec3W};
use crate::solver::sync_buf::SyncSlice;
use crate::solver::{BODY_STATE_DYNAMIC, BodyState};

/// 4-wide NEON register wrapper.
#[derive(Clone, Copy)]
// det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
pub(crate) struct NeonFloat(pub float32x4_t);

/// 4-wide NEON backend.
#[derive(Clone, Copy)]
pub(crate) struct NeonW4;

#[inline(always)]
fn transpose4(
    r0: NeonFloat,
    r1: NeonFloat,
    r2: NeonFloat,
    r3: NeonFloat,
) -> (NeonFloat, NeonFloat, NeonFloat, NeonFloat) {
    // SAFETY: NEON is guaranteed on aarch64.
    unsafe {
        // det-scan: allow(simd_type): Fast-mode NEON transpose, lane-exact
        let t0 = vzip1q_f32(r0.0, r2.0);
        // det-scan: allow(simd_type): Fast-mode NEON transpose, lane-exact
        let t1 = vzip1q_f32(r1.0, r3.0);
        // det-scan: allow(simd_type): Fast-mode NEON transpose, lane-exact
        let t2 = vzip2q_f32(r0.0, r2.0);
        // det-scan: allow(simd_type): Fast-mode NEON transpose, lane-exact
        let t3 = vzip2q_f32(r1.0, r3.0);
        (
            // det-scan: allow(simd_type): Fast-mode NEON transpose, lane-exact
            NeonFloat(vzip1q_f32(t0, t1)),
            // det-scan: allow(simd_type): Fast-mode NEON transpose, lane-exact
            NeonFloat(vzip2q_f32(t0, t1)),
            // det-scan: allow(simd_type): Fast-mode NEON transpose, lane-exact
            NeonFloat(vzip1q_f32(t2, t3)),
            // det-scan: allow(simd_type): Fast-mode NEON transpose, lane-exact
            NeonFloat(vzip2q_f32(t2, t3)),
        )
    }
}

static IDENTITY_STATE: BodyState = BodyState::IDENTITY;

#[inline(always)]
fn load_body_f32_ptr(states: SyncSlice<'_, BodyState>, index: i32) -> *const f32 {
    if index == 0 {
        (&raw const IDENTITY_STATE).cast::<f32>()
    } else {
        let idx = (index - 1) as usize;
        debug_assert!(idx < states.len());
        // SAFETY: index is within bounds of `states`.
        unsafe { states.as_ptr().add(idx).cast::<f32>() }
    }
}

impl SimdWide for NeonW4 {
    const LANES: usize = 4;
    type Float = NeonFloat;
    type Indices = [i32; 4];
    type Lanes = [f32; 4];

    #[inline(always)]
    fn zero_indices() -> Self::Indices {
        [0; 4]
    }

    #[inline(always)]
    fn splat_lanes(value: f32) -> Self::Lanes {
        [value; 4]
    }

    #[inline(always)]
    fn zero() -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vdupq_n_f32(0.0) })
    }

    #[inline(always)]
    fn splat(scalar: f32) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vdupq_n_f32(scalar) })
    }

    #[inline(always)]
    fn load(data: &[f32]) -> Self::Float {
        debug_assert!(data.len() >= 4);
        // SAFETY: caller guarantees at least 4 f32 elements.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vld1q_f32(data.as_ptr()) })
    }

    #[inline(always)]
    fn store(data: &mut [f32], v: Self::Float) {
        debug_assert!(data.len() >= 4);
        // SAFETY: caller guarantees at least 4 f32 elements.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        unsafe { vst1q_f32(data.as_mut_ptr(), v.0) }
    }

    #[inline(always)]
    fn from_i32_lanes(data: &[i32]) -> Self::Float {
        debug_assert!(data.len() >= 4);
        // SAFETY: caller guarantees at least 4 i32 elements.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vcvtq_f32_s32(vld1q_s32(data.as_ptr())) })
    }

    #[inline(always)]
    fn neg(a: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vnegq_f32(a.0) })
    }

    #[inline(always)]
    fn abs(a: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vabsq_f32(a.0) })
    }

    #[inline(always)]
    fn add(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vaddq_f32(a.0, b.0) })
    }

    #[inline(always)]
    fn sub(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vsubq_f32(a.0, b.0) })
    }

    #[inline(always)]
    fn mul(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vmulq_f32(a.0, b.0) })
    }

    #[inline(always)]
    fn div(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vdivq_f32(a.0, b.0) })
    }

    #[inline(always)]
    fn sqrt(a: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vsqrtq_f32(a.0) })
    }

    #[inline(always)]
    fn min(a: Self::Float, b: Self::Float) -> Self::Float {
        // `a < b ? a : b` matches SSE2/AVX2 `_mm_min_ps` and ScalarW4 even on signed zeros.
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vbslq_f32(vcltq_f32(a.0, b.0), a.0, b.0) })
    }

    #[inline(always)]
    fn max(a: Self::Float, b: Self::Float) -> Self::Float {
        // `a > b ? a : b` matches SSE2/AVX2 `_mm_max_ps` and ScalarW4 even on signed zeros.
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vbslq_f32(vcgtq_f32(a.0, b.0), a.0, b.0) })
    }

    #[inline(always)]
    fn and(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe {
            // det-scan: allow(simd_type): reinterpret the four mask lanes without changing any bits
            let lhs = vreinterpretq_u32_f32(a.0);
            // det-scan: allow(simd_type): reinterpret the four mask lanes without changing any bits
            let rhs = vreinterpretq_u32_f32(b.0);
            // det-scan: allow(simd_type): intersect all-ones/zero comparison masks with integer AND
            NeonFloat(vreinterpretq_f32_u32(vandq_u32(lhs, rhs)))
        }
    }

    #[inline(always)]
    fn or(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe {
            // det-scan: allow(simd_type): reinterpret the four mask lanes without changing any bits
            let lhs = vreinterpretq_u32_f32(a.0);
            // det-scan: allow(simd_type): reinterpret the four mask lanes without changing any bits
            let rhs = vreinterpretq_u32_f32(b.0);
            // det-scan: allow(simd_type): combine all-ones/zero comparison masks with integer OR
            NeonFloat(vreinterpretq_f32_u32(vorrq_u32(lhs, rhs)))
        }
    }

    #[cfg(test)]
    #[inline(always)]
    fn soft_mask(index_a: &[i32], index_b: &[i32]) -> Self::Float {
        debug_assert!(index_a.len() >= 4 && index_b.len() >= 4);
        // SAFETY: caller guarantees 4 i32 entries per slice.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let zero = vdupq_n_s32(0);
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let a = vceqq_s32(vld1q_s32(index_a.as_ptr()), zero);
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let b = vceqq_s32(vld1q_s32(index_b.as_ptr()), zero);
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            NeonFloat(vreinterpretq_f32_u32(vorrq_u32(a, b)))
        }
    }

    #[inline(always)]
    fn eq(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vreinterpretq_f32_u32(vceqq_f32(a.0, b.0)) })
    }

    #[inline(always)]
    fn gt(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vreinterpretq_f32_u32(vcgtq_f32(a.0, b.0)) })
    }

    #[inline(always)]
    fn lt(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vreinterpretq_f32_u32(vcltq_f32(a.0, b.0)) })
    }

    #[inline(always)]
    fn all_zero(a: Self::Float) -> bool {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        unsafe { vminvq_u32(vceqq_f32(a.0, vdupq_n_f32(0.0))) != 0 }
    }

    #[inline(always)]
    fn any_true(mask: Self::Float) -> bool {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let m = vreinterpretq_u32_f32(mask.0);
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let p = vorr_u32(vget_low_u32(m), vget_high_u32(m));
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            (vget_lane_u32::<0>(p) | vget_lane_u32::<1>(p)) != 0
        }
    }

    #[inline(always)]
    fn mask_bits(mask: Self::Float) -> u32 {
        const BITS: [u32; 4] = [1, 2, 4, 8];
        // SAFETY: NEON is guaranteed on aarch64 and `BITS` has 4 u32 elements.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let m = vreinterpretq_u32_f32(mask.0);
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let w = vandq_u32(m, vld1q_u32(BITS.as_ptr()));
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            vaddvq_u32(w)
        }
    }

    #[inline(always)]
    fn hmax(a: Self::Float) -> f32 {
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let m = vmax_f32(vget_low_f32(a.0), vget_high_f32(a.0));
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            let m = vpmax_f32(m, m);
            // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
            vget_lane_f32::<0>(m)
        }
    }

    #[inline(always)]
    fn blend(a: Self::Float, b: Self::Float, mask: Self::Float) -> Self::Float {
        // SAFETY: NEON is guaranteed on aarch64.
        // det-scan: allow(simd_type): Fast-mode NEON wide backend, bit-identical to ScalarW4
        NeonFloat(unsafe { vbslq_f32(vreinterpretq_u32_f32(mask.0), b.0, a.0) })
    }

    #[inline(always)]
    fn embed_index(value: Self::Float, base_index: i32, bit_count: u32) -> Self::Float {
        const LANES: [i32; 4] = [0, 1, 2, 3];
        let mask = (1u32 << bit_count) - 1;
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode NEON embed index, bit-identical to ScalarW4
            let index = vaddq_s32(vdupq_n_s32(base_index), vld1q_s32(LANES.as_ptr()));
            // det-scan: allow(simd_type): Fast-mode NEON embed index, bit-identical to ScalarW4
            let clear_low = vdupq_n_u32(!mask);
            // det-scan: allow(simd_type): Fast-mode NEON embed index, bit-identical to ScalarW4
            let masked = vandq_u32(vreinterpretq_u32_f32(value.0), clear_low);
            // det-scan: allow(simd_type): Fast-mode NEON embed index, bit-identical to ScalarW4
            let idx_u32 = vreinterpretq_u32_s32(index);
            // det-scan: allow(simd_type): Fast-mode NEON embed index, bit-identical to ScalarW4
            let bits = vorrq_u32(masked, idx_u32);
            // det-scan: allow(simd_type): Fast-mode NEON embed index, bit-identical to ScalarW4
            NeonFloat(vreinterpretq_f32_u32(bits))
        }
    }

    #[inline(always)]
    fn min_index(a: Self::Float, bit_count: u32) -> usize {
        let mask = (1u32 << bit_count) - 1;
        // SAFETY: NEON is guaranteed on aarch64.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode NEON min index, bit-identical to ScalarW4
            let m = vmin_f32(vget_low_f32(a.0), vget_high_f32(a.0));
            // det-scan: allow(simd_type): Fast-mode NEON min index, bit-identical to ScalarW4
            let m = vpmin_f32(m, m);
            // det-scan: allow(simd_type): Fast-mode NEON min index, bit-identical to ScalarW4
            let bits = vget_lane_u32::<0>(vreinterpret_u32_f32(m));
            (bits & mask) as usize
        }
    }

    #[inline(always)]
    fn gather_bodies(states: SyncSlice<'_, BodyState>, indices: &Self::Indices) -> BodyStateW<Self> {
        let p0 = load_body_f32_ptr(states, indices[0]);
        let p1 = load_body_f32_ptr(states, indices[1]);
        let p2 = load_body_f32_ptr(states, indices[2]);
        let p3 = load_body_f32_ptr(states, indices[3]);
        // SAFETY: `BodyState` is `#[repr(C, align(64))]` with 16 `f32`-sized slots.
        unsafe {
            let (vx, vy, vz, _) = transpose4(
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p0)),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p1)),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p2)),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p3)),
            );
            let (wx, wy, wz, _) = transpose4(
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p0.add(4))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p1.add(4))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p2.add(4))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p3.add(4))),
            );
            let (dpx, dpy, dpz, _) = transpose4(
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p0.add(8))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p1.add(8))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p2.add(8))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p3.add(8))),
            );
            let (dqx, dqy, dqz, dqs) = transpose4(
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p0.add(12))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p1.add(12))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p2.add(12))),
                // det-scan: allow(simd_type): Fast-mode NEON gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p3.add(12))),
            );
            BodyStateW {
                vel: BodyVelW {
                    v: Vec3W { x: vx, y: vy, z: vz },
                    w: Vec3W { x: wx, y: wy, z: wz },
                },
                dp: Vec3W {
                    x: dpx,
                    y: dpy,
                    z: dpz,
                },
                dq: QuatW {
                    v: Vec3W {
                        x: dqx,
                        y: dqy,
                        z: dqz,
                    },
                    s: dqs,
                },
            }
        }
    }

    #[inline(always)]
    fn gather_vel(states: SyncSlice<'_, BodyState>, indices: &Self::Indices) -> BodyVelW<Self> {
        let p0 = load_body_f32_ptr(states, indices[0]);
        let p1 = load_body_f32_ptr(states, indices[1]);
        let p2 = load_body_f32_ptr(states, indices[2]);
        let p3 = load_body_f32_ptr(states, indices[3]);
        // SAFETY: `BodyState` is `#[repr(C, align(64))]` with `v` at offset 0 and `w` at offset 4.
        unsafe {
            let (vx, vy, vz, _) = transpose4(
                // det-scan: allow(simd_type): Fast-mode NEON velocity gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p0)),
                // det-scan: allow(simd_type): Fast-mode NEON velocity gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p1)),
                // det-scan: allow(simd_type): Fast-mode NEON velocity gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p2)),
                // det-scan: allow(simd_type): Fast-mode NEON velocity gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p3)),
            );
            let (wx, wy, wz, _) = transpose4(
                // det-scan: allow(simd_type): Fast-mode NEON velocity gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p0.add(4))),
                // det-scan: allow(simd_type): Fast-mode NEON velocity gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p1.add(4))),
                // det-scan: allow(simd_type): Fast-mode NEON velocity gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p2.add(4))),
                // det-scan: allow(simd_type): Fast-mode NEON velocity gather, bit-identical to ScalarW4
                NeonFloat(vld1q_f32(p3.add(4))),
            );
            BodyVelW {
                v: Vec3W { x: vx, y: vy, z: vz },
                w: Vec3W { x: wx, y: wy, z: wz },
            }
        }
    }

    #[inline(always)]
    fn scatter_vel(states: SyncSlice<'_, BodyState>, indices: &Self::Indices, vel: &BodyVelW<Self>) {
        let zero = Self::zero();
        let (v0, v1, v2, v3) = transpose4(vel.v.x, vel.v.y, vel.v.z, zero);
        let (w0, w1, w2, w3) = transpose4(vel.w.x, vel.w.y, vel.w.z, zero);
        let vs = [v0, v1, v2, v3];
        let ws = [w0, w1, w2, w3];
        for lane in 0..4 {
            let idx = indices[lane];
            if idx == 0 {
                continue;
            }
            let slot = (idx - 1) as usize;
            debug_assert!(slot < states.len());
            // SAFETY: graph coloring guarantees exclusive access to dynamic bodies in this color;
            // offsets 0..4 (`v` + `pad0`) and 4..8 (`w` + `pad1`) are `f32` fields, `flags` at offset 11 is untouched.
            unsafe {
                let p = states.as_mut_ptr().add(slot);
                let flags = core::ptr::addr_of!((*p).flags).read();
                if (flags & BODY_STATE_DYNAMIC) == 0 {
                    continue;
                }
                let dst = p.cast::<f32>();
                // det-scan: allow(simd_type): Fast-mode NEON scatter, bit-identical to ScalarW4
                vst1q_f32(dst, vs[lane].0);
                // det-scan: allow(simd_type): Fast-mode NEON scatter, bit-identical to ScalarW4
                vst1q_f32(dst.add(4), ws[lane].0);
            }
        }
    }
}

/// Widens four `f32` to two `f64` pairs, low half first.
///
/// # Safety
/// The CPU must support NEON, which every aarch64 target of the engine does.
#[inline(always)]
// det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
unsafe fn widen_pair(src: &[f32; 4]) -> (float64x2_t, float64x2_t) {
    // SAFETY: NEON is baseline on aarch64 and `src` holds 4 `f32` elements.
    // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
    unsafe {
        // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
        let v = vld1q_f32(src.as_ptr());
        // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
        let lo = vcvt_f64_f32(vget_low_f32(v));
        // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
        let hi = vcvt_high_f64_f32(v);
        // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
        (lo, hi)
    }
}

/// Four-wide `f64` residual check across all blocks of a held island using two NEON `f64x2` halves.
/// Uses separate `vmulq_f64` and `vaddq_f64` (no FMA) to match scalar `dot3` bit for bit.
#[inline(always)]
pub(crate) fn hold_blocks_fail_w4(blocks: &[super::HoldBlockW4], vels: &[super::HoldVel], tol: f64) -> bool {
    // SAFETY: NEON is baseline on aarch64 and every array pointer references 4 `f32` elements.
    unsafe {
        // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
        let tol_v = vdupq_n_f64(tol);
        // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
        let neg_tol_v = vdupq_n_f64(-tol);

        for block in blocks {
            let a = &vels[block.idx_a as usize];
            let b = &vels[block.idx_b as usize];
            let n = block.normal;
            let vn_lin = n[0] * (b.linear[0] - a.linear[0])
                + n[1] * (b.linear[1] - a.linear[1])
                + n[2] * (b.linear[2] - a.linear[2]);
            let n_wa = [
                n[1] * a.angular[2] - n[2] * a.angular[1],
                n[2] * a.angular[0] - n[0] * a.angular[2],
                n[0] * a.angular[1] - n[1] * a.angular[0],
            ];
            let n_wb = [
                n[1] * b.angular[2] - n[2] * b.angular[1],
                n[2] * b.angular[0] - n[0] * b.angular[2],
                n[0] * b.angular[1] - n[1] * b.angular[0],
            ];
            let pts = &block.points;
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let (rbx_lo, rbx_hi) = widen_pair(&pts.rb_x);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let (rby_lo, rby_hi) = widen_pair(&pts.rb_y);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let (rbz_lo, rbz_hi) = widen_pair(&pts.rb_z);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let (rax_lo, rax_hi) = widen_pair(&pts.ra_x);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let (ray_lo, ray_hi) = widen_pair(&pts.ra_y);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let (raz_lo, raz_hi) = widen_pair(&pts.ra_z);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let (lv_lo, lv_hi) = widen_pair(&pts.leaving);

            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let vn = vdupq_n_f64(vn_lin);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let nwb0 = vdupq_n_f64(n_wb[0]);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let nwb1 = vdupq_n_f64(n_wb[1]);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let nwb2 = vdupq_n_f64(n_wb[2]);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let nwa0 = vdupq_n_f64(n_wa[0]);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let nwa1 = vdupq_n_f64(n_wa[1]);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let nwa2 = vdupq_n_f64(n_wa[2]);

            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let db_lo = vaddq_f64(
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                vaddq_f64(vmulq_f64(rbx_lo, nwb0), vmulq_f64(rby_lo, nwb1)),
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                vmulq_f64(rbz_lo, nwb2),
            );
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let da_lo = vaddq_f64(
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                vaddq_f64(vmulq_f64(rax_lo, nwa0), vmulq_f64(ray_lo, nwa1)),
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                vmulq_f64(raz_lo, nwa2),
            );
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let r_lo = vsubq_f64(vnegq_f64(vsubq_f64(vaddq_f64(vn, db_lo), da_lo)), lv_lo);

            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let db_hi = vaddq_f64(
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                vaddq_f64(vmulq_f64(rbx_hi, nwb0), vmulq_f64(rby_hi, nwb1)),
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                vmulq_f64(rbz_hi, nwb2),
            );
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let da_hi = vaddq_f64(
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                vaddq_f64(vmulq_f64(rax_hi, nwa0), vmulq_f64(ray_hi, nwa1)),
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                vmulq_f64(raz_hi, nwa2),
            );
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let r_hi = vsubq_f64(vnegq_f64(vsubq_f64(vaddq_f64(vn, db_hi), da_hi)), lv_hi);

            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let gt_lo = vcgtq_f64(r_lo, tol_v);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let gt_hi = vcgtq_f64(r_hi, tol_v);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let lt_lo = vcltq_f64(r_lo, neg_tol_v);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let lt_hi = vcltq_f64(r_hi, neg_tol_v);

            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let gt_mask = ((vgetq_lane_u64::<0>(gt_lo) & 1) as u8)
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                | (((vgetq_lane_u64::<1>(gt_lo) & 1) as u8) << 1)
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                | (((vgetq_lane_u64::<0>(gt_hi) & 1) as u8) << 2)
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                | (((vgetq_lane_u64::<1>(gt_hi) & 1) as u8) << 3);
            // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
            let lt_mask = ((vgetq_lane_u64::<0>(lt_lo) & 1) as u8)
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                | (((vgetq_lane_u64::<1>(lt_lo) & 1) as u8) << 1)
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                | (((vgetq_lane_u64::<0>(lt_hi) & 1) as u8) << 2)
                // det-scan: allow(simd_type): bit-exact NEON f64x2 hold residual check
                | (((vgetq_lane_u64::<1>(lt_hi) & 1) as u8) << 3);
            if ((gt_mask | (lt_mask & pts.loaded_mask)) & pts.active_mask) != 0 {
                return true;
            }
        }
        false
    }
}
