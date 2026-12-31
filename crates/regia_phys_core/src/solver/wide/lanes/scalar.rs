// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/simd_scalar.h, MIT licence.
//! Scalar-lane wide backends (`ScalarW4` and `ScalarW8`) with zero SIMD intrinsics.
//!
//! Used by [`crate::Mode::Strict`] and as the architecture-independent fallback/oracle for every
//! hardware SIMD backend.

use super::{BodyStateW, BodyVelW, QuatW, SimdWide, Vec3W};
use crate::linalg::Vec3;
use crate::linalg::sqrt;
use crate::solver::BodyState;
use crate::solver::sync_buf::SyncSlice;

/// 4-wide scalar-lane backend.
#[derive(Clone, Copy)]
pub(crate) struct ScalarW4;

/// 8-wide scalar-lane backend.
#[derive(Clone, Copy)]
pub(crate) struct ScalarW8;

macro_rules! impl_scalar_wide {
    ($name:ident, $n:literal, [$($i:literal),+]) => {
        impl SimdWide for $name {
            const LANES: usize = $n;
            type Float = [f32; $n];
            type Indices = [i32; $n];
            type Lanes = [f32; $n];

            #[inline(always)]
            fn zero_indices() -> Self::Indices {
                [0; $n]
            }

            #[inline(always)]
            fn splat_lanes(value: f32) -> Self::Lanes {
                [value; $n]
            }

            #[inline(always)]
            fn zero() -> Self::Float {
                [0.0; $n]
            }

            #[inline(always)]
            fn splat(scalar: f32) -> Self::Float {
                [scalar; $n]
            }

            #[inline(always)]
            fn load(data: &[f32]) -> Self::Float {
                let mut out = [0.0; $n];
                out.copy_from_slice(&data[..$n]);
                out
            }

            #[inline(always)]
            fn store(data: &mut [f32], v: Self::Float) {
                data[..$n].copy_from_slice(&v);
            }

            #[inline(always)]
            fn from_i32_lanes(data: &[i32]) -> Self::Float {
                let mut out = [0.0; $n];
                for (dst, &src) in out.iter_mut().zip(data.iter().take($n)) {
                    *dst = src as f32;
                }
                out
            }

            #[inline(always)]
            fn neg(a: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for (dst, &x) in out.iter_mut().zip(a.iter()) {
                    *dst = f32::from_bits(x.to_bits() ^ 0x8000_0000);
                }
                out
            }

            #[inline(always)]
            fn abs(a: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for (dst, &x) in out.iter_mut().zip(a.iter()) {
                    *dst = f32::from_bits(x.to_bits() & 0x7FFF_FFFF);
                }
                out
            }

            #[inline(always)]
            fn add(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = x + y;
                }
                out
            }

            #[inline(always)]
            fn sub(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = x - y;
                }
                out
            }

            #[inline(always)]
            fn mul(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = x * y;
                }
                out
            }

            #[inline(always)]
            fn div(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = x / y;
                }
                out
            }

            #[inline(always)]
            fn sqrt(a: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for (dst, &x) in out.iter_mut().zip(a.iter()) {
                    *dst = sqrt(x);
                }
                out
            }

            #[inline(always)]
            fn min(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = if x < y { x } else { y };
                }
                out
            }

            #[inline(always)]
            fn max(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = if x > y { x } else { y };
                }
                out
            }

            #[inline(always)]
            fn and(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = if x != 0.0 && y != 0.0 { 1.0 } else { 0.0 };
                }
                out
            }

            #[inline(always)]
            fn or(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = if x != 0.0 || y != 0.0 { 1.0 } else { 0.0 };
                }
                out
            }

            #[cfg(test)]
            #[inline(always)]
            fn soft_mask(index_a: &[i32], index_b: &[i32]) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &a), &b) in out.iter_mut().zip(index_a.iter()).zip(index_b.iter()) {
                    *dst = if a == 0 || b == 0 { 1.0 } else { 0.0 };
                }
                out
            }

            #[inline(always)]
            fn eq(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = if x == y { 1.0 } else { 0.0 };
                }
                out
            }

            #[inline(always)]
            fn gt(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = if x > y { 1.0 } else { 0.0 };
                }
                out
            }

            #[inline(always)]
            fn lt(a: Self::Float, b: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &x), &y) in out.iter_mut().zip(a.iter()).zip(b.iter()) {
                    *dst = if x < y { 1.0 } else { 0.0 };
                }
                out
            }

            #[inline(always)]
            fn all_zero(a: Self::Float) -> bool {
                a.iter().all(|&x| x == 0.0)
            }

            #[inline(always)]
            fn any_true(mask: Self::Float) -> bool {
                mask.iter().any(|&x| x != 0.0)
            }

            #[inline(always)]
            fn mask_bits(mask: Self::Float) -> u32 {
                let mut bits = 0u32;
                for (lane, &x) in mask.iter().enumerate() {
                    if x != 0.0 {
                        bits |= 1u32 << lane;
                    }
                }
                bits
            }

            #[inline(always)]
            fn hmax(a: Self::Float) -> f32 {
                let mut m = a[0];
                for &x in &a[1..] {
                    if x > m {
                        m = x;
                    }
                }
                m
            }

            #[inline(always)]
            fn blend(a: Self::Float, b: Self::Float, mask: Self::Float) -> Self::Float {
                let mut out = [0.0; $n];
                for (((dst, &xa), &xb), &m) in out.iter_mut().zip(a.iter()).zip(b.iter()).zip(mask.iter()) {
                    *dst = if m != 0.0 { xb } else { xa };
                }
                out
            }

            #[inline(always)]
            fn embed_index(value: Self::Float, base_index: i32, bit_count: u32) -> Self::Float {
                let mask = (1u32 << bit_count) - 1;
                let mut out = [0.0; $n];
                for (lane, (dst, &x)) in out.iter_mut().zip(value.iter()).enumerate() {
                    let bits = (x.to_bits() & !mask) | (((base_index + lane as i32) as u32) & mask);
                    *dst = f32::from_bits(bits);
                }
                out
            }

            #[inline(always)]
            fn min_index(a: Self::Float, bit_count: u32) -> usize {
                let mask = (1u32 << bit_count) - 1;
                let mut m = a[0];
                for &x in &a[1..] {
                    if x < m {
                        m = x;
                    }
                }
                (m.to_bits() & mask) as usize
            }

            // Keep the per-body transpose outside the arithmetic loop. The row kernel then
            // consumes contiguous component arrays instead of extending each gather's live range.
            #[inline(never)]
            fn gather_bodies(states: SyncSlice<'_, BodyState>, indices: &Self::Indices) -> BodyStateW<Self> {
                let s = [$(states.read_body_1based(indices[$i])),+];
                BodyStateW {
                    vel: BodyVelW {
                        v: Vec3W {
                            x: [$(s[$i].v.x),+],
                            y: [$(s[$i].v.y),+],
                            z: [$(s[$i].v.z),+],
                        },
                        w: Vec3W {
                            x: [$(s[$i].w.x),+],
                            y: [$(s[$i].w.y),+],
                            z: [$(s[$i].w.z),+],
                        },
                    },
                    dp: Vec3W {
                        x: [$(s[$i].dp.x),+],
                        y: [$(s[$i].dp.y),+],
                        z: [$(s[$i].dp.z),+],
                    },
                    dq: QuatW {
                        v: Vec3W {
                            x: [$(s[$i].dq.v.x),+],
                            y: [$(s[$i].dq.v.y),+],
                            z: [$(s[$i].dq.v.z),+],
                        },
                        s: [$(s[$i].dq.s),+],
                    },
                }
            }

            #[inline(never)]
            fn gather_vel(states: SyncSlice<'_, BodyState>, indices: &Self::Indices) -> BodyVelW<Self> {
                let s = [$(states.read_body_vel_1based(indices[$i])),+];
                BodyVelW {
                    v: Vec3W {
                        x: [$(s[$i].0.x),+],
                        y: [$(s[$i].0.y),+],
                        z: [$(s[$i].0.z),+],
                    },
                    w: Vec3W {
                        x: [$(s[$i].1.x),+],
                        y: [$(s[$i].1.y),+],
                        z: [$(s[$i].1.z),+],
                    },
                }
            }

            // Materialize the component arrays before splitting them back into individual bodies.
            #[inline(never)]
            fn scatter_vel(states: SyncSlice<'_, BodyState>, indices: &Self::Indices, vel: &BodyVelW<Self>) {
                $(
                    states.write_body_vel_1based(
                        indices[$i],
                        Vec3::new(vel.v.x[$i], vel.v.y[$i], vel.v.z[$i]),
                        Vec3::new(vel.w.x[$i], vel.w.y[$i], vel.w.z[$i]),
                    );
                )+
            }
        }
    };
}

