// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/simd.h, src/simd_wide.h and src/simd.c, MIT licence.
//! Platform-abstracted wide float lanes (`W4` and `W8`) with bit-identical scalar, SSE2, AVX2 and
//! NEON backends.
//!
//! Every backend performs IEEE 754 single-precision arithmetic with separate multiply and add (no
//! fused multiply-add contraction), correctly rounded square roots and identical tie behavior on
//! `min`/`max` (`a < b ? a : b` and `a > b ? a : b`), so scalar, SSE2, AVX2 and NEON produce the
//! same bits lane for lane on every supported architecture.

mod scalar;

// det-scan: allow(arch_cfg): platform seam for SSE2 wide backend, bit-identical to scalar
#[cfg(target_arch = "x86_64")]
pub(crate) mod sse2;

// det-scan: allow(arch_cfg): platform seam for AVX2 wide backend, bit-identical to scalar
#[cfg(target_arch = "x86_64")]
pub(crate) mod avx2;

// det-scan: allow(arch_cfg): platform seam for NEON wide backend, bit-identical to scalar
#[cfg(target_arch = "aarch64")]
pub(crate) mod neon;

pub(crate) use scalar::{ScalarW4, ScalarW8};

use crate::constants::FLT_MIN;
use crate::solver::BodyState;
use crate::solver::sync_buf::SyncSlice;

/// Maximum SIMD lane width supported by the wide solver.
pub const MAX_SIMD_WIDTH: usize = 8;

/// Wide SIMD backend selection for [`crate::Mode::Fast`] steps.
///
/// [`crate::Mode::Strict`] ignores this setting and always runs single-threaded on the bit-identical
/// 4-wide backend (SSE2 on `x86_64`, NEON on `aarch64`, scalar fallback elsewhere). In a wide
/// [`crate::Mode::Fast`] step (`ExecConfig::wide_solver`), every variant produces the same
/// simulation bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SimdWidth {
    /// Detect the widest hardware SIMD backend at runtime (AVX2 8-wide on `x86_64` when available,
    /// SSE2 4-wide otherwise, NEON 4-wide on `aarch64`, 4-wide scalar elsewhere).
    #[default]
    Auto,
    /// Force 4-wide execution (SSE2 on `x86_64`, NEON on `aarch64`, scalar fallback elsewhere).
    W4,
    /// Force 8-wide execution (AVX2 on `x86_64` when supported, 8-wide scalar fallback otherwise).
    W8,
    /// Force the 4-wide scalar-lane backend (no SIMD intrinsics).
    Scalar4,
    /// Force the 8-wide scalar-lane backend (no SIMD intrinsics).
    Scalar8,
}

impl SimdWidth {
    /// Resolve this setting to the effective lane count (4 or 8) on the current CPU.
    #[must_use]
    pub fn resolved_lanes(self) -> usize {
        match self {
            Self::Auto => detect_simd_width(),
            Self::W4 | Self::Scalar4 => 4,
            Self::W8 | Self::Scalar8 => 8,
        }
    }
}

