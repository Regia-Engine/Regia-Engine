// SPDX-License-Identifier: MPL-2.0
//! The deterministic physics core (ADR-14144).
//!
//! The base every Regia physics layer builds on, in either [`Mode`]:
//!
//! - [`Mode`]: [`Mode::Strict`] (lockstep and prediction, subject to the provider's NaN contract) or
//!   [`Mode::Fast`] (the same code wide and threaded, deterministic on one binary).
//! - [`DetMath`]: the transcendentals a Strict step may call, with three providers: [`PinnedLibm`]
//!   (Regia's default: the exactly pinned pure-Rust libm of [`math`] with every NaN result
//!   canonical, versioned by [`PINNED_LIBM_BITS_VERSION`]), [`LibmBare`] (math-bits version 0: bare
//!   pinned `libm` 0.2.16 with canonicalized `atan2`, ADR-14321) and [`PortableTrig`] (only
//!   `+ - * /`, comparisons, `floor` and the IEEE square root for core trig and exp; the widened
//!   methods inherit the pinned-libm defaults).
//! - [`math`]: the pinned libm wrappers, the one place in the lockstep closure that calls `libm`. In
//!   this crate only the providers call it (`cargo xtask det-scan` rule `math_bypass`).
//! - [`portable`]: the libm-free trigonometry behind [`PortableTrig`].
//! - [`float`]: `det_min`, `det_max`, `det_clamp`, `det_cmp`, `fmin`, `fmax`, `fclamp`,
//!   `total_cmp`, `canon_zero`, `canonical_f32_bits` and `canonical` (one zero sign and one NaN on
//!   every host, except `canon_zero`, which preserves NaN bits).
//! - [`fpu`]: the FTZ/DAZ guard; [`Mode::enter_step`] runs it for a Strict step.
//! - [`state`]: [`Snapshot`] (the raw-bits byte codec, framed snapshots and the snapshot ring).
//! - [`hash`]: [`StateHash`] and the word mix with the canonical float rule.
//! - [`geom`]: the greedy `f64` convex hull and multi-part collision models with a canonical,
//!   fingerprinted byte form (ADR-14206); [`geom::TerrainHeight`], the ground query surface;
//!   [`geom::height::HeightGrid`], a sampled height grid with its interpolation, slopes and ray-skip
//!   peaks; [`geom::shape::Shape`], the solver's one collision shape; [`geom::mesh`] and
//!   [`geom::tri_source::TriangleSource`], static triangle meshes and BVH; [`geom::tri_index::TriIndex`],
//!   the spatial index trait over a triangle store; [`geom::tris::StaticTriSet`] and
//!   [`geom::tris::MeshGroundSet`], static triangle sets with holes, a CSR grid and transform-placed
//!   mesh classes; and [`geom::poly2`], 2-D polygon and slab-clipping helpers.
//! - [`field`]: [`field::DisplacementField`], analytic ground waves summed in creation order, with the
//!   wave index and the one-dimensional gradient noise.
//! - [`query`]: [`query::floor::FloorQuery`], [`query::floor::FloorSample`],
//!   [`query::floor::GroundRule`] and [`query::floor::FloorUnderRule`],
//!   [`query::layered::LayeredGround`] multi-level floor, ride slope, solid ray entry and view-span
//!   queries, [`query::unified::UnifiedQueryWorld`] canonically ordered ray, shape-cast, overlap and
//!   closest-point queries over static geometry and bodies, [`query::terrain_ray`] ray marching and
//!   [`query::terrain_ray::ShapeEntry`], [`query::segment_grid::SegmentGrid`] scratch-based
//!   segment broad phase, and [`query::sphere_entry`] swept-sphere entry against convex hull planes.
//! - [`snap`]: the canonical snapshot byte codec (field writers, the bounds-checked reader, count
//!   ceilings, layout marks, FNV-1a and the decode-then-re-encode check), stored under [`Snapshot`].
//! - [`arena`]: the generational slot arena (lowest free slot first, retired slots, spawn planning).
//! - [`types`]: plain `f32` body state ([`types::BasisPose`], [`types::Collider`]) with its encodings.
//! - [`broadphase`]: [`broadphase::DetBroadphase`], the lockstep disc broadphase: a uniform XZ grid
//!   that visits the same contacts in the same ascending `(a, b)` order as the all-pairs loop, behind
//!   the [`broadphase::Broadphase`] trait (ADR-8048, ADR-8837, ADR-14209).
//! - [`spatial`]: [`spatial::DetSpatial`], conservative range, segment and shape queries in slot order
//!   on the same grid geometry (ADR-8318, ADR-8478).
//! - [`spatial_batch`]: [`spatial_batch::SpatialBatch`], many exact nearest, radius, cone, segment and
//!   swept-sphere queries in one call, with the same answers on any number of threads (ADR-16072).
//! - [`debug`]: render-free debug draw of both indexes, capture off by default (ADR-8562).
//! - [`crowd`]: [`crowd::MixedCrowd`], the seeded 900-body mixed-crowd step the broadphase is measured
//!   on (ADR-14209).
//! - [`collide`]: the deterministic 3D collision geometry pipeline (shapes, hull registry, pooled
//!   world-space parts, sphere-sphere and sphere-part tests, face/edge SAT with separator and
//!   support caches, and the sorted-cell broad phase; ADR-14145, ADR-14310).
//! - [`motion`]: kinematic motion against the world: swept body contact ([`motion::sweep`]), the
//!   terrain wall slide behind the [`motion::SlideMover`] trait ([`motion::terrain_slide`]), static
//!   mesh push-out and roof sweep ([`motion::mesh_push`]; ADR-14467), and the swept collide-and-slide
//!   mover for spheres, capsules and hulls ([`motion::swept_slide`], [`motion::mover_world`],
//!   [`motion::limits`]; ADR-14551).
//! - [`aabb_tree`] and [`pairs`]: the dynamic AABB tree and the tree broadphase's sorted persistent pair
//!   set, with [`query::world`] queries (overlaps, casts, the mover cast and collide; ADR-14235).
//! - [`container`]: the versioned state container that frames every [`Snapshot`] a game saves at a
//!   tick (the solver world, the game's own buffers, the hit history) with one version word and one
//!   checksum (ADR-14330).
//! - [`history`]: [`history::HitHistory`], the ECS-free ring of past hit-volume poses for lag
//!   compensation (ADR-14330).
//! - [`smoothing`]: [`smoothing::CorrectionSmoother`], presentation-only smoothing of prediction
//!   corrections (ADR-14330).
//! - [`digest`]: [`digest::DigestHook`], the optional game-defined FNV-1a digest in entity id order
//!   (ADR-14330).
//! - [`predict`]: [`predict::Predictor`], client-side prediction with rewind: per-tick body history,
//!   checkpoints, stored commands, and threshold-driven re-simulation from an authority (ADR-14720).
//! - [`radial`]: deterministic radial impulses and multi-tick radial forces (explosion pushes).
//! - [`modes`]: timed mode machines, a body's deploy and transform states stepped in integer ticks
//!   (ADR-14258).
//! - [`mount`]: the deterministic yaw-and-pitch articulated mount (pure kinematics on a parent body).
//!
//! The grids are caches: no grid, cell list or candidate buffer is part of a [`Snapshot`] or a
//! [`StateHash`]. A sim saves its bodies and the [`broadphase::BroadphaseConfig`] and resumes with a
//! fresh index that visits the same contacts in the same order.
//!
//! The crate depends on no ECS, GPU or engine crate (`libm`, `serde`, `tracing` and the ECS-free
//! `regia_tune` dial packs only), so a headless server or a game's sim links it alone. `regia_detsim` re-exports [`math`], [`float`],
//! [`fpu`], [`state`], [`broadphase`], [`spatial`] and [`debug`] under its own paths, and its desync hash is built on [`hash::Mix`].
//!
//! The Strict rules (f32 state, no `mul_add`, no std transcendentals, no hash-container iteration,
//! one thread, entity-id order) are checked by `cargo xtask det-scan`; this crate is on
//! `docs/ci/lockstep-closure.toml` and its `clippy.toml` denies the std float methods.
//!
//! ```
//! use regia_phys_core::{DetMath, Mode, PinnedLibm, PortableTrig};
//!
//! fn heading<M: DetMath>(m: &M, dx: f32, dz: f32) -> f32 {
//!     m.atan2(dx, dz)
//! }
//!
//! let mode = Mode::Strict;
//! let fp = mode.enter_step();
//! assert!(fp.is_some());
//! let a = heading(&PinnedLibm, 1.0, 1.0);
//! let b = heading(&PortableTrig, 1.0, 1.0);
//! assert!((a - b).abs() < 1e-6);
//! ```

