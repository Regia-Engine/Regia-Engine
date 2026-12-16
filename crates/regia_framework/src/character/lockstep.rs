// SPDX-License-Identifier: MPL-2.0
//! The framework character on the lockstep walker: an opt-in path for a
//! lockstep game.
//!
//! [`step_character`](super::step_character) runs on glam, the platform's float methods and a
//! `CollisionQuery` that needs the ECS world, so its bits are not the same on every target. A
//! lockstep game marks its characters with [`LockstepWalker`] and
//! [`CharacterSteppedExternally`](super::CharacterSteppedExternally) (so the `FixedUpdate` system
//! leaves them alone) and calls [`step_character_lockstep`] from its lockstep tick, in a fixed
//! entity order. That runs [`regia_detsim::walker::step`] on the walker state the component holds
//! and writes the result back to the entity's `Transform`, [`CharacterState`] and
//! [`CharacterMovement::mode`], so animation, cameras and the agent's `physics.characters` keep
//! working. The walker state is the sim's; the `Transform` is presentation.
//!
//! [`walker_params`] maps [`CharacterMovement`] onto [`WalkerParams`] (the table is on the book page
//! "Lockstep walker"). The two paths share their rules, not their bits: the walker's arithmetic is
//! the lockstep kit's (`regia_detsim::math`, `det_*`), the native path's is glam's.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_detsim::site_physics::WorldPhysics;
use regia_detsim::walker::{
    self, DetMover, Facing, JumpRule, SuitFlight, WalkerInput, WalkerMode, WalkerParams, WalkerReport,
    WalkerState,
};
use regia_scene::Transform;

use super::{
    CharacterInput, CharacterMovement, CharacterState, MovementMode, RotationMode, rotation_yaw, write_step,
    yaw_rotation,
};

/// Puts a character on the lockstep walker: the walker state, the match's world and the settings
/// [`CharacterMovement`] has no field for. The sim state is [`LockstepWalker::state`]; snapshot it
/// with the rest of the lockstep state. The component also has a snapshot/hash codec that retains
/// its world, jump and suit settings alongside that state.
#[derive(Component, Debug, Clone, PartialEq)]
pub struct LockstepWalker {
    /// The walker's sim state (position, velocity, timers, fuel, landing speed).
    pub state: WalkerState,
    /// The match's world (gravity, air, vacuum, low-g mode); every peer uses the same one.
    pub world: WorldPhysics,
    /// The jump rule, or `None` for [`CharacterMovement::jump_velocity`] as a fixed launch speed.
    pub jump: Option<JumpRule>,
    /// Suit flight, or `None` for a character that cannot fly.
    pub suit: Option<SuitFlight>,
}

impl LockstepWalker {
    /// A walker at the transform's position and facing on `world`, grounded as `grounded` says, with
    /// a fixed-speed jump and no suit.
    pub fn new(
        movement: &CharacterMovement,
        transform: &Transform,
        world: WorldPhysics,
        grounded: bool,
    ) -> Self {
        let mut walker = LockstepWalker {
            state: WalkerState::default(),
            world,
            jump: None,
            suit: None,
        };
        let params = walker_params(movement, &walker);
        let t = transform.translation;
        walker.state = WalkerState {
            yaw: walker::wrap_angle(rotation_yaw(transform.rotation)),
            ..WalkerState::at(&params, [t.x, t.y, t.z], grounded)
        };
        walker
    }
}

/// The walker settings of a framework character: [`CharacterMovement::sanitized`] field for field
/// (`snap_to_ground_distance` is `snap_to_ground`, `rotation_mode` is the facing, `jump_velocity` is
/// a [`JumpRule::Velocity`] unless the walker carries its own rule), plus the walker's suit, then
/// [`WalkerParams::sanitized`]. `ground_friction`, `mass` and `mode` have no walker field: the step
/// does not read friction, mass only weighs rapier pushes, and the mode is state.
pub fn walker_params(movement: &CharacterMovement, walker: &LockstepWalker) -> WalkerParams {
    let m = movement.sanitized();
    WalkerParams {
        radius: m.radius,
        half_height: m.half_height,
        max_walk_speed: m.max_walk_speed,
        sprint_speed_multiplier: m.sprint_speed_multiplier,
        acceleration: m.acceleration,
        braking_deceleration: m.braking_deceleration,
        air_control: m.air_control,
        jump: walker.jump.unwrap_or(JumpRule::Velocity(m.jump_velocity)),
        max_jumps: m.max_jumps,
        coyote_time: m.coyote_time,
        jump_buffer_time: m.jump_buffer_time,
        gravity_scale: m.gravity_scale,
        max_slope_angle: m.max_slope_angle,
        step_height: m.step_height,
        snap_to_ground: m.snap_to_ground_distance,
        crouch_half_height: m.crouch_half_height,
        crouch_speed_multiplier: m.crouch_speed_multiplier,
        turn_rate: m.turn_rate,
        facing: match m.rotation_mode {
            RotationMode::OrientToMovement => Facing::Movement,
            RotationMode::UseControllerYaw => Facing::Controller,
        },
        suit: walker.suit,
    }
    .sanitized()
}

