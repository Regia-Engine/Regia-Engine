// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/simd_avx2.h and src/contact_solver_wide.inl (W8 gather/scatter), MIT licence.
//! 8-wide AVX2 backend for `x86_64`, runtime-dispatched and bit-identical to [`super::ScalarW8`].
//!
//! Callers must only invoke [`Avx2W8`] methods inside an `#[target_feature(enable = "avx2")]`
//! entry point gated by [`super::is_avx2_available`].

#![allow(unsafe_code)] // AVX2 intrinsics require unsafe in Rust core::arch.

// det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
use core::arch::x86_64::{
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    __m256,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    __m256i,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _CMP_EQ_OQ,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _CMP_GT_OQ,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _CMP_LT_OQ,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm_castps_si128,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm_cvtsi128_si32,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm_cvtss_f32,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm_loadu_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm_max_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm_min_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm_shuffle_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_add_epi32,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm256_add_pd,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_add_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_and_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_andnot_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_castps256_ps128,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_castsi256_ps,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm256_cmp_pd,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_cmp_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_cvtepi32_ps,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm256_cvtps_pd,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_div_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_extractf128_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_loadu_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_loadu_si256,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_max_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_min_ps,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm256_movemask_pd,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_movemask_ps,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm256_mul_pd,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_mul_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_or_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_permute2f128_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_set1_epi32,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm256_set1_pd,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_set1_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_setr_epi32,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_setzero_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_shuffle_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_sqrt_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_storeu_ps,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm256_sub_pd,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_sub_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_unpackhi_ps,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_unpacklo_ps,
    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
    _mm256_xor_pd,
    // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
    _mm256_xor_ps,
};

#[cfg(test)]
// det-scan: allow(simd_type): test-only lane-mask primitive
use core::arch::x86_64::{_mm256_cmpeq_epi32, _mm256_or_si256, _mm256_setzero_si256};

use super::{BodyStateW, BodyVelW, QuatW, SimdWide, Vec3W};
use crate::solver::sync_buf::SyncSlice;
use crate::solver::{BODY_STATE_DYNAMIC, BodyState};

/// 8-wide AVX2 register wrapper.
#[derive(Clone, Copy)]
// det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
pub(crate) struct Avx2Float(pub __m256);

/// 8-wide AVX2 backend.
#[derive(Clone, Copy)]
pub(crate) struct Avx2W8;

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

#[inline(always)]
#[allow(clippy::too_many_arguments)]
// SAFETY: callers run this only from an `#[target_feature(enable = "avx2")]` entry gated by
// `is_avx2_available()`. The unpack and permute intrinsics read the eight registers they are given.
unsafe fn transpose8(
    r0: Avx2Float,
    r1: Avx2Float,
    r2: Avx2Float,
    r3: Avx2Float,
    r4: Avx2Float,
    r5: Avx2Float,
    r6: Avx2Float,
    r7: Avx2Float,
) -> [Avx2Float; 8] {
    // SAFETY: caller ensures AVX2 target feature is active.
    unsafe {
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let t0 = _mm256_unpacklo_ps(r0.0, r1.0);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let t1 = _mm256_unpackhi_ps(r0.0, r1.0);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let t2 = _mm256_unpacklo_ps(r2.0, r3.0);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let t3 = _mm256_unpackhi_ps(r2.0, r3.0);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let t4 = _mm256_unpacklo_ps(r4.0, r5.0);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let t5 = _mm256_unpackhi_ps(r4.0, r5.0);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let t6 = _mm256_unpacklo_ps(r6.0, r7.0);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let t7 = _mm256_unpackhi_ps(r6.0, r7.0);

        // 0x44 = _MM_SHUFFLE(1, 0, 1, 0), 0xEE = _MM_SHUFFLE(3, 2, 3, 2).
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let tt0 = _mm256_shuffle_ps(t0, t2, 0x44);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let tt1 = _mm256_shuffle_ps(t0, t2, 0xEE);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let tt2 = _mm256_shuffle_ps(t1, t3, 0x44);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let tt3 = _mm256_shuffle_ps(t1, t3, 0xEE);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let tt4 = _mm256_shuffle_ps(t4, t6, 0x44);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let tt5 = _mm256_shuffle_ps(t4, t6, 0xEE);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let tt6 = _mm256_shuffle_ps(t5, t7, 0x44);
        // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
        let tt7 = _mm256_shuffle_ps(t5, t7, 0xEE);

        [
            // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
            Avx2Float(_mm256_permute2f128_ps(tt0, tt4, 0x20)),
            // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
            Avx2Float(_mm256_permute2f128_ps(tt1, tt5, 0x20)),
            // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
            Avx2Float(_mm256_permute2f128_ps(tt2, tt6, 0x20)),
            // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
            Avx2Float(_mm256_permute2f128_ps(tt3, tt7, 0x20)),
            // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
            Avx2Float(_mm256_permute2f128_ps(tt0, tt4, 0x31)),
            // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
            Avx2Float(_mm256_permute2f128_ps(tt1, tt5, 0x31)),
            // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
            Avx2Float(_mm256_permute2f128_ps(tt2, tt6, 0x31)),
            // det-scan: allow(simd_type): Fast-mode AVX2 transpose, lane-exact
            Avx2Float(_mm256_permute2f128_ps(tt3, tt7, 0x31)),
        ]
    }
}

