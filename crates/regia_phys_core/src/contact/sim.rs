// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3): src/contact.c, src/contact.h, the per-contact body
// of the collide task in src/physics_world.c (contact recycling and touch state), the default
// friction and restitution mixing of src/physics_world.c, and b3ManifoldPoint / b3Manifold of
// include/box3d/types.h. SPDX-FileCopyrightText: 2026 Erin Catto. SPDX-License-Identifier: MIT
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// ADR-14217. Mark: adapt. Ported: b3ResizeContactManifolds, b3UpdateRecycledManifolds,
// b3PrepareRecycledContact, b3ComputeConvexManifold, b3UpdateConvexContact, the convex path of
// b3UpdateContact, the recycling test and touch-state update of the collide task, and the
// default friction (`sqrt(a * b)`) and restitution (`max`) mixing. Named issues: a contact holds
// one inline manifold (convex pairs never have more) instead of an allocated array; the world,
// solver-set, graph-color and island fields stay with their owners, so `ContactSim` keeps only what
// the narrowphase reads and writes; the shape-type register table is a table of pair functions indexed by
// shape kind, with a static half-space as a fourth kind; compound, mesh and height-field contacts and the pre-solve callback are not
// ported (the brief schedules them after the convex pairs); the friction and restitution
// callbacks are the defaults, not user hooks; the union contact cache holds both caches (only the
// one the pair type uses changes). None of these moves a bit of a convex manifold.

//! Persistent contacts between two convex shapes: manifold update, warm-start impulse matching by
//! feature id, contact recycling and touch begin and end.
//!
//! A [`ContactSim`] is kept between steps and implements [`crate::StateHash`] and
//! [`crate::Snapshot`]. [`ContactSim::collide`] is the per-step entry point; it runs the same scalar
//! code in [`crate::Mode::Strict`] and [`crate::Mode::Fast`].

use core::cell::RefCell;

use crate::body::Material;
use crate::geom::shape::{Shape, ShapeKind};
use crate::hash::{Mix, StateHash};
use crate::narrow::distance::SimplexCache;
use crate::narrow::manifold::{LocalManifold, SatCache, make_feature_id};
use crate::narrow::mesh_contact::{MeshContactCache, MeshMaterialMix, compute_mesh_manifolds_direct};
use crate::narrow::vec_math::{
    Aabb, CONTACT_RECYCLE_ANGULAR_DISTANCE, CONTACT_RECYCLE_DISTANCE, MAX_MANIFOLD_POINTS, MAX_MANIFOLDS,
    Matrix3, Quaternion, SPECULATIVE_DISTANCE, Transform, Vec3, abs_v, conjugate, distance_squared, dot,
    dot_quat, inv_mul_quat, inv_mul_transforms, length_squared, make_matrix_from_quat, max_f, max_v, min_f,
    mul_mv, mul_quat, mul_transforms, rotate_vector, sqrt_f,
};
use crate::narrow::{convex, half_space, planar};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Contact flag: the solid shapes touch (`b3_simTouchingFlag`).
pub const SIM_TOUCHING: u32 = 0x0001_0000;
/// Contact flag: the fat bounds no longer overlap; the owner destroys the contact
/// (`b3_simDisjoint`).
pub const SIM_DISJOINT: u32 = 0x0002_0000;
/// Contact flag: began touching this step (`b3_simStartedTouching`).
pub const SIM_STARTED_TOUCHING: u32 = 0x0004_0000;
/// Contact flag: stopped touching this step (`b3_simStoppedTouching`).
pub const SIM_STOPPED_TOUCHING: u32 = 0x0008_0000;
/// Contact flag: report a hit event (`b3_simEnableHitEvent`).
pub const SIM_ENABLE_HIT_EVENT: u32 = 0x0010_0000;
/// Contact flag: the cached relative pose is valid for recycling (`b3_relativeTransformValid`).
pub const RELATIVE_TRANSFORM_VALID: u32 = 0x0080_0000;
/// Contact flag: speculative points are enabled (`b3_enableSpeculativePoints`).
pub const ENABLE_SPECULATIVE_POINTS: u32 = 0x0100_0000;
/// Contact flag: recycled with the separation update deferred to the solver prepare stage
/// (`b3_simRecycled`).
pub const SIM_RECYCLED: u32 = 0x0200_0000;
/// Contact flag: recycled last step (`b3_simRecycleHint`).
pub const SIM_RECYCLE_HINT: u32 = 0x0400_0000;
/// Contact flag: this contact may be recycled (`b3_contactRecycleFlag`).
pub const CONTACT_RECYCLE: u32 = 0x0000_0010;

/// True when the pair must be swapped so shape A has the higher [`ShapeKind`] (Box3D's
/// non-primary register entries). Contacts store shapes in the swapped order.
pub fn needs_flip(a: &Shape, b: &Shape) -> bool {
    a.kind() < b.kind()
}

/// A pair manifold function in table form: shape A, shape B (A's kind at least B's), B in A's frame.
type CollideFn = fn(&mut LocalManifold, &Shape, &Shape, Transform, &mut ContactCache);

/// Dispatch entry in [`COLLIDE_TABLE`].
#[derive(Clone, Copy)]
enum PairEntry {
    /// Single-manifold convex or half-space pair.
    Convex(CollideFn),
    /// Multi-manifold triangle-source pair (mesh or height field against sphere, capsule, or hull).
    TriangleSource,
}

/// The pair dispatch table (Box3D's `s_registers`), indexed `[kind of A][kind of B]` with A's kind
/// at least B's. `None` marks a pair with no manifold (e.g. two static shapes) or the swapped order.
static COLLIDE_TABLE: [[Option<PairEntry>; ShapeKind::COUNT]; ShapeKind::COUNT] = {
    let mut t: [[Option<PairEntry>; ShapeKind::COUNT]; ShapeKind::COUNT] =
        [[None; ShapeKind::COUNT]; ShapeKind::COUNT];
    t[ShapeKind::Sphere as usize][ShapeKind::Sphere as usize] =
        Some(PairEntry::Convex(collide_sphere_sphere));
    t[ShapeKind::Capsule as usize][ShapeKind::Sphere as usize] =
        Some(PairEntry::Convex(collide_capsule_sphere));
    t[ShapeKind::Capsule as usize][ShapeKind::Capsule as usize] =
        Some(PairEntry::Convex(collide_capsule_capsule));
    t[ShapeKind::Hull as usize][ShapeKind::Sphere as usize] = Some(PairEntry::Convex(collide_hull_sphere));
    t[ShapeKind::Hull as usize][ShapeKind::Capsule as usize] = Some(PairEntry::Convex(collide_hull_capsule));
    t[ShapeKind::Hull as usize][ShapeKind::Hull as usize] = Some(PairEntry::Convex(collide_hull_hull));
    t[ShapeKind::HalfSpace as usize][ShapeKind::Sphere as usize] =
        Some(PairEntry::Convex(collide_half_space_sphere));
    t[ShapeKind::HalfSpace as usize][ShapeKind::Capsule as usize] =
        Some(PairEntry::Convex(collide_half_space_capsule));
    t[ShapeKind::HalfSpace as usize][ShapeKind::Hull as usize] =
        Some(PairEntry::Convex(collide_half_space_hull));
    t[ShapeKind::Mesh as usize][ShapeKind::Sphere as usize] = Some(PairEntry::TriangleSource);
    t[ShapeKind::Mesh as usize][ShapeKind::Capsule as usize] = Some(PairEntry::TriangleSource);
    t[ShapeKind::Mesh as usize][ShapeKind::Hull as usize] = Some(PairEntry::TriangleSource);
    t[ShapeKind::HeightField as usize][ShapeKind::Sphere as usize] = Some(PairEntry::TriangleSource);
    t[ShapeKind::HeightField as usize][ShapeKind::Capsule as usize] = Some(PairEntry::TriangleSource);
    t[ShapeKind::HeightField as usize][ShapeKind::Hull as usize] = Some(PairEntry::TriangleSource);
    t
};

/// Planar (2D XY) pair dispatch table for worlds with [`crate::WorldDef::planar`] enabled
/// (ADR-15433, Design 2). Every convex and half-space pair emits at most 2 points with exact
/// `normal.z == 0.0` and `point.z == 0.0`.
static PLANAR_COLLIDE_TABLE: [[Option<PairEntry>; ShapeKind::COUNT]; ShapeKind::COUNT] = {
    let mut t: [[Option<PairEntry>; ShapeKind::COUNT]; ShapeKind::COUNT] =
        [[None; ShapeKind::COUNT]; ShapeKind::COUNT];
    t[ShapeKind::Sphere as usize][ShapeKind::Sphere as usize] =
        Some(PairEntry::Convex(collide_planar_sphere_sphere));
    t[ShapeKind::Capsule as usize][ShapeKind::Sphere as usize] =
        Some(PairEntry::Convex(collide_planar_capsule_sphere));
    t[ShapeKind::Capsule as usize][ShapeKind::Capsule as usize] =
        Some(PairEntry::Convex(collide_planar_capsule_capsule));
    t[ShapeKind::Hull as usize][ShapeKind::Sphere as usize] =
        Some(PairEntry::Convex(collide_planar_hull_sphere));
    t[ShapeKind::Hull as usize][ShapeKind::Capsule as usize] =
        Some(PairEntry::Convex(collide_planar_hull_capsule));
    t[ShapeKind::Hull as usize][ShapeKind::Hull as usize] = Some(PairEntry::Convex(collide_planar_hull_hull));
    t[ShapeKind::HalfSpace as usize][ShapeKind::Sphere as usize] =
        Some(PairEntry::Convex(collide_planar_half_space_sphere));
    t[ShapeKind::HalfSpace as usize][ShapeKind::Capsule as usize] =
        Some(PairEntry::Convex(collide_planar_half_space_capsule));
    t[ShapeKind::HalfSpace as usize][ShapeKind::Hull as usize] =
        Some(PairEntry::Convex(collide_planar_half_space_hull));
    t[ShapeKind::Mesh as usize][ShapeKind::Sphere as usize] = Some(PairEntry::TriangleSource);
    t[ShapeKind::Mesh as usize][ShapeKind::Capsule as usize] = Some(PairEntry::TriangleSource);
    t[ShapeKind::Mesh as usize][ShapeKind::Hull as usize] = Some(PairEntry::TriangleSource);
    t
};

