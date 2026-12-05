// SPDX-License-Identifier: MPL-2.0
//! The walker as an F-02 golden scenario (`walker_mix`) and as a rate-gate model.

use crate::ballistic::LowG;
use crate::golden::rate_gate::RateModel;
use crate::golden::scenarios::SplitMix64;
use crate::golden::{DetRun, DetScenario, StateHasher};
use crate::math;
use crate::site_physics::WorldPhysics;
use crate::tick::TickRate;

use super::{
    FlatMover, HeightfieldMover, JumpRule, SuitFlight, WalkerInput, WalkerParams, WalkerState, step,
};

/// The procedural field of `walker_mix`: rolling ground (0.6 m swells) plus terraces that rise
/// 0.2 m every 2 m along X and drop 0.8 m every 8 m.
pub fn walker_mix_field(x: f32, z: f32) -> f32 {
    let swell = 0.6 * math::sin(0.35 * x) * math::cos(0.27 * z);
    let terrace = ((x * 0.5) as i32).rem_euclid(4) as f32 * 0.2;
    swell + terrace
}

/// Low-g gravity of `walker_mix`'s second and third walkers, m/s².
pub const WALKER_MIX_LOW_G: f32 = 1.62;

/// Seeded walkers on a procedural field as a [`DetScenario`] (`walker_mix`, 600 ticks at 60 Hz):
///
/// 0. an Earth walker ([`WalkerParams::DEFAULT`]) with a rocket suit ([`SuitFlight::ROCKET`]);
/// 1. a low-g walker (1.62 m/s², vacuum, mode A, [`LowG::Governor`]) with the suit jump
///    ([`JumpRule::Apex`] of 2.25 m), a double jump and an air-driven suit (so no thrust: vacuum);
/// 2. the same walker on a mode B world ([`LowG::Physical`]).
///
/// Every 20 ticks each walker draws a new stick, run and crouch from the seeded stream; a jump press
/// comes about one tick in 25 and the thrust button is held in about one 20-tick window in four. The
/// golden hashes every [`WalkerState`] word of each walker after each tick.
#[derive(Debug, Clone)]
pub struct WalkerMix {
    walkers: [(WalkerParams, WorldPhysics, WalkerState, WalkerInput); 3],
    rng: SplitMix64,
    dt: f32,
}

impl WalkerMix {
    /// The scenario reset for its default run.
    pub fn new() -> Self {
        let earth = WalkerParams {
            suit: Some(SuitFlight::ROCKET),
            ..WalkerParams::DEFAULT
        };
        let low = WalkerParams {
            jump: JumpRule::Apex { earth_apex_m: 2.25 },
            max_jumps: 2,
            suit: Some(SuitFlight {
                atmosphere_driven: true,
                ..SuitFlight::ROCKET
            }),
            ..WalkerParams::DEFAULT
        };
        let low_world = |low_g| WorldPhysics {
            gravity_m_s2: WALKER_MIX_LOW_G,
            air_density_kg_m3: 0.0,
            vacuum: true,
            low_g,
        };
        let mut s = WalkerMix {
            walkers: [
                (
                    earth,
                    WorldPhysics::EARTH,
                    WalkerState::default(),
                    WalkerInput::default(),
                ),
                (
                    low,
                    low_world(LowG::Governor),
                    WalkerState::default(),
                    WalkerInput::default(),
                ),
                (
                    low,
                    low_world(LowG::Physical),
                    WalkerState::default(),
                    WalkerInput::default(),
                ),
            ],
            rng: SplitMix64::new(0),
            dt: TickRate::DEFAULT.dt(),
        };
        s.reset(&s.default_run());
        s
    }

    /// The walkers' states after the last step.
    pub fn states(&self) -> [WalkerState; 3] {
        [self.walkers[0].2, self.walkers[1].2, self.walkers[2].2]
    }
}

impl Default for WalkerMix {
    fn default() -> Self {
        WalkerMix::new()
    }
}

