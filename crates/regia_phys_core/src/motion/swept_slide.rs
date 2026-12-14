// SPDX-License-Identifier: MPL-2.0
//! The swept collide-and-slide mover for a sphere, capsule or hull (ADR-14551).
//!
//! [`SweptSlide::move_shape`] moves a [`MoverShape`] from a position toward a target through a
//! [`MoverWorld`]. Each of up to [`SweptSlideParams::move_iterations`] passes:
//!
//! 1. gathers the planes the shape touches at its current position ([`MoverWorld::collide`], in
//!    unified-query order), turns each into a [`CollisionPlane`] through the [`PlaneRule`], and
//!    appends the ceiling and play-area planes of [`SweptSlideParams::limits`];
//! 2. solves the remaining move `target - position` against them ([`solve_planes`] with
//!    [`SweptSlideParams::solver_iterations`], skin [`SweptSlideParams::skin`] and tolerance
//!    [`SweptSlideParams::solver_tolerance`]);
//! 3. guards the solved move against the raw planes: no raw plane may end deeper than the skin
//!    unless the shape started deeper, in which case it may not go deeper still (the move is scaled
//!    down to the largest fraction that holds);
//! 4. casts the shape along the guarded move ([`MoverWorld::cast`]) and advances by the cast
//!    fraction, so it never passes the first thing on its own path;
//! 5. stops when the advance is shorter than [`SweptSlideParams::stop_distance`].
//!
//! Afterwards the velocity loses its part into every plane that pushed, measured relative to the
//! plane owner's start-of-tick velocity (a static plane clips as [`super::clip_vector`]), and
//! [`MoveLimits::clamp_move`] applies the ceiling and bounds exactly. The shape only ever moves
//! along the casts, so a move can end short but never teleports.
//!
//! Every value is `f32` in a fixed order with [`crate::linalg::sqrt`] and the `det_*` helpers; a
//! [`Mode::Strict`](crate::Mode) step gives the same bits on every host.

use crate::capture::{CaptureChannels, CharacterMoveRecord, QueryTap, TapRef, v3};
use crate::constants::LINEAR_SLOP;
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Vec3, sqrt};
use crate::motion::mover_world::{MoverContact, MoverWorld, mover_separation};
use crate::motion::plane_solver::{CollisionPlane, solve_planes};
use crate::motion::terrain_slide::{SlideBranch, SlideOutcome, TerrainWallParams, terrain_wall_slide};
use crate::motion::{BoundsRule, MoveLimits, SlideBody, SlideGround, SlideMover};
use crate::query::world::QueryShape;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// The moving shape: the hull of `points` (relative to the body position) rounded by `radius`.
#[derive(Clone, Debug, PartialEq)]
pub struct MoverShape {
    /// Core points relative to the body position; one for a sphere, two for a capsule, more for a
    /// hull. At least one and at most [`crate::constants::MAX_SHAPE_CAST_POINTS`]: [`ConvexSet`]
    /// reports no contact and no cast hit for a shape outside that range, so it moves through
    /// everything.
    ///
    /// [`ConvexSet`]: crate::motion::mover_world::ConvexSet
    pub points: Vec<Vec3>,
    /// Rounding radius, metres. Keep it above zero for a hull so contacts have a smooth normal.
    pub radius: f32,
}

impl MoverShape {
    /// A sphere of `radius` centred on the body position.
    pub fn sphere(radius: f32) -> Self {
        Self {
            points: vec![Vec3::ZERO],
            radius,
        }
    }

    /// A capsule between `center1` and `center2` (relative to the body position).
    pub fn capsule(center1: Vec3, center2: Vec3, radius: f32) -> Self {
        Self {
            points: vec![center1, center2],
            radius,
        }
    }

    /// An upright capsule centred on the body position: segment from `-half_height` to
    /// `+half_height` on `y`.
    pub fn upright_capsule(half_height: f32, radius: f32) -> Self {
        Self::capsule(
            Vec3::new(0.0, -half_height, 0.0),
            Vec3::new(0.0, half_height, 0.0),
            radius,
        )
    }