pub mod arena;
pub mod body;
pub mod broad;
pub mod ccd;
pub mod constants;
pub mod contact;
pub mod det_math;
pub mod event;
pub mod field;
pub mod float;
pub mod fpu;
pub mod geom;
mod graph;
pub mod hash;
mod island;
pub mod joint;
pub mod linalg;
pub mod math;
pub mod modes;
pub mod motion;
pub mod mount;
pub mod narrow;
pub mod portable;
pub mod query;
pub mod radial;
pub mod ragdoll;
pub mod sensor;
pub mod snap;
pub mod solver;
pub mod state;
pub mod types;
pub mod vehicle;
pub mod world;
pub mod world_snapshot;

pub mod aabb_tree;
pub mod broadphase;
pub mod crowd;
pub mod debris;
pub mod debug;
pub mod pairs;
pub mod spatial;
pub mod spatial_batch;

pub mod collide;

pub mod container;
pub mod digest;
pub mod history;
pub mod seam;
pub mod smoothing;
// The per-step capture hook for physics recorders (ADR-14718).
pub mod capture;

pub mod frame;

pub mod predict;

pub mod character;
pub mod wreck;

#[cfg(feature = "tools")]
pub mod tools;

pub mod seats;

pub mod gait;

pub use body::{BodyDef, BodyType, Filter, MassSource, Material, MotionLocks, ShapeDef};
pub use ccd::{ContinuousHitEvent, ContinuousSensorHit};
pub use det_math::{DetMath, LibmBare, Mode, PinnedLibm, PortableTrig};
pub use event::{
    BodyEvents, BodyMoveEvent, BodySleepEvent, ContactBeginTouchEvent, ContactEndTouchEvent, ContactEvents,
    ContactHitEvent, SensorBeginTouchEvent, SensorEndTouchEvent, SensorEvents, ShapeId, SleepEvents,
};
pub use frame::FrameInput;
pub use geom::planar::{
    DEFAULT_PLANAR_SLAB, MAX_PLANAR_COORD, MAX_PLANAR_POLYGON_VERTICES, PLANAR_DECOMPOSE_QUANTUM,
    PlanarChain, PlanarDef, PlanarPolygonError, build_planar_outline_mesh, build_planar_prism,
    decompose_planar_polygon, decompose_planar_polygon_2d, decompose_planar_polygon_with_limit,
    planar_capsule_mass, planar_circle_mass, planar_polygon_area, planar_polygon_mass, planar_shape_mass,
};
pub use geom::shape::{MassData, Shape, ShapeKind};
pub use hash::StateHash;
pub use linalg::{Quaternion, Vec3};
pub use sensor::{Sensor, Visitor, VolumeBody, VolumeEvent, VolumeEvents, VolumeShape, VolumeTracker};
pub use solver::tasks::{SerialExecutor, TaskExecutor, set_default_executor};
pub use solver::wide::lanes::SimdWidth;
/// Save, resume and send a Strict state: the raw-bits codec trait ([`state::DetState`]) under the
/// physics name. Every state type a Strict step keeps between ticks implements it and [`StateHash`].
pub use state::DetState as Snapshot;
pub use world::{
    BodyError, BodyId, ContactView, Contacts, ExecConfig, MIN_PARALLEL_COLLISIONS, MIN_PARALLEL_CONTACTS,
    ScaleError, StageTimes, World, WorldDef,
};

