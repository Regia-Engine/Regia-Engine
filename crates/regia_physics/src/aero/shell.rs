// SPDX-License-Identifier: MPL-2.0
//! Aerodynamic loads from the shape of a body (ADR-16960, ADR-17097).
//!
//! Two parts with plain data between them:
//!
//! 1. The scan, [`AeroShell::scan`]: closed triangle parts or convex parts in the body's frame go
//!    in as a [`ShellSource`]; a capped list of [`AeroPatch`]es comes out, each with a center, an
//!    outward normal, an area, the thickness of the body behind it and a `condition`. Only the
//!    outer surface counts: faces buried where parts touch or overlap and the walls of sealed
//!    cavities are dropped. Surface samples that lie on a thin part of the body (a wing, a fin, a
//!    plate) are grouped into [`AeroSection`]s from their opposite-surface thickness data, with
//!    smooth blending into bluff pressure across intermediate thickness ratios and wedge angles.
//!    The grouping reads the whole outer shape, so splitting a wing into several parts changes
//!    nothing.
//! 2. The load evaluator, [`shell_loads`]: the shell, the body's motion and the air go in; a force
//!    and a torque come out. It allocates nothing.
//!
//! # The model
//!
//! Every patch reads its own velocity through the air, spin included, so a turning body is slowed
//! by the flow over its surface. There is no scripted damping and no centering torque.
//!
//! - Patches on a thin section act as elements of one plate. Below the stall the lift slope is
//!   Helmbold's for the section's aspect ratio across the flow, with induced drag. Past the stall
//!   the loads blend smoothly into a flat plate's normal force. The load acts a quarter chord
//!   upwind of the element at small angles and at the element when the flow is broadside.
//! - Bluff patches use a windward or leeward pressure coefficient times the squared normal
//!   component of the local flow. Patches in the transition band of thickness ratio or surface
//!   opposition blend smoothly between the two.
//! - Every patch adds skin friction along its surface.
//!
//! Lift is perpendicular to the element's velocity and drag opposes it, so in still air the loads
//! only take energy from the body.
//!
//! # Limits
//!
//! Subsonic only. Camber gives no lift at zero angle. A rounded leading edge is charged the
//! pressure drag of its patches, part of which a real one recovers. Surfaces do not shield each
//! other and no wake is modeled. Openings narrower than the scan's lattice count as closed, and
//! parts closer than [`CONTACT_FRACTION`] of the body's diagonal count as touching. The loads are
//! an explicit force: a very light body with a large surface needs a short time step.
//!
//! Determinism: the scan sorts its triangles first, runs on the calling thread and uses no hash
//! map, so the result does not depend on the order of the parts or on the thread. Only `+ − × ÷`
//! and square roots are used, so there is no platform math library on this path.

mod geometry;
mod loads;
mod scan;
mod sections;

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};
use regia_detsim::digest::DigestWriter;
use regia_detsim::hash::FloatRule;
use regia_detsim::math as det_math;
use regia_ecs::prelude::{Resource, bevy_ecs};
use thiserror::Error;

use super::fluid::SymMat3;
use crate::convex_decomposition::convex_hull_of_points;

pub(in crate::aero) use loads::{
    FluidVisitEvent, step_fluid_body_covered, to_world, visit_fluid_loads, visit_loads,
};
pub use loads::{
    ShellLoads, shell_fluid_loads, shell_loads, shell_loads_with_sampler, step_fluid_body,
    step_fluid_body_with_sampler,
};

/// The most patches a shell has. The scan makes its patches larger until they fit.
pub const MAX_PATCHES: usize = 256;
/// The most triangles a [`ShellSource`] may hold.
pub const MAX_SHELL_TRIANGLES: usize = 65_536;
/// Parts closer than this fraction of the body's diagonal count as touching.
pub const CONTACT_FRACTION: f32 = 5e-4;
/// How many shells a [`ShellCache`] keeps unless told otherwise.
pub const DEFAULT_CACHE_CAPACITY: usize = 256;