    /// A rounded hull.
    pub fn hull(points: Vec<Vec3>, radius: f32) -> Self {
        Self { points, radius }
    }

    /// Height of the shape's top above the body position.
    pub fn top(&self) -> f32 {
        let mut top = f32::MIN;
        for p in &self.points {
            top = det_max(top, p.y);
        }
        top + self.radius
    }

    fn place(&self, position: Vec3, out: &mut Vec<Vec3>) {
        out.clear();
        for p in &self.points {
            out.push(position + *p);
        }
    }
}

impl StateHash for MoverShape {
    fn hash_into(&self, mix: &mut Mix) {
        self.points.hash_into(mix);
        self.radius.hash_into(mix);
    }
}

impl DetState for MoverShape {
    const STATE_TAG: [u8; 8] = *b"mvshape\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.seq(&self.points, |w, p| {
            w.f32(p.x);
            w.f32(p.y);
            w.f32(p.z);
        });
        w.f32(self.radius);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let points = r.seq(|r| Ok(Vec3::new(r.f32()?, r.f32()?, r.f32()?)))?;
        Ok(Self {
            points,
            radius: r.f32()?,
        })
    }
}

/// A game's own plane rule: given a touched contact and the plane the raw rule built for it,
/// return the plane to solve against, or `None` to drop the contact.
///
/// Two hooks compare equal when their function addresses are equal ([`core::ptr::fn_addr_eq`]); the
/// same function may have different addresses in different codegen units, so equality is a hint,
/// never an identity test a simulation should branch on.
#[derive(Clone, Copy, Debug)]
pub struct PlaneHook(pub fn(&MoverContact, CollisionPlane, &SweptSlideParams) -> Option<CollisionPlane>);

impl PartialEq for PlaneHook {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

/// How a touched contact becomes a solver plane.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PlaneRule {
    /// The contact plane as found.
    Raw,
    /// Steep upward-facing planes (normal `y` in `[0, wall.wall_normal_y)`) become walls: the normal
    /// `n` is replaced by `normalize(h.x, wall.slide_rise, h.z)` with `h` the unit horizontal part of
    /// `n`, and the depth by `depth / (n . n')`, so pushing into a steep slope does not lift the
    /// body up it (`slide_rise` lets a wall lift it that many metres per metre of push). Floors,
    /// ceilings and overhangs stay raw. When the leveled solve would leave a raw plane deeper than
    /// the skin, the pass re-solves with raw planes.
    #[default]
    LevelWalls,
    /// The game's rule.
    Hook(PlaneHook),
}

impl PlaneRule {
    fn tag(self) -> u8 {
        match self {
            Self::Raw => 0,
            Self::LevelWalls => 1,
            Self::Hook(_) => 2,
        }
    }
}

/// Tuning for [`SweptSlide`]. Every constant of the mover is here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SweptSlideParams {
    /// Collide-solve-cast passes per move (Box3D's sample uses 5).
    pub move_iterations: u32,
    /// Plane-solver iterations per pass.
    pub solver_iterations: u32,
    /// Skin width, metres: the depth the shape may rest at inside a plane without being pushed.
    pub skin: f32,
    /// Plane-solver convergence: an iteration whose total push is below this ends the solve.
    pub solver_tolerance: f32,
    /// A pass that advances less than this, metres, ends the move.
    pub stop_distance: f32,
    /// The largest push any one plane may apply in a pass, metres ([`CollisionPlane::push_limit`]).
    pub max_push: f32,
    /// Wall angle and slide rise ([`TerrainWallParams::wall_normal_y`],
    /// [`TerrainWallParams::slide_rise`]) for [`PlaneRule::LevelWalls`], and the whole family for the
    /// terrain wall pass of [`SlideMover::slide`].
    pub wall: TerrainWallParams,
    /// How contacts become planes.
    pub plane_rule: PlaneRule,
    /// Ceiling and play-area bounds.
    pub limits: MoveLimits,
}