/// Feeds every word of `s` into `h`, in declaration order (the golden `walker_mix` and the agent's
/// `detsim.walker_simulate` hash a walker with it).
pub fn hash_walker(h: &mut StateHasher, s: &WalkerState) {
    h.f32("pos_x", s.pos[0]);
    h.f32("pos_y", s.pos[1]);
    h.f32("pos_z", s.pos[2]);
    h.f32("vel_x", s.vel[0]);
    h.f32("vel_y", s.vel[1]);
    h.f32("vel_z", s.vel[2]);
    h.f32("yaw", s.yaw);
    h.bool("grounded", s.grounded);
    h.f32("normal_x", s.ground_normal[0]);
    h.f32("normal_y", s.ground_normal[1]);
    h.f32("normal_z", s.ground_normal[2]);
    h.f32("ground_vel_x", s.ground_velocity[0]);
    h.f32("ground_vel_y", s.ground_velocity[1]);
    h.f32("ground_vel_z", s.ground_velocity[2]);
    h.bool("crouched", s.crouched);
    h.u32("jumps_used", u32::from(s.jumps_used));
    h.f32("coyote_left", s.coyote_left);
    h.f32("buffer_left", s.buffer_left);
    h.f32("fuel_left", s.fuel_left);
    h.f32("landed_speed", s.landed_speed);
    h.bool("jumping", s.jumping);
    h.u32("mode", s.mode as u32);
}

impl DetScenario for WalkerMix {
    fn name(&self) -> &str {
        "walker_mix"
    }

    fn default_run(&self) -> DetRun {
        DetRun::new(0x57A1_CE12, 600, TickRate::DEFAULT)
    }

    fn reset(&mut self, run: &DetRun) {
        self.rng = SplitMix64::new(run.seed);
        self.dt = run.rate.dt();
        for (i, (params, _, state, input)) in self.walkers.iter_mut().enumerate() {
            let x = i as f32 * 3.0;
            let y = walker_mix_field(x, 0.0) + params.radius + params.half_height;
            *state = WalkerState::at(params, [x, y, 0.0], true);
            *input = WalkerInput::default();
        }
    }

    fn step(&mut self, tick: u32) {
        let mover = HeightfieldMover::new(walker_mix_field);
        for (params, world, state, input) in self.walkers.iter_mut() {
            if tick.is_multiple_of(20) {
                input.move_x = self.rng.signed();
                input.move_z = self.rng.signed();
                input.sprint = self.rng.unit() < 0.4;
                input.crouch = self.rng.unit() < 0.1;
                input.fly_held = self.rng.unit() < 0.25;
            }
            input.jump_pressed = self.rng.unit() < 0.04;
            step(params, world, &mover, state, input, self.dt);
        }
    }

    fn hash_state(&self, h: &mut StateHasher) {
        for (i, (_, _, state, _)) in self.walkers.iter().enumerate() {
            h.item("walker", i as u32);
            hash_walker(h, state);
        }
    }

    fn flip_bit(&mut self, bit: u32) -> bool {
        let x = &mut self.walkers[0].2.pos[0];
        *x = f32::from_bits(x.to_bits() ^ (1 << (bit % 32)));
        true
    }
}

/// The walker as a [`RateModel`] for the 60 Hz vs 120 Hz gates
/// ([`crate::golden::rate_gate::measure`]): one walker on a flat floor. Throttle walks forward
/// (-Z), strafe and steer walk along +X (the walker turns to face its movement).
#[derive(Debug, Clone)]
pub struct WalkerRateModel {
    /// The walker's settings.
    pub params: WalkerParams,
    /// The world.
    pub world: WorldPhysics,
    /// The walker's state.
    pub state: WalkerState,
}

impl WalkerRateModel {
    /// A walker with `params` standing on Earth at the origin.
    pub fn new(params: WalkerParams) -> Self {
        WalkerRateModel {
            params,
            world: WorldPhysics::EARTH,
            state: WalkerState::standing(&params, [0.0, 0.0]),
        }
    }
}

impl RateModel for WalkerRateModel {
    fn reset(&mut self) {
        self.state = WalkerState::standing(&self.params, [0.0, 0.0]);
    }

    fn step(&mut self, input: [f32; 3], dt: f32) {
        let walker_input = WalkerInput {
            move_x: input[1] + input[2],
            move_z: -input[0],
            ..WalkerInput::default()
        };
        step(
            &self.params,
            &self.world,
            &FlatMover::new(0.0),
            &mut self.state,
            &walker_input,
            dt,
        );
    }

    fn velocity_xz(&self) -> [f32; 2] {
        [self.state.vel[0], self.state.vel[2]]
    }

    fn yaw(&self) -> f32 {
        self.state.yaw
    }
}