fn collide_planar_sphere_sphere(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::Sphere(a), Shape::Sphere(b)) = (a, b) {
        planar::collide_planar_circles(m, a, b, xf);
    }
}

fn collide_planar_capsule_sphere(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::Capsule(a), Shape::Sphere(b)) = (a, b) {
        planar::collide_planar_capsule_and_circle(m, a, b, xf);
    }
}

fn collide_planar_capsule_capsule(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::Capsule(a), Shape::Capsule(b)) = (a, b) {
        planar::collide_planar_capsules(m, a, b, xf);
    }
}

fn collide_planar_hull_sphere(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::Hull(a), Shape::Sphere(b)) = (a, b) {
        planar::collide_planar_polygon_and_circle(m, a, b, xf);
    }
}

fn collide_planar_hull_capsule(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::Hull(a), Shape::Capsule(b)) = (a, b) {
        planar::collide_planar_polygon_and_capsule(m, a, b, xf);
    }
}

fn collide_planar_hull_hull(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::Hull(a), Shape::Hull(b)) = (a, b) {
        planar::collide_planar_polygons(m, a, b, xf);
    }
}

fn collide_planar_half_space_sphere(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::HalfSpace(a), Shape::Sphere(b)) = (a, b) {
        planar::collide_planar_half_space_and_circle(m, a, b, xf);
    }
}

fn collide_planar_half_space_capsule(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::HalfSpace(a), Shape::Capsule(b)) = (a, b) {
        planar::collide_planar_half_space_and_capsule(m, a, b, xf);
    }
}

fn collide_planar_half_space_hull(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::HalfSpace(a), Shape::Hull(b)) = (a, b) {
        planar::collide_planar_half_space_and_polygon(m, a, b, xf);
    }
}

/// Returns true when the pair table has a narrowphase function for `(kind_a, kind_b)` in either
/// order.
pub fn has_pair_function(kind_a: ShapeKind, kind_b: ShapeKind) -> bool {
    let (hi, lo) = if kind_a >= kind_b {
        (kind_a, kind_b)
    } else {
        (kind_b, kind_a)
    };
    COLLIDE_TABLE[hi.index()][lo.index()].is_some()
}

fn collide_sphere_sphere(m: &mut LocalManifold, a: &Shape, b: &Shape, xf: Transform, _: &mut ContactCache) {
    if let (Shape::Sphere(a), Shape::Sphere(b)) = (a, b) {
        convex::collide_spheres(m, a, b, xf);
    }
}

fn collide_capsule_sphere(m: &mut LocalManifold, a: &Shape, b: &Shape, xf: Transform, _: &mut ContactCache) {
    if let (Shape::Capsule(a), Shape::Sphere(b)) = (a, b) {
        convex::collide_capsule_and_sphere(m, a, b, xf);
    }
}

fn collide_capsule_capsule(m: &mut LocalManifold, a: &Shape, b: &Shape, xf: Transform, _: &mut ContactCache) {
    if let (Shape::Capsule(a), Shape::Capsule(b)) = (a, b) {
        convex::collide_capsules(m, a, b, xf);
    }
}

fn collide_hull_sphere(m: &mut LocalManifold, a: &Shape, b: &Shape, xf: Transform, cache: &mut ContactCache) {
    if let (Shape::Hull(a), Shape::Sphere(b)) = (a, b) {
        convex::collide_hull_and_sphere(m, a, b, xf, &mut cache.simplex);
    }
}

fn collide_hull_capsule(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    cache: &mut ContactCache,
) {
    if let (Shape::Hull(a), Shape::Capsule(b)) = (a, b) {
        convex::collide_hull_and_capsule(m, a, b, xf, &mut cache.simplex);
    }
}

fn collide_hull_hull(m: &mut LocalManifold, a: &Shape, b: &Shape, xf: Transform, cache: &mut ContactCache) {
    if let (Shape::Hull(a), Shape::Hull(b)) = (a, b) {
        convex::collide_hulls(m, a, b, xf, &mut cache.sat);
    }
}

fn collide_half_space_sphere(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::HalfSpace(a), Shape::Sphere(b)) = (a, b) {
        half_space::collide_half_space_and_sphere(m, a, b, xf);
    }
}

fn collide_half_space_capsule(
    m: &mut LocalManifold,
    a: &Shape,
    b: &Shape,
    xf: Transform,
    _: &mut ContactCache,
) {
    if let (Shape::HalfSpace(a), Shape::Capsule(b)) = (a, b) {
        half_space::collide_half_space_and_capsule(m, a, b, xf);
    }
}

fn collide_half_space_hull(m: &mut LocalManifold, a: &Shape, b: &Shape, xf: Transform, _: &mut ContactCache) {
    if let (Shape::HalfSpace(a), Shape::Hull(b)) = (a, b) {
        half_space::collide_half_space_and_hull(m, a, b, xf);
    }
}

/// A shape as one side of a contact sees it.
#[derive(Clone, Copy, Debug)]
pub struct ContactShape<'a> {
    /// Geometry in the body frame.
    pub shape: &'a Shape,
    /// Material.
    pub material: Material,
    /// Whether the shape asks for hit events.
    pub enable_hit_events: bool,
}

/// The body pose a contact reads (`b3BodySim`, the fields the narrowphase reads).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactBody {
    /// Body origin transform.
    pub transform: Transform,
    /// Center of mass, world.
    pub center: Vec3,
    /// Center of mass, body frame.
    pub local_center: Vec3,
    /// Largest extent of the body's shapes from its center of mass, for recycling.
    pub max_extent: Vec3,
    /// Static bodies count as zero extent for recycling.
    pub is_static: bool,
    /// A fast body never recycles.
    pub is_fast: bool,
}

/// A contact point with its solver state (`b3ManifoldPoint`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ManifoldPoint {
    /// Point relative to body A's center of mass, world orientation.
    pub anchor_a: Vec3,
    /// Point relative to body B's center of mass, world orientation.
    pub anchor_b: Vec3,
    /// Separation; negative when penetrating.
    pub separation: f32,
    /// Normal impulse of the final sub-step (the warm start carried by feature id).
    pub normal_impulse: f32,
    /// Estimated normal impulse balancing sustained loads at this feature, in N·s.
    pub support_impulse: f32,
    /// Normal impulse summed over the step.
    pub total_normal_impulse: f32,
    /// Relative normal velocity before the solve.
    pub normal_velocity: f32,
    /// Separation cached for recycling.
    pub base_separation: f32,
    /// Feature id (see [`make_feature_id`]).
    pub feature_id: u32,
    /// Triangle index for mesh contacts, -1 otherwise.
    pub triangle_index: i32,
    /// Whether the point matched a point of the previous step.
    pub persisted: bool,
    /// Triangle feature byte.
    pub triangle_feature: u8,
    /// Mesh contact flags.
    pub mesh_flags: u8,
}

/// The contact points between two shapes, world orientation (`b3Manifold`).
///
/// `point_count` sits first so contact classification reads it in the contact's leading cache line.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Manifold {
    /// Number of valid points, 0 to 4.
    pub point_count: usize,
    /// Unit normal from A to B, world.
    pub normal: Vec3,
    /// Central twist friction impulse.
    pub twist_impulse: f32,
    /// Central friction impulse.
    pub friction_impulse: Vec3,
    /// Rolling resistance impulse.
    pub rolling_impulse: Vec3,
    /// Points; the first `point_count` are valid.
    pub points: [ManifoldPoint; MAX_MANIFOLD_POINTS],
}

impl Manifold {
    /// The valid points.
    pub fn points(&self) -> &[ManifoldPoint] {
        &self.points[..self.point_count]
    }
}

/// The pair cache (`b3ContactCache`): GJK for sphere and capsule against a hull, SAT for two
/// hulls.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ContactCache {
    /// GJK warm start.
    pub simplex: SimplexCache,
    /// Separating-axis cache.
    pub sat: SatCache,
}

/// Tuning the per-step collide reads (`b3World` fields).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CollideSettings {
    /// Recycle distance; zero disables recycling.
    pub recycle_distance: f32,
    /// Leave the recycled separation update to the solver prepare stage
    /// ([`ContactSim::prepare_recycled`]); set when the solver runs this step.
    pub defer_recycled_update: bool,
}

impl Default for CollideSettings {
    fn default() -> Self {
        Self {
            recycle_distance: CONTACT_RECYCLE_DISTANCE,
            defer_recycled_update: false,
        }
    }
}

/// Heap-allocated overflow manifolds for multi-manifold contacts (`manifold_count > 1`).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct MultiManifolds(pub(crate) Vec<Manifold>);

/// Most boxes of each kind a thread keeps for reuse. It bounds the memory held after a burst of
/// ended contacts.
const SPARE_LIMIT: usize = 256;

/// Boxed storage of ended triangle-source contacts, emptied and kept for the next contact that
/// needs it. Only capacity carries over, so what a box held before never reaches a result.
#[expect(
    clippy::vec_box,
    reason = "contacts hold these as boxes; keeping the boxes reuses their allocations too"
)]
struct SpareStorage {
    mesh_caches: Vec<Box<MeshContactCache>>,
    lists: Vec<Box<MultiManifolds>>,
}