impl SweptSlideParams {
    /// Engine defaults: 5 passes, 20 solver iterations, a skin and tolerance of `2 * LINEAR_SLOP`
    /// (the cast may end `LINEAR_SLOP` inside a surface, so the skin is wider than that), a 1 cm stop
    /// distance, unlimited push, [`TerrainWallParams::REGIA`], [`PlaneRule::LevelWalls`] and no
    /// limits.
    pub const REGIA: SweptSlideParams = SweptSlideParams {
        move_iterations: 5,
        solver_iterations: 20,
        skin: 2.0 * LINEAR_SLOP,
        solver_tolerance: LINEAR_SLOP,
        stop_distance: 0.01,
        max_push: f32::MAX,
        wall: TerrainWallParams::REGIA,
        plane_rule: PlaneRule::LevelWalls,
        limits: MoveLimits::NONE,
    };
}

impl Default for SweptSlideParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for SweptSlideParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.move_iterations.hash_into(mix);
        self.solver_iterations.hash_into(mix);
        self.skin.hash_into(mix);
        self.solver_tolerance.hash_into(mix);
        self.stop_distance.hash_into(mix);
        self.max_push.hash_into(mix);
        self.wall.hash_into(mix);
        self.plane_rule.tag().hash_into(mix);
        self.limits.hash_into(mix);
    }
}

impl DetState for SweptSlideParams {
    const STATE_TAG: [u8; 8] = *b"swslidep";
    const STATE_VERSION: u32 = 1;

    /// A [`PlaneRule::Hook`] saves only its tag; loading it fails, since a function pointer cannot
    /// be restored. Set the hook again after loading.
    fn save(&self, w: &mut DetWriter) {
        w.u32(self.move_iterations);
        w.u32(self.solver_iterations);
        w.f32(self.skin);
        w.f32(self.solver_tolerance);
        w.f32(self.stop_distance);
        w.f32(self.max_push);
        self.wall.save(w);
        w.u8(self.plane_rule.tag());
        self.limits.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let move_iterations = r.u32()?;
        let solver_iterations = r.u32()?;
        let skin = r.f32()?;
        let solver_tolerance = r.f32()?;
        let stop_distance = r.f32()?;
        let max_push = r.f32()?;
        let wall = TerrainWallParams::load(r)?;
        let plane_rule = match r.u8()? {
            0 => PlaneRule::Raw,
            1 => PlaneRule::LevelWalls,
            2 => {
                return Err(DetStateError::bad_value(
                    "a plane hook cannot be restored; set it again",
                ));
            }
            t => return Err(DetStateError::bad_value(format_args!("plane rule {t}"))),
        };
        Ok(Self {
            move_iterations,
            solver_iterations,
            skin,
            solver_tolerance,
            stop_distance,
            max_push,
            wall,
            plane_rule,
            limits: MoveLimits::load(r)?,
        })
    }
}

/// What a [`SweptSlide::move_shape`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MoveReport {
    /// Final position.
    pub position: Vec3,
    /// Final velocity.
    pub velocity: Vec3,
    /// Passes run.
    pub passes: u32,
    /// Planes that pushed in the last pass.
    pub pushed: u32,
    /// Whether any pass's cast stopped short of its solved move.
    pub hit: bool,
    /// The most upward normal among the last pass's pushed planes with `y >= wall.wall_normal_y`
    /// (the shape is standing on it), or `None`.
    pub ground: Option<Vec3>,
    /// Whether a pushed plane faced down at least as steeply as a wall faces up (a ceiling), or the
    /// ceiling limit held the shape.
    pub ceiling: bool,
    /// Whether the last pass pushed against two planes that are not parallel (a crease or corner).
    pub crease: bool,
}

impl StateHash for MoveReport {
    fn hash_into(&self, mix: &mut Mix) {
        self.position.hash_into(mix);
        self.velocity.hash_into(mix);
        self.passes.hash_into(mix);
        self.pushed.hash_into(mix);
        self.hit.hash_into(mix);
        self.ground.hash_into(mix);
        self.ceiling.hash_into(mix);
        self.crease.hash_into(mix);
    }
}

