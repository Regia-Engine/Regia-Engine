// SPDX-License-Identifier: MPL-2.0
//! Analytic floors for hover controller checks.

#![allow(
    dead_code,
    reason = "shared test surfaces are used by independent harnesses; ADR-15417"
)]

use regia_phys_core::hover::{HoverGround, HoverSample};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};

pub struct Flat;
pub struct SignedZero;
#[derive(Default)]
pub struct Rolling {
    pub rise: f32,
}

fn sample(y: f32, gradient: [f32; 2]) -> FloorSample {
    FloorSample {
        y,
        normal: regia_phys_core::geom::height::normal(gradient),
        kind: FloorKind::Terrain,
        layer: 0,
        hit_id: FloorHitId::Terrain,
        rule: FloorRule::RawGrid,
    }
}

macro_rules! floor_query {
    ($t:ty, $body:expr) => {
        impl FloorQuery for $t {
            fn floor_under(&self, xz: [f32; 2], _y: f32) -> Option<FloorSample> {
                Some(($body)(xz))
            }
            fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
                self.floor_under(xz, 0.0)
            }
            fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
                self.floor_under(xz, y)
            }
            fn rest_floor(&self, xz: [f32; 2], y: f32, _c: f32) -> Option<FloorSample> {
                self.floor_under(xz, y)
            }
            fn ceiling_over(&self, _xz: [f32; 2], _y: f32) -> Option<f32> {
                None
            }
            fn layer_of_point(&self, _p: [f32; 3]) -> u32 {
                0
            }
        }
    };
}
floor_query!(Flat, |_xz: [f32; 2]| sample(0.0, [0.0; 2]));
floor_query!(Rolling, |xz: [f32; 2]| {
    let x = (xz[0] * 0.125).abs();
    sample(
        (x - x.floor()) * 0.5,
        [if xz[0] < 0.0 { -0.0625 } else { 0.0625 }, 0.0],
    )
});
floor_query!(SignedZero, |_xz: [f32; 2]| sample(0.0, [-0.0, 0.0]));
impl HoverGround for Flat {}
impl HoverGround for SignedZero {}
impl HoverGround for Rolling {
    fn hover_sample(&self, p: Vec3) -> Option<HoverSample> {
        let floor = self.floor_under([p.x, p.z], p.y)?;
        let mut s = HoverSample::from_floor(floor);
        s.rise = self.rise;
        Some(s)
    }
}