/// A closed part may miss closure by this fraction of its area (rounded vertices).
const CLOSURE_TOLERANCE: f64 = 1e-3;
/// Start value of the shell digests (the FNV-1a 64-bit offset basis).
const DIGEST_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// Why a shell could not be built. [`ShellError::code`] gives a stable lowercase identifier.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ShellError {
    /// The source has no triangles.
    #[error("the shape has no triangles")]
    Empty,
    /// A vertex, point, extent or rotation is not finite.
    #[error("the shape has a value that is not finite")]
    NonFinite,
    /// The part or body has no volume or no outer surface.
    #[error("the shape is flat or has no outer surface")]
    Degenerate,
    /// A part's triangles do not close.
    #[error("a part is not a closed surface")]
    OpenSurface,
    /// More triangles than [`MAX_SHELL_TRIANGLES`].
    #[error("the shape has {count} triangles; the most is {max}")]
    TooManyTriangles {
        /// Triangles after the refused part.
        count: usize,
        /// The limit.
        max: usize,
    },
    /// An index is past the end of the positions, or the index count is not a multiple of three.
    #[error("the triangle indices do not fit the positions")]
    BadIndex,
    /// A collider shape without a volume of its own (a height field, plane, segment or triangle).
    #[error("this collider shape encloses no volume")]
    UnsupportedShape,
}

impl ShellError {
    /// A stable identifier for tools and reports.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Empty => "aero_shell_empty",
            Self::NonFinite => "aero_shell_non_finite",
            Self::Degenerate => "aero_shell_degenerate",
            Self::OpenSurface => "aero_shell_open_surface",
            Self::TooManyTriangles { .. } => "aero_shell_too_many_triangles",
            Self::BadIndex => "aero_shell_bad_index",
            Self::UnsupportedShape => "aero_shell_unsupported_shape",
        }
    }
}

/// The outer geometry of a body in its own frame, as closed parts. Parts may touch and overlap.
/// The order they are added in changes nothing.
#[derive(Debug, Clone, Default)]
pub struct ShellSource {
    /// Each starts at its smallest vertex and is counter-clockwise seen from outside its part.
    triangles: Vec<[Vec3; 3]>,
    /// Sum of the triangles' hashes: the same for any order.
    hash: u64,
    /// See [`ShellSource::split_box`].
    splits: Vec<SplitBox>,
}

/// A box whose surface samples form patches of their own.
#[derive(Debug, Clone, Copy)]
struct SplitBox {
    center: Vec3,
    half_extents: Vec3,
    /// Turns a body-space direction into the box's own axes.
    to_box: Quat,
}

impl SplitBox {
    /// Whether a body-space point lies in the box, or within `slack` meters of it.
    fn contains(&self, point: Vec3, slack: f32) -> bool {
        let at = quat_rotate(self.to_box, point - self.center);
        at.abs().cmple(self.half_extents + Vec3::splat(slack)).all()
    }
}

impl ShellSource {
    /// A source with no parts.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a closed triangle part. The winding may be either way round as long as it is the same
    /// all over the part. Triangles without area are skipped. On an error the source is unchanged.
    pub fn add_triangles(&mut self, positions: &[Vec3], indices: &[u32]) -> Result<(), ShellError> {
        let (corners, rest) = indices.as_chunks::<3>();
        if !rest.is_empty() {
            return Err(ShellError::BadIndex);
        }
        let mut part = Vec::with_capacity(corners.len());
        for corner in corners {
            let mut triangle = [Vec3::ZERO; 3];
            for (slot, &index) in triangle.iter_mut().zip(corner) {
                *slot = *positions.get(index as usize).ok_or(ShellError::BadIndex)?;
            }
            part.push(triangle);
        }
        self.add_part(part)
    }

    /// Adds the convex hull of `points`.
    pub fn add_convex(&mut self, points: &[Vec3]) -> Result<(), ShellError> {
        if points.iter().any(|p| !p.is_finite()) {
            return Err(ShellError::NonFinite);
        }
        let hull = convex_hull_of_points(points, 0).ok_or(ShellError::Degenerate)?;
        self.add_triangles(&hull.vertices, hull.triangles.as_flattened())
    }