/// Scratch buffers kept between moves so a move does not allocate once they have grown.
#[derive(Clone, Debug, Default)]
struct Scratch {
    world_points: Vec<Vec3>,
    contacts: Vec<MoverContact>,
    raw: Vec<CollisionPlane>,
    planes: Vec<CollisionPlane>,
    owner_velocity: Vec<Vec3>,
}

/// The buffers of a [`SweptSlide`], kept by a caller between movers ([`SweptSlide::into_parts`],
/// [`SweptSlide::with_scratch`]). Holds no simulation state.
#[derive(Clone, Debug, Default)]
pub struct SlideScratch(Scratch);

/// The swept collide-and-slide [`SlideMover`] (see the module docs): one [`MoverShape`] moving
/// through one [`MoverWorld`].
#[derive(Debug)]
pub struct SweptSlide<'w, W: MoverWorld + ?Sized> {
    /// The tuning.
    pub params: SweptSlideParams,
    /// The moving shape.
    pub shape: MoverShape,
    world: &'w W,
    scratch: Scratch,
    capture: TapRef<'w>,
    capture_id: u64,
}

/// Normals whose dot product is at least this count as parallel for the crease test.
const PARALLEL_DOT: f32 = 0.99;

impl<'w, W: MoverWorld + ?Sized> SweptSlide<'w, W> {
    /// A mover for `shape` through `world` with `params`.
    pub fn new(params: SweptSlideParams, shape: MoverShape, world: &'w W) -> Self {
        Self {
            params,
            shape,
            world,
            scratch: Scratch::default(),
            capture: TapRef(None),
            capture_id: 0,
        }
    }

    /// Report every move to `tap` as mover `id` while its CHARACTERS channel is on, or stop
    /// reporting with `None` (spec 15 "Capture hook").
    pub fn set_capture(&mut self, tap: Option<&'w dyn QueryTap>, id: u64) {
        self.capture = TapRef(tap);
        self.capture_id = id;
    }

    fn report_move(&self, position: Vec3, velocity: Vec3, target: Vec3, report: &MoveReport) {
        if let Some(tap) = self.capture.wants(CaptureChannels::CHARACTERS) {
            tap.capture_character_move(&CharacterMoveRecord {
                id: self.capture_id,
                start: v3(position),
                velocity: v3(velocity),
                target: v3(target),
                end: v3(report.position),
                end_velocity: v3(report.velocity),
                hit: report.hit,
                grounded: report.ground.is_some(),
                passes: report.passes,
            });
        }
    }