/// The version of the bits [`math`] produces (ADR-8876). Lockstep peers compare it with the content hash
/// (spec 121 § 14, ADR-8084): every change to the bits of a `math` function bumps it, and every det golden
/// or pin that moves with it names the bump. [`portable`] is versioned by its own locked tables.
///
/// - `0`: bare `libm` 0.2.16 everywhere, with canonical zero and NaN steps around `atan2f` —
///   exposed as [`LibmBare`] (ADR-14321).
/// - `1`: [`math::atan2`] is the correctly rounded `atan2` with signed-zero inputs as `+0`, NaN results
///   canonical and no `-0` result; the old bits are [`math::atan2_libm`]. Every other function is
///   unchanged.
/// - `2`: [`math::sqrt`] and [`math::sqrt_f64`] return the canonical NaN for a NaN result (the square
///   root of a negative number or of a NaN), where they returned the NaN the host makes (ADR-11128).
///   Every input in the domain keeps its bits, and no other function changed.
pub const MATH_BITS_VERSION: u32 = 2;

/// The version of the bits [`PinnedLibm`] produces, which lockstep peers and replay headers compare with
/// the provider's [`DetMath::name`]. It is not [`MATH_BITS_VERSION`]: the provider folds every NaN
/// result to the canonical NaN, so at the same math version its NaN bits differ from [`math`]'s (`sin`,
/// `cos` and `acos` make a NaN whose sign the hardware picks). Every bump of [`MATH_BITS_VERSION`] that
/// moves a provider function bumps this too.
///
/// - `1`: [`math`] at [`MATH_BITS_VERSION`] 2, every NaN result the canonical NaN
///   ([`float::CANONICAL_NAN_BITS`]); signed zeros and every non-NaN result are [`math`]'s bits.
pub const PINNED_LIBM_BITS_VERSION: u32 = 1;

#[cfg(test)]
mod tests {
    use super::{MATH_BITS_VERSION, PINNED_LIBM_BITS_VERSION};

    /// The provider's version names the math version it is built on: a math bump fails here until
    /// [`PINNED_LIBM_BITS_VERSION`] is reviewed with it.
    #[test]
    fn pinned_libm_bits_follow_the_math_bits() {
        assert_eq!(
            (MATH_BITS_VERSION, PINNED_LIBM_BITS_VERSION),
            (2, 1),
            "MATH_BITS_VERSION moved: bump PINNED_LIBM_BITS_VERSION when a provider function's bits move"
        );
    }
}

pub mod articulation;
/// Saved hover controllers over shared floor queries.
pub mod hover;

/// Dynamic SAH/fat-AABB bounding-volume hierarchy for spatial queries.
pub mod bvh;

pub mod node_beam;
pub mod soft_soil;