/// The walker input of a framework character's input: `move_dir`'s X and Z, the jump, crouch and
/// sprint flags, `fly_held` for suit thrust, and `yaw` as the controller yaw (pass the current
/// facing, [`WalkerState::yaw`], to keep it, as the native path's `UseControllerYaw` does).
pub fn walker_input(input: &CharacterInput, yaw: f32, fly_held: bool) -> WalkerInput {
    WalkerInput {
        move_x: input.move_dir.x,
        move_z: input.move_dir.z,
        yaw,
        sprint: input.sprint,
        crouch: input.crouch,
        jump_pressed: input.jump,
        fly_held,
    }
}

/// The framework mode of a walker mode.
pub fn movement_mode(mode: WalkerMode) -> MovementMode {
    match mode {
        WalkerMode::Walking => MovementMode::Walking,
        WalkerMode::Falling => MovementMode::Falling,
        WalkerMode::Flying => MovementMode::Flying,
    }
}

/// One lockstep tick of a [`LockstepWalker`] character: [`walker::step`] on the component's state
/// with [`walker_params`], then the write-back (`Transform` translation and yaw, [`CharacterState`],
/// [`CharacterMovement::mode`]; [`CharacterInput::jump`] is cleared). Returns `None` (and changes
/// nothing) for an entity without `CharacterMovement`, `Transform` and `LockstepWalker`.
///
/// Call it from the game's lockstep tick for every walker in a fixed order, with the tick's input
/// from the command stream; `mover` is the match's collision (`regia_detsim::walker::FlatMover`,
/// `HeightfieldMover`, or `regia_world_geom::walker_mover::GeomMover`).
pub fn step_character_lockstep(
    world: &mut World,
    mover: &dyn DetMover,
    entity: Entity,
    input: &WalkerInput,
    dt: f32,
) -> Option<WalkerReport> {
    let movement = world.get::<CharacterMovement>(entity)?.clone();
    let transform = *world.get::<Transform>(entity)?;
    let mut walker = world.get::<LockstepWalker>(entity)?.clone();
    let params = walker_params(&movement, &walker);
    let report = walker::step(&params, &walker.world, mover, &mut walker.state, input, dt);
    if report.skipped {
        return Some(report);
    }
    let s = walker.state;
    let previous = world.get::<CharacterState>(entity).cloned().unwrap_or_default();
    let state = CharacterState {
        velocity: Vec3::from_array(s.vel),
        grounded: s.grounded,
        mode: movement_mode(s.mode),
        time_in_air: if s.grounded {
            0.0
        } else {
            previous.time_in_air + dt
        },
        landed_this_frame: report.landed,
        jumps_used: s.jumps_used,
        coyote_time_left: s.coyote_left,
        jump_buffer_time_left: s.buffer_left,
        crouched: s.crouched,
        ground_velocity: Vec3::from_array(s.ground_velocity),
    };
    let new_transform = Transform {
        translation: Vec3::from_array(s.pos),
        rotation: yaw_rotation(s.yaw),
        ..transform
    };
    write_step(world, entity, new_transform, state, movement_mode(s.mode));
    if let Some(mut component) = world.get_mut::<LockstepWalker>(entity) {
        component.state = s;
    }
    Some(report)
}

impl<M: DetMover + ?Sized> regia_detsim::walker::CharacterStep<M> for CharacterMovement {
    type State = LockstepWalker;
    type Input = WalkerInput;
    type Output = WalkerReport;

    /// Advance the supplied lockstep state with the existing parameter mapping and step.
    /// Presentation write-back remains the responsibility of `step_character_lockstep`.
    fn step(
        &self,
        mover: &M,
        walker: &mut LockstepWalker,
        input: &WalkerInput,
        tick: regia_detsim::walker::StepTick<'_>,
    ) -> WalkerReport {
        let _fp = tick.mode.enter_step();
        let params = walker_params(self, walker);
        let context = regia_detsim::walker::WalkerContext {
            world: &walker.world,
            mover,
        };
        regia_detsim::walker::CharacterStep::step(&params, &context, &mut walker.state, input, tick)
    }
}

