// SPDX-License-Identifier: MPL-2.0
//! Floor-query adapters for exact hover slopes and moving floors.

use crate::float::{det_max, det_min};
use crate::geom::{TerrainHeight, tri_index::TriIndex};
use crate::linalg::Vec3;
use crate::motion::SlideGround;
use crate::query::floor::{FloorKind, FloorQuery, FloorSample, SurfaceTag};
use crate::query::layered::LayeredGround;

/// Floor data consumed by the controller, without any height-grid knowledge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoverSample {
    /// Selected floor elevation, metres.
    pub height: f32,
    /// Contact gradient `(dh/dx, dh/dz)`.
    pub gradient: [f32; 2],
    /// Ride-damper gradient, optionally smoothed by the ground implementation.
    pub ride: [f32; 2],
    /// Attitude gradient, optionally averaged over a footprint.
    pub tilt: [f32; 2],
    /// Whether gentle-ground acceleration and lookahead are allowed on this floor.
    pub open: bool,
    /// Floor rise velocity under the body, metres per second.
    pub rise: f32,
    /// Gradient of the moving part of the floor, used for lateral throw force.
    pub wave: [f32; 2],
    /// Host tag of the selected support. Untagged ground when the query stores no tags.
    pub tag: SurfaceTag,
    /// Opt-in body-origin ceiling, metres. `None` leaves the vertical step unchanged.
    pub ceiling: Option<f32>,
}

impl HoverSample {
    /// Derive gradients by `-normal[x or z] / normal[y]`, one division per component.
    /// A nonpositive normal Y uses a zero gradient. Exact-gradient implementations override
    /// [`HoverGround::hover_sample`] to avoid normal-to-gradient rounding.
    pub fn from_floor(floor: FloorSample) -> Self {
        let n = floor.normal;
        let gradient = if n[1] > 0.0 {
            [-n[0] / n[1], -n[2] / n[1]]
        } else {
            [0.0; 2]
        };
        Self {
            height: floor.y,
            gradient,
            ride: gradient,
            tilt: gradient,
            open: matches!(floor.kind, FloorKind::Terrain | FloorKind::Recovered) && floor.layer == 0,
            rise: 0.0,
            wave: [0.0; 2],
            tag: SurfaceTag::Ground(0),
            ceiling: None,
        }
    }
}

/// Exact-gradient and moving-floor hooks over the shared floor query.
///
/// Default methods support any [`FloorQuery`]. An implementation may override the samples to
/// preserve a height provider's original gradient operation order, carry a floor across a ledge,
/// smooth footprint attitude, or add time-dependent rise and wave forces. All methods are pure
/// queries of the current tick. The controller never samples grid cells itself.
pub trait HoverGround: FloorQuery {
    /// Floor under a world position, or `None` for free fall with no supporting floor.
    fn hover_sample(&self, pos: Vec3) -> Option<HoverSample> {
        self.floor_under([pos.x, pos.z], pos.y)
            .map(HoverSample::from_floor)
    }
    /// Floor after a motion, including any implementation-specific support carry.
    fn hover_after_motion(&self, _from: Vec3, to: Vec3) -> Option<HoverSample> {
        self.hover_sample(to)
    }
    /// Floor height alone after a motion: the `height` of [`HoverGround::hover_after_motion`] bit
    /// for bit, and `None` exactly when that is `None`.
    ///
    /// The wall-slide bisection probes read only this. An implementation whose
    /// `hover_after_motion` fills gradients or a footprint tilt overrides it to skip them.
    fn hover_height_after_motion(&self, from: Vec3, to: Vec3) -> Option<f32> {
        self.hover_after_motion(from, to).map(|s| s.height)
    }
    /// Optional world XZ bounds `[min_x, max_x, min_z, max_z]`.
    fn hover_bounds(&self) -> Option<[f32; 4]> {
        None
    }

    /// Host tag at `pos`, including an opening the support selector skipped.
    ///
    /// The default is the tag on [`HoverGround::hover_sample`], or untagged ground in free fall.
    /// A layered query overrides this so an in-reach opening is reported even when `hover_sample`
    /// is `None`.
    fn hover_surface(&self, pos: Vec3) -> SurfaceTag {
        self.hover_sample(pos)
            .map(|sample| sample.tag)
            .unwrap_or_default()
    }
}

