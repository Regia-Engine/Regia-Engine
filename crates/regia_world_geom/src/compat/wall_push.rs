// SPDX-License-Identifier: MPL-2.0

//! The disc wall push mover: [`DiscWallPush`], the position-write variant of
//! [`regia_phys_core::motion::SlideMover`] that hover hulls of the compat layer move with.
//!
//! # What it is
//!
//! A hull is a disc of `radius_m` in plan riding at `altitude` over the floor under it. Each tick its
//! controller moves it, and [`DiscWallPush::step_hull`] then rewrites the end position by these rules,
//! in this order:
//!
//! 1. **Wall rule** ([`WallRule::SnapBack`]): the floor under the end, asked at the body's height
//!    (`floor(end.x, end.z, end.y)`), rising more than [`LedgeRule::hull_wall_m`] over the body sends
//!    the body back to its last position in plan and zeroes its horizontal speed; the floor is then
//!    read at the last position. With no last position (a first tick) the rule waits a tick.
//! 2. **Passage hold**: with the tunnels armed, a hull too wide for the passage
//!    ([`fits_passage`]) over a tunnel floor (asked at the body's height) goes back to its last plan
//!    position (its current one on a first tick), loses its horizontal speed and the floor is read
//!    there.
//! 3. **Ledge rule** ([`LedgeRule::keep_height`]): when the floor moved by more than
//!    [`LedgeRule::ledge_m`] from the floor the body rode (`end.y - altitude`), the body keeps its
//!    height: `lifted = max(end.y - floor, 0)` becomes its altitude and its remembered floor, a body
//!    that met a floor over it (`lifted == 0`) keeps only upward spring speed, and `y = floor +
//!    lifted`. Otherwise `y = floor + altitude`.
//! 4. **Crest clamp** (when the caller passes a ceiling altitude): an altitude over it is cut to it,
//!    the spring speed keeps only its downward part and `y = floor + ceiling`.
//! 5. **Passage confine** (tunnels armed): a hull too wide for the passage is held as in step 2, now
//!    asked at its new height, except that its height and the floor are not read again: it keeps the
//!    `y` of step 3 or 4, and the step returns the floor under the plan position it was held from.
//!    A hull that fits has its disc, clamped to
//!    [`WallPushParams::clamp_min_m`]`..=`[`WallPushParams::clamp_max_m`], pushed off the walls in the
//!    height band [`WallPushParams::band_m`] and its centre capped under the lid of its span
//!    ([`crate::compat::state::TunnelsState::confine_disc`]); a lid that lowered it sets its
//!    altitude to the new height over the floor and keeps only downward spring speed.
//! 6. **Move limits** ([`regia_phys_core::motion::MoveLimits`]): the world ceiling, then the play-area
//!    bounds, shared with [`regia_phys_core::motion::SweptSlide`], clamp the end against the move from
//!    the last position. The default ([`MoveLimits::NONE`]) leaves every bit of steps 1 to 5 as it is.
//!
//! The kinematic ground pass ([`ground_pass`]), the crest clamp of a body the hover chain did not
//! move ([`crest_clamp`]), the hull slide along a wall ([`hull_slide`]) and the pace clamp
//! ([`pace_clamp`]) are the pure pieces a host runs around it.
//!
//! # Where it may be used
//!
//! `DiscWallPush` is for controller bodies only: a hull or a character a controller drives, never a
//! dynamic body of the Soft Step world. No joint and no rigid contact is solved at position level by
//! it. It writes positions: a fast body whose move ends past a thin wall keeps going (it is not
//! swept), a body can be moved further than its speed allows (the walls push without a cap) and a
//! body can be put back where it was in one tick. It is therefore off by default and exempt from the
//! no-teleport acceptance number. [`regia_phys_core::motion::SweptSlide`] is the default mover and the
//! fix for all three; pick `DiscWallPush` only to reproduce a host whose rules it is.
//! [`HullMover`] is one [`SlideMover`] for either, picked by a [`MoverVariant`] setting whose
//! default is the swept mover. Both variants clamp to the same [`MoveLimits`] last and read floors
//! through the same [`SlideGround`].
//!
//! All arithmetic is `f32` with the deterministic `det_*` helpers and `regia_detsim::math::sqrt`,
//! so a step gives the same bits on every target.