impl SimdWide for Avx2W8 {
    const LANES: usize = 8;
    type Float = Avx2Float;
    type Indices = [i32; 8];
    type Lanes = [f32; 8];

    #[inline(always)]
    fn zero_indices() -> Self::Indices {
        [0; 8]
    }

    #[inline(always)]
    fn splat_lanes(value: f32) -> Self::Lanes {
        [value; 8]
    }

    #[inline(always)]
    fn zero() -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_setzero_ps() })
    }

    #[inline(always)]
    fn splat(scalar: f32) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_set1_ps(scalar) })
    }

    #[inline(always)]
    fn load(data: &[f32]) -> Self::Float {
        debug_assert!(data.len() >= 8);
        // SAFETY: caller guarantees 8 f32 elements and AVX2 target feature.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_loadu_ps(data.as_ptr()) })
    }

    #[inline(always)]
    fn store(data: &mut [f32], v: Self::Float) {
        debug_assert!(data.len() >= 8);
        // SAFETY: caller guarantees 8 f32 elements and AVX2 target feature.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        unsafe { _mm256_storeu_ps(data.as_mut_ptr(), v.0) }
    }

    #[inline(always)]
    fn from_i32_lanes(data: &[i32]) -> Self::Float {
        debug_assert!(data.len() >= 8);
        // SAFETY: caller guarantees 8 i32 elements and AVX2 target feature.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let ints = _mm256_loadu_si256(data.as_ptr().cast::<__m256i>());
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            Avx2Float(_mm256_cvtepi32_ps(ints))
        }
    }

    #[inline(always)]
    fn neg(a: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_xor_ps(a.0, _mm256_set1_ps(-0.0)) })
    }

    #[inline(always)]
    fn abs(a: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_andnot_ps(_mm256_set1_ps(-0.0), a.0) })
    }

    #[inline(always)]
    fn add(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_add_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn sub(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_sub_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn mul(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_mul_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn div(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_div_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn sqrt(a: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_sqrt_ps(a.0) })
    }

    #[inline(always)]
    fn min(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: AVX2 `vminps` returns `a < b ? a : b`, matching ScalarW8.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_min_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn max(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: AVX2 `vmaxps` returns `a > b ? a : b`, matching ScalarW8.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_max_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn and(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_and_ps(a.0, b.0) })
    }

    #[inline(always)]
    fn or(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_or_ps(a.0, b.0) })
    }

    #[cfg(test)]
    #[inline(always)]
    fn soft_mask(index_a: &[i32], index_b: &[i32]) -> Self::Float {
        debug_assert!(index_a.len() >= 8 && index_b.len() >= 8);
        // SAFETY: caller guarantees 8 i32 elements per slice and AVX2 target feature.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let zero = _mm256_setzero_si256();
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let a = _mm256_cmpeq_epi32(_mm256_loadu_si256(index_a.as_ptr().cast::<__m256i>()), zero);
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let b = _mm256_cmpeq_epi32(_mm256_loadu_si256(index_b.as_ptr().cast::<__m256i>()), zero);
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            Avx2Float(_mm256_castsi256_ps(_mm256_or_si256(a, b)))
        }
    }

    #[inline(always)]
    fn eq(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_cmp_ps(a.0, b.0, _CMP_EQ_OQ) })
    }

    #[inline(always)]
    fn gt(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_cmp_ps(a.0, b.0, _CMP_GT_OQ) })
    }

    #[inline(always)]
    fn lt(a: Self::Float, b: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_cmp_ps(a.0, b.0, _CMP_LT_OQ) })
    }

    #[inline(always)]
    fn all_zero(a: Self::Float) -> bool {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        unsafe { _mm256_movemask_ps(_mm256_cmp_ps(a.0, _mm256_setzero_ps(), _CMP_EQ_OQ)) == 0xFF }
    }

    #[inline(always)]
    fn any_true(mask: Self::Float) -> bool {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        unsafe { _mm256_movemask_ps(mask.0) != 0 }
    }

    #[inline(always)]
    fn mask_bits(mask: Self::Float) -> u32 {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        unsafe { _mm256_movemask_ps(mask.0) as u32 }
    }

    #[inline(always)]
    fn hmax(a: Self::Float) -> f32 {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let lo = _mm256_castps256_ps128(a.0);
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let hi = _mm256_extractf128_ps(a.0, 1);
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let m0 = _mm_max_ps(lo, hi);
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let m1 = _mm_max_ps(m0, _mm_shuffle_ps(m0, m0, 0xB1));
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            let m2 = _mm_max_ps(m1, _mm_shuffle_ps(m1, m1, 0x4E));
            // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
            _mm_cvtss_f32(m2)
        }
    }

    #[inline(always)]
    fn blend(a: Self::Float, b: Self::Float, mask: Self::Float) -> Self::Float {
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        // det-scan: allow(simd_type): Fast-mode AVX2 wide backend, bit-identical to ScalarW8
        Avx2Float(unsafe { _mm256_or_ps(_mm256_and_ps(mask.0, b.0), _mm256_andnot_ps(mask.0, a.0)) })
    }

    #[inline(always)]
    fn embed_index(value: Self::Float, base_index: i32, bit_count: u32) -> Self::Float {
        let mask = (1i32 << bit_count) - 1;
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode AVX2 embed index, bit-identical to ScalarW8
            let base_v = _mm256_set1_epi32(base_index);
            // det-scan: allow(simd_type): Fast-mode AVX2 embed index, bit-identical to ScalarW8
            let ramp = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
            // det-scan: allow(simd_type): Fast-mode AVX2 embed index, bit-identical to ScalarW8
            let index = _mm256_add_epi32(base_v, ramp);
            // det-scan: allow(simd_type): Fast-mode AVX2 embed index, bit-identical to ScalarW8
            let clear_low = _mm256_castsi256_ps(_mm256_set1_epi32(!mask));
            // det-scan: allow(simd_type): Fast-mode AVX2 embed index, bit-identical to ScalarW8
            let masked = _mm256_and_ps(value.0, clear_low);
            // det-scan: allow(simd_type): Fast-mode AVX2 embed index, bit-identical to ScalarW8
            let idx_ps = _mm256_castsi256_ps(index);
            // det-scan: allow(simd_type): Fast-mode AVX2 embed index, bit-identical to ScalarW8
            Avx2Float(_mm256_or_ps(masked, idx_ps))
        }
    }

    #[inline(always)]
    fn min_index(a: Self::Float, bit_count: u32) -> usize {
        let mask = (1u32 << bit_count) - 1;
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        unsafe {
            // det-scan: allow(simd_type): Fast-mode AVX2 min index, bit-identical to ScalarW8
            let lo = _mm256_castps256_ps128(a.0);
            // det-scan: allow(simd_type): Fast-mode AVX2 min index, bit-identical to ScalarW8
            let hi = _mm256_extractf128_ps::<1>(a.0);
            // det-scan: allow(simd_type): Fast-mode AVX2 min index, bit-identical to ScalarW8
            let m0 = _mm_min_ps(lo, hi);
            // det-scan: allow(simd_type): Fast-mode AVX2 min index, bit-identical to ScalarW8
            let m1 = _mm_min_ps(_mm_shuffle_ps(m0, m0, 0xB1), m0);
            // det-scan: allow(simd_type): Fast-mode AVX2 min index, bit-identical to ScalarW8
            let m2 = _mm_min_ps(_mm_shuffle_ps(m1, m1, 0x4E), m1);
            // det-scan: allow(simd_type): Fast-mode AVX2 min index, bit-identical to ScalarW8
            (_mm_cvtsi128_si32(_mm_castps_si128(m2)) as u32 & mask) as usize
        }
    }

    #[inline(always)]
    fn gather_bodies(states: SyncSlice<'_, BodyState>, indices: &Self::Indices) -> BodyStateW<Self> {
        let p0 = load_body_f32_ptr(states, indices[0]);
        let p1 = load_body_f32_ptr(states, indices[1]);
        let p2 = load_body_f32_ptr(states, indices[2]);
        let p3 = load_body_f32_ptr(states, indices[3]);
        let p4 = load_body_f32_ptr(states, indices[4]);
        let p5 = load_body_f32_ptr(states, indices[5]);
        let p6 = load_body_f32_ptr(states, indices[6]);
        let p7 = load_body_f32_ptr(states, indices[7]);
        // SAFETY: `BodyState` is `#[repr(C, align(64))]` with 16 `f32`-sized slots and AVX2 is active.
        unsafe {
            let vw = transpose8(
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p0)),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p1)),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p2)),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p3)),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p4)),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p5)),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p6)),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p7)),
            );
            let dpdq = transpose8(
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p0.add(8))),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p1.add(8))),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p2.add(8))),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p3.add(8))),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p4.add(8))),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p5.add(8))),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p6.add(8))),
                // det-scan: allow(simd_type): Fast-mode AVX2 gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p7.add(8))),
            );
            BodyStateW {
                vel: BodyVelW {
                    v: Vec3W {
                        x: vw[0],
                        y: vw[1],
                        z: vw[2],
                    },
                    w: Vec3W {
                        x: vw[4],
                        y: vw[5],
                        z: vw[6],
                    },
                },
                dp: Vec3W {
                    x: dpdq[0],
                    y: dpdq[1],
                    z: dpdq[2],
                },
                dq: QuatW {
                    v: Vec3W {
                        x: dpdq[4],
                        y: dpdq[5],
                        z: dpdq[6],
                    },
                    s: dpdq[7],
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
        let p4 = load_body_f32_ptr(states, indices[4]);
        let p5 = load_body_f32_ptr(states, indices[5]);
        let p6 = load_body_f32_ptr(states, indices[6]);
        let p7 = load_body_f32_ptr(states, indices[7]);
        // SAFETY: `BodyState` is `#[repr(C, align(64))]` with `v` and `w` in slots 0..8 and AVX2 is active.
        unsafe {
            let vw = transpose8(
                // det-scan: allow(simd_type): Fast-mode AVX2 velocity gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p0)),
                // det-scan: allow(simd_type): Fast-mode AVX2 velocity gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p1)),
                // det-scan: allow(simd_type): Fast-mode AVX2 velocity gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p2)),
                // det-scan: allow(simd_type): Fast-mode AVX2 velocity gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p3)),
                // det-scan: allow(simd_type): Fast-mode AVX2 velocity gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p4)),
                // det-scan: allow(simd_type): Fast-mode AVX2 velocity gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p5)),
                // det-scan: allow(simd_type): Fast-mode AVX2 velocity gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p6)),
                // det-scan: allow(simd_type): Fast-mode AVX2 velocity gather, bit-identical to ScalarW8
                Avx2Float(_mm256_loadu_ps(p7)),
            );
            BodyVelW {
                v: Vec3W {
                    x: vw[0],
                    y: vw[1],
                    z: vw[2],
                },
                w: Vec3W {
                    x: vw[4],
                    y: vw[5],
                    z: vw[6],
                },
            }
        }
    }

    #[inline(always)]
    fn scatter_vel(states: SyncSlice<'_, BodyState>, indices: &Self::Indices, vel: &BodyVelW<Self>) {
        let zero = Self::zero();
        // SAFETY: only called from an `#[target_feature(enable = "avx2")]` entry point.
        let vws = unsafe { transpose8(vel.v.x, vel.v.y, vel.v.z, zero, vel.w.x, vel.w.y, vel.w.z, zero) };
        for (lane, vw) in vws.iter().enumerate() {
            let idx = indices[lane];
            if idx == 0 {
                continue;
            }
            let slot = (idx - 1) as usize;
            debug_assert!(slot < states.len());
            // SAFETY: graph coloring guarantees exclusive access to dynamic bodies in this color;
            // offsets 0..8 (`v`, `pad0`, `w`, `pad1`) are `f32` fields, `flags` at offset 11 is untouched.
            unsafe {
                let p = states.as_mut_ptr().add(slot);
                let flags = core::ptr::addr_of!((*p).flags).read();
                if (flags & BODY_STATE_DYNAMIC) == 0 {
                    continue;
                }
                let dst = p.cast::<f32>();
                // det-scan: allow(simd_type): Fast-mode AVX2 scatter, bit-identical to ScalarW8
                _mm256_storeu_ps(dst, vw.0);
            }
        }
    }
}

