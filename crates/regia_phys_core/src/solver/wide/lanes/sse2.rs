// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/simd_sse2.h and src/contact_solver_wide.inl (W4 gather/scatter), MIT licence.
//! 4-wide SSE2 backend for `x86_64`, bit-identical to [`super::ScalarW4`].

#![allow(unsafe_code)] // SSE2 intrinsics are unsafe in Rust core::arch even though x86_64 mandates SSE2.

// det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
use core::arch::x86_64::{
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    __m128,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    __m128d,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    __m128i,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _MM_HINT_T0,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_add_epi32,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_add_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_add_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_and_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_andnot_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_castps_si128,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_castsi128_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_cmpeq_ps,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_cmpgt_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_cmpgt_ps,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_cmplt_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_cmplt_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_cvtepi32_ps,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_cvtps_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_cvtsi128_si32,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_cvtss_f32,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_div_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_loadu_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_loadu_si128,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_max_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_min_ps,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_movehl_ps,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_movemask_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_movemask_ps,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_mul_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_mul_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_or_ps,
    // det-scan: allow(simd_type): non-arithmetic cache-line prefetch hint
    _mm_prefetch,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_set1_epi32,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_set1_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_set1_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_setr_epi32,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_setzero_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_shuffle_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_sqrt_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_storeu_ps,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_sub_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_sub_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_unpackhi_ps,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_unpacklo_ps,
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    _mm_xor_pd,
    // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
    _mm_xor_ps,
};

#[cfg(test)]
// det-scan: allow(simd_type): test-only lane-mask primitive
use core::arch::x86_64::{_mm_cmpeq_epi32, _mm_or_si128, _mm_setzero_si128};

use super::{BodyStateW, BodyVelW, QuatW, SimdWide, Vec3W};
use crate::solver::sync_buf::SyncSlice;
use crate::solver::{BODY_STATE_DYNAMIC, BodyState};

/// 4-wide SSE2 register wrapper.
#[derive(Clone, Copy)]
// det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
pub(crate) struct Sse2Float(pub __m128);

/// 4-wide SSE2 backend.
#[derive(Clone, Copy)]
pub(crate) struct Sse2W4;

/// Hints the CPU to fetch the cache line containing `ptr` into L1/L2 cache ahead of a random-access
/// lookup. Pure microarchitectural hint: produces zero observable state or arithmetic difference.
#[inline(always)]
pub(crate) fn prefetch_t0<T>(ptr: *const T) {
    // SAFETY: `_mm_prefetch` is a non-faulting cache hint on x86_64.
    // det-scan: allow(simd_type): non-arithmetic cache-line prefetch hint
    unsafe {
        // det-scan: allow(simd_type): non-arithmetic cache-line prefetch hint
        _mm_prefetch(ptr.cast::<i8>(), _MM_HINT_T0);
    }
}