use regia_detsim::float::{det_clamp, det_max, det_min};
use regia_detsim::math;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::{
    MoveLimits, MoverWorld, SlideBody, SlideBranch, SlideGround, SlideMover, SlideOutcome, SweptSlide,
};
use regia_phys_core::state::{DetReader, DetState, DetStateError, DetWriter};

use crate::compat::hover_ground::{GroundDelta, sample_move_floor};
use crate::compat::sampler::{FloorSurface, TerrainSampler};
use crate::compat::state::{TunnelsState, hull_fits_passage, passage_hold_xz, tunnels_arm_active};

/// How the walls of a passage push a hull's disc, and how a blocked hull slides along a wall.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WallPushParams {
    /// The wall band, metres: walls whose height meets `floor + band_m[0] ..= max(y, floor) +
    /// band_m[1]` push the disc; a wall wholly under the band (a kerb) or over it (a roof beam) does
    /// not.
    pub band_m: [f32; 2],
    /// The smallest disc radius the walls push, metres.
    pub clamp_min_m: f32,
    /// The largest disc radius the walls push, metres: a wider hull is pushed as a disc of this size.
    pub clamp_max_m: f32,
    /// The gap kept between a hull's centre and the lid of its span, metres; `None` keeps the
    /// clamped disc radius.
    pub lid_gap_m: Option<f32>,
    /// The share of the speed into a wall a blocked hull keeps along it ([`hull_slide`]).
    pub slide_keep: f32,
    /// The side a head-on hull slides to ([`hull_slide`]): `1.0` or `-1.0`.
    pub slide_bias: f32,
}

/// The floor-step rules of [`DiscWallPush`]: when a step in the floor is a wall, and when the body
/// keeps its height over it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LedgeRule {
    /// A floor change over this in one tick is a ledge, metres: the body keeps its height.
    pub ledge_m: f32,
    /// A floor rising more than this over the body in one tick is a wall, metres
    /// ([`WallRule::SnapBack`]).
    pub hull_wall_m: f32,
    /// Whether a ledge keeps the body's height. `false` regrounds it at its altitude on any step.
    pub keep_height: bool,
}

/// What a hull meeting a wall step ([`LedgeRule::hull_wall_m`]) does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WallRule {
    /// Back to its last plan position, horizontal speed zeroed.
    #[default]
    SnapBack,
}

/// The widest passage a hull may enter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PassageRule {
    /// The widest passage span, metres: a hull whose diameter is wider is held at the mouth.
    pub max_m: f32,
}

/// The settings of a [`DiscWallPush`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiscWallPushParams {
    /// The hull's collision disc radius, metres: finite and positive
    /// ([`crate::compat::state::validate_hull_size`]); a hull outside that contract never fits a
    /// passage.
    pub radius_m: f32,
    /// The wall push and the hull slide.
    pub wall: WallPushParams,
    /// The ledge and wall steps.
    pub ledge: LedgeRule,
    /// What a wall step does.
    pub wall_rule: WallRule,
    /// The passage size.
    pub passage: PassageRule,
    /// The world ceiling and play-area bounds, applied last. The hull's top is taken as `radius_m`
    /// over its position.
    pub limits: MoveLimits,
}

impl DiscWallPushParams {
    /// Regia's defaults: a 1 m hull, walls pushed in a 0.25 m to 1.5 m band, discs of 0.1 m to 8 m,
    /// ledges over 0.5 m kept, walls over 2 m, passages up to 16 m, no limits.
    pub const REGIA: Self = Self {
        radius_m: 1.0,
        wall: WallPushParams {
            band_m: [0.25, 1.5],
            clamp_min_m: 0.1,
            clamp_max_m: 8.0,
            lid_gap_m: None,
            slide_keep: 0.5,
            slide_bias: 1.0,
        },
        ledge: LedgeRule {
            ledge_m: 0.5,
            hull_wall_m: 2.0,
            keep_height: true,
        },
        wall_rule: WallRule::SnapBack,
        passage: PassageRule { max_m: 16.0 },
        limits: MoveLimits::NONE,
    };