    /// The world the mover sweeps through.
    pub fn world(&self) -> &'w W {
        self.world
    }

    /// Point the mover at another world (the next tick's snapshot).
    pub fn set_world(&mut self, world: &'w W) {
        self.world = world;
    }

    /// A mover that reuses `scratch` from an earlier mover ([`SweptSlide::into_parts`]), so a caller
    /// that builds a mover per tick (a borrowed world that lives one tick) does not allocate once the
    /// buffers have grown. The scratch holds no state: a move starts from cleared buffers either way.
    /// Like [`SweptSlide::new`], the mover starts with no capture tap ([`SweptSlide::set_capture`]).
    pub fn with_scratch(
        params: SweptSlideParams,
        shape: MoverShape,
        world: &'w W,
        scratch: SlideScratch,
    ) -> Self {
        Self {
            params,
            shape,
            world,
            scratch: scratch.0,
            capture: TapRef(None),
            capture_id: 0,
        }
    }

    /// The shape and the grown scratch buffers, for the next [`SweptSlide::with_scratch`].
    pub fn into_parts(self) -> (MoverShape, SlideScratch) {
        (self.shape, SlideScratch(self.scratch))
    }

    /// Move the shape from `position` toward `target` and clip `velocity` (see the module docs).
    pub fn move_shape(&mut self, position: Vec3, velocity: Vec3, target: Vec3) -> MoveReport {
        let report = self.run(position, velocity, target, None);
        self.report_move(position, velocity, target, &report);
        report
    }

    /// [`SweptSlide::move_shape`], appending the position after every pass to `trace` (and the
    /// limit-clamped end when the limits moved it). The straight legs between `position` and the
    /// traced points are the path the shape swept.
    pub fn move_shape_traced(
        &mut self,
        position: Vec3,
        velocity: Vec3,
        target: Vec3,
        trace: &mut Vec<Vec3>,
    ) -> MoveReport {
        let report = self.run(position, velocity, target, Some(trace));
        self.report_move(position, velocity, target, &report);
        report
    }

    fn run(
        &mut self,
        position: Vec3,
        velocity: Vec3,
        target: Vec3,
        mut trace: Option<&mut Vec<Vec3>>,
    ) -> MoveReport {
        let params = self.params;
        let top = self.shape.top();
        let mut pos = position;
        let mut report = MoveReport::default();
        let mut s = core::mem::take(&mut self.scratch);
        s.planes.clear();
        s.owner_velocity.clear();
        let mut pass = 0u32;
        while pass < params.move_iterations {
            pass += 1;
            self.shape.place(pos, &mut s.world_points);
            let mover = QueryShape {
                points: &s.world_points,
                radius: self.shape.radius,
            };
            s.contacts.clear();
            self.world.collide(&mover, &mut s.contacts);

            s.raw.clear();
            s.planes.clear();
            s.owner_velocity.clear();
            for contact in &s.contacts {
                let depth = -mover_separation(&mover, &contact.plane);
                let raw = CollisionPlane {
                    push_limit: params.max_push,
                    ..CollisionPlane::rigid(contact.plane.normal, depth)
                };
                s.raw.push(raw);
                let plane = match params.plane_rule {
                    PlaneRule::Raw => Some(raw),
                    PlaneRule::LevelWalls => Some(level_wall(raw, &params.wall)),
                    PlaneRule::Hook(PlaneHook(hook)) => hook(contact, raw, &params),
                };
                if let Some(plane) = plane {
                    s.planes.push(plane);
                    s.owner_velocity.push(contact.body.velocity);
                }
            }
            limit_planes(&params, pos, top, &mut s.planes, &mut s.owner_velocity);

            let wanted = target - pos;
            let mut delta = solve_planes(
                wanted,
                &mut s.planes,
                params.solver_iterations,
                params.skin,
                params.solver_tolerance,
            )
            .translation;
            if matches!(params.plane_rule, PlaneRule::LevelWalls)
                && guard_fraction(&s.raw, delta, params.skin) < 1.0
            {
                // The leveled planes let the move cut into a raw plane: solve the raw planes.
                s.planes.clear();
                s.owner_velocity.clear();
                s.planes.extend_from_slice(&s.raw);
                for contact in &s.contacts {
                    s.owner_velocity.push(contact.body.velocity);
                }
                limit_planes(&params, pos, top, &mut s.planes, &mut s.owner_velocity);
                delta = solve_planes(
                    wanted,
                    &mut s.planes,
                    params.solver_iterations,
                    params.skin,
                    params.solver_tolerance,
                )
                .translation;
            }
            let guard = guard_fraction(&s.raw, delta, params.skin);
            delta = guard * delta;

            let fraction = if delta.length_squared() > 0.0 {
                det_clamp(self.world.cast(&mover, delta), 0.0, 1.0)
            } else {
                1.0
            };
            if fraction < 1.0 {
                report.hit = true;
            }
            let step = fraction * delta;
            pos += step;
            if let Some(trace) = trace.as_deref_mut() {
                trace.push(pos);
            }
            if step.length_squared() < params.stop_distance * params.stop_distance {
                break;
            }
        }

        // Velocity: remove the part into each pushing plane, relative to its owner's velocity.
        let mut v = velocity;
        let mut pushed = 0u32;
        let mut ground: Option<Vec3> = None;
        let mut ceiling = false;
        let mut crease = false;
        let mut first_normal: Option<Vec3> = None;
        for (plane, owner) in s.planes.iter().zip(&s.owner_velocity) {
            if plane.push == 0.0 || !plane.clip_velocity {
                continue;
            }
            pushed += 1;
            let n = plane.normal;
            let rel = v - *owner;
            v = rel - det_min(0.0, rel.dot(n)) * n + *owner;
            if n.y >= params.wall.wall_normal_y && ground.is_none_or(|g| n.y > g.y) {
                ground = Some(n);
            }
            if n.y <= -params.wall.wall_normal_y {
                ceiling = true;
            }
            match first_normal {
                None => first_normal = Some(n),
                Some(f) if f.dot(n) < PARALLEL_DOT => crease = true,
                Some(_) => {}
            }
        }
        let mut end = pos;
        if params.limits.clamp_move(position, &mut end, &mut v, top) {
            if params.limits.ceiling.is_some_and(|c| end.y + top >= c) {
                ceiling = true;
            }
            pos = end;
            if let Some(trace) = trace {
                trace.push(pos);
            }
        }
        self.scratch = s;
        report.position = pos;
        report.velocity = v;
        report.passes = pass;
        report.pushed = pushed;
        report.ground = ground;
        report.ceiling = ceiling;
        report.crease = crease;
        report
    }
}