impl regia_detsim::state::DetState for LockstepWalker {
    const STATE_TAG: [u8; 8] = *b"fwwalker";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut regia_detsim::state::DetWriter) {
        regia_detsim::state::DetState::save(&self.state, w);
        w.raw(&self.world.to_le_bytes());
        w.put(&self.jump);
        w.put(&self.suit);
    }

    fn load(r: &mut regia_detsim::state::DetReader<'_>) -> Result<Self, regia_detsim::state::DetStateError> {
        let state = <WalkerState as regia_detsim::state::DetState>::load(r)?;
        let mut bytes = [0u8; WorldPhysics::BYTES];
        bytes.copy_from_slice(r.raw(WorldPhysics::BYTES)?);
        let world =
            WorldPhysics::from_le_bytes(bytes).map_err(regia_detsim::state::DetStateError::bad_value)?;
        Ok(Self {
            state,
            world,
            jump: r.take()?,
            suit: r.take()?,
        })
    }
}

impl regia_detsim::walker::StateHash for LockstepWalker {
    fn hash_into(&self, m: &mut regia_detsim::hash::Mix) {
        regia_detsim::walker::StateHash::hash_into(&self.state, m);
        m.f32(self.world.gravity_m_s2);
        m.f32(self.world.air_density_kg_m3);
        m.u64(u64::from(self.world.vacuum));
        m.u64(u64::from(self.world.to_le_bytes()[WorldPhysics::BYTES - 1]));
        m.fold(&self.jump);
        m.fold(&self.suit);
    }
}

#[cfg(test)]
mod tests {
    use regia_detsim::walker::FlatMover;
    use regia_scene::Transform;

    use super::super::{Character, FlatPlaneQuery, step_character};
    use super::*;

    const DT: f32 = 1.0 / 60.0;

    /// The scripted inputs of both tests: walk forward, run, jump at tick 40, steer right, crouch,
    /// release.
    fn script(tick: u32) -> CharacterInput {
        let mut input = CharacterInput {
            move_dir: Vec3::new(0.0, 0.0, -1.0),
            ..CharacterInput::default()
        };
        if (20..60).contains(&tick) {
            input.sprint = true;
        }
        if tick == 40 {
            input.jump = true;
        }
        if (90..130).contains(&tick) {
            input.move_dir = Vec3::new(0.6, 0.0, -0.8);
        }
        if (150..180).contains(&tick) {
            input.crouch = true;
        }
        if tick >= 200 {
            input.move_dir = Vec3::ZERO;
        }
        input
    }

    fn spawn(world: &mut World, lockstep: bool) -> Entity {
        let movement = CharacterMovement::default();
        let transform = Transform::from_translation(Vec3::new(0.0, 1.2, 0.0));
        let walker = LockstepWalker::new(&movement, &transform, WorldPhysics::EARTH, true);
        let mut e = world.spawn((
            Character,
            movement,
            transform,
            CharacterState {
                grounded: true,
                ..CharacterState::default()
            },
            CharacterInput::default(),
        ));
        if lockstep {
            e.insert(walker);
        }
        e.id()
    }

    #[test]
    fn framework_lockstep_path_matches_walker_step() {
        let mut world = World::new();
        let entity = spawn(&mut world, true);
        let mover = FlatMover::new(0.0);
        let mut walker = world.get::<LockstepWalker>(entity).cloned().expect("walker");
        let params = walker_params(&CharacterMovement::default(), &walker);
        assert_eq!(params, WalkerParams::DEFAULT.sanitized());
        let mut jumped = false;
        for tick in 0..240 {
            let input = walker_input(&script(tick), walker.state.yaw, false);
            let framework =
                step_character_lockstep(&mut world, &mover, entity, &input, DT).expect("a walker");
            let direct = walker::step(&params, &walker.world, &mover, &mut walker.state, &input, DT);
            assert_eq!(framework, direct, "tick {tick}");
            jumped |= direct.jumped;
            let stepped = world.get::<LockstepWalker>(entity).expect("walker").state;
            assert_eq!(
                format!("{stepped:?}"),
                format!("{:?}", walker.state),
                "tick {tick}: the framework path is the walker step, bit for bit"
            );
            let t = world.get::<Transform>(entity).expect("transform").translation;
            assert_eq!(t.to_array().map(f32::to_bits), stepped.pos.map(f32::to_bits));
            let cs = world.get::<CharacterState>(entity).expect("state");
            assert_eq!(cs.grounded, stepped.grounded);
            assert_eq!(
                world.get::<CharacterMovement>(entity).expect("movement").mode,
                movement_mode(stepped.mode)
            );
        }
        assert!(jumped, "the script jumps");
        // An entity without the component is left to the native path.
        let plain = spawn(&mut world, false);
        let input = walker_input(&script(0), 0.0, false);
        assert_eq!(
            step_character_lockstep(&mut world, &mover, plain, &input, DT),
            None
        );
    }