    /// Fixture values: the settings of the compat contract (C11), under which [`DiscWallPush`]
    /// reproduces its reference host bit for bit. Not a default; a test and a host that ships those
    /// rules set them.
    pub fn compat_fixture() -> Self {
        Self {
            radius_m: crate::compat::state::UNIT_COLLISION_RADIUS_M,
            wall: WallPushParams {
                band_m: [0.5, 2.0],
                clamp_min_m: 0.3,
                clamp_max_m: 6.0,
                lid_gap_m: Some(crate::compat::state::UNIT_COLLISION_RADIUS_M),
                slide_keep: 0.6,
                slide_bias: 1.0,
            },
            ledge: LedgeRule {
                ledge_m: 0.75,
                hull_wall_m: 2.5,
                keep_height: true,
            },
            wall_rule: WallRule::SnapBack,
            passage: PassageRule { max_m: 22.0 },
            limits: MoveLimits::NONE,
        }
    }
}

impl Default for DiscWallPushParams {
    fn default() -> Self {
        Self::REGIA
    }
}

/// The ground pass of a body the hover chain did not ground ([`ground_pass`]) and the crest clamp
/// ([`crest_clamp`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroundPassParams {
    /// The most a kinematic body sinks in one tick over a floor that dropped away, metres.
    pub kinematic_fall_m: f32,
    /// The most a resting body's altitude bleeds back toward its rest height in one tick, metres.
    pub bleed_step_m: f32,
    /// A body within this of its rest height does not bleed, metres.
    pub bleed_margin_m: f32,
    /// A body on foot drops off a floor falling more than this, metres.
    pub step_down_m: f32,
    /// The most a crest lifts a body over its rest height, metres ([`crest_clamp`]).
    pub crest_air_m: f32,
}

impl GroundPassParams {
    /// Regia's defaults.
    pub const REGIA: Self = Self {
        kinematic_fall_m: 0.4,
        bleed_step_m: 0.4,
        bleed_margin_m: 0.05,
        step_down_m: 0.4,
        crest_air_m: 1.5,
    };

    /// Fixture values: the settings of the compat contract (C11). Not a default.
    pub fn compat_fixture() -> Self {
        Self {
            kinematic_fall_m: 0.5,
            bleed_step_m: 0.5,
            bleed_margin_m: 0.02,
            step_down_m: crate::compat::onfoot::PILOT_STEP_DOWN_M,
            crest_air_m: 1.8,
        }
    }
}

impl Default for GroundPassParams {
    fn default() -> Self {
        Self::REGIA
    }
}

/// The state of a hull [`DiscWallPush`] moves.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WallPushBody {
    /// The position the controller moved it to; rewritten by the step.
    pub position: [f32; 3],
    /// Velocity, metres per second; `velocity[1]` is the hover spring's vertical speed.
    pub velocity: [f32; 3],
    /// Height over the floor it rides, metres.
    pub altitude: f32,
    /// The floor it last rode over a ledge, or `None`.
    pub prev_terrain: Option<f32>,
}

/// What the floor under a body the hover chain did not ground is, and what kind of body it is
/// ([`ground_pass`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KinematicGround {
    /// The floor under the body, metres.
    pub floor_y: f32,
    /// Whether the tunnels are armed.
    pub armed: bool,
    /// Whether the hover chain drives the body.
    pub hover_driven: bool,
    /// Whether the body is on foot.
    pub on_foot: bool,
    /// Whether the body is airborne on a jet.
    pub jet_air: bool,
    /// Whether the body's altitude bleeds toward its rest height (a grounded hull at rest).
    pub bleeds: bool,
    /// The body's rest height over the floor, metres.
    pub rest_altitude_m: f32,
}

/// True when a disc of `radius` fits the passage: its diameter is no wider than [`PassageRule::max_m`]
/// ([`hull_fits_passage`]; a size outside the contract never fits).
#[inline]
pub fn fits_passage(radius: f32, rule: PassageRule) -> bool {
    hull_fits_passage(radius, rule.max_m)
}

/// Turn the horizontal velocity `v` of a hull blocked by a wall with plan normal `(nx, nz)` along the
/// wall, so it slides instead of stopping.
///
/// `blocked` is the speed the wall removed. Op order: tangent `t = (-nz, nx)`; `along = v.x * t.x +
/// v.z * t.z`; the side is the sign of `along`, or `bias` when `|along| <= 0.05`; `kept = keep *
/// blocked`; `target = side * sqrt(along * along + kept * kept)`; `v.xz += t * (target - along)`.
/// `v[1]` is untouched.
pub fn hull_slide(v: &mut [f32; 3], nx: f32, nz: f32, blocked: f32, keep: f32, bias: f32) {
    let (tx, tz) = (-nz, nx);
    let along = v[0] * tx + v[2] * tz;
    let side = if along.abs() > 0.05 { along.signum() } else { bias };
    let kept = keep * blocked;
    let target = side * math::sqrt(along * along + kept * kept);
    let delta = target - along;
    v[0] += tx * delta;
    v[2] += tz * delta;
}