thread_local! {
    /// A body that hops off a height field ends its contact and starts a new one on landing. The
    /// new contact takes the old one's boxes from here instead of allocating them again. Contacts
    /// end on the stepping thread, so a serial step finds them on the thread that collides.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static SPARE_STORAGE: RefCell<SpareStorage> = const {
        RefCell::new(SpareStorage {
            mesh_caches: Vec::new(),
            lists: Vec::new(),
        })
    };

    /// Reusable local manifold scratch for convex narrowphase so every convex pair does not zero
    /// 2 KiB of stack storage for `LocalManifold::default()`.
    static CONVEX_MANIFOLD: RefCell<LocalManifold> = RefCell::default();
}

/// A reset triangle cache from this thread's spare storage, or a new one.
fn take_spare_mesh_cache() -> Box<MeshContactCache> {
    SPARE_STORAGE
        .try_with(|spare| spare.borrow_mut().mesh_caches.pop())
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// An empty manifold list from this thread's spare storage, if one is kept.
fn take_spare_list() -> Option<Box<MultiManifolds>> {
    SPARE_STORAGE
        .try_with(|spare| spare.borrow_mut().lists.pop())
        .ok()
        .flatten()
}

/// Empties `list` and keeps it on this thread while there is room; otherwise it is dropped.
fn keep_spare_list(mut list: Box<MultiManifolds>) {
    list.0.clear();
    let _ = SPARE_STORAGE.try_with(|spare| {
        let mut spare = spare.borrow_mut();
        if spare.lists.len() < SPARE_LIMIT {
            spare.lists.push(list);
        }
    });
}

/// Resets `cache` and keeps it on this thread while there is room; otherwise it is dropped.
fn keep_spare_mesh_cache(mut cache: Box<MeshContactCache>) {
    cache.reset_keeping_capacity();
    let _ = SPARE_STORAGE.try_with(|spare| {
        let mut spare = spare.borrow_mut();
        if spare.mesh_caches.len() < SPARE_LIMIT {
            spare.mesh_caches.push(cache);
        }
    });
}

/// The persistent interaction between two shapes (`b3Contact`, the narrowphase part).
///
/// Ordered hot-first for `prepare_layout`, `prepare_group`, and `store_group`; cold triangle-source
/// caches (`multi_manifolds` and `mesh_cache`) are boxed so convex contacts carry only 16 bytes for
/// them instead of 112 bytes inline.
#[repr(C)]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContactSim {
    /// Flag bits (`SIM_*`, `CONTACT_*`).
    pub flags: u32,
    /// Mixed friction.
    pub friction: f32,
    /// Number of valid manifolds (`0..=MAX_MANIFOLDS`).
    pub manifold_count: usize,
    /// Mixed restitution.
    pub restitution: f32,
    /// Mixed rolling resistance.
    pub rolling_resistance: f32,
    /// Inline manifold used when `manifold_count <= 1` (zero heap allocation for convex contacts).
    pub manifold: Manifold,
    /// Relative tangent velocity, world.
    pub tangent_velocity: Vec3,
    /// Body A rotation when the relative pose was cached.
    pub cached_rotation_a: Quaternion,
    /// Body B rotation when the relative pose was cached.
    pub cached_rotation_b: Quaternion,
    /// B in A when cached.
    pub cached_relative_pose: Transform,
    /// GJK and SAT warm starts for convex pairs.
    pub cache: ContactCache,
    /// Contiguous manifold storage used when `manifold_count > 1` (up to [`MAX_MANIFOLDS`]).
    pub(crate) multi_manifolds: Option<Box<MultiManifolds>>,
    /// Per-triangle query and SAT/GJK cache for mesh and height-field contacts.
    pub mesh_cache: Option<Box<MeshContactCache>>,
}

/// Default friction mixing: the geometric mean (`b3DefaultFrictionCallback`).
pub fn mix_friction(a: f32, b: f32) -> f32 {
    sqrt_f(a * b)
}

/// Default restitution mixing: the larger (`b3DefaultRestitutionCallback`).
pub fn mix_restitution(a: f32, b: f32) -> f32 {
    max_f(a, b)
}

/// `b3ModifiedCross`: the cross product with every minus sign a plus.
#[inline]
fn modified_cross(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(
        a.y * b.z + a.z * b.y,
        a.z * b.x + a.x * b.z,
        a.x * b.y + a.y * b.x,
    )
}

/// Resolved contact shapes and optional precomputed world transforms/bounds passed into
/// [`ContactSim::collide_deferred_shapes`].
pub(crate) struct DeferredShapes<'a, 'b> {
    pub(crate) a: ContactShape<'a>,
    pub(crate) local_xf_a: Option<Transform>,
    pub(crate) world_xf_a: Option<Transform>,
    pub(crate) b: ContactShape<'b>,
    pub(crate) local_xf_b: Option<Transform>,
    pub(crate) world_xf_b: Option<Transform>,
    pub(crate) world_bounds_b: Option<Aabb>,
}

impl ContactSim {
    /// A new, not touching contact. `speculative` and `recycle` set the creation flags: recycling
    /// needs speculative points and both bodies allowing it (`b3CreateContact`).
    pub fn new(speculative: bool, recycle: bool) -> Self {
        let mut flags = 0;
        if speculative {
            flags |= ENABLE_SPECULATIVE_POINTS;
            if recycle {
                flags |= CONTACT_RECYCLE;
            }
        }
        Self {
            flags,
            cached_rotation_a: Quaternion::IDENTITY,
            cached_rotation_b: Quaternion::IDENTITY,
            ..Self::default()
        }
    }

    /// Hands the boxed triangle cache and manifold list of a contact that ends to this thread's
    /// spare storage, leaving both `None`. A contact that starts later on this thread reuses them.
    pub(crate) fn release_storage(&mut self) {
        if let Some(cache) = self.mesh_cache.take() {
            keep_spare_mesh_cache(cache);
        }
        if let Some(list) = self.multi_manifolds.take() {
            keep_spare_list(list);
        }
    }

    /// Whether the shapes touch.
    pub fn touching(&self) -> bool {
        self.flags & SIM_TOUCHING != 0
    }

    /// The active manifolds (`0..=MAX_MANIFOLDS`).
    pub fn manifolds(&self) -> &[Manifold] {
        if self.manifold_count > 1
            && let Some(multi) = self.multi_manifolds.as_deref()
        {
            &multi.0[..self.manifold_count]
        } else {
            core::slice::from_ref(&self.manifold)
                .split_at(self.manifold_count)
                .0
        }
    }

    /// Mutable slice of the active manifolds (`0..=MAX_MANIFOLDS`).
    pub fn manifolds_mut(&mut self) -> &mut [Manifold] {
        if self.manifold_count > 1
            && let Some(multi) = self.multi_manifolds.as_deref_mut()
        {
            &mut multi.0[..self.manifold_count]
        } else {
            core::slice::from_mut(&mut self.manifold)
                .split_at_mut(self.manifold_count)
                .0
        }
    }

    /// Mutable reference to manifold `index` (`0..self.manifold_count`).
    pub fn manifold_mut(&mut self, index: usize) -> &mut Manifold {
        debug_assert!(index < self.manifold_count);
        if self.manifold_count > 1
            && let Some(multi) = self.multi_manifolds.as_deref_mut()
        {
            &mut multi.0[index]
        } else {
            &mut self.manifold
        }
    }

    /// Sets the manifold count and zeroes the manifolds (`b3ResizeContactManifolds`).
    pub fn resize_manifolds(&mut self, count: usize) {
        debug_assert!(count <= MAX_MANIFOLDS);
        self.manifold = Manifold::default();
        if count > 1 {
            let multi = self
                .multi_manifolds
                .get_or_insert_with(|| Box::new(MultiManifolds(Vec::new())));
            multi.0.clear();
            multi.0.resize(count, Manifold::default());
        } else if let Some(multi) = self.multi_manifolds.as_deref_mut() {
            multi.0.clear();
        }
        self.manifold_count = count;
    }

    /// Updates the separations of a recycled contact from the current poses, keeping the anchors
    /// (`b3UpdateRecycledManifolds`).
    pub fn update_recycled_manifolds(&mut self, body_a: &ContactBody, body_b: &ContactBody) {
        let matrix_a = if body_a.transform.q == self.cached_rotation_a {
            Matrix3::IDENTITY
        } else {
            let dq_a = mul_quat(body_a.transform.q, conjugate(self.cached_rotation_a));
            make_matrix_from_quat(dq_a)
        };
        let matrix_b = if body_b.transform.q == self.cached_rotation_b {
            Matrix3::IDENTITY
        } else {
            let dq_b = mul_quat(body_b.transform.q, conjugate(self.cached_rotation_b));
            make_matrix_from_quat(dq_b)
        };

        let dc = body_b.center - body_a.center;

        if self.manifold_count == 1 {
            let manifold = &mut self.manifold;
            let normal = manifold.normal;
            for mp in manifold.points.iter_mut().take(manifold.point_count) {
                let r_a = mul_mv(matrix_a, mp.anchor_a);
                let r_b = mul_mv(matrix_b, mp.anchor_b);
                let dp = dc + (r_b - r_a);
                mp.separation = mp.base_separation + dot(dp, normal);
                mp.normal_velocity = 0.0;
                mp.persisted = true;
            }
            return;
        }
        for manifold in self.manifolds_mut() {
            let normal = manifold.normal;
            for mp in manifold.points.iter_mut().take(manifold.point_count) {
                let r_a = mul_mv(matrix_a, mp.anchor_a);
                let r_b = mul_mv(matrix_b, mp.anchor_b);
                let dp = dc + (r_b - r_a);
                mp.separation = mp.base_separation + dot(dp, normal);
                mp.normal_velocity = 0.0;
                mp.persisted = true;
            }
        }
    }