    /// Adds a box with the given center, half extents and rotation.
    pub fn add_box(&mut self, center: Vec3, half_extents: Vec3, rotation: Quat) -> Result<(), ShellError> {
        /// Outward counter-clockwise triangles; bit 0 of a corner is +x, bit 1 is +y, bit 2 is +z.
        const FACES: [u32; 36] = [
            0, 4, 6, 0, 6, 2, 1, 3, 7, 1, 7, 5, 0, 1, 5, 0, 5, 4, 2, 6, 7, 2, 7, 3, 0, 2, 3, 0, 3, 1, 4, 5,
            7, 4, 7, 6,
        ];
        if !rotation.is_finite() {
            return Err(ShellError::NonFinite);
        }
        let side = |corner: u32, bit: u32| if (corner >> bit) & 1 == 1 { 1.0 } else { -1.0 };
        let corners: [Vec3; 8] = std::array::from_fn(|i| {
            let corner = i as u32;
            let sign = Vec3::new(side(corner, 0), side(corner, 1), side(corner, 2));
            center + quat_rotate(rotation, sign * half_extents)
        });
        self.add_triangles(&corners, &FACES)
    }

    /// Keeps the surface inside this box in patches of its own, so that a part which touches its neighbor
    /// can turn without it. Adds no geometry. Where boxes overlap, the earliest one counts. The order
    /// of these calls is part of [`ShellSource::shape_hash`].
    ///
    /// # Errors
    /// [`ShellError::NonFinite`] or [`ShellError::Degenerate`] for a box that is not one.
    pub fn split_box(&mut self, center: Vec3, half_extents: Vec3, rotation: Quat) -> Result<(), ShellError> {
        if !(center.is_finite() && half_extents.is_finite() && rotation.is_finite()) {
            return Err(ShellError::NonFinite);
        }
        if half_extents.min_element() <= 0.0 || rotation.length_squared() <= 1.0e-6 {
            return Err(ShellError::Degenerate);
        }
        let r = rotation.normalize();
        let to_box = Quat::from_xyzw(-r.x, -r.y, -r.z, r.w);
        let mut digest = DigestWriter::new(DIGEST_BASIS, FloatRule::Canonical);
        feed_vec3(&mut digest, center);
        feed_vec3(&mut digest, half_extents);
        feed_vec3(&mut digest, Vec3::new(to_box.x, to_box.y, to_box.z));
        feed_vec3(&mut digest, Vec3::splat(to_box.w));
        self.splits.push(SplitBox {
            center,
            half_extents,
            to_box,
        });
        // The number of the box goes in too: the earliest box wins, so their order matters.
        let number = self.splits.len() as u64;
        self.hash = self.hash.wrapping_add(mix(digest.finish() ^ mix(number)));
        Ok(())
    }

    /// How many triangles the source holds.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.triangles.len()
    }

    /// A hash of the geometry: equal for the same triangles added in any order. The work is done as
    /// parts are added, so reading it is free.
    #[must_use]
    pub fn shape_hash(&self) -> u64 {
        mix(self.hash ^ self.triangles.len() as u64)
    }

    fn add_part(&mut self, mut part: Vec<[Vec3; 3]>) -> Result<(), ShellError> {
        if part.iter().flatten().any(|p| !p.is_finite()) {
            return Err(ShellError::NonFinite);
        }
        let area_vector = |t: &[Vec3; 3]| {
            let [a, b, c] = t.map(|p| p.as_dvec3());
            (b - a).cross(c - a) * 0.5
        };
        part.retain(|t| area_vector(t).length_squared() > 0.0);
        let Some(origin) = part.first().map(|t| t[0].as_dvec3()) else {
            return Err(ShellError::Degenerate);
        };
        let count = self.triangles.len() + part.len();
        if count > MAX_SHELL_TRIANGLES {
            return Err(ShellError::TooManyTriangles {
                count,
                max: MAX_SHELL_TRIANGLES,
            });
        }
        let (mut total, mut area, mut volume) = (glam::DVec3::ZERO, 0.0, 0.0);
        for triangle in &part {
            let vector = area_vector(triangle);
            total += vector;
            area += vector.length();
            volume += (triangle[0].as_dvec3() - origin).dot(vector) / 3.0;
        }
        if total.length() > CLOSURE_TOLERANCE * area {
            return Err(ShellError::OpenSurface);
        }
        if volume == 0.0 {
            return Err(ShellError::Degenerate);
        }
        self.triangles.reserve(part.len());
        for mut triangle in part {
            if volume < 0.0 {
                triangle.swap(1, 2);
            }
            // `+ 0.0` turns a negative zero into a positive one, so equal vertices have equal bits.
            let mut triangle = triangle.map(|p| p + Vec3::ZERO);
            let smallest = (1..3).fold(0, |best, i| {
                if geometry::vertex_order(triangle[i], triangle[best]).is_lt() {
                    i
                } else {
                    best
                }
            });
            triangle.rotate_left(smallest);
            let mut digest = DigestWriter::new(DIGEST_BASIS, FloatRule::Canonical);
            for vertex in triangle {
                feed_vec3(&mut digest, vertex);
            }
            self.hash = self.hash.wrapping_add(mix(digest.finish()));
            self.triangles.push(triangle);
        }
        Ok(())
    }

    /// The triangles in an order that depends only on their vertices.
    fn sorted_triangles(&self) -> Vec<[Vec3; 3]> {
        let mut sorted = self.triangles.clone();
        sorted.sort_by(|a, b| {
            geometry::vertex_order(a[0], b[0])
                .then_with(|| geometry::vertex_order(a[1], b[1]))
                .then_with(|| geometry::vertex_order(a[2], b[2]))
        });
        sorted
    }
}