/// [`hull_slide`] when the wall removed speed (`blocked > 0`); otherwise `v` is untouched.
pub fn hull_slide_tangent(v: &mut [f32; 3], nx: f32, nz: f32, blocked: f32, keep: f32, bias: f32) {
    if blocked > 0.0 {
        hull_slide(v, nx, nz, blocked, keep, bias);
    }
}

/// Hold the plan move `before -> p` to `cap` metres: a longer move is scaled back along its line
/// (`k = cap / sqrt(dx * dx + dz * dz)`, `p.xz = before.xz + d * k`). `p[1]` is untouched.
pub fn pace_clamp(before: [f32; 3], p: &mut [f32; 3], cap: f32) {
    let (dx, dz) = (p[0] - before[0], p[2] - before[2]);
    let moved = math::sqrt(dx * dx + dz * dz);
    if moved > cap {
        let k = cap / moved;
        p[0] = before[0] + dx * k;
        p[2] = before[2] + dz * k;
    }
}

/// The ground pass of a body the hover chain did not ground (a kinematic mover, a body on foot):
/// puts it on `g.floor_y`. The ridden floor is `y - altitude`. In order, the first that applies:
///
/// 1. Tunnels armed, not hover-driven, the floor dropped more than [`LedgeRule::ledge_m`]: the body
///    sinks at most [`GroundPassParams::kinematic_fall_m`] (`y = max(floor + altitude, y - fall)`,
///    altitude follows).
/// 2. [`LedgeRule::keep_height`] and either a body on foot, not on a jet, whose floor dropped more
///    than [`GroundPassParams::step_down_m`], or a hover-driven body (tunnels armed or on a jet) whose
///    floor moved more than [`LedgeRule::ledge_m`]: it keeps its height, as the ledge rule of
///    [`DiscWallPush::step_hull`].
/// 3. Otherwise it rides at its altitude; a bleeding body ([`KinematicGround::bleeds`], neither
///    hover-driven nor on foot) more than [`GroundPassParams::bleed_margin_m`] over its rest height
///    first sinks [`GroundPassParams::bleed_step_m`] toward it (never under it).
pub fn ground_pass(
    params: &GroundPassParams,
    ledge: &LedgeRule,
    body: &mut WallPushBody,
    g: &KinematicGround,
) {
    let hint_y = body.position[1];
    let altitude = body.altitude;
    let prev_floor = hint_y - altitude;
    let floor_y = g.floor_y;
    let foot_drop = g.on_foot && !g.jet_air && floor_y < prev_floor - params.step_down_m;
    if g.armed && !g.hover_driven && floor_y < prev_floor - ledge.ledge_m {
        let y = det_max(floor_y + altitude, hint_y - params.kinematic_fall_m);
        body.altitude = y - floor_y;
        body.position[1] = y;
    } else if ledge.keep_height
        && (foot_drop
            || (g.hover_driven && (g.armed || g.jet_air) && (floor_y - prev_floor).abs() > ledge.ledge_m))
    {
        keep_height(body, hint_y, floor_y);
    } else {
        let mut altitude = altitude;
        if !g.hover_driven && !g.on_foot && g.bleeds {
            let rest = g.rest_altitude_m;
            if altitude > rest + params.bleed_margin_m {
                altitude = det_max(altitude - params.bleed_step_m, rest);
                body.altitude = altitude;
            }
        }
        body.position[1] = floor_y + altitude;
    }
}

/// Hold a body's altitude to [`GroundPassParams::crest_air_m`] over `rest_altitude`: an altitude over
/// that ceiling is cut to it, the spring speed keeps only its downward part and `y = floor_y +
/// ceiling`.
pub fn crest_clamp(params: &GroundPassParams, body: &mut WallPushBody, floor_y: f32, rest_altitude: f32) {
    clamp_altitude(body, floor_y, rest_altitude + params.crest_air_m);
}

fn clamp_altitude(body: &mut WallPushBody, floor_y: f32, ceiling: f32) {
    if body.altitude > ceiling {
        body.altitude = ceiling;
        body.velocity[1] = det_min(body.velocity[1], 0.0);
        body.position[1] = floor_y + ceiling;
    }
}