/// [`PlaneRule::LevelWalls`] for one plane.
fn level_wall(raw: CollisionPlane, wall: &TerrainWallParams) -> CollisionPlane {
    let n = raw.normal;
    if n.y < 0.0 || n.y >= wall.wall_normal_y {
        return raw;
    }
    let h = sqrt(n.x * n.x + n.z * n.z);
    if h <= 0.0 {
        return raw;
    }
    let leveled = Vec3::new(n.x / h, wall.slide_rise, n.z / h).normalize();
    let cos = n.dot(leveled);
    if cos <= 0.0 {
        return raw;
    }
    CollisionPlane {
        normal: leveled,
        offset: raw.offset / cos,
        ..raw
    }
}

/// The ceiling and bounds as solver planes. A limit the body already sits outside gets depth `0`,
/// so it stops the body going further out without pulling it back in.
fn limit_planes(
    params: &SweptSlideParams,
    pos: Vec3,
    top: f32,
    planes: &mut Vec<CollisionPlane>,
    owners: &mut Vec<Vec3>,
) {
    let mut add = |normal: Vec3, depth: f32| {
        planes.push(CollisionPlane {
            push_limit: params.max_push,
            ..CollisionPlane::rigid(normal, det_min(depth, 0.0))
        });
        owners.push(Vec3::ZERO);
    };
    if let Some(ceiling) = params.limits.ceiling {
        add(-Vec3::Y, pos.y + top - ceiling);
    }
    if let BoundsRule::ClampXZ { min, max } = params.limits.bounds {
        add(Vec3::X, min[0] - pos.x);
        add(-Vec3::X, pos.x - max[0]);
        add(Vec3::Z, min[1] - pos.z);
        add(-Vec3::Z, pos.z - max[1]);
    }
}

/// The largest fraction of `delta` that leaves every raw plane no deeper than `skin`, or no deeper
/// than it started when it started deeper: for each plane moved into (`n . delta < 0`),
/// `t <= det_max(0, skin - offset) / -(n . delta)`, minimum over planes in slice order, clamped to
/// `[0, 1]`.
fn guard_fraction(raw: &[CollisionPlane], delta: Vec3, skin: f32) -> f32 {
    let mut t = 1.0f32;
    for plane in raw {
        let into = plane.normal.dot(delta);
        if into >= 0.0 {
            continue;
        }
        if into - plane.offset >= -skin {
            continue;
        }
        t = det_min(t, det_max(0.0, skin - plane.offset) / -into);
    }
    det_clamp(t, 0.0, 1.0)
}

