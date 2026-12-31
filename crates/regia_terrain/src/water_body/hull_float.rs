// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Collision/Shape/PolyhedronSubmergedVolumeCalculator.h (tetrahedra clipped by the water plane),
// Jolt/Physics/Collision/Shape/ConvexHullShape.cpp (GetSubmergedVolume) and Jolt/Physics/Body/Body.cpp
// (ApplyBuoyancyImpulse: buoyancy at the center of the submerged volume), MIT licence.
//
// MIT License
//
// Copyright 2021 Jorrit Rouwe
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//! Exact buoyancy of a convex hull (spec 87 § 5.3, ADR-16720), an option beside the sphere
//! [`Floater`](super::float::Floater).
//!
//! A [`HullFloater`] is a closed convex triangle hull fixed in a body's frame. Each step the hull is
//! cut by the water plane: the surface height and normal over the center of the hull's volume. The
//! part under the plane gives the displaced volume and its centroid, the center of buoyancy, so
//! draft, heel and pitch follow the hull's real shape without placing spheres by hand.
//!
//! The submerged part is summed from tetrahedra that join the hull's lowest vertex to every
//! triangle. A tetrahedron has one to four vertices under water (the lowest vertex always is), and
//! each of those cases has a closed form. [`hull_forces`] is pure, takes one surface sample and
//! does not allocate; the physics bridge (`regia_framework::buoyancy`) applies its result.
//!
//! One plane per body is the limit of this method: a wave shorter than the hull is seen only at the
//! hull's center. Spheres sample the surface once each and follow such waves.

use glam::{Quat, Vec3};
use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

use super::float::{FRESH_WATER_DENSITY, FloatForces, FloatPose, check, sphere_volume};
use super::{WaterBodyError, WaterSurface};

/// Most vertices one [`HullFloater`] carries.
pub const MAX_HULL_VERTICES: usize = 256;

/// Most triangles one [`HullFloater`] carries: a closed hull of [`MAX_HULL_VERTICES`] vertices has
/// at most this many.
pub const MAX_HULL_TRIANGLES: usize = 2 * MAX_HULL_VERTICES - 4;

/// Floats a body by the exact submerged volume of a convex hull (spec 87 § 5.3).
///
/// On a body that also has a [`Floater`](super::float::Floater), the hull is used and the spheres
/// are ignored; removing the hull goes back to the spheres.
#[derive(Component, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HullFloater {
    /// Vertices in the body's local frame (m), at most [`MAX_HULL_VERTICES`].
    pub vertices: Vec<[f32; 3]>,
    /// Index triples into `vertices`, counter-clockwise seen from outside, at most
    /// [`MAX_HULL_TRIANGLES`]. Together they close a convex solid.
    pub triangles: Vec<[u32; 3]>,
    /// Density of the water (kg/m³).
    #[serde(default = "fresh")]
    pub fluid_density: f32,
    /// Linear drag at full submersion (N·s/m), against the velocity relative to the water.
    #[serde(default)]
    pub linear_drag: f32,
    /// Angular drag at full submersion (N·m·s).
    #[serde(default)]
    pub angular_drag: f32,
}

fn fresh() -> f32 {
    FRESH_WATER_DENSITY
}

impl HullFloater {
    /// A hull from its vertices and outward counter-clockwise triangles, in fresh water with no
    /// drag. [`Self::validate`] checks the shape.
    #[must_use]
    pub fn new(vertices: Vec<[f32; 3]>, triangles: Vec<[u32; 3]>) -> Self {
        Self {
            vertices,
            triangles,
            fluid_density: FRESH_WATER_DENSITY,
            linear_drag: 0.0,
            angular_drag: 0.0,
        }
    }