/// The ledge rule's keep-height branch: the body stays at `hint_y` over `floor_y`, or is lifted by a
/// floor over it.
fn keep_height(body: &mut WallPushBody, hint_y: f32, floor_y: f32) {
    let lifted = det_max(hint_y - floor_y, 0.0);
    body.altitude = lifted;
    body.prev_terrain = Some(floor_y);
    if lifted == 0.0 {
        body.velocity[1] = det_max(body.velocity[1], 0.0);
    }
    body.position[1] = floor_y + lifted;
}

/// The compat layer's floor as a [`SlideGround`]: [`sample_move_floor`] over a terrain, a tunnel
/// state and a ground delta (craters).
///
/// `floor(p)` is the move floor under `(p.x, p.z)` for a body at `p.y`; `floor_after_motion(from,
/// to)` is `floor(to)`. The compat floor carries no gradient or tilt: both are reported as zero.
#[derive(Clone, Copy, Debug)]
pub struct CompatSlideGround<'a, N, D> {
    terrain: Option<&'a TerrainSampler>,
    tunnels: &'a TunnelsState<N>,
    delta: &'a D,
}

impl<'a, N, D: GroundDelta> CompatSlideGround<'a, N, D> {
    /// The floor of `terrain`, `tunnels` and `delta`.
    pub fn new(terrain: Option<&'a TerrainSampler>, tunnels: &'a TunnelsState<N>, delta: &'a D) -> Self {
        Self {
            terrain,
            tunnels,
            delta,
        }
    }
}

impl<N, D: GroundDelta> SlideGround for CompatSlideGround<'_, N, D> {
    fn floor(&self, p: [f32; 3]) -> (f32, [f32; 2]) {
        (
            sample_move_floor(self.terrain, self.tunnels, self.delta, p[0], p[2], p[1]),
            [0.0; 2],
        )
    }

    fn floor_after_motion(&self, _from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2]) {
        self.floor(to)
    }

    fn floor_and_tilt_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2], [f32; 2]) {
        let (floor, gradient) = self.floor_after_motion(from, to);
        (floor, gradient, [0.0; 2])
    }
}

/// The disc wall push mover: the position-write [`SlideMover`] of the compat layer's hover hulls.
/// See the [module docs](self) for the rules, their order and where it may be used.
///
/// The `ground` a step is given supplies the floor (with its craters); the walls, the lid and the
/// passage hold come from the terrain and tunnel state the mover was built over. Both must be the
/// same world.
#[derive(Clone, Copy, Debug)]
pub struct DiscWallPush<'w, N = ()> {
    /// The settings.
    pub params: DiscWallPushParams,
    terrain: Option<&'w TerrainSampler>,
    tunnels: &'w TunnelsState<N>,
}

impl<'w, N> DiscWallPush<'w, N> {
    /// A mover with `params` over `terrain` and `tunnels`.
    pub fn new(
        params: DiscWallPushParams,
        terrain: Option<&'w TerrainSampler>,
        tunnels: &'w TunnelsState<N>,
    ) -> Self {
        Self {
            params,
            terrain,
            tunnels,
        }
    }

    fn on_tunnel_floor(&self, x: f32, z: f32, y: f32) -> bool {
        self.tunnels.move_floor(self.terrain, x, z, y).surface == FloorSurface::TunnelFloor
    }

    /// The passage hold: `Some(xz)` puts a hull too wide for the passage back at `xz` (its last plan
    /// position, or its current one) with no horizontal speed.
    fn hold(&self, body: &mut WallPushBody, last: Option<[f32; 3]>, y: f32) -> Option<[f32; 2]> {
        let pos = body.position;
        let on = self.on_tunnel_floor(pos[0], pos[2], y);
        let held = passage_hold_xz(
            self.params.radius_m,
            self.params.passage.max_m,
            on,
            [pos[0], pos[2]],
            last.map(|p| [p[0], p[2]]),
        )?;
        body.position[0] = held[0];
        body.position[2] = held[1];
        body.velocity[0] = 0.0;
        body.velocity[2] = 0.0;
        Some(held)
    }

