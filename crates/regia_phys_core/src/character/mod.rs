// SPDX-License-Identifier: MPL-2.0
//! The character controller family: one trait, [`CharacterStep`], and the default capsule step on the
//! swept collide-and-slide mover ([`CapsuleStep`], over [`crate::motion::SweptSlide`]).
//!
//! A character is a controller, not a solver body. Each tick its step reads the world at the start
//! of the tick, moves the character, and writes everything it keeps between ticks into its state
//! type, which implements [`Snapshot`](crate::Snapshot) and [`StateHash`]. The family is
//! parameterized: step height, slope limit, stick distance, air control and the step rule are
//! settings or hooks, so a game picks numbers or plugs its own rule into the default step, and a
//! game with a different body (a foot on a grid, a walker that integrates its own way) implements
//! [`CharacterStep`] itself over the same inputs: the swept-mover world ([`crate::motion::MoverWorld`])
//! and the multi-level floor query ([`FloorQuery`]).
//!
//! What the default step covers: walking with a ground acceleration, steps up and down, a slope
//! limit with sliding down ground too steep to stand on, dropping off ledges, sticking to the floor
//! downhill, air control (a share of the ground acceleration or a game hook), an optional jetpack
//! with an [`AirlessThrust`] rule, multi-level floors through [`FloorQuery`], and moving platforms
//! (the platform's start-of-tick velocity is added to the move; its load is reported for the game to
//! apply). Hops, fuel and fall damage are game rules: the input carries a velocity impulse and the
//! report carries the landing speed.
//!
//! **Pushing.** Pieces of the world follow the swept mover's obstacle rule
//! ([`crate::motion::MoverRole`]): obstacles block the character, `Push` pieces are shoved by the
//! game's own pipeline and `Ignore` pieces are invisible. The character adds no rule of its own.
//!
//! **Determinism.** Strict mode: `f32` only, no `mul_add`, `sqrt` through [`crate::linalg::sqrt`],
//! sign-safe min/max/clamp through [`crate::float`], contacts in the mover world's fixed order. The
//! default step allocates nothing once its scratch buffers have grown (the world must not allocate
//! either: [`crate::motion::ScanMoverWorld`] does not).

mod capsule;

pub use capsule::{CapsuleStep, StepArgs};

use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::motion::{MoverWorld, SweptSlideParams};
use crate::query::floor::{FloorQuery, GroundRule};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// One fixed tick of a character: the hook of the controller family.
///
/// `W` is the world the implementation reads (the default step reads a [`CharacterWorld`]). An
/// implementation must be a pure function of its arguments and the state, follow the strict rules
/// (see the module docs), keep everything it needs between ticks in `State`, and treat the world's
/// pieces by the swept mover's obstacle rule. `&mut self` holds scratch buffers only: two
/// implementations with different scratch histories give the same bits.
pub trait CharacterStep<W: ?Sized> {
    /// The settings (saved with the match; implement [`DetState`] and [`StateHash`]).
    type Params;
    /// Everything kept between ticks (implement [`DetState`] and [`StateHash`]).
    type State;
    /// One tick's input.
    type Input;
    /// What the tick did, for the game's events.
    type Report;

    /// Advance `state` by `dt` seconds.
    fn step(
        &mut self,
        params: &Self::Params,
        world: &W,
        state: &mut Self::State,
        input: &Self::Input,
        dt: f32,
    ) -> Self::Report;
}

/// The world the default step reads.
#[derive(Clone, Copy)]
pub struct CharacterWorld<'a> {
    /// The swept-mover world: walls, stairs, slopes, platforms, props.
    pub mover: &'a dyn MoverWorld,
    /// The multi-level floor (terrain, bridges, tunnels), or `None` when the mover world holds all
    /// the ground. The character never ends a tick below the floor this query selects for it.
    pub floor: Option<&'a dyn FloorQuery>,
    /// Which floor the query reads ([`GroundRule::Layered`]: the full layered floor).
    pub ground_rule: GroundRule,
    /// The world has no air (a vacuum): a jetpack with [`AirlessThrust::Refuse`] gives no thrust.
    pub airless: bool,
}