impl_scalar_wide!(ScalarW4, 4, [0, 1, 2, 3]);
impl_scalar_wide!(ScalarW8, 8, [0, 1, 2, 3, 4, 5, 6, 7]);

/// Scalar reference four-wide `f64` residual check across all blocks of a held island.
// det-scan: allow(arch_cfg): scalar fallback compiled on non-SIMD targets and test oracle builds
#[cfg(any(test, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
#[inline(always)]
pub(crate) fn hold_blocks_fail_w4(blocks: &[super::HoldBlockW4], vels: &[super::HoldVel], tol: f64) -> bool {
    let neg_tol = -tol;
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
        let mut gt_mask = 0u8;
        let mut lt_mask = 0u8;
        for k in 0..4 {
            let dot_b = (f64::from(pts.rb_x[k]) * n_wb[0] + f64::from(pts.rb_y[k]) * n_wb[1])
                + f64::from(pts.rb_z[k]) * n_wb[2];
            let dot_a = (f64::from(pts.ra_x[k]) * n_wa[0] + f64::from(pts.ra_y[k]) * n_wa[1])
                + f64::from(pts.ra_z[k]) * n_wa[2];
            let residual = -((vn_lin + dot_b) - dot_a) - f64::from(pts.leaving[k]);
            if residual > tol {
                gt_mask |= 1u8 << k;
            }
            if residual < neg_tol {
                lt_mask |= 1u8 << k;
            }
        }
        if ((gt_mask | (lt_mask & pts.loaded_mask)) & pts.active_mask) != 0 {
            return true;
        }
    }
    false
}