    /// One tick of the hull at `body`: rules 1 to 6 of the [module docs](self), in that order.
    /// `last` is the body's position before this tick's move (`None` on its first tick); `crest` is
    /// a ceiling on its altitude for this tick, or `None`. Returns the floor read by rules 1 and 2:
    /// the one the hull stands on, except after a rule 5 hold, which does not read it again.
    pub fn step_hull<G: SlideGround + ?Sized>(
        &self,
        ground: &G,
        body: &mut WallPushBody,
        last: Option<[f32; 3]>,
        crest: Option<f32>,
    ) -> f32 {
        let p = &self.params;
        let initial = body.position;
        let hint_y = body.position[1];
        let prev_floor = hint_y - body.altitude;
        let mut floor_y = ground.floor([body.position[0], hint_y, body.position[2]]).0;
        // 1. The wall rule.
        match p.wall_rule {
            WallRule::SnapBack => {
                if floor_y - hint_y > p.ledge.hull_wall_m
                    && let Some(last) = last
                {
                    floor_y = ground.floor([last[0], hint_y, last[2]]).0;
                    body.position[0] = last[0];
                    body.position[2] = last[2];
                    body.velocity[0] = 0.0;
                    body.velocity[2] = 0.0;
                }
            }
        }
        let armed = tunnels_arm_active(self.tunnels.enabled, self.tunnels.mesh.as_ref());
        // 2. The passage hold.
        if armed && let Some(held) = self.hold(body, last, hint_y) {
            floor_y = ground.floor([held[0], hint_y, held[1]]).0;
        }
        // 3. The ledge rule.
        if p.ledge.keep_height && (floor_y - prev_floor).abs() > p.ledge.ledge_m {
            keep_height(body, hint_y, floor_y);
        } else {
            body.position[1] = floor_y + body.altitude;
        }
        // 4. The crest clamp.
        if let Some(ceiling) = crest {
            clamp_altitude(body, floor_y, ceiling);
        }
        // 5. The passage confine.
        if armed {
            self.confine(body, last, floor_y);
        }
        // 6. The move limits.
        if p.limits != MoveLimits::NONE {
            let start = v3(last.unwrap_or(initial));
            let mut end = v3(body.position);
            let mut velocity = v3(body.velocity);
            if p.limits.clamp_move(start, &mut end, &mut velocity, p.radius_m) {
                if end.y != body.position[1] {
                    body.altitude = end.y - floor_y;
                }
                body.position = end.to_array();
                body.velocity = velocity.to_array();
            }
        }
        floor_y
    }

    fn confine(&self, body: &mut WallPushBody, last: Option<[f32; 3]>, floor_y: f32) {
        let p = &self.params;
        let pos = body.position;
        if !fits_passage(p.radius_m, p.passage) {
            // A hull that grew too wide for the passage this tick (or stood on its rim) is held.
            let _ = self.hold(body, last, pos[1]);
            return;
        }
        let radius = det_clamp(p.radius_m, p.wall.clamp_min_m, p.wall.clamp_max_m);
        let lid_gap = p.wall.lid_gap_m.unwrap_or(radius);
        let Some(at) = self
            .tunnels
            .confine_disc(self.terrain, pos, floor_y, radius, p.wall.band_m, lid_gap)
        else {
            return;
        };
        body.position[0] = at[0];
        body.position[2] = at[2];
        if at[1] < pos[1] {
            body.position[1] = at[1];
            body.altitude = at[1] - floor_y;
            body.velocity[1] = det_min(body.velocity[1], 0.0);
        }
    }
}