    /// The solver prepare stage's deferred recycled update (`b3PrepareRecycledContact`).
    pub fn prepare_recycled(&mut self, body_a: &ContactBody, body_b: &ContactBody) {
        if self.flags & SIM_RECYCLED == 0 {
            return;
        }
        self.update_recycled_manifolds(body_a, body_b);
        self.flags &= !SIM_RECYCLED;
    }

    /// Recomputes the manifold in A's frame and carries impulses by feature id
    /// (`b3ComputeConvexManifold`). Returns whether any point exists.
    pub fn compute_convex_manifold(
        &mut self,
        shape_a: &Shape,
        xf_a: Transform,
        shape_b: &Shape,
        xf_b: Transform,
    ) -> bool {
        self.compute_convex_manifold_inner(shape_a, xf_a, shape_b, xf_b, None, false, false)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "ADR-16934: the shape pair, its poses and the three path switches of one private hot call"
    )]
    fn compute_convex_manifold_inner(
        &mut self,
        shape_a: &Shape,
        xf_a: Transform,
        shape_b: &Shape,
        xf_b: Transform,
        precomputed_b_to_a: Option<Transform>,
        use_wide_sat: bool,
        planar: bool,
    ) -> bool {
        CONVEX_MANIFOLD.with_borrow_mut(|geom| {
            geom.normal = Vec3::ZERO;
            geom.triangle_normal = Vec3::ZERO;
            geom.point_count = 0;
            geom.triangle_index = 0;
            geom.feature = 0;
            let transform_b_to_a = precomputed_b_to_a.unwrap_or_else(|| inv_mul_transforms(xf_a, xf_b));

            if planar {
                match PLANAR_COLLIDE_TABLE[shape_a.kind().index()][shape_b.kind().index()] {
                    Some(PairEntry::Convex(collide)) => {
                        collide(geom, shape_a, shape_b, transform_b_to_a, &mut self.cache)
                    }
                    _ => {
                        debug_assert!(
                            false,
                            "planar contact shapes out of order or without a convex manifold"
                        );
                        geom.point_count = 0;
                    }
                }
            } else if use_wide_sat && let (Shape::Hull(a), Shape::Hull(b)) = (shape_a, shape_b) {
                crate::narrow::wide::collide_hulls_wide(geom, a, b, transform_b_to_a, &mut self.cache.sat);
            } else {
                match COLLIDE_TABLE[shape_a.kind().index()][shape_b.kind().index()] {
                    Some(PairEntry::Convex(collide)) => {
                        collide(geom, shape_a, shape_b, transform_b_to_a, &mut self.cache)
                    }
                    // Non-primary order or a pair with no convex manifold.
                    _ => {
                        debug_assert!(false, "contact shapes out of order or without a convex manifold");
                        geom.point_count = 0;
                    }
                }
            }

            if geom.point_count == 0 {
                if self.manifold_count > 0 {
                    self.resize_manifolds(0);
                }
                return false;
            }

            let mut old_points = [ManifoldPoint::default(); MAX_MANIFOLD_POINTS];
            let mut old_count = 0;
            if self.manifold_count == 0 {
                self.resize_manifolds(1);
            } else {
                old_count = self.manifold.point_count;
                old_points[..old_count].copy_from_slice(&self.manifold.points[..old_count]);
            }

            debug_assert!(geom.point_count <= MAX_MANIFOLD_POINTS);
            let manifold = &mut self.manifold;
            manifold.point_count = geom.point_count;

            let matrix_a = make_matrix_from_quat(xf_a.q);
            manifold.normal = mul_mv(matrix_a, geom.normal);
            if planar {
                manifold.normal.z = 0.0;
            }

            let offset_ab = xf_a.p - xf_b.p;
            for (source, target) in geom.points().iter().zip(manifold.points.iter_mut()) {
                // Points are computed in frame A.
                target.anchor_a = mul_mv(matrix_a, source.point);
                target.anchor_b = target.anchor_a + offset_ab;
                if planar {
                    target.anchor_a.z = 0.0;
                    target.anchor_b.z = 0.0;
                }
                target.separation = source.separation;
                target.feature_id = make_feature_id(source.pair);
                target.triangle_index = -1;
                target.triangle_feature = 0;
                target.mesh_flags = 0;
                target.normal_velocity = 0.0;
            }

            // Carry impulses from the old points; each old point is claimed at most once.
            for pt2 in manifold.points.iter_mut().take(geom.point_count) {
                pt2.total_normal_impulse = 0.0;
                pt2.persisted = false;
                for pt1 in old_points.iter_mut().take(old_count) {
                    if pt2.feature_id == pt1.feature_id {
                        pt2.normal_impulse = pt1.normal_impulse;
                        pt2.support_impulse = pt1.support_impulse;
                        pt2.persisted = true;
                        pt1.feature_id = u32::MAX;
                        break;
                    }
                }
                if !pt2.persisted {
                    pt2.normal_impulse = 0.0;
                    pt2.support_impulse = 0.0;
                }
            }
            true
        })
    }

    /// Updates the manifold and the mixed material (`b3UpdateConvexContact`). With `flip`, A and
    /// B were swapped to call the pair function, so the normal is negated and the anchors
    /// swapped back.
    pub fn update_convex_contact(
        &mut self,
        a: ContactShape<'_>,
        xf_a: Transform,
        b: ContactShape<'_>,
        xf_b: Transform,
        flip: bool,
    ) -> bool {
        self.update_convex_contact_inner(a, xf_a, b, xf_b, None, flip, false, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn update_convex_contact_inner(
        &mut self,
        a: ContactShape<'_>,
        xf_a: Transform,
        b: ContactShape<'_>,
        xf_b: Transform,
        precomputed_b_to_a: Option<Transform>,
        flip: bool,
        use_wide_sat: bool,
        planar: bool,
    ) -> bool {
        let touching = self.compute_convex_manifold_inner(
            a.shape,
            xf_a,
            b.shape,
            xf_b,
            precomputed_b_to_a,
            use_wide_sat,
            planar,
        );
        if !touching {
            debug_assert_eq!(self.manifold_count, 0);
            return false;
        }

        if flip {
            // The feature ids are not flipped: they only need to match from step to step.
            let manifold = &mut self.manifold;
            manifold.normal = -manifold.normal;
            if planar {
                manifold.normal.z = 0.0;
            }
            for mp in manifold.points.iter_mut().take(manifold.point_count) {
                core::mem::swap(&mut mp.anchor_a, &mut mp.anchor_b);
            }
        }

        let material_a = a.material;
        let material_b = b.material;
        self.friction = mix_friction(material_a.friction, material_b.friction);
        self.restitution = mix_restitution(material_a.restitution, material_b.restitution);

        if material_a.rolling_resistance > 0.0 || material_b.rolling_resistance > 0.0 {
            let max_radius = max_f(a.shape.rolling_radius(), b.shape.rolling_radius());
            self.rolling_resistance =
                max_f(material_a.rolling_resistance, material_b.rolling_resistance) * max_radius;
        } else {
            self.rolling_resistance = 0.0;
        }

        let tangent_velocity_a = rotate_vector(xf_a.q, material_a.tangent_velocity);
        let tangent_velocity_b = rotate_vector(xf_b.q, material_b.tangent_velocity);
        self.tangent_velocity = tangent_velocity_a - tangent_velocity_b;
        if planar {
            self.tangent_velocity.z = 0.0;
        }

        if a.enable_hit_events || b.enable_hit_events {
            self.flags |= SIM_ENABLE_HIT_EVENT;
        } else {
            self.flags &= !SIM_ENABLE_HIT_EVENT;
        }
        true
    }

    /// Updates the manifolds and the touching flag, with anchors relative to each body's center
    /// of mass (`b3UpdateContact`). The shapes must be in contact order (see [`needs_flip`]).
    pub fn update(
        &mut self,
        a: ContactShape<'_>,
        body_a: &ContactBody,
        b: ContactShape<'_>,
        body_b: &ContactBody,
    ) -> bool {
        self.update_with_local_transforms(a, body_a, None, b, body_b, None)
    }

    /// Updates manifolds for a pair whose shapes may be compound children with local transforms
    /// inside their owning bodies.
    pub fn update_with_local_transforms(
        &mut self,
        a: ContactShape<'_>,
        body_a: &ContactBody,
        local_xf_a: Option<Transform>,
        b: ContactShape<'_>,
        body_b: &ContactBody,
        local_xf_b: Option<Transform>,
    ) -> bool {
        self.update_inner(
            a, body_a, local_xf_a, None, b, body_b, local_xf_b, None, None, None, false, false,
        )
    }

    /// Mesh contact of the planar (2D XY) narrowphase: rebuilds the manifolds in the contact's own list or a spare one.
    fn update_planar_mesh(
        &mut self,
        a: ContactShape<'_>,
        xf_a: Transform,
        b: ContactShape<'_>,
        xf_b: Transform,
        world_bounds_b: Aabb,
    ) -> bool {
        let mut spare = None;
        let mut list = match self.multi_manifolds.as_deref_mut() {
            Some(multi) => core::mem::take(&mut multi.0),
            None => {
                spare = take_spare_list();
                spare
                    .as_deref_mut()
                    .map(|spare| core::mem::take(&mut spare.0))
                    .unwrap_or_default()
            }
        };
        let carried_one = self.manifold_count == 1;
        if self.manifold_count <= 1 {
            list.clear();
            if self.manifold_count == 1 {
                list.push(self.manifold);
            }
        }
        let mut mix = MeshMaterialMix::default();
        let hit = match a.shape {
            Shape::Mesh(m) => planar::compute_planar_mesh_manifolds(
                m,
                a.material,
                xf_a,
                b.shape,
                b.material,
                xf_b,
                world_bounds_b,
                &mut list,
                &mut mix,
            ),
            _ => false,
        };
        if hit {
            self.manifold_count = list.len();
            self.manifold = list[0];
            if list.len() == 1 {
                list.clear();
            }
            self.friction = mix.friction;
            self.restitution = mix.restitution;
            self.rolling_resistance = mix.rolling_resistance;
            self.tangent_velocity = mix.tangent_velocity;
            if a.enable_hit_events || b.enable_hit_events {
                self.flags |= SIM_ENABLE_HIT_EVENT;
            } else {
                self.flags &= !SIM_ENABLE_HIT_EVENT;
            }
        } else if self.manifold_count > 0 {
            self.resize_manifolds(0);
        }
        // The list goes back even when one manifold is enough, so its capacity is kept. A list that never held a
        // manifold is not attached, so the contact's storage is the same whether the list was new or spare.
        match self.multi_manifolds.as_deref_mut() {
            Some(multi) => multi.0 = list,
            None if hit || carried_one => {
                let mut boxed = spare.unwrap_or_default();
                boxed.0 = list;
                self.multi_manifolds = Some(boxed);
            }
            None => {
                if let Some(mut boxed) = spare {
                    boxed.0 = list;
                    keep_spare_list(boxed);
                }
            }
        }
        hit
    }

    #[allow(clippy::too_many_arguments)]
    fn update_inner(
        &mut self,
        a: ContactShape<'_>,
        body_a: &ContactBody,
        local_xf_a: Option<Transform>,
        precomputed_xf_a: Option<Transform>,
        b: ContactShape<'_>,
        body_b: &ContactBody,
        local_xf_b: Option<Transform>,
        precomputed_xf_b: Option<Transform>,
        precomputed_world_bounds_b: Option<Aabb>,
        precomputed_body_rel: Option<Transform>,
        use_wide_sat: bool,
        planar: bool,
    ) -> bool {
        let xf_a = match (precomputed_xf_a, local_xf_a) {
            (Some(xf), _) => xf,
            (None, Some(t)) => mul_transforms(body_a.transform, t),
            (None, None) => body_a.transform,
        };
        let xf_b = match (precomputed_xf_b, local_xf_b) {
            (Some(xf), _) => xf,
            (None, Some(t)) => mul_transforms(body_b.transform, t),
            (None, None) => body_b.transform,
        };
        let precomputed_b_to_a = if local_xf_a.is_none() && local_xf_b.is_none() {
            precomputed_body_rel
        } else {
            None
        };

        let table = if planar {
            &PLANAR_COLLIDE_TABLE
        } else {
            &COLLIDE_TABLE
        };
        let touching = match table[a.shape.kind().index()][b.shape.kind().index()] {
            Some(PairEntry::Convex(_)) => self.update_convex_contact_inner(
                a,
                xf_a,
                b,
                xf_b,
                precomputed_b_to_a,
                false,
                use_wide_sat,
                planar,
            ),
            Some(PairEntry::TriangleSource) if planar => {
                let world_bounds_b = precomputed_world_bounds_b
                    .unwrap_or_else(|| b.shape.compute_aabb(xf_b).inflate(SPECULATIVE_DISTANCE));
                self.update_planar_mesh(a, xf_a, b, xf_b, world_bounds_b)
            }
            Some(PairEntry::TriangleSource) => {
                let world_bounds_b = precomputed_world_bounds_b
                    .unwrap_or_else(|| b.shape.compute_aabb(xf_b).inflate(SPECULATIVE_DISTANCE));
                let is_fast = body_a.is_fast || body_b.is_fast;
                let mesh_cache = self.mesh_cache.get_or_insert_with(take_spare_mesh_cache);
                let mut mix = MeshMaterialMix::default();
                let hit = match a.shape {
                    Shape::Mesh(m) => compute_mesh_manifolds_direct(
                        m,
                        a.material,
                        xf_a,
                        b.shape,
                        b.material,
                        xf_b,
                        world_bounds_b,
                        self.flags,
                        is_fast,
                        mesh_cache,
                        &mut self.manifold,
                        &mut self.manifold_count,
                        &mut self.multi_manifolds,
                        take_spare_list,
                        &mut mix,
                    ),
                    Shape::HeightField(hf) => compute_mesh_manifolds_direct(
                        hf,
                        a.material,
                        xf_a,
                        b.shape,
                        b.material,
                        xf_b,
                        world_bounds_b,
                        self.flags,
                        is_fast,
                        mesh_cache,
                        &mut self.manifold,
                        &mut self.manifold_count,
                        &mut self.multi_manifolds,
                        take_spare_list,
                        &mut mix,
                    ),
                    _ => {
                        debug_assert!(false, "expected triangle source shape A");
                        return false;
                    }
                };
                if hit {
                    self.friction = mix.friction;
                    self.restitution = mix.restitution;
                    self.rolling_resistance = mix.rolling_resistance;
                    self.tangent_velocity = mix.tangent_velocity;
                    if a.enable_hit_events || b.enable_hit_events {
                        self.flags |= SIM_ENABLE_HIT_EVENT;
                    } else {
                        self.flags &= !SIM_ENABLE_HIT_EVENT;
                    }
                }
                hit
            }
            None => {
                if self.manifold_count > 0 {
                    self.resize_manifolds(0);
                }
                false
            }
        };

        if touching {
            let center_a = match local_xf_a {
                Some(t) => rotate_vector(body_a.transform.q, body_a.local_center - t.p),
                None => rotate_vector(xf_a.q, body_a.local_center),
            };
            let center_b = match local_xf_b {
                Some(t) => rotate_vector(body_b.transform.q, body_b.local_center - t.p),
                None => rotate_vector(xf_b.q, body_b.local_center),
            };
            for manifold in self.manifolds_mut() {
                for mp in manifold.points.iter_mut().take(manifold.point_count) {
                    mp.anchor_a -= center_a;
                    mp.anchor_b -= center_b;
                    if planar {
                        mp.anchor_a.z = 0.0;
                        mp.anchor_b.z = 0.0;
                    }
                }
            }
            if self.manifold_count > 1
                && let Some(multi) = self.multi_manifolds.as_deref()
            {
                self.manifold = multi.0[0];
            }
            self.flags |= SIM_TOUCHING;
        } else {
            self.flags &= !SIM_TOUCHING;
        }
        touching
    }

    /// One narrowphase step of this contact (the per-contact body of Box3D's collide task).
    ///
    /// With `bounds_overlap` false the contact is marked [`SIM_DISJOINT`] and not touching; the
    /// owner destroys it. Otherwise, when the relative motion since the cached pose is within the
    /// recycle tolerance the manifold is kept and only its separations move
    /// ([`ContactSim::update_recycled_manifolds`], now or deferred); else the manifold is
    /// recomputed. Sets [`SIM_STARTED_TOUCHING`] or [`SIM_STOPPED_TOUCHING`] on a change and
    /// returns true when the touch state changed (or the contact became disjoint).
    pub fn collide(
        &mut self,
        a: ContactShape<'_>,
        body_a: &ContactBody,
        b: ContactShape<'_>,
        body_b: &ContactBody,
        bounds_overlap: bool,
        settings: &CollideSettings,
    ) -> bool {
        self.collide_with_local_transforms(a, body_a, None, b, body_b, None, bounds_overlap, settings)
    }

    /// Narrowphase step supporting compound child shapes with optional local transforms.
    #[allow(clippy::too_many_arguments)]
    pub fn collide_with_local_transforms(
        &mut self,
        a: ContactShape<'_>,
        body_a: &ContactBody,
        local_xf_a: Option<Transform>,
        b: ContactShape<'_>,
        body_b: &ContactBody,
        local_xf_b: Option<Transform>,
        bounds_overlap: bool,
        settings: &CollideSettings,
    ) -> bool {
        self.collide_inner(
            a,
            body_a,
            local_xf_a,
            b,
            body_b,
            local_xf_b,
            bounds_overlap,
            settings,
            false,
            false,
        )
    }

    /// Like [`ContactSim::collide_with_local_transforms`], dispatching to the planar (2D XY)
    /// narrowphase table and planar static-outline manifold generator (ADR-15433).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collide_with_local_transforms_planar(
        &mut self,
        a: ContactShape<'_>,
        body_a: &ContactBody,
        local_xf_a: Option<Transform>,
        b: ContactShape<'_>,
        body_b: &ContactBody,
        local_xf_b: Option<Transform>,
        bounds_overlap: bool,
        settings: &CollideSettings,
    ) -> bool {
        self.collide_inner(
            a,
            body_a,
            local_xf_a,
            b,
            body_b,
            local_xf_b,
            bounds_overlap,
            settings,
            false,
            true,
        )
    }

    /// Narrowphase step that defers reading `ContactShape` (material, geometry, hit flags) until
    /// bounds overlap and recycling misses, avoiding cold shape cache-line reads on recycled pairs.
    #[inline]
    #[expect(
        clippy::too_many_arguments,
        reason = "ADR-16934: the arguments of `collide` plus the deferred shape closure"
    )]
    pub(crate) fn collide_deferred_shapes<'a, 'b>(
        &mut self,
        body_a: &ContactBody,
        body_b: &ContactBody,
        bounds_overlap: bool,
        settings: &CollideSettings,
        use_wide_sat: bool,
        planar: bool,
        make_shapes: impl FnOnce() -> DeferredShapes<'a, 'b>,
    ) -> bool {
        if !bounds_overlap {
            self.flags |= SIM_DISJOINT;
            self.flags &= !SIM_TOUCHING;
            return true;
        }

        let was_touching = self.flags & SIM_TOUCHING != 0;
        let transform_a = body_a.transform;
        let transform_b = body_b.transform;
        let is_fast = body_a.is_fast || body_b.is_fast;

        let recycle_distance = settings.recycle_distance;
        let recycle_distance_non_touching = min_f(recycle_distance, SPECULATIVE_DISTANCE);
        let recycle_tolerance = if was_touching {
            recycle_distance
        } else {
            recycle_distance_non_touching
        };

        // Compute the relative pose once and reuse it for recycle checking, cache storage, and
        // non-compound convex narrowphase.
        let rel_xf = inv_mul_transforms(transform_a, transform_b);

        if !is_fast
            && recycle_distance > 0.0
            && self.flags & RELATIVE_TRANSFORM_VALID != 0
            && self.flags & CONTACT_RECYCLE != 0
        {
            // cos(relative angle / 2) is the quaternion dot product; squared for the double cover.
            let angle_a = dot_quat(transform_a.q, self.cached_rotation_a);
            let angle_b = dot_quat(transform_b.q, self.cached_rotation_b);
            let angular_distance = min_f(angle_a * angle_a, angle_b * angle_b);

            let xfc = self.cached_relative_pose;
            let max_extent_a = if body_a.is_static {
                Vec3::ZERO
            } else {
                body_a.max_extent
            };
            let max_extent_b = if body_b.is_static {
                Vec3::ZERO
            } else {
                body_b.max_extent
            };
            let max_extent = max_v(max_extent_a, max_extent_b);

            // Conservative advancement: distance + 2 * |modified_cross(|qr.v|, extent)| within
            // the tolerance.
            let dist_squared = distance_squared(rel_xf.p, xfc.p);
            if angular_distance > CONTACT_RECYCLE_ANGULAR_DISTANCE
                && dist_squared < recycle_tolerance * recycle_tolerance
            {
                let distance = sqrt_f(dist_squared);
                let slack = recycle_tolerance - distance;
                let qr = inv_mul_quat(xfc.q, rel_xf.q);
                let arc = modified_cross(abs_v(qr.v), max_extent);
                let arc_sq = 4.0 * length_squared(arc);
                if arc_sq < slack * slack {
                    self.flags |= SIM_RECYCLE_HINT;
                    if self.manifold_count > 0 {
                        if settings.defer_recycled_update {
                            self.flags |= SIM_RECYCLED;
                        } else {
                            self.update_recycled_manifolds(body_a, body_b);
                        }
                    }
                    return false;
                }
            }
        }

        // Cache the pose for recycling.
        self.flags &= !(SIM_RECYCLED | SIM_RECYCLE_HINT);
        self.cached_rotation_a = transform_a.q;
        self.cached_rotation_b = transform_b.q;
        self.cached_relative_pose = rel_xf;
        self.flags |= RELATIVE_TRANSFORM_VALID;

        let DeferredShapes {
            a,
            local_xf_a,
            world_xf_a: precomputed_xf_a,
            b,
            local_xf_b,
            world_xf_b: precomputed_xf_b,
            world_bounds_b: precomputed_bounds_b,
        } = make_shapes();
        let touching = self.update_inner(
            a,
            body_a,
            local_xf_a,
            precomputed_xf_a,
            b,
            body_b,
            local_xf_b,
            precomputed_xf_b,
            precomputed_bounds_b,
            Some(rel_xf),
            use_wide_sat,
            planar,
        );

        let mut changed = false;
        if touching && !was_touching {
            self.flags |= SIM_STARTED_TOUCHING;
            changed = true;
        } else if !touching && was_touching {
            self.flags |= SIM_STOPPED_TOUCHING;
            changed = true;
        }

        if touching {
            if self.manifold_count == 1 {
                let manifold = &mut self.manifold;
                for mp in manifold.points.iter_mut().take(manifold.point_count) {
                    mp.base_separation = mp.separation;
                }
            } else {
                for manifold in self.manifolds_mut() {
                    for mp in manifold.points.iter_mut().take(manifold.point_count) {
                        mp.base_separation = mp.separation;
                    }
                }
                if self.manifold_count > 1
                    && let Some(multi) = self.multi_manifolds.as_deref()
                {
                    self.manifold = multi.0[0];
                }
            }
        }
        changed
    }

    #[allow(clippy::too_many_arguments)]
    fn collide_inner(
        &mut self,
        a: ContactShape<'_>,
        body_a: &ContactBody,
        local_xf_a: Option<Transform>,
        b: ContactShape<'_>,
        body_b: &ContactBody,
        local_xf_b: Option<Transform>,
        bounds_overlap: bool,
        settings: &CollideSettings,
        use_wide_sat: bool,
        planar: bool,
    ) -> bool {
        self.collide_deferred_shapes(
            body_a,
            body_b,
            bounds_overlap,
            settings,
            use_wide_sat,
            planar,
            || DeferredShapes {
                a,
                local_xf_a,
                world_xf_a: None,
                b,
                local_xf_b,
                world_xf_b: None,
                world_bounds_b: None,
            },
        )
    }
}