impl<T: TerrainHeight + ?Sized, I: TriIndex + ?Sized> HoverGround for LayeredGround<'_, T, I> {
    fn hover_sample(&self, p: Vec3) -> Option<HoverSample> {
        let selected = self.floor_under([p.x, p.z], p.y)?;
        let mut s = HoverSample::from_floor(selected);
        let (tag, rise, ceiling) = self.hover_annotation(&selected, p.to_array());
        s.tag = tag;
        s.rise = rise;
        s.ceiling = ceiling;
        if !self.floor_rule().is_default_fast_path() {
            return Some(s);
        }
        let (height, gradient, tilt) = self.floor_and_tilt(p.to_array());
        s.height = height;
        s.gradient = gradient;
        s.ride = self.ride_gradient(p.to_array(), height);
        s.tilt = tilt;
        Some(s)
    }
    fn hover_surface(&self, pos: Vec3) -> SurfaceTag {
        self.hover_surface_at(pos.to_array())
    }
    fn hover_after_motion(&self, from: Vec3, to: Vec3) -> Option<HoverSample> {
        if !self.floor_rule().is_default_fast_path() {
            return self.hover_sample(to);
        }
        let selected = self.hover_sample(to);
        if selected.is_none()
            && self
                .terrain_after_motion(from.to_array(), to.to_array())
                .is_none()
        {
            return None;
        }
        let (height, gradient, tilt) = self.floor_and_tilt_after_motion(from.to_array(), to.to_array());
        let mut sample = selected.unwrap_or(HoverSample {
            height,
            gradient,
            ride: gradient,
            tilt,
            open: true,
            rise: 0.0,
            wave: [0.0; 2],
            tag: SurfaceTag::Ground(0),
            ceiling: self.ceiling_limit([to.x, to.z], to.y),
        });
        sample.height = height;
        sample.gradient = gradient;
        sample.tilt = tilt;
        Some(sample)
    }
    fn hover_height_after_motion(&self, from: Vec3, to: Vec3) -> Option<f32> {
        let below = self.floor_under([to.x, to.z], to.y);
        if !self.floor_rule().is_default_fast_path() {
            return below.map(|floor| floor.y);
        }
        if below.is_none()
            && self
                .terrain_after_motion(from.to_array(), to.to_array())
                .is_none()
        {
            return None;
        }
        Some(LayeredGround::floor_height_after_motion(
            self,
            from.to_array(),
            to.to_array(),
        ))
    }
}

pub(super) struct GroundView<'a, G: HoverGround + ?Sized> {
    pub ground: &'a G,
}
impl<G: HoverGround + ?Sized> GroundView<'_, G> {
    pub fn sample(&self, p: Vec3) -> HoverSample {
        self.ground.hover_sample(p).unwrap_or(HoverSample {
            height: f32::MIN,
            gradient: [0.0; 2],
            ride: [0.0; 2],
            tilt: [0.0; 2],
            open: false,
            rise: 0.0,
            wave: [0.0; 2],
            tag: SurfaceTag::Ground(0),
            ceiling: None,
        })
    }
    pub fn floor(&self, p: Vec3) -> (f32, (f32, f32)) {
        let s = self.sample(p);
        (s.height, (s.gradient[0], s.gradient[1]))
    }
    pub fn height(&self, x: f32, z: f32) -> f32 {
        self.ground.raw_ground([x, z]).map_or(f32::MIN, |f| f.y)
    }
    pub fn ride_gradient(&self, p: Vec3, _height: f32) -> (f32, f32) {
        let s = self.sample(p);
        (s.ride[0], s.ride[1])
    }
    pub fn rise_rate(&self, x: f32, z: f32, y: f32) -> f32 {
        self.sample(Vec3::new(x, y, z)).rise
    }
    pub fn quake_gradient(&self, x: f32, z: f32, y: f32) -> (f32, f32) {
        let s = self.sample(Vec3::new(x, y, z));
        (s.wave[0], s.wave[1])
    }
    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        let [x0, x1, z0, z1] = self
            .ground
            .hover_bounds()
            .unwrap_or([f32::MIN, f32::MAX, f32::MIN, f32::MAX]);
        (det_min(x0, x1), det_max(x0, x1), det_min(z0, z1), det_max(z0, z1))
    }
}
impl<G: HoverGround + ?Sized> SlideGround for GroundView<'_, G> {
    fn floor(&self, p: [f32; 3]) -> (f32, [f32; 2]) {
        let s = self.sample(Vec3::new(p[0], p[1], p[2]));
        (s.height, s.gradient)
    }
    fn floor_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2]) {
        let (h, g, _) = self.floor_and_tilt_after_motion(from, to);
        (h, g)
    }
    fn floor_and_tilt_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2], [f32; 2]) {
        let s = self
            .ground
            .hover_after_motion(
                Vec3::new(from[0], from[1], from[2]),
                Vec3::new(to[0], to[1], to[2]),
            )
            .unwrap_or_else(|| self.sample(Vec3::new(to[0], to[1], to[2])));
        (s.height, s.gradient, s.tilt)
    }
    fn floor_height_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> f32 {
        let to = Vec3::new(to[0], to[1], to[2]);
        self.ground
            .hover_height_after_motion(Vec3::new(from[0], from[1], from[2]), to)
            .unwrap_or_else(|| self.sample(to).height)
    }
}