/// Whether the running CPU supports AVX2 (Box3D's `b3IsAVX2Available`).
#[must_use]
pub fn is_avx2_available() -> bool {
    // det-scan: allow(arch_cfg): runtime AVX2 dispatch selects an arithmetic-equivalent backend
    #[cfg(target_arch = "x86_64")]
    {
        // det-scan: allow(arch_cfg): runtime AVX2 dispatch selects an arithmetic-equivalent backend
        std::arch::is_x86_feature_detected!("avx2")
    }
    // det-scan: allow(arch_cfg): non-x86_64 fallback for AVX2 availability probe
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// The widest hardware lane count available on the current CPU: 8 with AVX2, 4 otherwise
/// (Box3D's `b3GetSIMDWidth`).
#[must_use]
pub fn detect_simd_width() -> usize {
    if is_avx2_available() { 8 } else { 4 }
}

/// Hints the CPU to fetch the cache line containing `ptr` ahead of a random-access lookup.
/// Pure cache hint (no-op on targets without an intrinsic); never alters arithmetic or state.
#[inline(always)]
pub(crate) fn prefetch_read<T>(ptr: *const T) {
    // det-scan: allow(arch_cfg): microarchitectural cache hint only, zero arithmetic effect
    #[cfg(target_arch = "x86_64")]
    sse2::prefetch_t0(ptr);
    // det-scan: allow(arch_cfg): no-op fallback on other architectures
    #[cfg(not(target_arch = "x86_64"))]
    let _ = ptr;
}

/// Hints the CPU to fetch the cache line `byte_offset` bytes past the start of `value`.
#[inline(always)]
pub(crate) fn prefetch_offset<T>(value: &T, byte_offset: usize) {
    prefetch_read(core::ptr::from_ref(value).cast::<u8>().wrapping_add(byte_offset));
}

/// A fixed-width float lane backend (`LANES` = 1, 4 or 8).
///
/// All operations are pure value transforms with IEEE single-precision semantics and no fused
/// multiply-add contraction.
pub(crate) trait SimdWide: Copy + Sized {
    /// Number of `f32` lanes (1, 4 or 8).
    const LANES: usize;

    /// The opaque wide float register / lane array.
    type Float: Copy + Send + Sync;

    /// Fixed-width lane index array (`[i32; 4]` for 4-wide, `[i32; 8]` for 8-wide).
    type Indices: Copy + Send + Sync + AsRef<[i32]> + AsMut<[i32]>;

    /// Fixed-width scalar float array matching `Self::LANES` (`[f32; 4]` or `[f32; 8]`).
    type Lanes: Copy + Default + AsRef<[f32]> + AsMut<[f32]>;

    /// All lanes `0`.
    fn zero_indices() -> Self::Indices;

    /// Scalar lane array filled with `value`.
    fn splat_lanes(value: f32) -> Self::Lanes;

    /// All lanes `+0.0`.
    fn zero() -> Self::Float;

    /// Broadcast `scalar` to every lane.
    fn splat(scalar: f32) -> Self::Float;

    /// Load `Self::LANES` floats from `data`.
    fn load(data: &[f32]) -> Self::Float;

    /// Store `Self::LANES` floats into `data`.
    fn store(data: &mut [f32], v: Self::Float);

    /// Convert `Self::LANES` `i32` values to `f32` lanes.
    fn from_i32_lanes(data: &[i32]) -> Self::Float;

    /// Sign-bit negation (`-a`, flipping the sign bit of zeros too).
    fn neg(a: Self::Float) -> Self::Float;

    /// Absolute value (clears the sign bit).
    fn abs(a: Self::Float) -> Self::Float;

    /// Lane-wise `a + b`.
    fn add(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Lane-wise `a - b`.
    fn sub(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Lane-wise `a * b`.
    fn mul(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Lane-wise `a / b`.
    fn div(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Lane-wise IEEE square root.
    fn sqrt(a: Self::Float) -> Self::Float;

    /// Lane-wise `a + b * c` (two roundings, never fused).
    #[cfg(test)]
    #[inline(always)]
    fn add_mul(a: Self::Float, b: Self::Float, c: Self::Float) -> Self::Float {
        Self::add(a, Self::mul(b, c))
    }

    /// Lane-wise `if a < b { a } else { b }` (matches SSE2/AVX2 `_mm_min_ps` on every target).
    fn min(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Lane-wise `if a > b { a } else { b }` (matches SSE2/AVX2 `_mm_max_ps` on every target).
    fn max(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Mask AND.
    fn and(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Mask OR.
    fn or(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Lane mask `index_a[lane] == 0 || index_b[lane] == 0`.
    #[cfg(test)]
    fn soft_mask(index_a: &[i32], index_b: &[i32]) -> Self::Float;

    /// Lane mask `a == b`.
    fn eq(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Lane mask `a > b`.
    fn gt(a: Self::Float, b: Self::Float) -> Self::Float;

    /// Lane mask `a < b`.
    fn lt(a: Self::Float, b: Self::Float) -> Self::Float;

    /// `true` iff every lane equals `0.0`.
    fn all_zero(a: Self::Float) -> bool;

    /// `true` iff any lane of `mask` is true.
    fn any_true(mask: Self::Float) -> bool;

    /// Bitmask of true lanes in `mask` (bit `i` set iff lane `i` is true).
    fn mask_bits(mask: Self::Float) -> u32;

    /// Horizontal maximum across all lanes (for finite non-NaN lanes).
    fn hmax(a: Self::Float) -> f32;

    /// Lane-wise `if mask { b } else { a }`.
    fn blend(a: Self::Float, b: Self::Float, mask: Self::Float) -> Self::Float;

    /// Embed lane index `base_index + lane` into the low `bit_count` mantissa bits of positive
    /// finite values (Box3D's `b3EmbedIndexW`).
    fn embed_index(value: Self::Float, base_index: i32, bit_count: u32) -> Self::Float;

    /// Recover the embedded low `bit_count`-bit index from the minimum lane of `a` (Box3D's
    /// `b3MinIndexW`).
    fn min_index(a: Self::Float, bit_count: u32) -> usize;

    /// Gather `Self::LANES` awake body states by 1-based `indices` (0 means static/identity) from
    /// a color-disjoint state buffer.
    fn gather_bodies(states: SyncSlice<'_, BodyState>, indices: &Self::Indices) -> BodyStateW<Self>;

    /// Gather only linear and angular velocities for `Self::LANES` awake bodies by 1-based
    /// `indices` (0 means static/zero) from a color-disjoint state buffer.
    fn gather_vel(states: SyncSlice<'_, BodyState>, indices: &Self::Indices) -> BodyVelW<Self>;

    /// Scatter `Self::LANES` velocities back into dynamic awake body states (0 or non-dynamic
    /// skipped) in a color-disjoint state buffer.
    fn scatter_vel(states: SyncSlice<'_, BodyState>, indices: &Self::Indices, vel: &BodyVelW<Self>);
}

/// Wide 2D vector (Box3D's `b3Vec2W`).
#[derive(Clone, Copy)]
pub(crate) struct Vec2W<W: SimdWide> {
    pub x: W::Float,
    pub y: W::Float,
}

impl<W: SimdWide> Vec2W<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        Self {
            x: W::zero(),
            y: W::zero(),
        }
    }
}

/// Wide 3D vector in SoA form (Box3D's `b3Vec3W`).
#[derive(Clone, Copy)]
pub(crate) struct Vec3W<W: SimdWide> {
    pub x: W::Float,
    pub y: W::Float,
    pub z: W::Float,
}

impl<W: SimdWide> Vec3W<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self { x: z, y: z, z }
    }

    #[inline(always)]
    pub fn add(self, b: Self) -> Self {
        Self {
            x: W::add(self.x, b.x),
            y: W::add(self.y, b.y),
            z: W::add(self.z, b.z),
        }
    }

    #[inline(always)]
    pub fn sub(self, b: Self) -> Self {
        Self {
            x: W::sub(self.x, b.x),
            y: W::sub(self.y, b.y),
            z: W::sub(self.z, b.z),
        }
    }

    #[inline(always)]
    pub fn scale(self, s: W::Float) -> Self {
        Self {
            x: W::mul(s, self.x),
            y: W::mul(s, self.y),
            z: W::mul(s, self.z),
        }
    }

    /// `self + s * b`.
    #[inline(always)]
    pub fn add_scaled(self, s: W::Float, b: Self) -> Self {
        Self {
            x: W::add(self.x, W::mul(s, b.x)),
            y: W::add(self.y, W::mul(s, b.y)),
            z: W::add(self.z, W::mul(s, b.z)),
        }
    }

    /// `(x*x + y*y) + z*z`.
    #[inline(always)]
    pub fn dot(self, b: Self) -> W::Float {
        W::add(
            W::add(W::mul(self.x, b.x), W::mul(self.y, b.y)),
            W::mul(self.z, b.z),
        )
    }

    /// Cross product.
    #[inline(always)]
    pub fn cross(self, b: Self) -> Self {
        Self {
            x: W::sub(W::mul(self.y, b.z), W::mul(self.z, b.y)),
            y: W::sub(W::mul(self.z, b.x), W::mul(self.x, b.z)),
            z: W::sub(W::mul(self.x, b.y), W::mul(self.y, b.x)),
        }
    }

    /// Unit vector perpendicular to unit `self` (Box3D's `b3PerpW`).
    #[inline(always)]
    pub fn perp(self) -> Self {
        let zero = W::zero();
        let half = W::splat(0.5);
        let mask = W::or(W::lt(self.x, W::neg(half)), W::gt(self.x, half));
        let p = Self {
            x: W::blend(zero, self.y, mask),
            y: W::blend(self.z, W::neg(self.x), mask),
            z: W::blend(W::neg(self.y), zero, mask),
        };
        let len_sq = p.dot(p);
        let valid = W::gt(len_sq, W::splat(1000.0 * FLT_MIN));
        let s = W::blend(zero, W::div(W::splat(1.0), W::sqrt(len_sq)), valid);
        p.scale(s)
    }
}

/// Wide quaternion (Box3D's `b3QuatW`).
#[derive(Clone, Copy)]
pub(crate) struct QuatW<W: SimdWide> {
    pub v: Vec3W<W>,
    pub s: W::Float,
}

#[cfg(test)]
impl<W: SimdWide> QuatW<W> {
    /// Inverse-rotate `a` by `self` (Box3D's `b3InvRotateVectorW`).
    #[inline(always)]
    pub fn inv_rotate(self, a: Vec3W<W>) -> Vec3W<W> {
        let t = self.v.cross(a);
        let t = Vec3W {
            x: W::add(t.x, t.x),
            y: W::add(t.y, t.y),
            z: W::add(t.z, t.z),
        };
        let u = self.v.cross(t);
        Vec3W {
            x: W::add(W::sub(a.x, W::mul(self.s, t.x)), u.x),
            y: W::add(W::sub(a.y, W::mul(self.s, t.y)), u.y),
            z: W::add(W::sub(a.z, W::mul(self.s, t.z)), u.z),
        }
    }
}

/// Wide symmetric 2×2 matrix (Box3D's `b3SymMatrix2W`).
#[derive(Clone, Copy)]
pub(crate) struct SymMatrix2W<W: SimdWide> {
    pub cxx: W::Float,
    pub cxy: W::Float,
    pub cyy: W::Float,
}

impl<W: SimdWide> SymMatrix2W<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self {
            cxx: z,
            cxy: z,
            cyy: z,
        }
    }

    #[inline(always)]
    pub fn mul_v(self, a: Vec2W<W>) -> Vec2W<W> {
        Vec2W {
            x: W::add(W::mul(self.cxx, a.x), W::mul(self.cxy, a.y)),
            y: W::add(W::mul(self.cxy, a.x), W::mul(self.cyy, a.y)),
        }
    }
}

/// Wide symmetric 3×3 matrix (Box3D's `b3SymMatrix3W`).
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct SymMatrix3W<W: SimdWide> {
    pub cxx: W::Float,
    pub cxy: W::Float,
    pub cxz: W::Float,
    pub cyy: W::Float,
    pub cyz: W::Float,
    pub czz: W::Float,
}

#[cfg(test)]
impl<W: SimdWide> SymMatrix3W<W> {
    /// `self * a` with Box3D's right-associated sum order (`b3MulMVW`).
    #[inline(always)]
    pub fn mul_v(self, a: Vec3W<W>) -> Vec3W<W> {
        Vec3W {
            x: W::add(
                W::mul(self.cxx, a.x),
                W::add(W::mul(self.cxy, a.y), W::mul(self.cxz, a.z)),
            ),
            y: W::add(
                W::mul(self.cxy, a.x),
                W::add(W::mul(self.cyy, a.y), W::mul(self.cyz, a.z)),
            ),
            z: W::add(
                W::mul(self.cxz, a.x),
                W::add(W::mul(self.cyz, a.y), W::mul(self.czz, a.z)),
            ),
        }
    }

    /// Inverse of a symmetric 3×3 matrix (Box3D's `b3InvertSymW`).
    #[inline(always)]
    pub fn invert(self) -> Self {
        let cxx = W::sub(W::mul(self.cyy, self.czz), W::mul(self.cyz, self.cyz));
        let cxy = W::sub(W::mul(self.cxz, self.cyz), W::mul(self.cxy, self.czz));
        let cxz = W::sub(W::mul(self.cxy, self.cyz), W::mul(self.cxz, self.cyy));
        let cyy = W::sub(W::mul(self.cxx, self.czz), W::mul(self.cxz, self.cxz));
        let cyz = W::sub(W::mul(self.cxy, self.cxz), W::mul(self.cxx, self.cyz));
        let czz = W::sub(W::mul(self.cxx, self.cyy), W::mul(self.cxy, self.cxy));

        let det = W::add(
            W::mul(self.cxx, cxx),
            W::add(W::mul(self.cxy, cxy), W::mul(self.cxz, cxz)),
        );
        let valid = W::gt(W::abs(det), W::splat(1000.0 * FLT_MIN));
        let inv_det = W::blend(W::zero(), W::div(W::splat(1.0), det), valid);

        Self {
            cxx: W::mul(inv_det, cxx),
            cxy: W::mul(inv_det, cxy),
            cxz: W::mul(inv_det, cxz),
            cyy: W::mul(inv_det, cyy),
            cyz: W::mul(inv_det, cyz),
            czz: W::mul(inv_det, czz),
        }
    }
}

/// Wide body linear and angular velocities for velocity-only solver stages.
#[derive(Clone, Copy)]
pub(crate) struct BodyVelW<W: SimdWide> {
    pub v: Vec3W<W>,
    pub w: Vec3W<W>,
}

impl<W: SimdWide> BodyVelW<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        Self {
            v: Vec3W::zero(),
            w: Vec3W::zero(),
        }
    }
}

/// Wide body state (Box3D's `b3BodyStateW`).
#[derive(Clone, Copy)]
pub(crate) struct BodyStateW<W: SimdWide> {
    pub vel: BodyVelW<W>,
    pub dp: Vec3W<W>,
    pub dq: QuatW<W>,
}

impl<W: SimdWide> BodyStateW<W> {
    #[inline(always)]
    pub fn identity() -> Self {
        Self {
            vel: BodyVelW::zero(),
            dp: Vec3W::zero(),
            dq: QuatW {
                v: Vec3W::zero(),
                s: W::splat(1.0),
            },
        }
    }
}

/// Post-wrench substep motion of one body during `try_hold_support`.
#[derive(Clone, Copy, Default)]
pub(crate) struct HoldVel {
    pub linear: [f64; 3],
    pub angular: [f64; 3],
}

/// One manifold of a held island with up to four contact points packed in four-wide SoA form.
#[derive(Clone, Copy)]
pub(crate) struct HoldBlockW4 {
    pub normal: [f64; 3],
    pub idx_a: u32,
    pub idx_b: u32,
    pub points: HoldBlockPointsW4,
}

/// Up to four contact points of a held manifold packed in structure-of-arrays form.
///
/// Unused lanes carry zero coordinates and are masked out by `active_mask`; `loaded_mask` marks
/// lanes with positive `support_impulse` that also enforce the `-tol` lower residual bound.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct HoldBlockPointsW4 {
    pub ra_x: [f32; 4],
    pub ra_y: [f32; 4],
    pub ra_z: [f32; 4],
    pub rb_x: [f32; 4],
    pub rb_y: [f32; 4],
    pub rb_z: [f32; 4],
    pub leaving: [f32; 4],
    pub active_mask: u8,
    pub loaded_mask: u8,
}

#[inline(always)]
fn hold_vn_leaving_generic<W: SimdWide>(
    vn_lin: f32,
    n_wa: crate::linalg::Vec3,
    n_wb: crate::linalg::Vec3,
    pts: &mut HoldBlockPointsW4,
) -> [f32; 4] {
    let rbx = W::load(&pts.rb_x);
    let rby = W::load(&pts.rb_y);
    let rbz = W::load(&pts.rb_z);
    let rax = W::load(&pts.ra_x);
    let ray = W::load(&pts.ra_y);
    let raz = W::load(&pts.ra_z);
    let dot_b = W::add(
        W::add(W::mul(rbx, W::splat(n_wb.x)), W::mul(rby, W::splat(n_wb.y))),
        W::mul(rbz, W::splat(n_wb.z)),
    );
    let dot_a = W::add(
        W::add(W::mul(rax, W::splat(n_wa.x)), W::mul(ray, W::splat(n_wa.y))),
        W::mul(raz, W::splat(n_wa.z)),
    );
    let vn = W::sub(W::add(W::splat(vn_lin), dot_b), dot_a);
    // `W::max(vn, zero)` evaluates `vn > 0 ? vn : +0`, matching `det_max(0.0, vn)` for every `f32`
    // bit pattern including `-0.0` and `NaN`.
    let leaving = W::max(vn, W::zero());
    W::store(&mut pts.leaving, leaving);
    let mut vn_out = [0.0f32; 4];
    W::store(&mut vn_out, vn);
    vn_out
}

/// Computes four-wide `vn = vn_lin + anchor_b.dot(n_wb) - anchor_a.dot(n_wa)` and stores
/// `leaving = det_max(0.0, vn)` into `pts.leaving`, bit-identical to the scalar expressions.
#[inline(always)]
pub(crate) fn hold_vn_leaving_w4(
    vn_lin: f32,
    n_wa: crate::linalg::Vec3,
    n_wb: crate::linalg::Vec3,
    pts: &mut HoldBlockPointsW4,
) -> [f32; 4] {
    // det-scan: allow(arch_cfg): platform seam selects bit-identical 4-wide SSE2 on x86_64
    #[cfg(target_arch = "x86_64")]
    {
        hold_vn_leaving_generic::<sse2::Sse2W4>(vn_lin, n_wa, n_wb, pts)
    }
    // det-scan: allow(arch_cfg): platform seam selects bit-identical 4-wide NEON on aarch64
    #[cfg(target_arch = "aarch64")]
    {
        hold_vn_leaving_generic::<neon::NeonW4>(vn_lin, n_wa, n_wb, pts)
    }
    // det-scan: allow(arch_cfg): scalar 4-wide fallback on other architectures
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        hold_vn_leaving_generic::<ScalarW4>(vn_lin, n_wa, n_wb, pts)
    }
}

/// Evaluates the four-wide `f64` residuals across all manifold blocks of a held island and returns
/// `true` when any active point violates `tol` (or `-tol` for loaded points), bit-identical to
/// scalar `dot3`.
///
/// Running the entire island's block loop inside one dispatch avoids per-block AVX2 target-feature
/// call transitions and `vzeroupper` instructions. `use_avx2` must only be `true` when
/// [`is_avx2_available`] holds.
#[inline(always)]
#[allow(unsafe_code)]
pub(crate) fn hold_blocks_fail_w4(
    blocks: &[HoldBlockW4],
    vels: &[HoldVel],
    tol: f64,
    use_avx2: bool,
) -> bool {
    // det-scan: allow(arch_cfg): platform seam selects bit-identical non-FMA AVX2/SSE2 f64 backend
    #[cfg(target_arch = "x86_64")]
    {
        if use_avx2 {
            // SAFETY: caller passes `use_avx2` from `is_avx2_available()`.
            unsafe { avx2::hold_blocks_fail_w4(blocks, vels, tol) }
        } else {
            sse2::hold_blocks_fail_w4(blocks, vels, tol)
        }
    }
    // det-scan: allow(arch_cfg): platform seam selects bit-identical non-FMA NEON f64 backend
    #[cfg(target_arch = "aarch64")]
    {
        let _ = use_avx2;
        neon::hold_blocks_fail_w4(blocks, vels, tol)
    }
    // det-scan: allow(arch_cfg): scalar f64 fallback on other architectures
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = use_avx2;
        scalar::hold_blocks_fail_w4(blocks, vels, tol)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linalg::{Quaternion, Vec3};
    use crate::solver::BODY_STATE_DYNAMIC;

    struct Lcg(u64);
    impl Lcg {
        fn next_u32(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 32) as u32
        }

        fn next_f32(&mut self) -> f32 {
            let u = self.next_u32();
            match u & 0x3F {
                0 => 0.0,
                1 => -0.0,
                2 => f32::MIN_POSITIVE,
                3 => -f32::MIN_POSITIVE,
                4 => 1.0,
                5 => -1.0,
                _ => ((u as i32) as f32) * (1.0 / 1_000_000_000.0),
            }
        }
    }

    fn compare_backend<A: SimdWide, B: SimdWide>(
        run_a: impl Fn(&[f32], &[f32], &[f32], &[i32], &[i32], &mut [f32; 8]),
        run_b: impl Fn(&[f32], &[f32], &[f32], &[i32], &[i32], &mut [f32; 8]),
        lanes: usize,
    ) {
        let mut rng = Lcg(0xDEAD_BEEF_CAFE_BABE);
        for trial in 0..10_000 {
            let mut a = [0.0f32; 8];
            let mut b = [0.0f32; 8];
            let mut c = [0.0f32; 8];
            let mut ia = [0i32; 8];
            let mut ib = [0i32; 8];
            for k in 0..lanes {
                a[k] = rng.next_f32();
                b[k] = rng.next_f32();
                c[k] = rng.next_f32();
                ia[k] = (rng.next_u32() % 5) as i32;
                ib[k] = (rng.next_u32() % 5) as i32;
            }
            let mut out_a = [0.0f32; 8];
            let mut out_b = [0.0f32; 8];
            run_a(
                &a[..lanes],
                &b[..lanes],
                &c[..lanes],
                &ia[..lanes],
                &ib[..lanes],
                &mut out_a,
            );
            run_b(
                &a[..lanes],
                &b[..lanes],
                &c[..lanes],
                &ia[..lanes],
                &ib[..lanes],
                &mut out_b,
            );
            for k in 0..lanes {
                assert_eq!(
                    out_a[k].to_bits(),
                    out_b[k].to_bits(),
                    "trial {trial} lane {k}: {:08x} ({}) vs {:08x} ({}) for a={} b={} c={}",
                    out_a[k].to_bits(),
                    out_a[k],
                    out_b[k].to_bits(),
                    out_b[k],
                    a[k],
                    b[k],
                    c[k]
                );
            }
        }
    }

    #[inline(always)]
    fn exercise_ops<W: SimdWide>(
        a: &[f32],
        b: &[f32],
        c: &[f32],
        ia: &[i32],
        ib: &[i32],
        out: &mut [f32; 8],
    ) {
        let va = W::load(a);
        let vb = W::load(b);
        let vc = W::load(c);
        let sum = W::add(va, vb);
        let diff = W::sub(va, vb);
        let prod = W::mul(va, vb);
        let denom = W::add(W::abs(vc), W::splat(0.25));
        let quot = W::div(sum, denom);
        let root = W::sqrt(W::add(W::abs(diff), W::splat(1.0e-6)));
        let madd = W::add_mul(quot, prod, root);
        let mn = W::min(va, vb);
        let mx = W::max(va, vb);
        let neg = W::neg(mn);
        let mask1 = W::gt(va, vb);
        let mask2 = W::lt(vb, vc);
        let soft = W::soft_mask(ia, ib);
        let comb = W::or(W::and(mask1, mask2), soft);
        let blended = W::blend(W::add(madd, neg), mx, comb);
        let idx = W::from_i32_lanes(ia);
        let v3a: Vec3W<W> = Vec3W { x: va, y: vb, z: vc };
        let v3b: Vec3W<W> = Vec3W {
            x: blended,
            y: idx,
            z: root,
        };
        let perp = v3a.perp();
        let cross = v3a.cross(v3b);
        let dot = perp.dot(cross);
        let q: QuatW<W> = QuatW {
            v: v3a,
            s: W::splat(0.5),
        };
        let rot = q.inv_rotate(v3b);
        let sym: SymMatrix3W<W> = SymMatrix3W {
            cxx: W::add(W::abs(va), W::splat(2.0)),
            cxy: W::mul(vb, W::splat(0.1)),
            cxz: W::mul(vc, W::splat(0.1)),
            cyy: W::add(W::abs(vb), W::splat(2.0)),
            cyz: W::mul(va, W::splat(0.1)),
            czz: W::add(W::abs(vc), W::splat(2.0)),
        };
        let inv = sym.invert();
        let mv = inv.mul_v(rot);
        let res = W::add(W::add(dot, mv.x), W::add(mv.y, mv.z));
        W::store(&mut out[..W::LANES], res);
    }

    fn test_gather_scatter<W: SimdWide>(run_gather_scatter: impl Fn(&mut [BodyState], &W::Indices)) {
        let mut states_ref = vec![
            BodyState {
                v: Vec3::new(1.0, -2.0, 3.5),
                pad0: 0.0,
                w: Vec3::new(-0.5, 4.0, -1.25),
                pad1: 0.0,
                dp: Vec3::new(0.1, 0.2, 0.3),
                flags: BODY_STATE_DYNAMIC,
                dq: Quaternion::new(Vec3::new(0.01, -0.02, 0.03), 0.999),
            },
            BodyState {
                v: Vec3::new(-3.0, 0.5, 2.0),
                pad0: 0.0,
                w: Vec3::new(0.25, -0.75, 1.5),
                pad1: 0.0,
                dp: Vec3::new(-0.4, 0.5, -0.6),
                flags: 0, // kinematic: must never be written back
                dq: Quaternion::new(Vec3::new(-0.04, 0.05, -0.06), 0.996),
            },
            BodyState {
                v: Vec3::new(7.0, 8.0, 9.0),
                pad0: 0.0,
                w: Vec3::new(-7.0, -8.0, -9.0),
                pad1: 0.0,
                dp: Vec3::new(0.7, 0.8, 0.9),
                flags: BODY_STATE_DYNAMIC,
                dq: Quaternion::IDENTITY,
            },
        ];
        let mut states_simd = states_ref.clone();
        let indices = [1, 0, 2, 3, 0, 1, 2, 3];
        let idx = &indices[..W::LANES];
        // Avoid duplicate dynamic writes in one color: use unique indices up to lanes.
        let mut states_big = Vec::new();
        for k in 0..8 {
            let mut s = states_ref[k % 3];
            s.v.x += k as f32 * 0.25;
            s.flags = if k % 3 == 1 { 0 } else { BODY_STATE_DYNAMIC };
            states_big.push(s);
        }
        let mut states_big_simd = states_big.clone();
        let unique_idx = [1, 0, 2, 3, 4, 5, 6, 7];
        let mut uidx_w = W::zero_indices();
        uidx_w.as_mut().copy_from_slice(&unique_idx[..W::LANES]);
        let _ = (idx, &mut states_ref, &mut states_simd);

        // Reference scalar gather + bump + scatter.
        if W::LANES == 4 {
            let uidx4 = [1, 0, 2, 3];
            let s = SyncSlice::from_slice(&mut states_big);
            let mut b = ScalarW4::gather_bodies(s, &uidx4);
            let vel = ScalarW4::gather_vel(s, &uidx4);
            assert_eq!(b.vel.v.x.map(f32::to_bits), vel.v.x.map(f32::to_bits));
            assert_eq!(b.vel.w.z.map(f32::to_bits), vel.w.z.map(f32::to_bits));
            b.vel.v = b.vel.v.add(b.dp);
            b.vel.w = b.vel.w.sub(b.dq.v);
            ScalarW4::scatter_vel(s, &uidx4, &b.vel);
        } else {
            let s = SyncSlice::from_slice(&mut states_big);
            let mut b = ScalarW8::gather_bodies(s, &unique_idx);
            let vel = ScalarW8::gather_vel(s, &unique_idx);
            assert_eq!(b.vel.v.x.map(f32::to_bits), vel.v.x.map(f32::to_bits));
            assert_eq!(b.vel.w.z.map(f32::to_bits), vel.w.z.map(f32::to_bits));
            b.vel.v = b.vel.v.add(b.dp);
            b.vel.w = b.vel.w.sub(b.dq.v);
            ScalarW8::scatter_vel(s, &unique_idx, &b.vel);
        }
        run_gather_scatter(&mut states_big_simd, &uidx_w);
        assert_eq!(states_big, states_big_simd);
        // Kinematic bodies (flags == 0) must keep exact velocity bits and flags.
        assert_eq!(states_big_simd[1].flags, 0);
        assert_eq!(states_big_simd[4].flags, 0);
    }

    #[inline(always)]
    fn check_embed_min<W: SimdWide>(vals: &[f32], base: i32) -> usize {
        let v = W::load(vals);
        let emb = W::embed_index(v, base, 7);
        W::min_index(emb, 7)
    }

    #[inline(always)]
    fn check_eq_mask_hmax<W: SimdWide>(vals: &[f32]) -> (f32, u32) {
        let v = W::load(vals);
        let m = W::hmax(v);
        let bits = W::mask_bits(W::eq(v, W::splat(m)));
        (m, bits)
    }

    #[test]
    fn scalar_w4_and_w8_agree_on_four_lanes() {
        let mut rng = Lcg(0x1234_5678_9ABC_DEF0);
        for trial in 0..2_000 {
            let mut a = [0.0f32; 8];
            let mut b = [0.0f32; 8];
            let mut c = [0.0f32; 8];
            let mut ia = [0i32; 8];
            let mut ib = [0i32; 8];
            for k in 0..8 {
                a[k] = rng.next_f32();
                b[k] = rng.next_f32();
                c[k] = rng.next_f32();
                ia[k] = (rng.next_u32() % 4) as i32;
                ib[k] = (rng.next_u32() % 4) as i32;
            }
            let mut out4 = [0.0f32; 8];
            let mut out8 = [0.0f32; 8];
            exercise_ops::<ScalarW4>(&a[..4], &b[..4], &c[..4], &ia[..4], &ib[..4], &mut out4);
            exercise_ops::<ScalarW8>(&a, &b, &c, &ia, &ib, &mut out8);
            for k in 0..4 {
                assert_eq!(out4[k].to_bits(), out8[k].to_bits(), "trial {trial} lane {k}");
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn sse2_matches_scalar_w4_bit_for_bit() {
        compare_backend::<ScalarW4, sse2::Sse2W4>(exercise_ops::<ScalarW4>, exercise_ops::<sse2::Sse2W4>, 4);
        test_gather_scatter::<sse2::Sse2W4>(|states, uidx| {
            let s = SyncSlice::from_slice(states);
            let b = sse2::Sse2W4::gather_bodies(s, uidx);
            let mut vel = sse2::Sse2W4::gather_vel(s, uidx);
            vel.v = vel.v.add(b.dp);
            vel.w = vel.w.sub(b.dq.v);
            sse2::Sse2W4::scatter_vel(s, uidx, &vel);
        });
        let vals = [3.5f32, 1.25, 4.0, 1.25];
        assert_eq!(
            check_embed_min::<ScalarW4>(&vals, 16),
            check_embed_min::<sse2::Sse2W4>(&vals, 16)
        );
        for test_vals in [
            [3.5f32, 4.0, 4.0, 1.25],
            [-0.0f32, 0.0, -1.0, -2.0],
            [-5.0f32, -2.0, -2.0, -8.0],
        ] {
            let (ms, bs) = check_eq_mask_hmax::<ScalarW4>(&test_vals);
            let (mv, bv) = check_eq_mask_hmax::<sse2::Sse2W4>(&test_vals);
            assert_eq!(ms, mv);
            assert_eq!(bs, bv);
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    #[allow(unsafe_code)]
    fn avx2_matches_scalar_w8_bit_for_bit() {
        if !is_avx2_available() {
            return;
        }
        #[target_feature(enable = "avx2")]
        // SAFETY: this test returns first when `is_avx2_available()` is false.
        unsafe fn run_avx2(a: &[f32], b: &[f32], c: &[f32], ia: &[i32], ib: &[i32], out: &mut [f32; 8]) {
            exercise_ops::<avx2::Avx2W8>(a, b, c, ia, ib, out);
        }
        #[target_feature(enable = "avx2")]
        // SAFETY: this test returns first when `is_avx2_available()` is false.
        unsafe fn run_gs_avx2(states: &mut [BodyState], uidx: &[i32; 8]) {
            let s = SyncSlice::from_slice(states);
            let b = avx2::Avx2W8::gather_bodies(s, uidx);
            let mut vel = avx2::Avx2W8::gather_vel(s, uidx);
            vel.v = vel.v.add(b.dp);
            vel.w = vel.w.sub(b.dq.v);
            avx2::Avx2W8::scatter_vel(s, uidx, &vel);
        }
        #[target_feature(enable = "avx2")]
        // SAFETY: this test returns first when `is_avx2_available()` is false.
        unsafe fn run_min_avx2(vals: &[f32], base: i32) -> usize {
            check_embed_min::<avx2::Avx2W8>(vals, base)
        }
        #[target_feature(enable = "avx2")]
        // SAFETY: this test returns first when `is_avx2_available()` is false.
        unsafe fn run_hmax_avx2(vals: &[f32]) -> (f32, u32) {
            check_eq_mask_hmax::<avx2::Avx2W8>(vals)
        }
        compare_backend::<ScalarW8, avx2::Avx2W8>(
            exercise_ops::<ScalarW8>,
            |a, b, c, ia, ib, out| {
                // SAFETY: guarded by `is_avx2_available()` above.
                unsafe { run_avx2(a, b, c, ia, ib, out) }
            },
            8,
        );
        test_gather_scatter::<avx2::Avx2W8>(|states, uidx| {
            // SAFETY: guarded by `is_avx2_available()` above.
            unsafe { run_gs_avx2(states, uidx) }
        });
        let vals = [3.5f32, 2.25, 4.0, 1.25, 5.0, 1.25, 6.0, 2.0];
        // SAFETY: guarded by `is_avx2_available()` above.
        assert_eq!(check_embed_min::<ScalarW8>(&vals, 24), unsafe {
            run_min_avx2(&vals, 24)
        });
        for test_vals in [
            [3.5f32, 2.25, 6.0, 1.25, 5.0, 1.25, 6.0, 2.0],
            [-0.0f32, 0.0, -1.0, -2.0, -3.0, 0.0, -4.0, -5.0],
            [-9.0f32, -2.0, -7.0, -3.0, -2.0, -8.0, -4.0, -6.0],
        ] {
            let (ms, bs) = check_eq_mask_hmax::<ScalarW8>(&test_vals);
            // SAFETY: guarded by `is_avx2_available()` above.
            let (mv, bv) = unsafe { run_hmax_avx2(&test_vals) };
            assert_eq!(ms, mv);
            assert_eq!(bs, bv);
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn neon_matches_scalar_w4_bit_for_bit() {
        compare_backend::<ScalarW4, neon::NeonW4>(exercise_ops::<ScalarW4>, exercise_ops::<neon::NeonW4>, 4);
        test_gather_scatter::<neon::NeonW4>(|states, uidx| {
            let s = SyncSlice::from_slice(states);
            let b = neon::NeonW4::gather_bodies(s, uidx);
            let mut vel = neon::NeonW4::gather_vel(s, uidx);
            vel.v = vel.v.add(b.dp);
            vel.w = vel.w.sub(b.dq.v);
            neon::NeonW4::scatter_vel(s, uidx, &vel);
        });
        let vals = [3.5f32, 1.25, 4.0, 1.25];
        assert_eq!(
            check_embed_min::<ScalarW4>(&vals, 16),
            check_embed_min::<neon::NeonW4>(&vals, 16)
        );
        for test_vals in [
            [3.5f32, 4.0, 4.0, 1.25],
            [-0.0f32, 0.0, -1.0, -2.0],
            [-5.0f32, -2.0, -2.0, -8.0],
        ] {
            let (ms, bs) = check_eq_mask_hmax::<ScalarW4>(&test_vals);
            let (mv, bv) = check_eq_mask_hmax::<neon::NeonW4>(&test_vals);
            assert_eq!(ms, mv);
            assert_eq!(bs, bv);
        }
    }

    #[test]
    fn hold_vn_leaving_w4_matches_scalar_bit_exact() {
        let mut rng = Lcg(0xA5A5_5A5A_1234_5678);
        let specials = [
            0.0f32,
            -0.0,
            1.0e-7,
            -1.0e-7,
            3.0e-4,
            -3.0e-4,
            f32::NAN,
            1.5,
            -2.5,
        ];
        for trial in 0..2_000 {
            let mut pts = HoldBlockPointsW4 {
                ra_x: [0.0; 4],
                ra_y: [0.0; 4],
                ra_z: [0.0; 4],
                rb_x: [0.0; 4],
                rb_y: [0.0; 4],
                rb_z: [0.0; 4],
                leaving: [0.0; 4],
                active_mask: 0x0F,
                loaded_mask: 0x0F,
            };
            let (vn_lin, n_wa, n_wb) = if trial < specials.len() {
                let s = specials[trial];
                pts.ra_x = [s, -s, 0.5, -0.5];
                pts.ra_y = [-0.5, 0.5, s, -s];
                pts.ra_z = [0.25, -0.25, 0.25, -0.25];
                pts.rb_x = [-0.5, 0.5, -s, s];
                pts.rb_y = [0.5, -0.5, 0.5, -0.5];
                pts.rb_z = [-0.25, 0.25, -0.25, 0.25];
                (s, Vec3::new(0.1, -0.2, 0.3), Vec3::new(-0.3, 0.2, -0.1))
            } else {
                for k in 0..4 {
                    pts.ra_x[k] = rng.next_f32();
                    pts.ra_y[k] = rng.next_f32();
                    pts.ra_z[k] = rng.next_f32();
                    pts.rb_x[k] = rng.next_f32();
                    pts.rb_y[k] = rng.next_f32();
                    pts.rb_z[k] = rng.next_f32();
                }
                (
                    rng.next_f32(),
                    Vec3::new(rng.next_f32(), rng.next_f32(), rng.next_f32()),
                    Vec3::new(rng.next_f32(), rng.next_f32(), rng.next_f32()),
                )
            };
            let mut scalar_pts = pts;
            let vn_scalar = hold_vn_leaving_generic::<ScalarW4>(vn_lin, n_wa, n_wb, &mut scalar_pts);
            let vn_simd = hold_vn_leaving_w4(vn_lin, n_wa, n_wb, &mut pts);
            for k in 0..4 {
                let ra = Vec3::new(pts.ra_x[k], pts.ra_y[k], pts.ra_z[k]);
                let rb = Vec3::new(pts.rb_x[k], pts.rb_y[k], pts.rb_z[k]);
                let ref_vn = vn_lin + rb.dot(n_wb) - ra.dot(n_wa);
                let ref_lv = crate::float::det_max(0.0, ref_vn);
                if ref_vn.is_nan() {
                    assert!(vn_simd[k].is_nan(), "trial {trial} lane {k}");
                } else {
                    assert_eq!(vn_simd[k].to_bits(), ref_vn.to_bits(), "trial {trial} lane {k}");
                    assert_eq!(vn_scalar[k].to_bits(), ref_vn.to_bits(), "trial {trial} lane {k}");
                }
                assert_eq!(
                    pts.leaving[k].to_bits(),
                    ref_lv.to_bits(),
                    "trial {trial} lane {k}"
                );
                assert_eq!(
                    scalar_pts.leaving[k].to_bits(),
                    ref_lv.to_bits(),
                    "trial {trial} lane {k}"
                );
            }
        }
    }

    #[test]
    fn hold_residuals_w4_matches_scalar_across_edges_and_nan() {
        let mut rng = Lcg(0x1357_9BDF_2468_ACE0);
        let tols = [1.0e-4_f64, 1.0e-3_f64, 0.0_f64];
        for trial in 0..4_000 {
            let mut pts = HoldBlockPointsW4 {
                ra_x: [0.0; 4],
                ra_y: [0.0; 4],
                ra_z: [0.0; 4],
                rb_x: [0.0; 4],
                rb_y: [0.0; 4],
                rb_z: [0.0; 4],
                leaving: [0.0; 4],
                active_mask: (rng.next_u32() & 0x0F) as u8,
                loaded_mask: (rng.next_u32() & 0x0F) as u8,
            };
            for k in 0..4 {
                pts.ra_x[k] = rng.next_f32() * 0.5;
                pts.ra_y[k] = rng.next_f32() * 0.5;
                pts.ra_z[k] = rng.next_f32() * 0.5;
                pts.rb_x[k] = rng.next_f32() * 0.5;
                pts.rb_y[k] = rng.next_f32() * 0.5;
                pts.rb_z[k] = rng.next_f32() * 0.5;
                pts.leaving[k] = if (rng.next_u32() & 3) == 0 {
                    rng.next_f32().abs() * 1.0e-3
                } else {
                    0.0
                };
            }
            if trial < 16 {
                pts.ra_x[trial % 4] = f32::NAN;
            }
            let vels = [
                HoldVel::default(),
                HoldVel {
                    linear: [
                        f64::from(rng.next_f32()) * 1.0e-3,
                        f64::from(rng.next_f32()) * 1.0e-3,
                        f64::from(rng.next_f32()) * 1.0e-3,
                    ],
                    angular: [
                        f64::from(rng.next_f32()) * 1.0e-3,
                        f64::from(rng.next_f32()) * 1.0e-3,
                        f64::from(rng.next_f32()) * 1.0e-3,
                    ],
                },
                HoldVel {
                    linear: [
                        f64::from(rng.next_f32()) * 1.0e-3,
                        f64::from(rng.next_f32()) * 1.0e-3,
                        f64::from(rng.next_f32()) * 1.0e-3,
                    ],
                    angular: [
                        f64::from(rng.next_f32()) * 1.0e-3,
                        f64::from(rng.next_f32()) * 1.0e-3,
                        f64::from(rng.next_f32()) * 1.0e-3,
                    ],
                },
            ];
            let block = HoldBlockW4 {
                normal: [
                    f64::from(rng.next_f32()),
                    f64::from(rng.next_f32()),
                    f64::from(rng.next_f32()),
                ],
                idx_a: (trial % 2) as u32,
                idx_b: 2,
                points: pts,
            };
            let blocks = [block];
            let tol = tols[trial % tols.len()];
            let expected = scalar::hold_blocks_fail_w4(&blocks, &vels, tol);
            assert_eq!(
                hold_blocks_fail_w4(&blocks, &vels, tol, false),
                expected,
                "baseline SIMD mismatch at trial {trial}"
            );
            assert_eq!(
                hold_blocks_fail_w4(&blocks, &vels, tol, is_avx2_available()),
                expected,
                "wide SIMD mismatch at trial {trial}"
            );
        }
    }
}