// ---- StateHash and Snapshot ----

impl StateHash for SimplexCache {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            metric,
            count,
            index_a,
            index_b,
        } = *self;
        metric.hash_into(mix);
        count.hash_into(mix);
        index_a.hash_into(mix);
        index_b.hash_into(mix);
    }
}

impl StateHash for SatCache {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            separation,
            kind,
            index_a,
            index_b,
            hit,
        } = *self;
        separation.hash_into(mix);
        kind.hash_into(mix);
        index_a.hash_into(mix);
        index_b.hash_into(mix);
        hit.hash_into(mix);
    }
}

impl StateHash for ManifoldPoint {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            anchor_a,
            anchor_b,
            separation,
            normal_impulse,
            support_impulse,
            total_normal_impulse,
            normal_velocity,
            base_separation,
            feature_id,
            triangle_index,
            persisted,
            triangle_feature,
            mesh_flags,
        } = *self;
        anchor_a.hash_into(mix);
        anchor_b.hash_into(mix);
        separation.hash_into(mix);
        normal_impulse.hash_into(mix);
        support_impulse.hash_into(mix);
        total_normal_impulse.hash_into(mix);
        normal_velocity.hash_into(mix);
        base_separation.hash_into(mix);
        feature_id.hash_into(mix);
        triangle_index.hash_into(mix);
        persisted.hash_into(mix);
        triangle_feature.hash_into(mix);
        mesh_flags.hash_into(mix);
    }
}