#[inline(always)]
fn transpose4(
    r0: Sse2Float,
    r1: Sse2Float,
    r2: Sse2Float,
    r3: Sse2Float,
) -> (Sse2Float, Sse2Float, Sse2Float, Sse2Float) {
    // SAFETY: SSE2 is guaranteed on x86_64.
    unsafe {
        // det-scan: allow(simd_type): Fast-mode SSE2 transpose, lane-exact
        let t0 = _mm_unpacklo_ps(r0.0, r2.0);
        // det-scan: allow(simd_type): Fast-mode SSE2 transpose, lane-exact
        let t1 = _mm_unpacklo_ps(r1.0, r3.0);
        // det-scan: allow(simd_type): Fast-mode SSE2 transpose, lane-exact
        let t2 = _mm_unpackhi_ps(r0.0, r2.0);
        // det-scan: allow(simd_type): Fast-mode SSE2 transpose, lane-exact
        let t3 = _mm_unpackhi_ps(r1.0, r3.0);
        (
            // det-scan: allow(simd_type): Fast-mode SSE2 transpose, lane-exact
            Sse2Float(_mm_unpacklo_ps(t0, t1)),
            // det-scan: allow(simd_type): Fast-mode SSE2 transpose, lane-exact
            Sse2Float(_mm_unpackhi_ps(t0, t1)),
            // det-scan: allow(simd_type): Fast-mode SSE2 transpose, lane-exact
            Sse2Float(_mm_unpacklo_ps(t2, t3)),
            // det-scan: allow(simd_type): Fast-mode SSE2 transpose, lane-exact
            Sse2Float(_mm_unpackhi_ps(t2, t3)),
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

impl SimdWide for Sse2W4 {
    const LANES: usize = 4;
    type Float = Sse2Float;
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
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_setzero_ps() })
    }

    #[inline(always)]
    fn splat(scalar: f32) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_set1_ps(scalar) })
    }

    #[inline(always)]
    fn load(data: &[f32]) -> Self::Float {
        debug_assert!(data.len() >= 4);
        // SAFETY: caller guarantees at least 4 f32 elements; `_mm_loadu_ps` allows unaligned reads.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_loadu_ps(data.as_ptr()) })
    }

    #[inline(always)]
    fn store(data: &mut [f32], v: Self::Float) {
        debug_assert!(data.len() >= 4);
        // SAFETY: caller guarantees at least 4 f32 elements; `_mm_storeu_ps` allows unaligned writes.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        unsafe { _mm_storeu_ps(data.as_mut_ptr(), v.0) }
    }

    #[inline(always)]
    fn from_i32_lanes(data: &[i32]) -> Self::Float {
        debug_assert!(data.len() >= 4);
        // SAFETY: caller guarantees at least 4 i32 elements.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            let ints = _mm_loadu_si128(data.as_ptr().cast::<__m128i>());
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            Sse2Float(_mm_cvtepi32_ps(ints))
        }
    }

    #[inline(always)]
    fn neg(a: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_xor_ps(a.0, _mm_set1_ps(-0.0)) })
    }

    #[inline(always)]
    fn abs(a: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_andnot_ps(_mm_set1_ps(-0.0), a.0) })
    }

    #[inline(always)]
    fn add(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_add_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn sub(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_sub_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn mul(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_mul_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn div(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_div_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn sqrt(a: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_sqrt_ps(a.0) })
    }

    #[inline(always)]
    fn min(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 `minps` returns `a < b ? a : b`, matching ScalarW4.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_min_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn max(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 `maxps` returns `a > b ? a : b`, matching ScalarW4.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_max_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn and(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_and_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn or(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_or_ps(a.0, b.0) })
    }

    #[cfg(test)]
    #[inline(always)]
    fn soft_mask(index_a: &[i32], index_b: &[i32]) -> Self::Float {
        debug_assert!(index_a.len() >= 4 && index_b.len() >= 4);
        // SAFETY: caller guarantees 4 i32 entries per slice.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            let zero = _mm_setzero_si128();
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            let a = _mm_cmpeq_epi32(_mm_loadu_si128(index_a.as_ptr().cast::<__m128i>()), zero);
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            let b = _mm_cmpeq_epi32(_mm_loadu_si128(index_b.as_ptr().cast::<__m128i>()), zero);
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            Sse2Float(_mm_castsi128_ps(_mm_or_si128(a, b)))
        }
    }

    #[inline(always)]
    fn eq(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_cmpeq_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn gt(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_cmpgt_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn lt(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_cmplt_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn all_zero(a: Self::Float) -> bool {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        unsafe { _mm_movemask_ps(_mm_cmpeq_ps(a.0, _mm_setzero_ps())) == 0xF }
    }

    #[inline(always)]
    fn any_true(mask: Self::Float) -> bool {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        unsafe { _mm_movemask_ps(mask.0) != 0 }
    }

    #[inline(always)]
    fn mask_bits(mask: Self::Float) -> u32 {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        unsafe { _mm_movemask_ps(mask.0) as u32 }
    }

    #[inline(always)]
    fn hmax(a: Self::Float) -> f32 {
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            let m1 = _mm_max_ps(a.0, _mm_shuffle_ps(a.0, a.0, 0xB1));
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            let m2 = _mm_max_ps(m1, _mm_shuffle_ps(m1, m1, 0x4E));
            // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
            _mm_cvtss_f32(m2)
        }
    }

    #[inline(always)]
    fn blend(a: Self::Float, b: Self::Float, mask: Self::Float) -> Self::Float {
        // SAFETY: SSE2 is guaranteed on x86_64.
        // det-scan: allow(simd_type): Fast-mode SSE2 wide backend, bit-identical to ScalarW4
        Sse2Float(unsafe { _mm_or_ps(_mm_and_ps(mask.0, b.0), _mm_andnot_ps(mask.0, a.0)) })
    }

    #[inline(always)]
    fn embed_index(value: Self::Float, base_index: i32, bit_count: u32) -> Self::Float {
        let mask = (1i32 << bit_count) - 1;
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode SSE2 embed index, bit-identical to ScalarW4
            let index = _mm_add_epi32(_mm_set1_epi32(base_index), _mm_setr_epi32(0, 1, 2, 3));
            // det-scan: allow(simd_type): Fast-mode SSE2 embed index, bit-identical to ScalarW4
            let clear_low = _mm_castsi128_ps(_mm_set1_epi32(!mask));
            // det-scan: allow(simd_type): Fast-mode SSE2 embed index, bit-identical to ScalarW4
            Sse2Float(_mm_or_ps(_mm_and_ps(value.0, clear_low), _mm_castsi128_ps(index)))
        }
    }

    #[inline(always)]
    fn min_index(a: Self::Float, bit_count: u32) -> usize {
        let mask = (1u32 << bit_count) - 1;
        // SAFETY: SSE2 is guaranteed on x86_64.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode SSE2 min index, bit-identical to ScalarW4
            let m1 = _mm_min_ps(a.0, _mm_shuffle_ps(a.0, a.0, 0xB1));
            // det-scan: allow(simd_type): Fast-mode SSE2 min index, bit-identical to ScalarW4
            let m2 = _mm_min_ps(m1, _mm_shuffle_ps(m1, m1, 0x4E));
            // det-scan: allow(simd_type): Fast-mode SSE2 min index, bit-identical to ScalarW4
            (_mm_cvtsi128_si32(_mm_castps_si128(m2)) as u32 & mask) as usize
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
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p0)),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p1)),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p2)),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p3)),
            );
            let (wx, wy, wz, _) = transpose4(
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p0.add(4))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p1.add(4))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p2.add(4))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p3.add(4))),
            );
            let (dpx, dpy, dpz, _) = transpose4(
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p0.add(8))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p1.add(8))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p2.add(8))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p3.add(8))),
            );
            let (dqx, dqy, dqz, dqs) = transpose4(
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p0.add(12))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p1.add(12))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p2.add(12))),
                // det-scan: allow(simd_type): Fast-mode SSE2 gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p3.add(12))),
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
                // det-scan: allow(simd_type): Fast-mode SSE2 velocity gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p0)),
                // det-scan: allow(simd_type): Fast-mode SSE2 velocity gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p1)),
                // det-scan: allow(simd_type): Fast-mode SSE2 velocity gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p2)),
                // det-scan: allow(simd_type): Fast-mode SSE2 velocity gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p3)),
            );
            let (wx, wy, wz, _) = transpose4(
                // det-scan: allow(simd_type): Fast-mode SSE2 velocity gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p0.add(4))),
                // det-scan: allow(simd_type): Fast-mode SSE2 velocity gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p1.add(4))),
                // det-scan: allow(simd_type): Fast-mode SSE2 velocity gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p2.add(4))),
                // det-scan: allow(simd_type): Fast-mode SSE2 velocity gather, bit-identical to ScalarW4
                Sse2Float(_mm_loadu_ps(p3.add(4))),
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
                // det-scan: allow(simd_type): Fast-mode SSE2 scatter, bit-identical to ScalarW4
                _mm_storeu_ps(dst, vs[lane].0);
                // det-scan: allow(simd_type): Fast-mode SSE2 scatter, bit-identical to ScalarW4
                _mm_storeu_ps(dst.add(4), ws[lane].0);
            }
        }
    }
}