impl core::fmt::Debug for CharacterWorld<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CharacterWorld")
            .field("floor", &self.floor.is_some())
            .field("ground_rule", &self.ground_rule)
            .field("airless", &self.airless)
            .finish_non_exhaustive()
    }
}

impl<'a> CharacterWorld<'a> {
    /// A world of mover geometry only, with air.
    pub fn mover(mover: &'a dyn MoverWorld) -> Self {
        Self {
            mover,
            floor: None,
            ground_rule: GroundRule::Layered,
            airless: false,
        }
    }

    /// The same world with `floor` as the multi-level floor.
    #[must_use]
    pub fn with_floor(mut self, floor: &'a dyn FloorQuery) -> Self {
        self.floor = Some(floor);
        self
    }
}

/// What a jetpack does where there is no air.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AirlessThrust {
    /// No thrust in a vacuum (fans, wings): the report says the thrust was refused.
    #[default]
    Refuse,
    /// Full thrust everywhere (a rocket).
    Rocket,
}

impl AirlessThrust {
    fn tag(self) -> u8 {
        match self {
            AirlessThrust::Refuse => 0,
            AirlessThrust::Rocket => 1,
        }
    }
}

/// A jetpack: upward acceleration while [`CharacterInput::thrust`] is held. Fuel is the game's rule:
/// it clears the input when the tank is empty.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Jetpack {
    /// Upward acceleration, m/s², on top of gravity (the climb accelerates at `accel + gravity.y`).
    pub accel: f32,
    /// Fastest climb under thrust, m/s; a faster rise is not slowed, only not sped up.
    pub max_climb: f32,
    /// What it does in a vacuum.
    pub airless: AirlessThrust,
}

/// The values an [`AirHook`] reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AirArgs {
    /// The character's own velocity after the input impulse and before gravity, m/s.
    pub velocity: Vec3,
    /// The input's wished horizontal velocity, m/s (`y` is 0).
    pub wish: Vec3,
    /// The tick length, seconds.
    pub dt: f32,
    /// Standing on ground too steep to walk (sliding) rather than in the air.
    pub steep: bool,
    /// Seconds since the character last stood on walkable ground.
    pub air_time: f32,
}

/// A game's air-control rule: the character's own velocity after air control (gravity and the
/// jetpack are applied after it). It must be a pure function of its arguments.
///
/// Two hooks compare equal when their function addresses are equal ([`core::ptr::fn_addr_eq`]).
#[derive(Clone, Copy)]
pub struct AirHook(pub fn(&AirArgs) -> Vec3);

impl core::fmt::Debug for AirHook {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("AirHook(..)")
    }
}

impl PartialEq for AirHook {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

/// How the character steers off the ground.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AirRule {
    /// Approach the wished horizontal velocity at `ground_accel * share` m/s².
    Share(f32),
    /// The game's rule.
    Hook(AirHook),
}

/// A game's step-up rule: given the blocked move, return where the character ends, or `None` to keep
/// the blocked end. It must be a pure function of its arguments.
///
/// Two hooks compare equal when their function addresses are equal ([`core::ptr::fn_addr_eq`]).
#[derive(Clone, Copy)]
pub struct StepHook(pub fn(&StepArgs<'_>) -> Option<Vec3>);

impl core::fmt::Debug for StepHook {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("StepHook(..)")
    }
}

impl PartialEq for StepHook {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

/// How a walking character climbs a rise that blocks its move.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum StepRule {
    /// Up by [`CapsuleParams::step_up`], forward by the blocked part of the move, down onto walkable
    /// ground (see [`CapsuleStep`]).
    #[default]
    UpForwardDown,
    /// Never step: a rise is a wall.
    Off,
    /// The game's rule.
    Hook(StepHook),
}

impl StepRule {
    fn tag(self) -> u8 {
        match self {
            StepRule::UpForwardDown => 0,
            StepRule::Off => 1,
            StepRule::Hook(_) => 2,
        }
    }
}

/// Whether the character rides what it stands on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PlatformRule {
    /// A moving body's start-of-tick velocity is added to the move, kept when the character leaves
    /// it and removed when it lands on one; the load is reported.
    #[default]
    Carry,
    /// Moving bodies are ground like any other; nothing is carried or reported.
    Ignore,
}