impl StateHash for Manifold {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            points,
            normal,
            twist_impulse,
            friction_impulse,
            rolling_impulse,
            point_count,
        } = self;
        // Only the valid points: stale slots never reach the solver.
        points[..*point_count].hash_into(mix);
        normal.hash_into(mix);
        twist_impulse.hash_into(mix);
        friction_impulse.hash_into(mix);
        rolling_impulse.hash_into(mix);
    }
}

impl StateHash for ContactCache {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { simplex, sat } = self;
        simplex.hash_into(mix);
        sat.hash_into(mix);
    }
}

impl StateHash for ContactSim {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            flags,
            // The inline manifold and the multi-manifold storage are both read through
            // `manifolds()`, which returns exactly the valid ones.
            manifold_count: _,
            manifold: _,
            multi_manifolds: _,
            cached_rotation_a,
            cached_rotation_b,
            cached_relative_pose,
            friction,
            restitution,
            rolling_resistance,
            tangent_velocity,
            cache,
            mesh_cache,
        } = self;
        flags.hash_into(mix);
        self.manifolds().hash_into(mix);
        cached_rotation_a.hash_into(mix);
        cached_rotation_b.hash_into(mix);
        cached_relative_pose.hash_into(mix);
        friction.hash_into(mix);
        restitution.hash_into(mix);
        rolling_resistance.hash_into(mix);
        tangent_velocity.hash_into(mix);
        cache.hash_into(mix);
        if let Some(mc) = mesh_cache {
            mc.hash_into(mix);
        }
    }
}

fn put_vec3(w: &mut DetWriter, v: Vec3) {
    w.f32(v.x);
    w.f32(v.y);
    w.f32(v.z);
}

fn get_vec3(r: &mut DetReader<'_>) -> Result<Vec3, DetStateError> {
    Ok(Vec3::new(r.f32()?, r.f32()?, r.f32()?))
}

fn put_quat(w: &mut DetWriter, q: Quaternion) {
    put_vec3(w, q.v);
    w.f32(q.s);
}

fn get_quat(r: &mut DetReader<'_>) -> Result<Quaternion, DetStateError> {
    let v = get_vec3(r)?;
    Ok(Quaternion { v, s: r.f32()? })
}

impl DetState for ManifoldPoint {
    const STATE_TAG: [u8; 8] = *b"phmanpt\0";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        let Self {
            anchor_a,
            anchor_b,
            separation,
            normal_impulse,
            support_impulse,
            total_normal_impulse,
            normal_velocity,
            base_separation,
            feature_id,
            triangle_index,
            persisted,
            triangle_feature,
            mesh_flags,
        } = *self;
        put_vec3(w, anchor_a);
        put_vec3(w, anchor_b);
        w.f32(separation);
        w.f32(normal_impulse);
        w.f32(support_impulse);
        w.f32(total_normal_impulse);
        w.f32(normal_velocity);
        w.f32(base_separation);
        w.u32(feature_id);
        w.i32(triangle_index);
        w.bool(persisted);
        w.u8(triangle_feature);
        w.u8(mesh_flags);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            anchor_a: get_vec3(r)?,
            anchor_b: get_vec3(r)?,
            separation: r.f32()?,
            normal_impulse: r.f32()?,
            support_impulse: r.f32()?,
            total_normal_impulse: r.f32()?,
            normal_velocity: r.f32()?,
            base_separation: r.f32()?,
            feature_id: r.u32()?,
            triangle_index: r.i32()?,
            persisted: r.bool()?,
            triangle_feature: r.u8()?,
            mesh_flags: r.u8()?,
        })
    }
}