impl<N> SlideMover for DiscWallPush<'_, N> {
    /// [`DiscWallPush::step_hull`] on a [`SlideBody`]: the last position is `body.start`, the altitude
    /// is the height of `body.position` over the floor under the start (asked at the start's height),
    /// the velocity's `y` is the spring speed, and there is no crest clamp. `body.rest` and
    /// `body.speed_cap` are not read: a wall push is not capped (see the [module docs](self)). The
    /// outcome's floor is the one [`DiscWallPush::step_hull`] returns, its gradient and tilt those of
    /// `ground` under the end, its `hit_speed` the speed the step removed, and its branch `Clear`
    /// (untouched), `Slide` (pushed along a wall or lid) or `Crease` (sent back to its last position
    /// or held).
    fn slide<G: SlideGround + ?Sized>(&mut self, ground: &G, body: &mut SlideBody) -> SlideOutcome {
        let start = body.start.to_array();
        let start_floor = ground.floor(start).0;
        let mut hull = WallPushBody {
            position: body.position.to_array(),
            velocity: body.velocity.to_array(),
            altitude: body.position.y - start_floor,
            prev_terrain: None,
        };
        let pushed_from = hull.position;
        let floor = self.step_hull(ground, &mut hull, Some(start), None);
        let end = v3(hull.position);
        let velocity = v3(hull.velocity);
        let hit_speed = (body.velocity - velocity).length();
        let snapped = hull.position[0] == start[0]
            && hull.position[2] == start[2]
            && (pushed_from[0] != start[0] || pushed_from[2] != start[2]);
        let branch = if snapped {
            SlideBranch::Crease
        } else if hull.position != pushed_from || velocity != body.velocity {
            SlideBranch::Slide
        } else {
            SlideBranch::Clear
        };
        let (_, gradient, tilt) = ground.floor_and_tilt_after_motion(start, hull.position);
        body.position = end;
        body.velocity = velocity;
        SlideOutcome {
            hit_speed,
            floor,
            gradient,
            tilt,
            branch,
        }
    }
}

/// Which slide mover a hull moves with. The default is [`MoverVariant::SweptSlide`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MoverVariant {
    /// The swept collide-and-slide mover ([`SweptSlide`]): never ends inside a wall and never moves
    /// further than its swept path.
    #[default]
    SweptSlide,
    /// The disc wall push ([`DiscWallPush`]): writes positions; see the [module docs](self) for where
    /// it may be used.
    DiscWallPush,
}

/// One [`SlideMover`] for either variant, picked by a [`MoverVariant`] setting.
pub enum HullMover<'w, W: MoverWorld + ?Sized, N = ()> {
    /// The swept collide-and-slide mover.
    SweptSlide(SweptSlide<'w, W>),
    /// The disc wall push.
    DiscWallPush(DiscWallPush<'w, N>),
}

impl<'w, W: MoverWorld + ?Sized, N> HullMover<'w, W, N> {
    /// The mover `variant` names, built by the matching constructor; the other is not called.
    pub fn pick(
        variant: MoverVariant,
        swept: impl FnOnce() -> SweptSlide<'w, W>,
        wall_push: impl FnOnce() -> DiscWallPush<'w, N>,
    ) -> Self {
        match variant {
            MoverVariant::SweptSlide => Self::SweptSlide(swept()),
            MoverVariant::DiscWallPush => Self::DiscWallPush(wall_push()),
        }
    }

    /// The variant this mover is.
    pub fn variant(&self) -> MoverVariant {
        match self {
            Self::SweptSlide(_) => MoverVariant::SweptSlide,
            Self::DiscWallPush(_) => MoverVariant::DiscWallPush,
        }
    }
}

impl<W: MoverWorld + ?Sized, N> SlideMover for HullMover<'_, W, N> {
    /// The picked variant's [`SlideMover::slide`].
    fn slide<G: SlideGround + ?Sized>(&mut self, ground: &G, body: &mut SlideBody) -> SlideOutcome {
        match self {
            Self::SweptSlide(m) => m.slide(ground, body),
            Self::DiscWallPush(m) => m.slide(ground, body),
        }
    }
}

impl StateHash for MoverVariant {
    fn hash_into(&self, mix: &mut Mix) {
        (*self as u8).hash_into(mix);
    }
}

impl DetState for MoverVariant {
    const STATE_TAG: [u8; 8] = *b"mvrvar\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(*self as u8);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::SweptSlide),
            1 => Ok(Self::DiscWallPush),
            v => Err(DetStateError::bad_value(format_args!("mover variant {v}"))),
        }
    }
}

impl StateHash for WallPushParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.band_m.hash_into(mix);
        self.clamp_min_m.hash_into(mix);
        self.clamp_max_m.hash_into(mix);
        self.lid_gap_m.hash_into(mix);
        self.slide_keep.hash_into(mix);
        self.slide_bias.hash_into(mix);
    }
}

impl StateHash for LedgeRule {
    fn hash_into(&self, mix: &mut Mix) {
        self.ledge_m.hash_into(mix);
        self.hull_wall_m.hash_into(mix);
        self.keep_height.hash_into(mix);
    }
}