impl PlatformRule {
    fn tag(self) -> u8 {
        match self {
            PlatformRule::Carry => 0,
            PlatformRule::Ignore => 1,
        }
    }
}

/// The default step's settings. Every number of the step is here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapsuleParams {
    /// Capsule radius, meters.
    pub radius: f32,
    /// Half the capsule's cylinder, meters: the capsule spans `half_height + radius` above and below
    /// its center.
    pub half_height: f32,
    /// The swept mover's tuning. Its wall angle ([`crate::motion::TerrainWallParams::wall_normal_y`])
    /// should match [`CapsuleParams::walkable_normal_y`] so walls the mover levels are the slopes the
    /// character cannot walk.
    pub slide: SweptSlideParams,
    /// The slope limit: ground whose unit normal has `y` at least this is walkable (the cosine of
    /// the steepest walkable slope); flatter-than-vertical ground below it is steep and slid down.
    pub walkable_normal_y: f32,
    /// Highest rise stepped up while walking, meters.
    pub step_up: f32,
    /// Stick distance: how far a walking character is pulled down onto walkable ground after a move
    /// that left it hanging (downhill, down a stair), meters. A larger drop is a ledge.
    pub step_down: f32,
    /// Forward reach of the step-up retry, meters: a step that lands on the edge of the rise, too
    /// steep to stand on (a slow walk moves only a little past the riser in a tick), is tried again
    /// with the capsule moved this far forward from the riser. `0` turns the retry off.
    pub step_forward_retry: f32,
    /// How far below the capsule the ground test reaches, meters.
    pub ground_probe: f32,
    /// How the character climbs a rise.
    pub step_rule: StepRule,
    /// Approach rate to the wished velocity on walkable ground, m/s².
    pub ground_accel: f32,
    /// How the character steers off walkable ground.
    pub air: AirRule,
    /// Gravity, m/s².
    pub gravity: Vec3,
    /// Mass, kg: the platform load is `mass * gravity`.
    pub mass: f32,
    /// A jetpack, or `None`.
    pub jetpack: Option<Jetpack>,
    /// Whether moving ground carries the character.
    pub platform: PlatformRule,
}

impl CapsuleParams {
    /// Engine defaults: a 0.3 m radius, 0.6 m half height (1.8 m tall), [`SweptSlideParams::REGIA`],
    /// walkable up to 60° (`walkable_normal_y` 0.5, the mover's wall angle), 0.3 m steps up and down,
    /// a 0.15 m step-up retry (a capsule half its radius past an edge rests on it at 30°), a 2 cm
    /// ground probe, the up-forward-down step, 40 m/s² ground acceleration, a 0.3 air share,
    /// `-9.81` gravity, 80 kg, no jetpack, platforms carry.
    pub const REGIA: CapsuleParams = CapsuleParams {
        radius: 0.3,
        half_height: 0.6,
        slide: SweptSlideParams::REGIA,
        walkable_normal_y: 0.5,
        step_up: 0.3,
        step_down: 0.3,
        step_forward_retry: 0.15,
        ground_probe: 0.02,
        step_rule: StepRule::UpForwardDown,
        ground_accel: 40.0,
        air: AirRule::Share(0.3),
        gravity: Vec3::new(0.0, -9.81, 0.0),
        mass: 80.0,
        jetpack: None,
        platform: PlatformRule::Carry,
    };

    /// Offset from the capsule center down to its lowest point.
    pub fn foot_offset(&self) -> f32 {
        self.half_height + self.radius
    }
}

impl Default for CapsuleParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for CapsuleParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.radius.hash_into(mix);
        self.half_height.hash_into(mix);
        self.slide.hash_into(mix);
        self.walkable_normal_y.hash_into(mix);
        self.step_up.hash_into(mix);
        self.step_down.hash_into(mix);
        self.step_forward_retry.hash_into(mix);
        self.ground_probe.hash_into(mix);
        self.step_rule.tag().hash_into(mix);
        self.ground_accel.hash_into(mix);
        match self.air {
            AirRule::Share(s) => {
                0u8.hash_into(mix);
                s.hash_into(mix);
            }
            AirRule::Hook(_) => 1u8.hash_into(mix),
        }
        self.gravity.hash_into(mix);
        self.mass.hash_into(mix);
        match self.jetpack {
            None => 0u8.hash_into(mix),
            Some(j) => {
                1u8.hash_into(mix);
                j.accel.hash_into(mix);
                j.max_climb.hash_into(mix);
                j.airless.tag().hash_into(mix);
            }
        }
        self.platform.tag().hash_into(mix);
    }
}