impl<W: MoverWorld + ?Sized> SlideMover for SweptSlide<'_, W> {
    /// The terrain wall pass first ([`terrain_wall_slide`] with [`SweptSlideParams::wall`], from
    /// `body.start` toward `body.position`), then the swept move from `body.start` toward the
    /// terrain-allowed end. When the swept move ends elsewhere, the terrain pass runs again on that
    /// end and, if it pulls the end back, the pulled-back end is clamped to
    /// [`SweptSlideParams::limits`] and a final cast from the start limits it to the swept path.
    /// `body.rest` feeds the terrain pass only; `body.speed_cap` caps the final horizontal speed.
    fn slide<G: SlideGround + ?Sized>(&mut self, ground: &G, body: &mut SlideBody) -> SlideOutcome {
        let start = body.start;
        let v_in = body.velocity;
        let terrain = terrain_wall_slide(ground, body, &self.params.wall);
        let target = body.position;
        let report = self.move_shape(start, body.velocity, target);
        let mut end = report.position;
        let mut v = report.velocity;
        let mut branch = terrain.branch;
        if end != target {
            let mut again = SlideBody {
                start,
                position: end,
                velocity: v,
                rest: body.rest,
                speed_cap: body.speed_cap,
            };
            let second = terrain_wall_slide(ground, &mut again, &self.params.wall);
            if second.branch != SlideBranch::Clear {
                // A slide along a terrain wall can carry the end back out of a limit the swept move
                // held. Clamp it first: the limits widened to include the start form a box, so the
                // whole cast segment from the start stays inside them.
                self.params.limits.clamp_move(
                    start,
                    &mut again.position,
                    &mut again.velocity,
                    self.shape.top(),
                );
                self.shape.place(start, &mut self.scratch.world_points);
                let mover = QueryShape {
                    points: &self.scratch.world_points,
                    radius: self.shape.radius,
                };
                let path = again.position - start;
                let t = det_clamp(self.world.cast(&mover, path), 0.0, 1.0);
                end = start + t * path;
                v = again.velocity;
            }
            if branch == SlideBranch::Clear {
                branch = if report.crease {
                    SlideBranch::Crease
                } else {
                    SlideBranch::Slide
                };
            }
        }
        let cap = body.speed_cap;
        let flat = sqrt(v.x * v.x + v.z * v.z);
        if flat > cap {
            v.x *= cap / flat;
            v.z *= cap / flat;
        }
        let (floor, gradient, tilt) = ground.floor_and_tilt_after_motion(start.to_array(), end.to_array());
        let removed = v_in - v;
        body.position = end;
        body.velocity = v;
        SlideOutcome {
            hit_speed: det_max(terrain.hit_speed, sqrt(removed.length_squared())),
            floor,
            gradient,
            tilt,
            branch,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::mover_world::{ConvexPiece, ConvexSet, EmptyMoverWorld, MoverBody};

    #[test]
    fn empty_world_moves_to_target() {
        let world = EmptyMoverWorld;
        let mut m = SweptSlide::new(SweptSlideParams::REGIA, MoverShape::sphere(0.5), &world);
        let r = m.move_shape(Vec3::ZERO, Vec3::X, Vec3::new(2.0, 0.0, 1.0));
        assert_eq!(r.position, Vec3::new(2.0, 0.0, 1.0));
        assert_eq!(r.velocity, Vec3::X);
        assert!(!r.hit);
    }

    #[test]
    fn wall_stops_and_slides() {
        let mut set = ConvexSet::new();
        set.add(ConvexPiece::cuboid(
            Vec3::new(3.0, 0.0, 0.0),
            Vec3::new(0.5, 5.0, 5.0),
            MoverBody::fixed(1),
        ))
        .expect("wall");
        let world = set.mover_world();
        let mut m = SweptSlide::new(SweptSlideParams::REGIA, MoverShape::sphere(0.5), &world);
        let mut pos = Vec3::ZERO;
        let v = Vec3::new(4.0, 0.0, 4.0);
        for _ in 0..30 {
            let r = m.move_shape(pos, v, pos + (1.0 / 30.0) * v);
            pos = r.position;
        }
        assert!(pos.x <= 2.0 + 2.0 * LINEAR_SLOP, "x {}", pos.x);
        assert!(pos.x > 1.9, "x {}", pos.x);
        assert!(pos.z > 3.9, "z {}", pos.z);
    }

    #[test]
    fn limits_hold_the_shape() {
        let world = EmptyMoverWorld;
        let params = SweptSlideParams {
            limits: MoveLimits {
                ceiling: Some(2.0),
                bounds: BoundsRule::ClampXZ {
                    min: [-1.0, -1.0],
                    max: [1.0, 1.0],
                },
            },
            ..SweptSlideParams::REGIA
        };
        let mut m = SweptSlide::new(params, MoverShape::sphere(0.5), &world);
        let r = m.move_shape(Vec3::ZERO, Vec3::new(5.0, 5.0, 0.0), Vec3::new(3.0, 3.0, 0.5));
        assert_eq!(r.position, Vec3::new(1.0, 1.5, 0.5));
        assert_eq!(r.velocity, Vec3::ZERO);
        assert!(r.ceiling);
    }

    /// A terrain cliff rising steeply where `z - 0.3 x > 0.1`, flat ground at `y = 0` elsewhere. Its
    /// downhill face normal has a `+x` part, so a slide along it gains `x`.
    struct SlantedCliff;

    impl SlantedCliff {
        const STEEP: f32 = 20.0;
    }

    impl SlideGround for SlantedCliff {
        fn floor(&self, p: [f32; 3]) -> (f32, [f32; 2]) {
            let over = p[2] - 0.3 * p[0] - 0.1;
            if over > 0.0 {
                (Self::STEEP * over, [-0.3 * Self::STEEP, Self::STEEP])
            } else {
                (0.0, [0.0, 0.0])
            }
        }

        fn floor_after_motion(&self, _from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2]) {
            self.floor(to)
        }

        fn floor_and_tilt_after_motion(&self, _from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2], [f32; 2]) {
            let (h, g) = self.floor(to);
            (h, g, g)
        }
    }

    #[test]
    fn slide_holds_the_limits_after_the_second_terrain_pass() {
        // The swept move stops at the x bound; the terrain pass on that end meets the cliff and
        // slides along it, which carries the end back past the bound.
        let world = EmptyMoverWorld;
        let params = SweptSlideParams {
            limits: MoveLimits {
                ceiling: None,
                bounds: BoundsRule::ClampXZ {
                    min: [-10.0, -10.0],
                    max: [1.0, 10.0],
                },
            },
            ..SweptSlideParams::REGIA
        };
        let mut m = SweptSlide::new(params, MoverShape::sphere(0.5), &world);
        let mut body = SlideBody {
            start: Vec3::ZERO,
            position: Vec3::new(3.0, 0.0, 0.5),
            velocity: Vec3::new(180.0, 0.0, 30.0),
            rest: None,
            speed_cap: f32::MAX,
        };
        let out = m.slide(&SlantedCliff, &mut body);
        assert_eq!(out.branch, SlideBranch::Slide);
        assert!(body.position.x <= 1.0, "past the x bound: {:?}", body.position);
        assert!(
            body.velocity.x <= 0.0,
            "velocity out of the x bound: {:?}",
            body.velocity
        );
        assert!(
            body.position.z > 0.1,
            "the slide along the cliff was lost: {:?}",
            body.position
        );
    }

    #[test]
    fn params_round_trip_and_hook_refuses_to_load() {
        let params = SweptSlideParams {
            skin: 0.02,
            plane_rule: PlaneRule::Raw,
            ..SweptSlideParams::REGIA
        };
        let bytes = crate::state::snapshot(&params, 7).expect("save");
        let (tick, back): (u64, SweptSlideParams) = crate::state::restore(&bytes).expect("load");
        assert_eq!((tick, back), (7, params));
        let hooked = SweptSlideParams {
            plane_rule: PlaneRule::Hook(PlaneHook(|_, plane, _| Some(plane))),
            ..SweptSlideParams::REGIA
        };
        let bytes = crate::state::snapshot(&hooked, 7).expect("save");
        assert!(crate::state::restore::<SweptSlideParams>(&bytes).is_err());
    }
}