/// Spreads every input bit over the whole word (the public-domain SplitMix64 finalizer), so sums
/// of hashes do not cancel in patterns.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// One piece of a body's outer surface, in the body's frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AeroPatch {
    /// Area-weighted center, meters.
    pub center: Vec3,
    /// Unit normal pointing out of the body.
    pub normal: Vec3,
    /// Surface area, m².
    pub area: f32,
    /// Distance from the patch straight through the body to the opposite outer surface, meters.
    /// Sealed cavities on the way count as solid.
    pub thickness: f32,
    /// How whole the patch is: 1 is undamaged. Set it with [`AeroShell::set_condition`].
    pub condition: f32,
    /// Index of the thin section the patch belongs to; `None` for a bluff patch.
    pub section: Option<u16>,
    /// Unit normal of the surface halfway between this patch and the opposite one.
    plane_normal: Vec3,
    /// Share of this patch's load taken from its thin section (0 = bluff pressure, 1 = thin wing).
    thin_weight: f32,
    /// Sample-summed vector area `sum(A_k * n_k)`, body space, m².
    vector_area: Vec3,
    /// Area-weighted second central moment of the patch surface about `center`: xx, yy, zz, xy, xz, yz, m².
    spread: [f32; 6],
    /// Curvature normal moment `H = sum(A_k * n_k * (x_k - center)^T)` stored as columns `[x, y, z]`, m³.
    normal_moment: [Vec3; 3],
}

impl AeroPatch {
    /// Sample-summed vector area `sum(A_k * n_k)`, body space, m².
    #[must_use]
    pub(in crate::aero) fn vector_area_body(&self) -> Vec3 {
        self.vector_area
    }

    /// Second central moment tensor of the patch surface about `center`, body space, m².
    #[must_use]
    pub(in crate::aero) fn spread_tensor(&self) -> SymMat3 {
        SymMat3(self.spread)
    }

    /// Evaluates `H * u = sum(A_k * n_k * ((x_k - center) · u))`, body space, m³.
    #[must_use]
    pub(in crate::aero) fn normal_moment_mul(&self, u: Vec3) -> Vec3 {
        self.normal_moment[0] * u.x + self.normal_moment[1] * u.y + self.normal_moment[2] * u.z
    }
}

/// A thin part of the outer shape (a wing, a fin, a plate) that carries lift as one surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AeroSection {
    /// Center of the mid surface, body frame, meters.
    pub center: Vec3,
    /// Unit normal of the mid surface. Its sign carries no meaning.
    pub normal: Vec3,
    /// Planform area, m² (one side).
    pub area: f32,
    /// Lengths of the rectangle with the same spread, longest first, meters.
    pub extents: [f32; 2],
    /// Mean thickness, meters.
    pub thickness: f32,
    /// Second moment of the mid surface about its center over its area: xx, yy, zz, xy, xz, yz, m².
    spread: [f32; 6],
}