fn save_vec3(w: &mut DetWriter, v: Vec3) {
    w.f32(v.x);
    w.f32(v.y);
    w.f32(v.z);
}

fn load_vec3(r: &mut DetReader<'_>) -> Result<Vec3, DetStateError> {
    Ok(Vec3::new(r.f32()?, r.f32()?, r.f32()?))
}

const HOOK_NOT_RESTORED: &str = "a character hook cannot be restored; set it again";

impl DetState for CapsuleParams {
    const STATE_TAG: [u8; 8] = *b"chcapprm";
    const STATE_VERSION: u32 = 1;

    /// A hook ([`StepRule::Hook`], [`AirRule::Hook`]) saves only its tag; loading it fails, since a
    /// function pointer cannot be restored. Set the hook again after loading.
    fn save(&self, w: &mut DetWriter) {
        w.f32(self.radius);
        w.f32(self.half_height);
        self.slide.save(w);
        w.f32(self.walkable_normal_y);
        w.f32(self.step_up);
        w.f32(self.step_down);
        w.f32(self.step_forward_retry);
        w.f32(self.ground_probe);
        w.u8(self.step_rule.tag());
        w.f32(self.ground_accel);
        match self.air {
            AirRule::Share(s) => {
                w.u8(0);
                w.f32(s);
            }
            AirRule::Hook(_) => w.u8(1),
        }
        save_vec3(w, self.gravity);
        w.f32(self.mass);
        match self.jetpack {
            None => w.u8(0),
            Some(j) => {
                w.u8(1);
                w.f32(j.accel);
                w.f32(j.max_climb);
                w.u8(j.airless.tag());
            }
        }
        w.u8(self.platform.tag());
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let radius = r.f32()?;
        let half_height = r.f32()?;
        let slide = SweptSlideParams::load(r)?;
        let walkable_normal_y = r.f32()?;
        let step_up = r.f32()?;
        let step_down = r.f32()?;
        let step_forward_retry = r.f32()?;
        let ground_probe = r.f32()?;
        let step_rule = match r.u8()? {
            0 => StepRule::UpForwardDown,
            1 => StepRule::Off,
            2 => return Err(DetStateError::bad_value(HOOK_NOT_RESTORED)),
            t => return Err(DetStateError::bad_value(format_args!("step rule {t}"))),
        };
        let ground_accel = r.f32()?;
        let air = match r.u8()? {
            0 => AirRule::Share(r.f32()?),
            1 => return Err(DetStateError::bad_value(HOOK_NOT_RESTORED)),
            t => return Err(DetStateError::bad_value(format_args!("air rule {t}"))),
        };
        let gravity = load_vec3(r)?;
        let mass = r.f32()?;
        let jetpack = match r.u8()? {
            0 => None,
            1 => Some(Jetpack {
                accel: r.f32()?,
                max_climb: r.f32()?,
                airless: match r.u8()? {
                    0 => AirlessThrust::Refuse,
                    1 => AirlessThrust::Rocket,
                    t => return Err(DetStateError::bad_value(format_args!("airless thrust {t}"))),
                },
            }),
            t => return Err(DetStateError::bad_value(format_args!("jetpack tag {t}"))),
        };
        let platform = match r.u8()? {
            0 => PlatformRule::Carry,
            1 => PlatformRule::Ignore,
            t => return Err(DetStateError::bad_value(format_args!("platform rule {t}"))),
        };
        Ok(Self {
            radius,
            half_height,
            slide,
            walkable_normal_y,
            step_up,
            step_down,
            step_forward_retry,
            ground_probe,
            step_rule,
            ground_accel,
            air,
            gravity,
            mass,
            jetpack,
            platform,
        })
    }
}