    /// A box of `half_extents` centered on the body's origin.
    #[must_use]
    pub fn cuboid(half_extents: [f32; 3]) -> Self {
        let [x, y, z] = half_extents;
        // Vertex `i` takes +x, +y, +z from bits 0, 1, 2 of `i`.
        let vertices = (0..8u32)
            .map(|i| {
                let side = |bit: u32, h: f32| if i & bit == 0 { -h } else { h };
                [side(1, x), side(2, y), side(4, z)]
            })
            .collect();
        Self::new(
            vertices,
            vec![
                [0, 4, 6],
                [0, 6, 2],
                [1, 3, 7],
                [1, 7, 5],
                [0, 1, 5],
                [0, 5, 4],
                [2, 6, 7],
                [2, 7, 3],
                [0, 2, 3],
                [0, 3, 1],
                [4, 5, 7],
                [4, 7, 6],
            ],
        )
    }

    /// The hull's volume (m³), or 0 when it has no usable shape (too few or too many vertices or
    /// triangles, an index past the vertices, a number that is not finite, or nothing enclosed).
    #[must_use]
    pub fn volume(&self) -> f32 {
        self.measure().map_or(0.0, |(volume, _)| volume)
    }

    /// Volume and centroid (body frame), or `None` when the hull has no usable shape.
    fn measure(&self) -> Option<(f32, Vec3)> {
        let n = self.vertices.len();
        if !(4..=MAX_HULL_VERTICES).contains(&n)
            || !(4..=MAX_HULL_TRIANGLES).contains(&self.triangles.len())
            || self.triangles.iter().any(|t| t.iter().any(|&i| i as usize >= n))
        {
            return None;
        }
        let corner = |i: u32| Vec3::from_array(self.vertices[i as usize]);
        // Distances from a vertex keep the sum accurate when the hull sits far from the origin.
        let origin = corner(0);
        let (mut volume6, mut center24) = (0.0f32, Vec3::ZERO);
        for &[a, b, c] in &self.triangles {
            let (a, b, c) = (corner(a) - origin, corner(b) - origin, corner(c) - origin);
            let v = a.dot(b.cross(c));
            volume6 += v;
            center24 += v * (a + b + c);
        }
        let volume = volume6 / 6.0;
        let center = origin + center24 / (4.0 * volume6);
        (volume > 0.0 && volume.is_finite() && center.is_finite()).then_some((volume, center))
    }

    /// Checks the counts, the numbers, that the triangles close a convex solid with outward
    /// winding, the density and the drag. Meant for load and edit time: it visits every vertex for
    /// every triangle.
    ///
    /// # Errors
    ///
    /// The first problem found. An open or doubled edge is reported as `hull_floater.open_edges`; a
    /// vertex outside a triangle's plane (a dent, or inward winding) as `hull_floater.concavity`,
    /// in meters.
    pub fn validate(&self) -> Result<(), WaterBodyError> {
        let n = self.vertices.len();
        check("hull_floater.vertices", n as f32, 4.0, MAX_HULL_VERTICES as f32)?;
        check(
            "hull_floater.triangles",
            self.triangles.len() as f32,
            4.0,
            MAX_HULL_TRIANGLES as f32,
        )?;
        for c in self.vertices.iter().flatten() {
            check("hull_floater.vertex", *c, -1000.0, 1000.0)?;
        }
        let mut edges = Vec::with_capacity(3 * self.triangles.len());
        for &[a, b, c] in &self.triangles {
            for i in [a, b, c] {
                check("hull_floater.index", i as f32, 0.0, (n - 1) as f32)?;
            }
            edges.extend([(a, b), (b, c), (c, a)]);
        }
        edges.sort_unstable();
        let unmatched = edges
            .iter()
            .enumerate()
            .filter(|&(i, &(a, b))| {
                a == b || edges.get(i + 1) == Some(&(a, b)) || edges.binary_search(&(b, a)).is_err()
            })
            .count();
        check("hull_floater.open_edges", unmatched as f32, 0.0, 0.0)?;
        let corner = |i: u32| Vec3::from_array(self.vertices[i as usize]);
        let (low, high) =
            self.vertices
                .iter()
                .fold((Vec3::INFINITY, Vec3::NEG_INFINITY), |(low, high), &v| {
                    let v = Vec3::from_array(v);
                    (low.min(v), high.max(v))
                });
        let tolerance = 1.0e-3 * (high - low).length();
        let mut dent = 0.0f32;
        for &[a, b, c] in &self.triangles {
            let (a, b, c) = (corner(a), corner(b), corner(c));
            let normal = (b - a).cross(c - a).normalize_or_zero();
            for &v in &self.vertices {
                dent = dent.max(normal.dot(Vec3::from_array(v) - a));
            }
        }
        check("hull_floater.concavity", dent, 0.0, tolerance)?;
        check("hull_floater.volume", self.volume(), 1.0e-6, 1.0e9)?;
        check("hull_floater.fluid_density", self.fluid_density, 1.0, 20_000.0)?;
        check("hull_floater.linear_drag", self.linear_drag, 0.0, 1.0e7)?;
        check("hull_floater.angular_drag", self.angular_drag, 0.0, 1.0e7)
    }
}