impl AeroSection {
    /// The squared length of the rectangle with this section's spread along `axis`, times the
    /// squared length of `axis`.
    fn extent_squared(&self, axis: Vec3) -> f32 {
        let [xx, yy, zz, xy, xz, yz] = self.spread;
        let diagonal = xx * axis.x * axis.x + yy * axis.y * axis.y + zz * axis.z * axis.z;
        let mixed = xy * axis.x * axis.y + xz * axis.x * axis.z + yz * axis.y * axis.z;
        (12.0 * (diagonal + 2.0 * mixed)).max(0.0)
    }

    /// Corners of the rectangle with this section's spread on its mid surface, in order around it, body
    /// frame, meters. For drawing.
    #[must_use]
    pub fn corners(&self) -> [Vec3; 4] {
        let (u, v) = self.normal.any_orthonormal_pair();
        let [xx, yy, zz, xy, xz, yz] = self.spread;
        let spread = |a: Vec3, b: Vec3| {
            a.x * (xx * b.x + xy * b.y + xz * b.z)
                + a.y * (xy * b.x + yy * b.y + yz * b.z)
                + a.z * (xz * b.x + yz * b.y + zz * b.z)
        };
        // The direction of the longest spread in the plane.
        let angle = 0.5 * det_math::atan2(2.0 * spread(u, v), spread(u, u) - spread(v, v));
        let (sin, cos) = det_math::sin_cos(angle);
        let long = (u * cos + v * sin) * (0.5 * self.extents[0]);
        let short = (v * cos - u * sin) * (0.5 * self.extents[1]);
        [
            self.center - long - short,
            self.center + long - short,
            self.center + long + short,
            self.center - long + short,
        ]
    }

    /// Aspect ratio for a flow along `flow` (body frame): span across the flow squared over area.
    /// `None` when the flow has no direction in the section's plane.
    #[must_use]
    pub fn aspect_ratio(&self, flow: Vec3) -> Option<f32> {
        let across = self.normal.cross(flow);
        let length_squared = across.length_squared();
        (length_squared > 0.0 && length_squared.is_finite())
            .then(|| self.extent_squared(across) / (length_squared * self.area))
    }
}

/// The outer surface of a body as aerodynamic patches and thin sections, in the body's frame.
#[derive(Debug, Clone, PartialEq)]
pub struct AeroShell {
    patches: Vec<AeroPatch>,
    sections: Vec<AeroSection>,
    shape_hash: u64,
}

impl AeroShell {
    /// Scans a body's geometry. This is the slow part (milliseconds): keep the result, or use a
    /// [`ShellCache`], and scan again only when the shape changes.
    pub fn scan(source: &ShellSource) -> Result<Self, ShellError> {
        let _span = tracing::info_span!("aero_shell_scan", triangles = source.triangle_count()).entered();
        if source.triangles.is_empty() {
            return Err(ShellError::Empty);
        }
        let (patches, sections) = scan::scan(&source.sorted_triangles(), &source.splits)?;
        Ok(Self {
            patches,
            sections,
            shape_hash: source.shape_hash(),
        })
    }

    /// The patches, at most [`MAX_PATCHES`].
    #[must_use]
    pub fn patches(&self) -> &[AeroPatch] {
        &self.patches
    }

    /// The thin sections.
    #[must_use]
    pub fn sections(&self) -> &[AeroSection] {
        &self.sections
    }

    /// The outer area, m².
    #[must_use]
    pub fn area(&self) -> f32 {
        self.patches.iter().map(|p| p.area).sum()
    }

    /// The [`ShellSource::shape_hash`] this shell was scanned from. A change of condition leaves it
    /// as it is.
    #[must_use]
    pub fn shape_hash(&self) -> u64 {
        self.shape_hash
    }

    /// Sets one patch's condition, limited to 0..=1. Never scans. Returns whether the patch exists
    /// and the value is a number.
    pub fn set_condition(&mut self, patch: usize, condition: f32) -> bool {
        match self.patches.get_mut(patch) {
            Some(patch) if !condition.is_nan() => {
                patch.condition = condition.clamp(0.0, 1.0);
                true
            }
            _ => false,
        }
    }