/// What the character stands on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GroundState {
    /// Nothing within the ground probe.
    #[default]
    Air,
    /// Walkable ground.
    Walkable,
    /// Ground too steep to stand on: the character slides down it.
    Steep,
}

impl GroundState {
    /// The state's name: `"air"`, `"walkable"` or `"steep"`.
    pub const fn name(self) -> &'static str {
        match self {
            GroundState::Air => "air",
            GroundState::Walkable => "walkable",
            GroundState::Steep => "steep",
        }
    }

    fn tag(self) -> u8 {
        match self {
            GroundState::Air => 0,
            GroundState::Walkable => 1,
            GroundState::Steep => 2,
        }
    }
}

/// The moving body a character stood on at the end of the last tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformLink {
    /// The body's stable id ([`crate::motion::MoverBody::stable_id`]).
    pub stable_id: u64,
    /// The body's velocity at the contact point at the start of the last tick, m/s.
    pub velocity: Vec3,
}

/// The default step's state: everything kept between ticks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapsuleState {
    /// Capsule center, world meters.
    pub position: Vec3,
    /// The character's own velocity, m/s, relative to the platform it stands on.
    pub velocity: Vec3,
    /// What it stands on after the last tick.
    pub ground: GroundState,
    /// The ground's unit normal (`+Y` in the air).
    pub ground_normal: Vec3,
    /// The ground contact point (the capsule's lowest point in the air).
    pub ground_point: Vec3,
    /// The moving body under it, or `None`. The next tick's ground test reads it: a platform going
    /// down is still found below the probe's usual reach ([`CapsuleStep`] step 2).
    pub platform: Option<PlatformLink>,
    /// Seconds since it last stood on walkable ground (0 while it stands): a game's coyote window
    /// reads this.
    pub air_time: f32,
    /// The floor layer of the multi-level floor query (0 without one).
    pub layer: u32,
}

impl CapsuleState {
    /// A character with its capsule center at `position`, at rest, in the air (the first tick finds
    /// the ground).
    pub fn at(position: Vec3) -> Self {
        Self {
            position,
            velocity: Vec3::ZERO,
            ground: GroundState::Air,
            ground_normal: Vec3::Y,
            ground_point: position,
            platform: None,
            air_time: 0.0,
            layer: 0,
        }
    }

    /// True when every float word is finite.
    pub fn is_finite(&self) -> bool {
        let v = |v: Vec3| v.x.is_finite() && v.y.is_finite() && v.z.is_finite();
        v(self.position)
            && v(self.velocity)
            && v(self.ground_normal)
            && v(self.ground_point)
            && self.platform.is_none_or(|p| v(p.velocity))
            && self.air_time.is_finite()
    }
}

impl StateHash for CapsuleState {
    fn hash_into(&self, mix: &mut Mix) {
        self.position.hash_into(mix);
        self.velocity.hash_into(mix);
        self.ground.tag().hash_into(mix);
        self.ground_normal.hash_into(mix);
        self.ground_point.hash_into(mix);
        match self.platform {
            None => 0u8.hash_into(mix),
            Some(p) => {
                1u8.hash_into(mix);
                p.stable_id.hash_into(mix);
                p.velocity.hash_into(mix);
            }
        }
        self.air_time.hash_into(mix);
        self.layer.hash_into(mix);
    }
}

impl DetState for CapsuleState {
    const STATE_TAG: [u8; 8] = *b"chcapst\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        save_vec3(w, self.position);
        save_vec3(w, self.velocity);
        w.u8(self.ground.tag());
        save_vec3(w, self.ground_normal);
        save_vec3(w, self.ground_point);
        match self.platform {
            None => w.u8(0),
            Some(p) => {
                w.u8(1);
                w.u64(p.stable_id);
                save_vec3(w, p.velocity);
            }
        }
        w.f32(self.air_time);
        w.u32(self.layer);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let position = load_vec3(r)?;
        let velocity = load_vec3(r)?;
        let ground = match r.u8()? {
            0 => GroundState::Air,
            1 => GroundState::Walkable,
            2 => GroundState::Steep,
            t => return Err(DetStateError::bad_value(format_args!("ground state {t}"))),
        };
        let ground_normal = load_vec3(r)?;
        let ground_point = load_vec3(r)?;
        let platform = match r.u8()? {
            0 => None,
            1 => Some(PlatformLink {
                stable_id: r.u64()?,
                velocity: load_vec3(r)?,
            }),
            t => return Err(DetStateError::bad_value(format_args!("platform link {t}"))),
        };
        Ok(Self {
            position,
            velocity,
            ground,
            ground_normal,
            ground_point,
            platform,
            air_time: r.f32()?,
            layer: r.u32()?,
        })
    }
}