/// A hull vertex relative to the body's origin, in world axes.
#[derive(Clone, Copy)]
struct Corner {
    position: Vec3,
    /// Signed distance to the water plane: negative is under water.
    distance: f32,
}

impl Corner {
    const ZERO: Self = Self {
        position: Vec3::ZERO,
        distance: 0.0,
    };

    fn dry(self) -> bool {
        self.distance >= 0.0
    }

    /// Where the edge from this corner to `other`, on the plane's other side, meets the plane.
    fn cut(self, other: Self) -> Vec3 {
        let delta = self.distance - other.distance;
        if delta.abs() < 1.0e-6 {
            self.position
        } else {
            self.position + self.distance * (other.position - self.position) / delta
        }
    }
}

/// Six times a volume and four times its centroid.
type Part = (f32, Vec3);

/// A whole tetrahedron. A negative volume can only be rounding, since every tetrahedron starts at a
/// vertex of the convex hull, so it counts as zero.
fn tetrahedron(a: Vec3, b: Vec3, c: Vec3, d: Vec3) -> Part {
    let volume6 = (a - d).dot((b - d).cross(c - d));
    (volume6.max(0.0), a + b + c + d)
}

/// The part under water of a tetrahedron with only `a` submerged: a smaller tetrahedron.
fn one_wet(a: Corner, b: Corner, c: Corner, d: Corner) -> Part {
    tetrahedron(a.position, a.cut(b), a.cut(c), a.cut(d))
}

/// The part under water of a tetrahedron with `a` and `b` submerged. The plane cuts four edges;
/// three tetrahedra from one of the cut points fill the wedge.
fn two_wet(a: Corner, b: Corner, c: Corner, d: Corner) -> Part {
    let (ac, ad, bd, bc) = (a.cut(c), a.cut(d), b.cut(d), b.cut(c));
    let parts = [
        tetrahedron(bd, bc, b.position, ac),
        tetrahedron(bd, a.position, ad, ac),
        tetrahedron(bd, b.position, a.position, ac),
    ];
    let volume6 = parts[0].0 + parts[1].0 + parts[2].0;
    if volume6 > 0.0 {
        let weighted = parts[0].0 * parts[0].1 + parts[1].0 * parts[1].1 + parts[2].0 * parts[2].1;
        (volume6, weighted / volume6)
    } else {
        (0.0, Vec3::ZERO)
    }
}

/// The part under water of a tetrahedron with only `d` dry: the whole less its dry tip.
fn three_wet(a: Corner, b: Corner, c: Corner, d: Corner) -> Part {
    let tip = tetrahedron(a.cut(d), b.cut(d), c.cut(d), d.position);
    let whole = tetrahedron(a.position, b.position, c.position, d.position);
    let volume6 = (whole.0 - tip.0).max(0.0);
    if volume6 > 0.0 {
        (volume6, (whole.0 * whole.1 - tip.0 * tip.1) / volume6)
    } else {
        (0.0, Vec3::ZERO)
    }
}

/// The hull's part under a plane.
struct Submerged {
    volume: f32,
    /// Its centroid, relative to the body's origin in world axes.
    center: Vec3,
    /// Vertices under the plane.
    vertices: u32,
}

