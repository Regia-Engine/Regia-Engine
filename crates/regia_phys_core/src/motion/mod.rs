// SPDX-License-Identifier: MPL-2.0
//! Kinematic motion against the world: swept body contact, the terrain wall slide and static mesh
//! push-out (ADR-14467).
//!
//! - [`sweep`]: time of first contact between two bodies moving in a straight line over one tick
//!   (sphere-sphere, sphere-hull and hull-hull), so a fast body cannot pass through a thin one.
//! - [`terrain_slide`]: a move that would climb a terrain slope steeper than a wall stops at the
//!   wall, then slides along it, turns away from a crease, or rests in the crease, with the velocity
//!   brought in line with the path taken ([`terrain_slide::terrain_wall_slide`]).
//! - [`mesh_push`]: pushing a body out of static wall triangles and stopping a rise under static
//!   roofs ([`mesh_push::push_out`], [`mesh_push::sweep_roofs`]).
//! - [`swept_slide`]: the swept collide-and-slide mover for a sphere, capsule or hull
//!   ([`SweptSlide`], ADR-14551): casts the body along its move against a [`MoverWorld`], gathers
//!   the planes it touches in query order and solves its move against them with [`plane_solver`],
//!   so it never moves further than the swept path allows.
//! - [`mover_world`]: what a swept mover collides with ([`MoverWorld`]), the broadphase-tree world
//!   ([`TreeMoverWorld`]) and a set of static and kinematic convex pieces ([`ConvexSet`]).
//! - [`limits`]: the ceiling and play-area bounds every slide mover applies last ([`MoveLimits`]).
//!
//! [`SweptSlide`] is the default [`SlideMover`]. `regia_world_geom::compat::wall_push::DiscWallPush`
//! is a second, position-write one for controller hulls (a disc pushed off passage walls, no sweep),
//! picked by setting; it shares [`MoveLimits`] and the ground query with the swept mover.
//!
//! Every function is a pure function of its inputs and a [`Mode::Strict`](crate::Mode) step gives the
//! same bits on every host: `f32` only, no `mul_add`, the correctly rounded [`crate::linalg::sqrt`],
//! and [`det_min`](crate::float::det_min) / [`det_max`](crate::float::det_max) in place of the std
//! float methods. Ground heights come only through the ground query ([`SlideGround`], implemented for
//! [`LayeredGround`]); nothing here samples a height grid itself. The tuning structs
//! ([`sweep::SweepParams`], [`terrain_slide::TerrainWallParams`]) are kept between ticks and implement
//! [`StateHash`](crate::StateHash) and [`DetState`](crate::state::DetState).

pub mod limits;
pub mod mesh_push;
pub mod mover_world;
pub mod plane_solver;
pub mod sweep;
pub mod swept_slide;
pub mod terrain_slide;

use crate::geom::TerrainHeight;
use crate::geom::tri_index::TriIndex;
use crate::linalg::Vec3;
use crate::query::layered::LayeredGround;

pub use limits::{BoundsRule, MoveLimits};
pub use mover_world::{
    ConvexPiece, ConvexSet, ConvexSetError, EmptyMoverWorld, MoverBody, MoverContact, MoverLookup, MoverRole,
    MoverWorld, ScanMoverWorld, TreeMoverWorld,
};
pub use plane_solver::{CollisionPlane, PlaneSolverResult, clip_vector, solve_planes};
pub use swept_slide::{
    MoveReport, MoverShape, PlaneHook, PlaneRule, SlideScratch, SweptSlide, SweptSlideParams,
};
pub use terrain_slide::{CreaseRule, SlideBranch, SlideOutcome, TerrainWallParams, TerrainWallSlide};

/// The ground a slide moves over: floor height and slope at a point, before and after a move.
///
/// Heights come from the implementor (a [`LayeredGround`] over a terrain and optional static
/// triangles); a slide only compares them. Gradients are `(dh/dx, dh/dz)`.
pub trait SlideGround {
    /// Floor height and gradient under `p` (`[x, y, z]`).
    fn floor(&self, p: [f32; 3]) -> (f32, [f32; 2]);
    /// Floor height and gradient under `to` for a body that moved there from `from` (carries a body
    /// that started above the terrain onto the terrain where the plain floor would drop it).
    fn floor_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2]);
    /// [`SlideGround::floor_after_motion`] plus the body-tilt gradient.
    fn floor_and_tilt_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2], [f32; 2]);
    /// The height of [`SlideGround::floor_after_motion`] alone, bit for bit.
    ///
    /// The wall-slide bisection probes compare floor heights only, so a ground whose gradient or
    /// tilt costs extra height samples overrides this to skip them.
    fn floor_height_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> f32 {
        self.floor_after_motion(from, to).0
    }
}

impl<T: TerrainHeight + ?Sized, I: TriIndex + ?Sized> SlideGround for LayeredGround<'_, T, I> {
    #[inline]
    fn floor(&self, p: [f32; 3]) -> (f32, [f32; 2]) {
        LayeredGround::floor(self, p)
    }

    #[inline]
    fn floor_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2]) {
        LayeredGround::floor_after_motion(self, from, to)
    }

    #[inline]
    fn floor_and_tilt_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2], [f32; 2]) {
        LayeredGround::floor_and_tilt_after_motion(self, from, to)
    }

    #[inline]
    fn floor_height_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> f32 {
        LayeredGround::floor_height_after_motion(self, from, to)
    }
}

/// One body's move over a tick, as a slide sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlideBody {
    /// Where the body was at the start of the tick.
    pub start: Vec3,
    /// Where the integrator put it; a slide moves it back onto a reachable path.
    pub position: Vec3,
    /// Velocity, metres per second; a slide removes the parts the ground refused.
    pub velocity: Vec3,
    /// The lowest floor the body may cross into while airborne (its height above the ground it
    /// would rest on), or `None` for a body on the ground, which may not cross into any floor above
    /// the one under its start.
    pub rest: Option<f32>,
    /// The largest horizontal speed the body keeps after a slide, metres per second.
    pub speed_cap: f32,
}

/// A kinematic mover that takes a body's proposed move over a tick and brings it back onto a path
/// the ground allows.
///
/// [`TerrainWallSlide`] is the terrain wall implementation and [`SweptSlide`] the swept-volume one
/// (the default); both implement this trait, so a body's controller holds one `SlideMover` and does not care which ground test runs.
pub trait SlideMover {
    /// Move `body` from `body.start` toward `body.position` over `ground`, rewriting its position and
    /// velocity, and report what the ground did.
    fn slide<G: SlideGround + ?Sized>(&mut self, ground: &G, body: &mut SlideBody) -> SlideOutcome;
}