impl StateHash for DiscWallPushParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.radius_m.hash_into(mix);
        self.wall.hash_into(mix);
        self.ledge.hash_into(mix);
        let rule: u8 = match self.wall_rule {
            WallRule::SnapBack => 0,
        };
        rule.hash_into(mix);
        self.passage.max_m.hash_into(mix);
        self.limits.hash_into(mix);
    }
}

impl DetState for DiscWallPushParams {
    const STATE_TAG: [u8; 8] = *b"dwpushp\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.radius_m);
        let wall = &self.wall;
        for v in [wall.band_m[0], wall.band_m[1], wall.clamp_min_m, wall.clamp_max_m] {
            w.f32(v);
        }
        save_opt(w, wall.lid_gap_m);
        w.f32(wall.slide_keep);
        w.f32(wall.slide_bias);
        w.f32(self.ledge.ledge_m);
        w.f32(self.ledge.hull_wall_m);
        w.bool(self.ledge.keep_height);
        w.u8(match self.wall_rule {
            WallRule::SnapBack => 0,
        });
        w.f32(self.passage.max_m);
        self.limits.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let radius_m = r.f32()?;
        let band_m = [r.f32()?, r.f32()?];
        let clamp_min_m = r.f32()?;
        let clamp_max_m = r.f32()?;
        let lid_gap_m = load_opt(r, "lid gap")?;
        let slide_keep = r.f32()?;
        let slide_bias = r.f32()?;
        let ledge = LedgeRule {
            ledge_m: r.f32()?,
            hull_wall_m: r.f32()?,
            keep_height: r.bool()?,
        };
        let wall_rule = match r.u8()? {
            0 => WallRule::SnapBack,
            t => return Err(DetStateError::bad_value(format_args!("wall rule {t}"))),
        };
        let passage = PassageRule { max_m: r.f32()? };
        let limits = MoveLimits::load(r)?;
        Ok(Self {
            radius_m,
            wall: WallPushParams {
                band_m,
                clamp_min_m,
                clamp_max_m,
                lid_gap_m,
                slide_keep,
                slide_bias,
            },
            ledge,
            wall_rule,
            passage,
            limits,
        })
    }
}

impl StateHash for GroundPassParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.kinematic_fall_m.hash_into(mix);
        self.bleed_step_m.hash_into(mix);
        self.bleed_margin_m.hash_into(mix);
        self.step_down_m.hash_into(mix);
        self.crest_air_m.hash_into(mix);
    }
}

impl DetState for GroundPassParams {
    const STATE_TAG: [u8; 8] = *b"gpassp\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        for v in [
            self.kinematic_fall_m,
            self.bleed_step_m,
            self.bleed_margin_m,
            self.step_down_m,
            self.crest_air_m,
        ] {
            w.f32(v);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            kinematic_fall_m: r.f32()?,
            bleed_step_m: r.f32()?,
            bleed_margin_m: r.f32()?,
            step_down_m: r.f32()?,
            crest_air_m: r.f32()?,
        })
    }
}

impl StateHash for WallPushBody {
    fn hash_into(&self, mix: &mut Mix) {
        self.position.hash_into(mix);
        self.velocity.hash_into(mix);
        self.altitude.hash_into(mix);
        self.prev_terrain.hash_into(mix);
    }
}

impl DetState for WallPushBody {
    const STATE_TAG: [u8; 8] = *b"wpbody\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        for v in self.position.into_iter().chain(self.velocity) {
            w.f32(v);
        }
        w.f32(self.altitude);
        save_opt(w, self.prev_terrain);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let position = [r.f32()?, r.f32()?, r.f32()?];
        let velocity = [r.f32()?, r.f32()?, r.f32()?];
        let altitude = r.f32()?;
        let prev_terrain = load_opt(r, "remembered floor")?;
        Ok(Self {
            position,
            velocity,
            altitude,
            prev_terrain,
        })
    }
}

fn v3(a: [f32; 3]) -> Vec3 {
    Vec3::new(a[0], a[1], a[2])
}

fn save_opt(w: &mut DetWriter, v: Option<f32>) {
    match v {
        None => w.u8(0),
        Some(v) => {
            w.u8(1);
            w.f32(v);
        }
    }
}

fn load_opt(r: &mut DetReader<'_>, what: &str) -> Result<Option<f32>, DetStateError> {
    match r.u8()? {
        0 => Ok(None),
        1 => Ok(Some(r.f32()?)),
        t => Err(DetStateError::bad_value(format_args!("{what} tag {t}"))),
    }
}