    /// The native path and the lockstep path agree within a tolerance on flat ground (their rules
    /// are the same; their arithmetic is not).
    #[test]
    fn native_and_lockstep_paths_agree_on_flat_ground() {
        let mut world = World::new();
        let native = spawn(&mut world, false);
        let lockstep = spawn(&mut world, true);
        let mover = FlatMover::new(0.0);
        let mut worst = 0.0_f32;
        for tick in 0..240 {
            let input = script(tick);
            step_character(&mut world, &FlatPlaneQuery, native, &input, DT);
            let yaw = world.get::<LockstepWalker>(lockstep).expect("walker").state.yaw;
            let report = step_character_lockstep(
                &mut world,
                &mover,
                lockstep,
                &walker_input(&input, yaw, false),
                DT,
            )
            .expect("a walker");
            assert!(!report.skipped);
            let a = world.get::<Transform>(native).expect("t").translation;
            let b = world.get::<Transform>(lockstep).expect("t").translation;
            worst = worst.max((a - b).length());
            let (sa, sb) = (
                world.get::<CharacterState>(native).expect("s"),
                world.get::<CharacterState>(lockstep).expect("s"),
            );
            assert_eq!(sa.grounded, sb.grounded, "tick {tick}");
            assert_eq!(sa.crouched, sb.crouched, "tick {tick}");
            assert_eq!(sa.jumps_used, sb.jumps_used, "tick {tick}");
            assert!((sa.velocity - sb.velocity).length() < 1.0e-3, "tick {tick}");
            let ya = rotation_yaw(world.get::<Transform>(native).expect("t").rotation);
            let yb = rotation_yaw(world.get::<Transform>(lockstep).expect("t").rotation);
            assert!(
                walker::wrap_angle(ya - yb).abs() < 1.0e-3,
                "tick {tick}: yaw {ya} vs {yb}"
            );
        }
        assert!(worst < 1.0e-3, "positions differ by up to {worst} m");
    }
}

#[cfg(test)]
mod shared_step_tests {
    use super::*;
    use regia_detsim::walker::{CharacterStep, FlatMover, StepTick};

    #[test]
    fn shared_character_trait_keeps_lockstep_component_bits() {
        let movement = CharacterMovement::default();
        let mut component = LockstepWalker::new(&movement, &Transform::default(), WorldPhysics::EARTH, true);
        let params = walker_params(&movement, &component);
        let mut direct = component.state;
        let mover = FlatMover::new(0.0);
        for i in 0u64..180 {
            let input = WalkerInput {
                move_z: -0.75,
                jump_pressed: i.is_multiple_of(60),
                crouch: i % 80 < 20,
                ..WalkerInput::default()
            };
            let expected = walker::step(&params, &component.world, &mover, &mut direct, &input, 1.0 / 60.0);
            let got = CharacterStep::step(
                &movement,
                &mover,
                &mut component,
                &input,
                StepTick {
                    dt: 1.0 / 60.0,
                    mode: regia_detsim::walker::Mode::Strict,
                    math: &regia_detsim::walker::PinnedLibm,
                },
            );
            assert_eq!(expected, got);
            assert_eq!(
                regia_detsim::state::snapshot(&direct, i).expect("valid test fixture"),
                regia_detsim::state::snapshot(&component.state, i).expect("valid test fixture")
            );
        }
    }
}

#[cfg(test)]
mod saved_component_tests {
    use super::*;
    use regia_detsim::state::{restore, snapshot};
    use regia_detsim::walker::StateHash;

    #[test]
    fn component_snapshot_and_hash_include_world_and_suit_settings() {
        let component = LockstepWalker::new(
            &CharacterMovement::default(),
            &Transform::default(),
            WorldPhysics::EARTH,
            true,
        );
        let bytes = snapshot(&component, 17).expect("valid test fixture");
        let (tick, back): (u64, LockstepWalker) = restore(&bytes).expect("valid test fixture");
        assert_eq!(tick, 17);
        assert_eq!(bytes, snapshot(&back, 17).expect("valid test fixture"));
        assert_eq!(component.state_hash(), back.state_hash());
        let mut world = component.clone();
        world.world.gravity_m_s2 += 1.0;
        let mut jump = component.clone();
        jump.jump = Some(JumpRule::Velocity(3.0));
        let mut suit = component.clone();
        suit.suit = Some(SuitFlight::ROCKET);
        for changed in [world, jump, suit] {
            assert_ne!(changed.state_hash(), component.state_hash());
        }
    }
}
