// SPDX-License-Identifier: MPL-2.0
//! Layered, creased and moving-floor corpus geometry.

use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hover::{HoverGround, HoverSample};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::floor::{FloorQuery, FloorSample, SurfaceTag};

pub fn terrain() -> HeightGrid {
    let mut samples = Vec::with_capacity(17 * 17);
    for z in 0..17 {
        for x in 0..17 {
            let ramp = (x as f32 - 8.0) * 0.125 + (z as f32 - 8.0) * 0.0625;
            let wall = if x >= 8 { 8.0 } else { 0.0 };
            let corner = if z >= 10 { 8.0 } else { 0.0 };
            samples.push(ramp + wall + corner);
        }
    }
    HeightGrid::new(
        GridFrame {
            origin: [-16.0, -16.0],
            spacing: 2.0,
            mirror_x: false,
            height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        17,
        17,
        samples,
    )
    .expect("valid test grid")
}

pub fn surfaces() -> StaticTriSet {
    let mut triangles = Vec::new();
    for y in [4.0, 8.0] {
        triangles.extend([
            [[-14.0, y, -14.0], [-4.0, y, -4.0], [-4.0, y, -14.0]],
            [[-14.0, y, -14.0], [-14.0, y, -4.0], [-4.0, y, -4.0]],
        ]);
    }
    StaticTriSet::build(&triangles, &[], &[], LayeredGroundParams::default()).expect("valid test layers")
}

pub struct Moving<'a, G: HoverGround + ?Sized> {
    pub inner: &'a G,
    pub offset: f32,
    pub rise: f32,
    pub wave: [f32; 2],
}
impl<G: HoverGround + ?Sized> Moving<'_, G> {
    fn shifted(&self, s: Option<FloorSample>) -> Option<FloorSample> {
        s.map(|mut s| {
            s.y += self.offset;
            s
        })
    }
    fn motion(&self, s: Option<HoverSample>) -> Option<HoverSample> {
        s.map(|mut s| {
            s.height += self.offset;
            s.rise = self.rise;
            s.wave = self.wave;
            s.ceiling = s.ceiling.map(|c| c + self.offset);
            s
        })
    }
    fn unshift(&self, p: Vec3) -> Vec3 {
        Vec3::new(p.x, p.y - self.offset, p.z)
    }
}
impl<G: HoverGround + ?Sized> FloorQuery for Moving<'_, G> {
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.shifted(self.inner.floor_under(xz, y - self.offset))
    }
    fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
        self.shifted(self.inner.raw_ground(xz))
    }
    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.shifted(self.inner.nearest_floor(xz, y - self.offset))
    }
    fn rest_floor(&self, xz: [f32; 2], y: f32, c: f32) -> Option<FloorSample> {
        self.shifted(self.inner.rest_floor(xz, y - self.offset, c))
    }
    fn ceiling_over(&self, xz: [f32; 2], y: f32) -> Option<f32> {
        self.inner
            .ceiling_over(xz, y - self.offset)
            .map(|h| h + self.offset)
    }
    fn layer_of_point(&self, p: [f32; 3]) -> u32 {
        self.inner.layer_of_point([p[0], p[1] - self.offset, p[2]])
    }
    fn surface_tag(&self, sample: &FloorSample) -> SurfaceTag {
        self.inner.surface_tag(sample)
    }
}
impl<G: HoverGround + ?Sized> HoverGround for Moving<'_, G> {
    fn hover_sample(&self, p: Vec3) -> Option<HoverSample> {
        self.motion(self.inner.hover_sample(self.unshift(p)))
    }
    fn hover_after_motion(&self, a: Vec3, b: Vec3) -> Option<HoverSample> {
        self.motion(self.inner.hover_after_motion(self.unshift(a), self.unshift(b)))
    }
    fn hover_bounds(&self) -> Option<[f32; 4]> {
        Some([-16.0, 16.0, -16.0, 16.0])
    }
    fn hover_surface(&self, p: Vec3) -> SurfaceTag {
        self.inner.hover_surface(self.unshift(p))
    }
}