/// Cuts `hull`, turned by `rotation`, with the plane through `point` (relative to the body's origin)
/// with the unit normal `normal`. `total` and `center` are the hull's volume and its centroid
/// (relative to the body's origin, world axes); the hull must have passed [`HullFloater::measure`].
fn submerge(
    hull: &HullFloater,
    rotation: Quat,
    point: Vec3,
    normal: Vec3,
    total: f32,
    center: Vec3,
) -> Submerged {
    let mut corners = [Corner::ZERO; MAX_HULL_VERTICES];
    let (mut lowest, mut depth, mut wet) = (0usize, f32::INFINITY, 0u32);
    for (i, (corner, vertex)) in corners.iter_mut().zip(&hull.vertices).enumerate() {
        let position = rotation * Vec3::from_array(*vertex);
        let distance = (position - point).dot(normal);
        *corner = Corner { position, distance };
        wet += u32::from(!corner.dry());
        if distance < depth {
            (lowest, depth) = (i, distance);
        }
    }
    if wet == 0 {
        return Submerged {
            volume: 0.0,
            center: Vec3::ZERO,
            vertices: 0,
        };
    }
    if wet as usize == hull.vertices.len() {
        return Submerged {
            volume: total,
            center,
            vertices: wet,
        };
    }
    let low = corners[lowest];
    let (mut volume6, mut weighted) = (0.0f32, Vec3::ZERO);
    for t in &hull.triangles {
        // A triangle that touches the lowest vertex spans no volume with it.
        if t.iter().any(|&i| i as usize == lowest) {
            continue;
        }
        let [a, b, c] = t.map(|i| corners[i as usize]);
        // The order of the corners keeps every tetrahedron's volume positive.
        let (v, m) = match (a.dry(), b.dry(), c.dry()) {
            (true, true, true) => one_wet(low, c, b, a),
            (false, true, true) => two_wet(low, a, c, b),
            (true, false, true) => two_wet(low, b, a, c),
            (true, true, false) => two_wet(low, c, b, a),
            (false, false, true) => three_wet(low, b, a, c),
            (false, true, false) => three_wet(low, a, c, b),
            (true, false, false) => three_wet(low, c, b, a),
            (false, false, false) => tetrahedron(low.position, c.position, b.position, a.position),
        };
        volume6 += v;
        weighted += v * m;
    }
    if volume6 > 0.0 {
        Submerged {
            volume: (volume6 / 6.0).min(total),
            center: weighted / (4.0 * volume6),
            vertices: wet,
        }
    } else {
        Submerged {
            volume: 0.0,
            center: Vec3::ZERO,
            vertices: 0,
        }
    }
}

/// The buoyant and drag force and torque on `hull` at `pose`, with `water(x, z)` the surface over a
/// point (`None`: no water there) and `gravity` the downward acceleration (m/s²).
///
/// `water` is asked once, over the centroid of the hull's volume; its height and normal are the
/// plane that cuts the hull. Buoyancy `ρ g V` acts straight up at the centroid of the submerged
/// part. Drag has the same form and units as a sphere floater's, taken at that same point:
/// `linear_drag` times the submerged share against the velocity relative to the water, and
/// `angular_drag` times the share against the spin.
///
/// The result is zero when there is no water over the center, when the hull has no usable shape
/// ([`HullFloater::volume`] is 0), when a number is not finite, and when the sample's
/// [`WaterSurface::miss`] is over half the radius of the sphere with the hull's volume (the height
/// then belongs to a distant point of a folded crest). [`FloatForces::wet_points`] counts the
/// vertices under water.
#[must_use]
pub fn hull_forces(
    hull: &HullFloater,
    pose: &FloatPose,
    water: impl Fn(f32, f32) -> Option<WaterSurface>,
    gravity: f32,
) -> FloatForces {
    sampled_hull_forces(
        hull,
        pose,
        |x, z| Some((water(x, z)?, hull.fluid_density)),
        gravity,
    )
}