/// One tick's input to the default step. A NaN or infinite component reads as 0.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CharacterInput {
    /// Wished horizontal velocity, m/s (`y` is ignored): the game turns its stick, speed and facing
    /// into this.
    pub wish: Vec3,
    /// A velocity change applied this tick before the move (a hop, a knockback), m/s. An upward
    /// impulse leaves the ground: the step does not stick the character back down this tick.
    pub impulse: Vec3,
    /// The jetpack's thrust is held.
    pub thrust: bool,
}

/// The load a character puts on the moving body it stands on: apply `force` at `point` to the body
/// with `stable_id` in the solver step that follows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformLoad {
    /// The body's stable id.
    pub stable_id: u64,
    /// Contact point, world meters.
    pub point: Vec3,
    /// Force, newtons (`mass * gravity`).
    pub force: Vec3,
}

/// What one default step did.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CapsuleReport {
    /// `dt` was not finite and positive: nothing moved.
    pub skipped: bool,
    /// The state held a NaN or infinite word on entry and was reset to rest first (the position to
    /// the origin if it was not finite).
    pub recovered: bool,
    /// The character stood on walkable ground at the start of the tick.
    pub was_walking: bool,
    /// It landed on walkable ground this tick.
    pub landed: bool,
    /// Its downward speed into the ground when it landed, m/s (0 otherwise): the game's fall damage
    /// reads this.
    pub landing_speed: f32,
    /// It left walkable ground this tick (a ledge, a hop, a slope too steep).
    pub left_ground: bool,
    /// Rise of a step taken this tick, meters (0 without one).
    pub stepped_up: f32,
    /// The stick-to-floor pull moved it down this tick.
    pub stuck_down: bool,
    /// The multi-level floor lifted or snapped it this tick.
    pub floor_clamped: bool,
    /// A ceiling stopped its rise.
    pub ceiling: bool,
    /// The jetpack thrust this tick.
    pub thrusting: bool,
    /// Thrust was held in a vacuum with [`AirlessThrust::Refuse`].
    pub thrust_refused: bool,
    /// The platform velocity added to this tick's move, m/s.
    pub platform_velocity: Vec3,
    /// The load on the moving body it stood on at the start of the tick.
    pub platform_load: Option<PlatformLoad>,
}

pub mod seat;
pub mod walker;

use crate::{DetMath, Mode};

/// The time, execution mode and deterministic math provider for a character policy tick.
#[derive(Clone, Copy)]
pub struct StepTick<'a> {
    /// Positive finite duration in seconds.
    pub dt: f32,
    /// Strict enters the default IEEE floating-point environment before arithmetic.
    pub mode: Mode,
    /// Match-wide math provider; peers use the same provider and version.
    pub math: &'a dyn DetMath,
}

/// One character policy tick, independent of how a controller stores its state or queries obstacles.
///
/// Implementations keep their own state, input and report types: sharing this trait does not
/// convert saved state or substitute one movement function for another. A host calls characters
/// in stable entity order. The context holds queries and other externally supplied world data.
pub trait CharacterPolicy<C: ?Sized> {
    /// Persistent simulation state, included in the host's snapshot and state hash.
    type State: crate::Snapshot + crate::StateHash;
    /// One tick's command.
    type Input;
    /// Tick outcome, including any events or validation error.
    type Output;

    /// Advance `state` with `input` over `context` using `tick`.
    fn step(
        &self,
        context: &C,
        state: &mut Self::State,
        input: &Self::Input,
        tick: StepTick<'_>,
    ) -> Self::Output;
}