/// Four-wide `f64` residual check across all blocks of a held island using AVX2 `f64x4` without
/// FMA, executing the full island block loop inside one AVX2 target-feature region so constants
/// stay hoisted and `vzeroupper` runs once per island rather than once per contact manifold.
///
/// # Safety
/// Must only be called when [`super::is_avx2_available`] returns `true`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn hold_blocks_fail_w4(
    blocks: &[super::HoldBlockW4],
    vels: &[super::HoldVel],
    tol: f64,
) -> bool {
    // SAFETY: caller upholds AVX2 availability; every array pointer references a 4-element `[f32; 4]`.
    unsafe {
        // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
        let sign = _mm256_set1_pd(-0.0);
        // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
        let tol_v = _mm256_set1_pd(tol);
        // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
        let neg_tol_v = _mm256_set1_pd(-tol);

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

            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let rbx = _mm256_cvtps_pd(_mm_loadu_ps(pts.rb_x.as_ptr()));
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let rby = _mm256_cvtps_pd(_mm_loadu_ps(pts.rb_y.as_ptr()));
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let rbz = _mm256_cvtps_pd(_mm_loadu_ps(pts.rb_z.as_ptr()));
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let rax = _mm256_cvtps_pd(_mm_loadu_ps(pts.ra_x.as_ptr()));
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let ray = _mm256_cvtps_pd(_mm_loadu_ps(pts.ra_y.as_ptr()));
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let raz = _mm256_cvtps_pd(_mm_loadu_ps(pts.ra_z.as_ptr()));
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let lv = _mm256_cvtps_pd(_mm_loadu_ps(pts.leaving.as_ptr()));

            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let dot_b = _mm256_add_pd(
                // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
                _mm256_add_pd(
                    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
                    _mm256_mul_pd(rbx, _mm256_set1_pd(n_wb[0])),
                    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
                    _mm256_mul_pd(rby, _mm256_set1_pd(n_wb[1])),
                ),
                // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
                _mm256_mul_pd(rbz, _mm256_set1_pd(n_wb[2])),
            );
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let dot_a = _mm256_add_pd(
                // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
                _mm256_add_pd(
                    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
                    _mm256_mul_pd(rax, _mm256_set1_pd(n_wa[0])),
                    // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
                    _mm256_mul_pd(ray, _mm256_set1_pd(n_wa[1])),
                ),
                // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
                _mm256_mul_pd(raz, _mm256_set1_pd(n_wa[2])),
            );
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let inner = _mm256_sub_pd(_mm256_add_pd(_mm256_set1_pd(vn_lin), dot_b), dot_a);
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let r = _mm256_sub_pd(_mm256_xor_pd(inner, sign), lv);

            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let gt_mask = _mm256_movemask_pd(_mm256_cmp_pd::<_CMP_GT_OQ>(r, tol_v)) as u8;
            // det-scan: allow(simd_type): bit-exact AVX2 f64x4 hold residual check
            let lt_mask = _mm256_movemask_pd(_mm256_cmp_pd::<_CMP_LT_OQ>(r, neg_tol_v)) as u8;
            if ((gt_mask | (lt_mask & pts.loaded_mask)) & pts.active_mask) != 0 {
                return true;
            }
        }
        false
    }
}