    /// Puts the listed patches at `rest`'s place turned by `rotation` about `origin`. `rest` is the
    /// shell this one was cloned from. Sections stay as scanned. Never scans and allocates nothing.
    pub(in crate::aero) fn turn_patches(
        &mut self,
        rest: &Self,
        indices: &[u16],
        origin: Vec3,
        rotation: Quat,
    ) {
        let inv = Quat::from_xyzw(-rotation.x, -rotation.y, -rotation.z, rotation.w);
        for &index in indices {
            let index = usize::from(index);
            if let (Some(patch), Some(from)) = (self.patches.get_mut(index), rest.patches.get(index)) {
                patch.center = origin + quat_rotate(rotation, from.center - origin);
                patch.normal = quat_rotate(rotation, from.normal);
                patch.plane_normal = quat_rotate(rotation, from.plane_normal);
                patch.vector_area = quat_rotate(rotation, from.vector_area);
                patch.spread = SymMat3(from.spread).rotate(rotation).0;
                patch.normal_moment = [Vec3::X, Vec3::Y, Vec3::Z]
                    .map(|axis| quat_rotate(rotation, from.normal_moment_mul(quat_rotate(inv, axis))));
            }
        }
    }

    /// A digest of every patch and section, for determinism checks.
    #[must_use]
    pub fn digest(&self) -> u64 {
        let mut digest = DigestWriter::new(DIGEST_BASIS, FloatRule::Canonical);
        digest.u64(self.shape_hash);
        digest.u64(self.patches.len() as u64);
        for patch in &self.patches {
            feed_vec3(&mut digest, patch.center);
            feed_vec3(&mut digest, patch.normal);
            digest.f32(patch.area);
            digest.f32(patch.thickness);
            digest.f32(patch.condition);
            digest.u32(patch.section.map_or(u32::MAX, u32::from));
            feed_vec3(&mut digest, patch.plane_normal);
            digest.f32(patch.thin_weight);
            feed_vec3(&mut digest, patch.vector_area);
            for value in patch.spread {
                digest.f32(value);
            }
            for col in patch.normal_moment {
                feed_vec3(&mut digest, col);
            }
        }
        digest.u64(self.sections.len() as u64);
        for section in &self.sections {
            feed_vec3(&mut digest, section.center);
            feed_vec3(&mut digest, section.normal);
            for value in [section.area, section.thickness]
                .into_iter()
                .chain(section.extents)
                .chain(section.spread)
            {
                digest.f32(value);
            }
        }
        digest.finish()
    }
}

/// Feeds the three components of `v`.
fn feed_vec3(digest: &mut DigestWriter, v: Vec3) {
    for value in v.to_array() {
        digest.f32(value);
    }
}

#[derive(Debug)]
struct CacheEntry {
    shell: Arc<AeroShell>,
    last_used: u64,
}

/// Scanned shells by shape, so bodies of one shape share a scan. When full, the shell unused for
/// the longest time goes first. A body that takes damage clones its shell and changes the
/// condition of the clone. As a resource it serves every aircraft and shell body of a world.
#[derive(Debug, Resource)]
pub struct ShellCache {
    entries: BTreeMap<(u64, usize), CacheEntry>,
    capacity: usize,
    clock: u64,
    scans: u64,
}

impl Default for ShellCache {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_CACHE_CAPACITY)
    }
}

impl ShellCache {
    /// A cache that keeps up to `capacity` shells (at least one).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            capacity: capacity.max(1),
            clock: 0,
            scans: 0,
        }
    }

    /// The shell of `source`: the kept one when this shape was scanned before, otherwise a new scan.
    pub fn get_or_scan(&mut self, source: &ShellSource) -> Result<Arc<AeroShell>, ShellError> {
        self.clock += 1;
        let key = (source.shape_hash(), source.triangle_count());
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = self.clock;
            return Ok(Arc::clone(&entry.shell));
        }
        self.scans += 1;
        let shell = Arc::new(AeroShell::scan(source)?);
        if self.entries.len() >= self.capacity {
            let oldest = self.entries.iter().min_by_key(|(_, entry)| entry.last_used);
            if let Some(oldest) = oldest.map(|(key, _)| *key) {
                self.entries.remove(&oldest);
            }
        }
        let entry = CacheEntry {
            shell: Arc::clone(&shell),
            last_used: self.clock,
        };
        self.entries.insert(key, entry);
        Ok(shell)
    }

    /// How many scans this cache has run.
    #[must_use]
    pub fn scans(&self) -> u64 {
        self.scans
    }

    /// How many shells it holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether it holds no shells.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drops every shell. The scan count stays.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}