impl DetState for Manifold {
    const STATE_TAG: [u8; 8] = *b"phmanif\0";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        let Self {
            points,
            normal,
            twist_impulse,
            friction_impulse,
            rolling_impulse,
            point_count,
        } = self;
        w.u8(*point_count as u8);
        for p in &points[..*point_count] {
            p.save(w);
        }
        put_vec3(w, *normal);
        w.f32(*twist_impulse);
        put_vec3(w, *friction_impulse);
        put_vec3(w, *rolling_impulse);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let point_count = r.u8()? as usize;
        if point_count > MAX_MANIFOLD_POINTS {
            return Err(DetStateError::bad_value(format_args!(
                "manifold point count {point_count} > 4"
            )));
        }
        let mut m = Manifold {
            point_count,
            ..Manifold::default()
        };
        for p in m.points.iter_mut().take(point_count) {
            *p = ManifoldPoint::load(r)?;
        }
        m.normal = get_vec3(r)?;
        m.twist_impulse = r.f32()?;
        m.friction_impulse = get_vec3(r)?;
        m.rolling_impulse = get_vec3(r)?;
        Ok(m)
    }
}

impl DetState for ContactCache {
    const STATE_TAG: [u8; 8] = *b"phcntcch";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let Self {
            simplex:
                SimplexCache {
                    metric,
                    count,
                    index_a: simplex_a,
                    index_b: simplex_b,
                },
            sat:
                SatCache {
                    separation,
                    kind,
                    index_a: sat_a,
                    index_b: sat_b,
                    hit,
                },
        } = self;
        w.f32(*metric);
        w.u16(*count);
        w.raw(simplex_a);
        w.raw(simplex_b);
        w.f32(*separation);
        w.raw(&[*kind, *sat_a, *sat_b, *hit]);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let metric = r.f32()?;
        let count = r.u16()?;
        if count > 4 {
            return Err(DetStateError::bad_value(format_args!(
                "simplex cache count {count} > 4"
            )));
        }
        let index_a = r.array::<4>()?;
        let index_b = r.array::<4>()?;
        let separation = r.f32()?;
        let [kind, sat_a, sat_b, hit] = r.array::<4>()?;
        Ok(Self {
            simplex: SimplexCache {
                metric,
                count,
                index_a,
                index_b,
            },
            sat: SatCache {
                separation,
                kind,
                index_a: sat_a,
                index_b: sat_b,
                hit,
            },
        })
    }
}

impl DetState for ContactSim {
    const STATE_TAG: [u8; 8] = *b"phcontct";
    const STATE_VERSION: u32 = 3;

    fn save(&self, w: &mut DetWriter) {
        let Self {
            flags,
            manifold_count,
            // Both manifold stores are written through `manifolds()`.
            manifold: _,
            multi_manifolds: _,
            cached_rotation_a,
            cached_rotation_b,
            cached_relative_pose: Transform { p, q },
            friction,
            restitution,
            rolling_resistance,
            tangent_velocity,
            cache,
            mesh_cache,
        } = self;
        w.u32(*flags);
        w.u8(*manifold_count as u8);
        for m in self.manifolds() {
            m.save(w);
        }
        put_quat(w, *cached_rotation_a);
        put_quat(w, *cached_rotation_b);
        put_vec3(w, *p);
        put_quat(w, *q);
        w.f32(*friction);
        w.f32(*restitution);
        w.f32(*rolling_resistance);
        put_vec3(w, *tangent_velocity);
        cache.save(w);
        match mesh_cache {
            Some(mc) => {
                w.bool(true);
                mc.save(w);
            }
            None => w.bool(false),
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let flags = r.u32()?;
        let manifold_count = r.u8()? as usize;
        if manifold_count > MAX_MANIFOLDS {
            return Err(DetStateError::bad_value(format_args!(
                "contact manifold count {manifold_count} > {MAX_MANIFOLDS}"
            )));
        }
        let mut manifold = Manifold::default();
        let mut multi_manifolds = None;
        if manifold_count == 1 {
            manifold = Manifold::load(r)?;
        } else if manifold_count > 1 {
            let mut list = Vec::with_capacity(manifold_count);
            for _ in 0..manifold_count {
                list.push(Manifold::load(r)?);
            }
            manifold = list[0];
            multi_manifolds = Some(Box::new(MultiManifolds(list)));
        }
        let cached_rotation_a = get_quat(r)?;
        let cached_rotation_b = get_quat(r)?;
        let p = get_vec3(r)?;
        let q = get_quat(r)?;
        let friction = r.f32()?;
        let restitution = r.f32()?;
        let rolling_resistance = r.f32()?;
        let tangent_velocity = get_vec3(r)?;
        let cache = ContactCache::load(r)?;
        let has_mesh_cache = r.bool()?;
        let mesh_cache = if has_mesh_cache {
            Some(Box::new(MeshContactCache::load(r)?))
        } else {
            None
        };
        Ok(Self {
            flags,
            manifold_count,
            manifold,
            multi_manifolds,
            cached_rotation_a,
            cached_rotation_b,
            cached_relative_pose: Transform { p, q },
            friction,
            restitution,
            rolling_resistance,
            tangent_velocity,
            cache,
            mesh_cache,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Mix;
    use crate::narrow::hull::{Hull, Sphere};
    use crate::narrow::vec_math::abs_f;
    use crate::state;

    fn body(p: Vec3, is_static: bool) -> ContactBody {
        ContactBody {
            transform: Transform {
                p,
                q: Quaternion::IDENTITY,
            },
            center: p,
            local_center: Vec3::ZERO,
            max_extent: Vec3::new(0.5, 0.5, 0.5),
            is_static,
            is_fast: false,
        }
    }

    fn side(shape: &Shape) -> ContactShape<'_> {
        ContactShape {
            shape,
            material: Material::default(),
            enable_hit_events: false,
        }
    }

    fn hash_of<T: StateHash>(v: &T) -> u64 {
        let mut mix = Mix::new(0x5eed);
        v.hash_into(&mut mix);
        mix.finish()
    }

    /// A touching contact with one point at the bottom of B, cached at the current poses.
    fn touching_contact(body_a: &ContactBody, body_b: &ContactBody) -> ContactSim {
        let mut c = ContactSim::new(true, true);
        c.resize_manifolds(1);
        c.manifold.normal = Vec3::new(0.0, 1.0, 0.0);
        c.manifold.point_count = 1;
        let world = Vec3::new(0.25, 0.5, -0.25);
        c.manifold.points[0] = ManifoldPoint {
            anchor_a: world - body_a.center,
            anchor_b: world - body_b.center,
            separation: -0.002,
            base_separation: -0.002,
            normal_impulse: 3.5,
            support_impulse: 2.25,
            feature_id: 0x0102_0304,
            triangle_index: -1,
            ..ManifoldPoint::default()
        };
        c.flags |= SIM_TOUCHING | RELATIVE_TRANSFORM_VALID;
        c.cached_rotation_a = body_a.transform.q;
        c.cached_rotation_b = body_b.transform.q;
        c.cached_relative_pose = inv_mul_transforms(body_a.transform, body_b.transform);
        c
    }

    #[test]
    fn creation_flags_need_speculative_points_for_recycling() {
        assert_eq!(
            ContactSim::new(true, true).flags,
            ENABLE_SPECULATIVE_POINTS | CONTACT_RECYCLE
        );
        assert_eq!(ContactSim::new(true, false).flags, ENABLE_SPECULATIVE_POINTS);
        assert_eq!(ContactSim::new(false, true).flags, 0);
        assert!(ContactSim::new(true, true).manifolds().is_empty());
    }

    #[test]
    fn default_material_mixing() {
        assert_eq!(mix_friction(0.25, 1.0), 0.5);
        assert_eq!(mix_restitution(0.25, 0.75), 0.75);
        assert_eq!(
            modified_cross(Vec3::new(1.0, 2.0, 3.0), Vec3::new(4.0, 5.0, 6.0)),
            Vec3::new(27.0, 18.0, 13.0)
        );
    }

    #[test]
    fn disjoint_bounds_end_the_contact() {
        let a = body(Vec3::ZERO, true);
        let b = body(Vec3::new(0.0, 1.0, 0.0), false);
        let mut c = touching_contact(&a, &b);
        let shape = Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        });
        assert!(c.collide(
            side(&shape),
            &a,
            side(&shape),
            &b,
            false,
            &CollideSettings::default()
        ));
        assert_ne!(c.flags & SIM_DISJOINT, 0);
        assert!(!c.touching());
    }

    #[test]
    fn small_motion_recycles_and_moves_only_the_separation() {
        let a = body(Vec3::ZERO, true);
        let b0 = body(Vec3::new(0.0, 1.0, 0.0), false);
        let mut c = touching_contact(&a, &b0);
        let before = c.manifold.points[0];
        // 1 mm up along the normal: within the 5 cm recycle distance, so no narrowphase call.
        let b1 = body(Vec3::new(0.0, 1.001, 0.0), false);
        let shape = Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        });
        let changed = c.collide(
            side(&shape),
            &a,
            side(&shape),
            &b1,
            true,
            &CollideSettings::default(),
        );
        assert!(!changed);
        assert_ne!(c.flags & SIM_RECYCLE_HINT, 0);
        assert_eq!(c.flags & SIM_RECYCLED, 0);
        let p = c.manifold.points[0];
        assert_eq!(p.anchor_a, before.anchor_a);
        assert_eq!(p.anchor_b, before.anchor_b);
        assert_eq!(p.normal_impulse, before.normal_impulse);
        assert!(p.persisted);
        assert!(
            abs_f(p.separation - (before.base_separation + 0.001)) < 1e-6,
            "{}",
            p.separation
        );