/// Widens four `f32` to two `f64` pairs, low half first.
///
/// # Safety
/// The CPU must support SSE2, which every x86_64 target of the engine does.
#[inline(always)]
// det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
unsafe fn widen_pair(src: &[f32; 4]) -> (__m128d, __m128d) {
    // SAFETY: caller ensures SSE2 (guaranteed on x86_64) and `src` has 4 `f32` elements.
    // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
    unsafe {
        // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
        let v = _mm_loadu_ps(src.as_ptr());
        // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
        let lo = _mm_cvtps_pd(v);
        // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
        let hi = _mm_cvtps_pd(_mm_movehl_ps(v, v));
        // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
        (lo, hi)
    }
}

/// Four-wide `f64` residual check across all blocks of a held island using two SSE2 `f64x2` halves.
/// Performs separate IEEE-754 `mul`/`add`/`sub` with identical operation order to scalar `dot3`.
#[inline(always)]
pub(crate) fn hold_blocks_fail_w4(blocks: &[super::HoldBlockW4], vels: &[super::HoldVel], tol: f64) -> bool {
    // SAFETY: SSE2 is baseline on x86_64 and all array pointers reference 4-element `[f32; 4]`.
    unsafe {
        // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
        let sign = _mm_set1_pd(-0.0);
        // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
        let tol_v = _mm_set1_pd(tol);
        // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
        let neg_tol_v = _mm_set1_pd(-tol);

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
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let (rbx_lo, rbx_hi) = widen_pair(&pts.rb_x);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let (rby_lo, rby_hi) = widen_pair(&pts.rb_y);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let (rbz_lo, rbz_hi) = widen_pair(&pts.rb_z);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let (rax_lo, rax_hi) = widen_pair(&pts.ra_x);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let (ray_lo, ray_hi) = widen_pair(&pts.ra_y);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let (raz_lo, raz_hi) = widen_pair(&pts.ra_z);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let (lv_lo, lv_hi) = widen_pair(&pts.leaving);

            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let vn = _mm_set1_pd(vn_lin);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let nwb0 = _mm_set1_pd(n_wb[0]);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let nwb1 = _mm_set1_pd(n_wb[1]);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let nwb2 = _mm_set1_pd(n_wb[2]);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let nwa0 = _mm_set1_pd(n_wa[0]);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let nwa1 = _mm_set1_pd(n_wa[1]);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let nwa2 = _mm_set1_pd(n_wa[2]);

            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let db_lo = _mm_add_pd(
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                _mm_add_pd(_mm_mul_pd(rbx_lo, nwb0), _mm_mul_pd(rby_lo, nwb1)),
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                _mm_mul_pd(rbz_lo, nwb2),
            );
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let da_lo = _mm_add_pd(
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                _mm_add_pd(_mm_mul_pd(rax_lo, nwa0), _mm_mul_pd(ray_lo, nwa1)),
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                _mm_mul_pd(raz_lo, nwa2),
            );
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let r_lo = _mm_sub_pd(_mm_xor_pd(_mm_sub_pd(_mm_add_pd(vn, db_lo), da_lo), sign), lv_lo);

            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let db_hi = _mm_add_pd(
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                _mm_add_pd(_mm_mul_pd(rbx_hi, nwb0), _mm_mul_pd(rby_hi, nwb1)),
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                _mm_mul_pd(rbz_hi, nwb2),
            );
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let da_hi = _mm_add_pd(
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                _mm_add_pd(_mm_mul_pd(rax_hi, nwa0), _mm_mul_pd(ray_hi, nwa1)),
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                _mm_mul_pd(raz_hi, nwa2),
            );
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let r_hi = _mm_sub_pd(_mm_xor_pd(_mm_sub_pd(_mm_add_pd(vn, db_hi), da_hi), sign), lv_hi);

            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let gt_mask = (_mm_movemask_pd(_mm_cmpgt_pd(r_lo, tol_v)) as u8)
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                | ((_mm_movemask_pd(_mm_cmpgt_pd(r_hi, tol_v)) as u8) << 2);
            // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
            let lt_mask = (_mm_movemask_pd(_mm_cmplt_pd(r_lo, neg_tol_v)) as u8)
                // det-scan: allow(simd_type): bit-exact SSE2 f64x2 hold residual check
                | ((_mm_movemask_pd(_mm_cmplt_pd(r_hi, neg_tol_v)) as u8) << 2);
            if ((gt_mask | (lt_mask & pts.loaded_mask)) & pts.active_mask) != 0 {
                return true;
            }
        }
        false
    }
}