/// Exact displacement and drag with density (kg/m³) from the same sample as the water plane.
/// A missing sample or nonpositive density leaves the body dry.
#[must_use]
pub fn sampled_hull_forces(
    hull: &HullFloater,
    pose: &FloatPose,
    water: impl Fn(f32, f32) -> Option<(WaterSurface, f32)>,
    gravity: f32,
) -> FloatForces {
    let Some((total, center)) = hull.measure() else {
        return FloatForces::default();
    };
    // Everything below is relative to the body's origin, so a body far from the world's origin
    // keeps its precision.
    let center = pose.rotation * center;
    let over = pose.position + center;
    if !over.is_finite() {
        return FloatForces::default();
    }
    let Some((surface, density)) = water(over.x, over.z) else {
        return FloatForces::default();
    };
    let normal = Vec3::from_array(surface.normal);
    if !density.is_finite()
        || density <= 0.0
        || !surface.height.is_finite()
        || !normal.is_finite()
        || surface.miss.is_nan()
        || sphere_volume(2.0 * surface.miss) > total
    {
        return FloatForces::default();
    }
    let point = Vec3::new(center.x, surface.height - pose.position.y, center.z);
    let under = submerge(hull, pose.rotation, point, normal, total, center);
    if under.volume <= 0.0 {
        return FloatForces::default();
    }
    let share = under.volume / total;
    let arm = under.center - (pose.center_of_mass - pose.position);
    let velocity = pose.linear_velocity + pose.angular_velocity.cross(arm);
    let relative = velocity - Vec3::from_array(surface.velocity);
    let force = Vec3::new(0.0, density * gravity * under.volume, 0.0) - hull.linear_drag * share * relative;
    let torque = arm.cross(force) - hull.angular_drag * share * pose.angular_velocity;
    FloatForces {
        force: force.to_array(),
        torque: torque.to_array(),
        submerged_volume: under.volume,
        submerged_fraction: share,
        wet_points: under.vertices,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::water_body::{WaterBody, WaterClock, WaterLook};

    const G: f32 = 9.81;

    fn level(y: f32) -> impl Fn(f32, f32) -> Option<WaterSurface> {
        let lake = WaterBody::plane([0.0, y, 0.0], [100.0, 100.0], WaterLook::lake());
        move |x, z| lake.surface(x, z, &WaterClock::default())
    }

    #[test]
    fn sample_density_plane_and_current_drive_the_same_displacement() {
        let mut hull = HullFloater::cuboid([0.5; 3]);
        hull.linear_drag = 20.0;
        let mut water = level(0.0)(0.0, 0.0).expect("lake");
        water.velocity = [2.0, 0.0, 0.0];
        let out = sampled_hull_forces(&hull, &at(0.0), |_, _| Some((water, 1025.0)), G);
        assert!((out.submerged_volume - 0.5).abs() < 1e-6);
        assert!((out.force[1] - 1025.0 * G * 0.5).abs() < 0.001);
        assert!((out.force[0] - 20.0).abs() < 1e-4);
        assert!((out.torque[2] - 5.0).abs() < 1e-4);
    }

    fn at(y: f32) -> FloatPose {
        FloatPose {
            position: Vec3::new(1.0, y, -2.0),
            rotation: Quat::IDENTITY,
            center_of_mass: Vec3::new(1.0, y, -2.0),
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
        }
    }

    /// A keel-down triangular prism: 2 m wide at the deck, 0.5 m deep, 2 m long, keel on y = 0.
    fn prism() -> HullFloater {
        HullFloater::new(
            vec![
                [0.0, 0.0, -1.0],
                [-1.0, 0.5, -1.0],
                [1.0, 0.5, -1.0],
                [0.0, 0.0, 1.0],
                [-1.0, 0.5, 1.0],
                [1.0, 0.5, 1.0],
            ],
            vec![
                [0, 1, 2],
                [3, 5, 4],
                [1, 4, 5],
                [1, 5, 2],
                [0, 3, 4],
                [0, 4, 1],
                [0, 2, 5],
                [0, 5, 3],
            ],
        )
    }

    /// Height of the body's origin where buoyancy carries `mass`.
    fn equilibrium(hull: &HullFloater, mass: f32) -> f32 {
        let water = level(0.0);
        let (mut lo, mut hi) = (-10.0f32, 10.0f32);
        for _ in 0..60 {
            let m = 0.5 * (lo + hi);
            let up = hull_forces(hull, &at(m), &water, G).force[1] - mass * G;
            if up > 0.0 { lo = m } else { hi = m }
        }
        0.5 * (lo + hi)
    }

    /// The submerged part under a plane at height `y` of the body frame with a normal `n`.
    fn under(hull: &HullFloater, y: f32, n: Vec3) -> (f32, Vec3) {
        let (total, center) = hull.measure().expect("a usable hull");
        let s = submerge(
            hull,
            Quat::IDENTITY,
            Vec3::new(0.0, y, 0.0),
            n.normalize(),
            total,
            center,
        );
        (s.volume, s.center)
    }

    #[test]
    fn volumes_and_validation() {
        let cube = HullFloater::cuboid([0.5, 0.25, 1.0]);
        assert!((cube.volume() - 1.0).abs() < 1.0e-6);
        assert_eq!(cube.validate(), Ok(()));
        let prism = prism();
        assert!((prism.volume() - 1.0).abs() < 1.0e-6);
        assert_eq!(prism.validate(), Ok(()));
    }

    /// A box floats at the draft `ρ_b / ρ · height`, exactly rather than on average.
    #[test]
    fn box_draft_matches_archimedes() {
        let hull = HullFloater::cuboid([0.5, 0.5, 0.5]);
        for density in [50.0f32, 300.0, 500.0, 800.0, 990.0] {
            let draft = 0.5 - equilibrium(&hull, density);
            let expect = density / FRESH_WATER_DENSITY;
            assert!(
                (draft - expect).abs() < 1.0e-4,
                "density {density}: draft {draft} vs {expect}"
            );
        }
    }

    /// The prism's submerged section is a triangle similar to the whole, so its draft is
    /// `height · sqrt(ρ_b / ρ)`.
    #[test]
    fn prism_draft_matches_its_closed_form() {
        let hull = prism();
        for density in [90.0f32, 250.0, 490.0, 810.0] {
            let draft = -equilibrium(&hull, density * hull.volume());
            let expect = 0.5 * (density / FRESH_WATER_DENSITY).sqrt();
            assert!(
                (draft - expect).abs() < 1.0e-4,
                "density {density}: draft {draft} vs {expect}"
            );
        }
    }

    /// Volume and centroid of a cut box against closed forms: a level cut, and cuts whose sloped
    /// waterline stays on the side faces, where the section is a trapezoid.
    #[test]
    fn cut_box_matches_the_trapezoid() {
        let hull = HullFloater::cuboid([1.0, 0.5, 2.0]);
        let (volume, center) = under(&hull, -0.1, Vec3::Y);
        assert!((volume - 2.0 * 0.4 * 4.0).abs() < 1.0e-5, "{volume}");
        assert!((center - Vec3::new(0.0, -0.3, 0.0)).length() < 1.0e-5, "{center}");
        for slope in [-0.3f32, 0.1, 0.35] {
            // The waterline is y = 0.05 + slope·x; the depth under it at x is d(x) = 0.55 + slope·x.
            let (volume, center) = under(&hull, 0.05, Vec3::new(-slope, 1.0, 0.0));
            let area = 2.0 * 0.55;
            let x = slope * (2.0 / 3.0) / area;
            let y = -0.5 + 0.5 * (2.0 * 0.55 * 0.55 + slope * slope * (2.0 / 3.0)) / area;
            assert!((volume - 4.0 * area).abs() < 1.0e-4, "slope {slope}: {volume}");
            assert!(
                (center - Vec3::new(x, y, 0.0)).length() < 1.0e-4,
                "slope {slope}: {center} vs {x} {y}"
            );
        }
    }

    /// For any cut, the parts on the two sides of the plane add up to the whole hull: volume and
    /// first moment.
    #[test]
    fn the_two_sides_of_a_cut_make_the_whole() {
        for hull in [HullFloater::cuboid([1.0, 0.5, 2.0]), prism()] {
            let (total, center) = hull.measure().expect("a usable hull");
            for n in [
                Vec3::Y,
                Vec3::new(0.3, 1.0, -0.2),
                Vec3::new(-1.0, 0.4, 0.9),
                Vec3::new(0.01, 1.0, 0.0),
                Vec3::X,
            ] {
                for y in [-0.3f32, 0.0, 0.1, 0.25, 0.4, 0.5] {
                    let (a, ca) = under(&hull, y, n);
                    let (b, cb) = under(&hull, y, -n);
                    assert!((a + b - total).abs() < 2.0e-4, "{n} {y}: {a} + {b} vs {total}");
                    let moment = a * ca + b * cb - total * center;
                    assert!(moment.length() < 5.0e-4, "{n} {y}: {moment}");
                }
            }
        }
    }

    /// Fully under water the hull carries `ρ g V` at its own centroid, not at the center of mass:
    /// the prism's volume sits off the body's origin, so a low center of mass gives a torque arm.
    #[test]
    fn deep_hull_is_pushed_at_its_centroid() {
        let hull = prism();
        let pose = FloatPose {
            center_of_mass: Vec3::new(1.25, -3.0, -2.0),
            ..at(-3.0)
        };
        let out = hull_forces(&hull, &pose, level(0.0), G);
        assert!((out.force[1] - 9810.0).abs() < 0.1, "{out:?}");
        assert_eq!(out.submerged_fraction, 1.0);
        assert_eq!(out.wet_points, 6);
        // The arm from the center of mass to the centroid is (-0.25, 1/3, 0).
        assert!((out.torque[2] + 0.25 * 9810.0).abs() < 0.1, "{out:?}");
    }

    #[test]
    fn dry_and_unusable_hulls_get_nothing() {
        let hull = HullFloater::cuboid([0.5; 3]);
        let none = FloatForces::default();
        assert_eq!(hull_forces(&hull, &at(0.6), level(0.0), G), none);
        assert_eq!(hull_forces(&hull, &at(-3.0), |_, _| None, G), none);
        let with = |edit: fn(&mut WaterSurface)| {
            let lake = level(0.0);
            hull_forces(
                &hull,
                &at(-0.1),
                move |x, z| {
                    lake(x, z).map(|mut s| {
                        edit(&mut s);
                        s
                    })
                },
                G,
            )
        };
        let wet = with(|_| {});
        assert!(wet.force[1] > 0.0);
        // The sphere of 1 m³ has a radius of 0.62 m.
        assert_eq!(with(|s| s.miss = 0.3), wet);
        assert_eq!(with(|s| s.miss = 0.32), none);
        assert_eq!(with(|s| s.miss = f32::NAN), none);
        assert_eq!(with(|s| s.height = f32::NAN), none);
        assert_eq!(with(|s| s.normal = [f32::NAN; 3]), none);
        assert_eq!(hull_forces(&hull, &at(f32::NAN), level(0.0), G), none);

        let mut bad = hull.clone();
        bad.triangles[3][1] = 8;
        assert_eq!(bad.volume(), 0.0);
        assert_eq!(hull_forces(&bad, &at(-0.1), level(0.0), G), none);
        assert!(bad.validate().is_err());
        let mut nan = hull.clone();
        nan.vertices[2][0] = f32::NAN;
        assert_eq!(hull_forces(&nan, &at(-0.1), level(0.0), G), none);
        assert!(nan.validate().is_err());
        let mut many = hull.clone();
        many.vertices.resize(MAX_HULL_VERTICES + 1, [0.0; 3]);
        assert_eq!(hull_forces(&many, &at(-0.1), level(0.0), G), none);
        assert!(many.validate().is_err());
    }

    #[test]
    fn validate_names_the_problem() {
        let name = |hull: &HullFloater| match hull.validate() {
            Err(WaterBodyError::OutOfRange { name, .. }) => name,
            Err(WaterBodyError::NotFinite(name)) => name,
            other => panic!("expected a range error, got {other:?}"),
        };
        let hull = HullFloater::cuboid([0.5; 3]);
        let mut open = hull.clone();
        open.triangles.pop();
        assert_eq!(name(&open), "hull_floater.open_edges");
        let mut inward = hull.clone();
        for t in &mut inward.triangles {
            t.swap(1, 2);
        }
        assert_eq!(name(&inward), "hull_floater.concavity");
        // Pull one corner of the cube past its center: closed, but dented.
        let mut dented = hull.clone();
        dented.vertices[7] = [-0.2; 3];
        assert_eq!(name(&dented), "hull_floater.concavity");
        let mut flat = hull.clone();
        for v in &mut flat.vertices {
            v[1] = 0.0;
        }
        assert_eq!(name(&flat), "hull_floater.volume");
        let mut dense = hull.clone();
        dense.fluid_density = 0.0;
        assert_eq!(name(&dense), "hull_floater.fluid_density");
        let mut drag = hull;
        drag.linear_drag = f32::NAN;
        assert_eq!(name(&drag), "hull_floater.linear_drag");
    }

    /// A flat hull heeled either way is turned back; the torque matches the wall-sided formula
    /// `ρ g V (BM (1 + tan² θ / 2) - BG) sin θ`.
    #[test]
    fn a_heeled_hull_rights_itself() {
        let hull = HullFloater::cuboid([1.0, 0.25, 1.0]);
        // Half density: the waterline runs through the center at every heel.
        for angle in [0.15f32, -0.15] {
            let pose = FloatPose {
                rotation: Quat::from_rotation_z(angle),
                ..at(0.0)
            };
            let out = hull_forces(&hull, &pose, level(0.0), G);
            let volume = hull.volume() / 2.0;
            assert!((out.submerged_volume - volume).abs() < 1.0e-4, "{out:?}");
            // Draft 0.25, beam 2: BM = beam² / (12 · draft), BG = draft / 2.
            let (bm, bg) = (4.0 / 3.0, 0.125);
            let arm = (bm * (1.0 + 0.5 * angle.tan().powi(2)) - bg) * angle.sin();
            let expect = -FRESH_WATER_DENSITY * G * volume * arm;
            assert!(
                (out.torque[2] - expect).abs() < 2.0,
                "angle {angle}: {} vs {expect}",
                out.torque[2]
            );
        }
    }

    /// Drag pulls toward the water's velocity in proportion to the submerged share, and the spin is
    /// damped.
    #[test]
    fn drag_follows_the_water() {
        let mut hull = HullFloater::cuboid([0.5; 3]);
        hull.linear_drag = 100.0;
        hull.angular_drag = 40.0;
        let lake = level(0.0);
        let stream = move |x: f32, z: f32| {
            lake(x, z).map(|s| WaterSurface {
                velocity: [2.0, 0.0, 0.0],
                ..s
            })
        };
        let out = hull_forces(&hull, &at(0.0), &stream, G);
        assert!((out.force[0] - 100.0).abs() < 1.0e-3, "{out:?}");
        let spun = FloatPose {
            linear_velocity: Vec3::new(2.0, 0.0, 0.0),
            angular_velocity: Vec3::new(0.0, 3.0, 0.0),
            ..at(0.0)
        };
        let out = hull_forces(&hull, &spun, &stream, G);
        assert!(out.force[0].abs() < 1.0e-3, "{out:?}");
        assert!((out.torque[1] + 60.0).abs() < 1.0e-3, "{out:?}");
    }

    /// The hull data round-trips, and a file without the optional fields gets fresh water and no
    /// drag.
    #[test]
    fn serde_defaults() {
        let hull = HullFloater::cuboid([0.5; 3]);
        let text = serde_json::to_string(&hull).expect("json");
        assert_eq!(serde_json::from_str::<HullFloater>(&text).expect("hull"), hull);
        let mut value = serde_json::to_value(&hull).expect("json");
        let map = value.as_object_mut().expect("object");
        for key in ["fluid_density", "linear_drag", "angular_drag"] {
            map.remove(key);
        }
        assert_eq!(serde_json::from_value::<HullFloater>(value).expect("hull"), hull);
    }
}