        // Deferred: the separation moves in the solver prepare stage instead.
        let mut d = touching_contact(&a, &b0);
        let settings = CollideSettings {
            defer_recycled_update: true,
            ..CollideSettings::default()
        };
        assert!(!d.collide(side(&shape), &a, side(&shape), &b1, true, &settings));
        assert_ne!(d.flags & SIM_RECYCLED, 0);
        assert_eq!(d.manifold.points[0].separation, before.separation);
        d.prepare_recycled(&a, &b1);
        assert_eq!(d.flags & SIM_RECYCLED, 0);
        assert_eq!(d.manifold.points[0], p);
    }

    #[test]
    fn snapshot_round_trip_keeps_hash() {
        let a = body(Vec3::ZERO, true);
        let b = body(Vec3::new(0.0, 1.0, 0.0), false);
        let mut c = touching_contact(&a, &b);
        c.friction = 0.6;
        c.cache.simplex = SimplexCache {
            metric: 1.5,
            count: 2,
            index_a: [1, 2, 0, 0],
            index_b: [3, 4, 0, 0],
        };
        c.cache.sat = SatCache {
            separation: -0.01,
            kind: 2,
            index_a: 7,
            index_b: 9,
            hit: 1,
        };
        let bytes = state::snapshot(&c, 42).expect("snapshot");
        let (tick, back): (u64, ContactSim) = state::restore(&bytes).expect("restore");
        assert_eq!(tick, 42);
        assert_eq!(back, c);
        assert_eq!(hash_of(&back), hash_of(&c));

        let empty = ContactSim::new(true, false);
        let (_, back): (u64, ContactSim) =
            state::restore(&state::snapshot(&empty, 0).expect("snapshot")).expect("restore");
        assert_eq!(back, empty);

        // A stale slot past point_count does not move the hash.
        let mut stale = c.clone();
        stale.manifold.points[3].separation = 9.0;
        assert_eq!(hash_of(&stale), hash_of(&c));
        let mut moved = c.clone();
        moved.manifold.points[0].normal_impulse = 3.25;
        assert_ne!(hash_of(&moved), hash_of(&c));
        let mut load = c.clone();
        load.manifold.points[0].support_impulse += 1.0;
        assert_ne!(hash_of(&load), hash_of(&c));
    }

    fn sorted_ids(c: &ContactSim) -> Vec<u32> {
        let mut ids: Vec<u32> = c.manifold.points().iter().map(|p| p.feature_id).collect();
        ids.sort_unstable();
        ids
    }

    /// A unit box resting on a wider ground box, slid 1e-4 m sideways per step for 60 steps: every
    /// step recomputes the manifold (recycling off), keeps the same feature ids and carries each
    /// point's impulse. The ground is wider so the top box's bottom face lies strictly inside the
    /// ground's top face: two equal boxes with coincident edges clip to eight tied candidates, and
    /// the 4-point reduction may pick a different four once the first offset breaks the tie.
    #[test]
    fn box_on_box_sliding_keeps_feature_ids_and_impulses() {
        let ground = Shape::Hull(Hull::make_box(2.0, 0.5, 2.0));
        let top = Shape::Hull(Hull::make_cube(0.5));
        let a = body(Vec3::ZERO, true);
        let mut c = ContactSim::new(true, false);
        let settings = CollideSettings::default();

        let mut ids: Vec<u32> = Vec::new();
        for step in 0..60 {
            let b = body(Vec3::new(1e-4 * step as f32, 0.995, 0.0), false);
            let changed = c.collide(side(&ground), &a, side(&top), &b, true, &settings);
            assert_eq!(changed, step == 0, "touch change at step {step}");
            assert!(c.touching(), "step {step}");
            assert_eq!(c.manifold.point_count, 4, "step {step}");
            if step == 0 {
                ids = sorted_ids(&c);
                assert!(
                    c.manifold
                        .points()
                        .iter()
                        .all(|p| !p.persisted && p.normal_impulse == 0.0 && p.support_impulse == 0.0)
                );
            } else {
                assert_eq!(sorted_ids(&c), ids, "feature ids changed at step {step}");
                for p in c.manifold.points() {
                    assert!(p.persisted, "step {step}");
                    assert_eq!(p.support_impulse, 0.5 * p.normal_impulse);
                    // The impulse written below on the previous step, keyed by feature id.
                    assert_eq!(
                        p.normal_impulse,
                        (p.feature_id & 0xffff) as f32 + step as f32 - 1.0
                    );
                }
            }
            for p in c.manifold.points() {
                assert!(
                    abs_f(p.separation + 0.005) < 1e-5,
                    "step {step}: {}",
                    p.separation
                );
            }
            assert!(abs_f(c.manifold.normal.y - 1.0) < 1e-6);
            // Stand-in for the solver: a distinct impulse per feature.
            let manifold = &mut c.manifold;
            for p in manifold.points.iter_mut().take(manifold.point_count) {
                p.normal_impulse = (p.feature_id & 0xffff) as f32 + step as f32;
                p.support_impulse = 0.5 * p.normal_impulse;
            }
            c.flags &= !(SIM_STARTED_TOUCHING | SIM_STOPPED_TOUCHING);
        }
    }

    /// The same slide with recycling on: the manifold is reused (anchors and ids fixed) until
    /// the accumulated motion leaves the recycle tolerance, and impulses carry either way.
    #[test]
    fn box_on_box_sliding_with_recycling_keeps_ids() {
        let ground = Shape::Hull(Hull::make_cube(0.5));
        let top = Shape::Hull(Hull::make_cube(0.5));
        let a = body(Vec3::ZERO, true);
        let mut c = ContactSim::new(true, true);
        let settings = CollideSettings::default();
        let mut ids: Vec<u32> = Vec::new();
        let mut recycled = 0;
        for step in 0..60 {
            let b = body(Vec3::new(1e-4 * step as f32, 0.995, 0.0), false);
            c.collide(side(&ground), &a, side(&top), &b, true, &settings);
            assert!(c.touching());
            if c.flags & SIM_RECYCLE_HINT != 0 {
                recycled += 1;
            }
            if step == 0 {
                ids = sorted_ids(&c);
            } else {
                assert_eq!(sorted_ids(&c), ids, "step {step}");
                assert!(
                    c.manifold.points().iter().all(|p| p.normal_impulse == 1.0),
                    "step {step}"
                );
            }
            let manifold = &mut c.manifold;
            for p in manifold.points.iter_mut().take(manifold.point_count) {
                p.normal_impulse = 1.0;
            }
        }
        // 59 steps of 0.1 mm stay inside the 5 cm tolerance.
        assert_eq!(recycled, 59);
    }

    #[test]
    fn contact_sim_stays_compact_for_20k_cache_residency() {
        let sim_size = core::mem::size_of::<ContactSim>();
        let contact_size = core::mem::size_of::<crate::contact::Contact>();
        assert!(
            sim_size <= 432,
            "ContactSim grew to {sim_size} bytes (> 432 B); keep cold triangle caches boxed"
        );
        assert!(
            contact_size <= 496,
            "Contact grew to {contact_size} bytes (> 496 B); keep hot contact records compact"
        );
        // Classification fields read by `prepare_layout` stay inside the leading 64-byte cache line.
        assert!(core::mem::offset_of!(crate::contact::Contact, sim) <= 32);
        assert!(
            core::mem::offset_of!(crate::contact::Contact, sim)
                + core::mem::offset_of!(ContactSim, manifold)
                + core::mem::offset_of!(Manifold, point_count)
                < 64
        );
    }

    #[test]
    fn unchanged_rotation_recycled_matrix_is_bit_exact_identity() {
        let cases = [
            Quaternion::IDENTITY,
            Quaternion::new(Vec3::new(-0.0, -0.0, -0.0), 1.0),
            Quaternion::new(Vec3::new(-0.0, 0.0, -0.0), -1.0),
            Quaternion::new(Vec3::new(0.5, 0.5, 0.5), 0.5),
            Quaternion::new(Vec3::new(-0.5, 0.5, -0.5), -0.5),
            Quaternion::new(Vec3::new(0.123, -0.456, 0.789), 0.394).normalize(),
            Quaternion::new(Vec3::new(-0.8, 0.1, -0.2), -0.55).normalize(),
        ];
        for q1 in cases {
            for q2 in cases {
                if q1 != q2 {
                    continue;
                }
                let m = make_matrix_from_quat(mul_quat(q1, conjugate(q2)));
                let id = Matrix3::IDENTITY;
                for (a, b) in [
                    (m.cx.x, id.cx.x),
                    (m.cx.y, id.cx.y),
                    (m.cx.z, id.cx.z),
                    (m.cy.x, id.cy.x),
                    (m.cy.y, id.cy.y),
                    (m.cy.z, id.cy.z),
                    (m.cz.x, id.cz.x),
                    (m.cz.y, id.cz.y),
                    (m.cz.z, id.cz.z),
                ] {
                    assert_eq!(a.to_bits(), b.to_bits(), "q1={q1:?} q2={q2:?}");
                }
            }
        }
    }
}
