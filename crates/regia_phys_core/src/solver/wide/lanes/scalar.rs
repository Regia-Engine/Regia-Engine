// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/simd_scalar.h, MIT licence.
//! Scalar-lane wide backends (`ScalarW4` and `ScalarW8`) with zero SIMD intrinsics.
//!
//! Used by [`crate::Mode::Strict`] and as the architecture-independent fallback/oracle for every
//! hardware SIMD backend.

use super::{BodyStateW, QuatW, SimdWide, Vec3W};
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
    ($name:ident, $n:literal) => {
        impl SimdWide for $name {
            const LANES: usize = $n;
            type Float = [f32; $n];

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

            #[inline(always)]
            fn soft_mask(index_a: &[i32], index_b: &[i32]) -> Self::Float {
                let mut out = [0.0; $n];
                for ((dst, &a), &b) in out.iter_mut().zip(index_a.iter()).zip(index_b.iter()) {
                    *dst = if a == 0 || b == 0 { 1.0 } else { 0.0 };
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

            #[inline(always)]
            fn gather_bodies(states: SyncSlice<'_, BodyState>, indices: &[i32]) -> BodyStateW<Self> {
                let mut vx = [0.0; $n];
                let mut vy = [0.0; $n];
                let mut vz = [0.0; $n];
                let mut wx = [0.0; $n];
                let mut wy = [0.0; $n];
                let mut wz = [0.0; $n];
                let mut dpx = [0.0; $n];
                let mut dpy = [0.0; $n];
                let mut dpz = [0.0; $n];
                let mut dqx = [0.0; $n];
                let mut dqy = [0.0; $n];
                let mut dqz = [0.0; $n];
                let mut dqs = [0.0; $n];
                for (lane, &idx) in indices.iter().take($n).enumerate() {
                    let s = states.read_body_1based(idx);
                    vx[lane] = s.v.x;
                    vy[lane] = s.v.y;
                    vz[lane] = s.v.z;
                    wx[lane] = s.w.x;
                    wy[lane] = s.w.y;
                    wz[lane] = s.w.z;
                    dpx[lane] = s.dp.x;
                    dpy[lane] = s.dp.y;
                    dpz[lane] = s.dp.z;
                    dqx[lane] = s.dq.v.x;
                    dqy[lane] = s.dq.v.y;
                    dqz[lane] = s.dq.v.z;
                    dqs[lane] = s.dq.s;
                }
                BodyStateW {
                    v: Vec3W {
                        x: vx,
                        y: vy,
                        z: vz,
                    },
                    w: Vec3W {
                        x: wx,
                        y: wy,
                        z: wz,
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

            #[inline(always)]
            fn scatter_bodies(states: SyncSlice<'_, BodyState>, indices: &[i32], body: &BodyStateW<Self>) {
                for (lane, &idx) in indices.iter().take($n).enumerate() {
                    if idx == 0 {
                        continue;
                    }
                    states.write_body_vel_1based(
                        idx,
                        Vec3::new(body.v.x[lane], body.v.y[lane], body.v.z[lane]),
                        Vec3::new(body.w.x[lane], body.w.y[lane], body.w.z[lane]),
                    );
                }
            }
        }
    };
}

impl_scalar_wide!(ScalarW4, 4);
impl_scalar_wide!(ScalarW8, 8);
