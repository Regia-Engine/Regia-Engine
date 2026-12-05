// SPDX-License-Identifier: MPL-2.0
//! The dynamic vehicle as an F-02 golden scenario (`ground_vehicle_dynamic_mix`, ADR-10567).

use crate::ballistic::LowG;
use crate::golden::scenarios::SplitMix64;
use crate::golden::{DetRun, DetScenario, StateHasher};
use crate::site_physics::EARTH_G;
use crate::tick::TickRate;

use super::super::GroundField;
use super::super::wheeled::WheeledInput;
use super::contact::{FleetContactConfig, FleetSetup, StaticBox, VehicleContact, step_fleet};
use super::tire::TireParams;
use super::{DynamicParams, DynamicState, WorldPhysics};

/// One world of the mix.
#[derive(Debug, Clone)]
struct MixWorld {
    world: WorldPhysics,
    states: Vec<DynamicState>,
    inputs: Vec<WheeledInput>,
    contacts: u32,
    recovered: u32,
}

/// The dynamic model as a [`DetScenario`] (`ground_vehicle_dynamic_mix`, ADR-10567): four worlds
/// (gravity 9.81, 1.62, 3.71 and 24.79 m/s²; Earth air, vacuum, thin air, Earth air), each with six
/// vehicles (two each of [`GroundVehicleDynamicMix::types`]: a rear-drive car, a front-drive hatch
/// and an all-wheel-drive truck) in two facing rows on [`GroundField`], and three static boxes
/// ([`GroundVehicleDynamicMix::obstacles`]), 1200 ticks at 60 Hz through
/// [`step_fleet`] with [`FleetContactConfig::DEFAULT`]. Every vehicle draws new seeded inputs every
/// 30 ticks (world, then vehicle order); some draws brake or pull the handbrake, and every 7th draw
/// is released. The golden hashes every state word and gear of every vehicle and the counts of
/// contacts and recovered steps.
#[derive(Debug, Clone)]
pub struct GroundVehicleDynamicMix {
    worlds: Vec<MixWorld>,
    rng: SplitMix64,
    dt: f32,
    draws: u32,
    scratch: Vec<VehicleContact>,
}

impl GroundVehicleDynamicMix {
    /// Vehicles per world.
    pub const PER_WORLD: usize = 6;
    /// Ticks between new input draws.
    pub const INPUT_PERIOD: u32 = 30;
    /// The four worlds' gravities, m/s².
    pub const GRAVITIES: [f32; 4] = [EARTH_G, 1.62, 3.71, 24.79];
    /// The four worlds' air densities, kg/m³ (the second world is a vacuum).
    pub const AIR: [f32; 4] = [1.2, 0.0, 0.02, 1.2];

    /// The three vehicle types: [`DynamicParams::DEFAULT`] (rear drive), a light front-drive hatch
    /// and a heavy all-wheel-drive truck (40 % front).
    pub fn types() -> [DynamicParams; 3] {
        let hatch = DynamicParams {
            mass_kg: 1100.0,
            yaw_inertia_kg_m2: 1600.0,
            pitch_inertia_kg_m2: 1500.0,
            roll_inertia_kg_m2: 420.0,
            front_axle_m: 1.0,
            rear_axle_m: 1.45,
            track_width_m: 1.5,
            half_length_m: 2.0,
            half_width_m: 0.85,
            body_height_m: 1.4,
            wheel_radius_m: 0.3,
            wheel_inertia_kg_m2: 0.9,
            rest_length_m: 0.38,
            travel_m: 0.2,
            spring_n_m: 26_000.0,
            damper_n_s_m: 2_600.0,
            bump_stiffness_n_m: 260_000.0,
            max_steer_rad: 0.65,
            steer_rate_rad_s: 3.0,
            tire: TireParams {
                mu: 0.95,
                long_stiffness: 17.0,
                cornering_stiffness: 13.0,
                low_speed_m_s: 1.5,
                relaxation_length_m: 0.3,
                standstill_damping: 3.0,
            },
            rolling_resistance: 0.013,
            drag_area_m2: 0.6,
            torque_curve: [
                [1000.0, 110.0],
                [2500.0, 140.0],
                [4000.0, 150.0],
                [5500.0, 145.0],
                [6500.0, 130.0],
                [7000.0, 110.0],
            ],
            idle_rpm: 850.0,
            redline_rpm: 7000.0,
            engine_brake_nm: 30.0,
            gears: [3.6, 2.2, 1.5, 1.12, 0.9],
            reverse_ratio: 3.4,
            final_drive: 4.1,
            efficiency: 0.9,
            upshift_rpm: 6500.0,
            downshift_rpm: 3000.0,
            drive_front: 1.0,
            brake_torque_nm: 5_500.0,
            brake_front: 0.7,
            handbrake_torque_nm: 2_500.0,
            substeps: 4,
        };
        let truck = DynamicParams {
            mass_kg: 2600.0,
            yaw_inertia_kg_m2: 5200.0,
            pitch_inertia_kg_m2: 4800.0,
            roll_inertia_kg_m2: 1300.0,
            front_axle_m: 1.5,
            rear_axle_m: 1.7,
            track_width_m: 1.75,
            half_length_m: 2.7,
            half_width_m: 1.0,
            body_height_m: 1.9,
            wheel_radius_m: 0.4,
            wheel_inertia_kg_m2: 2.0,
            rest_length_m: 0.5,
            travel_m: 0.3,
            spring_n_m: 60_000.0,
            damper_n_s_m: 6_000.0,
            bump_stiffness_n_m: 600_000.0,
            max_steer_rad: 0.55,
            steer_rate_rad_s: 2.0,
            tire: TireParams {
                mu: 0.9,
                long_stiffness: 15.0,
                cornering_stiffness: 11.0,
                low_speed_m_s: 1.5,
                relaxation_length_m: 0.3,
                standstill_damping: 3.0,
            },
            rolling_resistance: 0.015,
            drag_area_m2: 1.1,
            torque_curve: [
                [800.0, 380.0],
                [1500.0, 460.0],
                [2500.0, 500.0],
                [3500.0, 470.0],
                [4300.0, 420.0],
                [4800.0, 360.0],
            ],
            idle_rpm: 700.0,
            redline_rpm: 4800.0,
            engine_brake_nm: 80.0,
            gears: [4.2, 2.5, 1.6, 1.15, 0.85],
            reverse_ratio: 3.8,
            final_drive: 3.7,
            efficiency: 0.88,
            upshift_rpm: 4300.0,
            downshift_rpm: 2000.0,
            drive_front: 0.4,
            brake_torque_nm: 14_000.0,
            brake_front: 0.6,
            handbrake_torque_nm: 5_000.0,
            substeps: 4,
        };
        [DynamicParams::DEFAULT, hatch, truck]
    }

    /// The three static boxes of every world: a wall across the far end, a pillar between the
    /// rows and a long low barrier at an angle on the right.
    pub fn obstacles() -> [StaticBox; 3] {
        [
            StaticBox {
                center: [0.0, -40.0],
                yaw: core::f32::consts::FRAC_PI_2,
                half_length_m: 30.0,
                half_width_m: 1.0,
                y_min: -100.0,
                y_max: 100.0,
            },
            StaticBox {
                center: [4.0, -8.0],
                yaw: 0.3,
                half_length_m: 0.8,
                half_width_m: 0.8,
                y_min: -100.0,
                y_max: 100.0,
            },
            StaticBox {
                center: [22.0, -10.0],
                yaw: 0.5,
                half_length_m: 12.0,
                half_width_m: 0.6,
                y_min: -100.0,
                y_max: 100.0,
            },
        ]
    }

    /// Parameters per vehicle slot (types repeat in order).
    fn slot_params() -> [DynamicParams; Self::PER_WORLD] {
        let t = Self::types();
        [t[0], t[1], t[2], t[0], t[1], t[2]]
    }

    /// The scenario reset for its default run.
    pub fn new() -> Self {
        let mut s = GroundVehicleDynamicMix {
            worlds: Vec::new(),
            rng: SplitMix64::new(0),
            dt: TickRate::DEFAULT.dt(),
            draws: 0,
            scratch: Vec::with_capacity(64),
        };
        s.reset(&s.default_run());
        s
    }

    /// The vehicles of world `w` (0..4), or an empty slice.
    pub fn vehicles(&self, w: usize) -> &[DynamicState] {
        self.worlds.get(w).map_or(&[], |m| m.states.as_slice())
    }

    /// Contacts resolved so far, summed over every world.
    pub fn contacts(&self) -> u32 {
        self.worlds.iter().map(|m| m.contacts).sum()
    }

    /// Recovered (non-finite) steps so far, summed over every world.
    pub fn recovered_steps(&self) -> u32 {
        self.worlds.iter().map(|m| m.recovered).sum()
    }
}

impl Default for GroundVehicleDynamicMix {
    fn default() -> Self {
        GroundVehicleDynamicMix::new()
    }
}

impl DetScenario for GroundVehicleDynamicMix {
    fn name(&self) -> &str {
        "ground_vehicle_dynamic_mix"
    }

    fn default_run(&self) -> DetRun {
        DetRun::new(0xD1_7A_C0_25, 1200, TickRate::DEFAULT)
    }

    fn reset(&mut self, run: &DetRun) {
        self.worlds.clear();
        let params = Self::slot_params();
        for (w, (gravity, air)) in Self::GRAVITIES.into_iter().zip(Self::AIR).enumerate() {
            let world = WorldPhysics {
                gravity_m_s2: gravity,
                air_density_kg_m3: air,
                vacuum: w == 1,
                low_g: LowG::Governor,
            };
            let mut states = Vec::with_capacity(Self::PER_WORLD);
            for (i, p) in params.iter().enumerate() {
                let row = i / 3;
                let x = (i % 3) as f32 * 7.0 - 7.0 + w as f32 * 0.5;
                let (z, yaw) = if row == 0 {
                    (0.0, 0.05 * i as f32)
                } else {
                    (-18.0, core::f32::consts::PI - 0.04 * i as f32)
                };
                states.push(DynamicState::settled(p, &world, &GroundField, x, z, yaw));
            }
            self.worlds.push(MixWorld {
                world,
                states,
                inputs: vec![WheeledInput::default(); Self::PER_WORLD],
                contacts: 0,
                recovered: 0,
            });
        }
        self.rng = SplitMix64::new(run.seed);
        self.dt = run.rate.dt();
        self.draws = 0;
    }

    fn step(&mut self, tick: u32) {
        if tick.is_multiple_of(Self::INPUT_PERIOD) {
            let release = self.draws % 7 == 3;
            self.draws += 1;
            for m in &mut self.worlds {
                for input in &mut m.inputs {
                    let throttle = self.rng.unit() * 1.3 - 0.3;
                    let steer = self.rng.signed() * 0.8;
                    let roll = self.rng.unit();
                    *input = if release {
                        WheeledInput {
                            steer,
                            ..WheeledInput::default()
                        }
                    } else {
                        WheeledInput {
                            throttle,
                            brake: if roll < 0.1 { 0.8 } else { 0.0 },
                            steer,
                            handbrake: roll > 0.93,
                        }
                    };
                }
            }
        }
        let params = Self::slot_params();
        let obstacles = Self::obstacles();
        let setup = FleetSetup {
            params: &params,
            obstacles: &obstacles,
            config: FleetContactConfig::DEFAULT,
        };
        let dt = self.dt;
        for m in &mut self.worlds {
            match step_fleet(
                &setup,
                &m.world,
                &GroundField,
                &mut m.states,
                &m.inputs,
                dt,
                &mut self.scratch,
            ) {
                Ok(stats) => {
                    m.contacts += stats.contacts;
                    m.recovered += stats.recovered;
                }
                // The slices are built parallel and the configuration is the valid default.
                Err(_) => m.recovered += 1000,
            }
        }
    }

    fn hash_state(&self, h: &mut StateHasher) {
        let mut slot = 0;
        for m in &self.worlds {
            for s in &m.states {
                h.item("vehicle", slot);
                slot += 1;
                for (name, w) in super::STATE_WORD_NAMES.into_iter().zip(s.words()) {
                    h.f32(name, w);
                }
                h.u32("gear", s.gear as i32 as u32);
            }
        }
        h.u32("contacts", self.contacts());
        h.u32("recovered", self.recovered_steps());
    }

    fn flip_bit(&mut self, bit: u32) -> bool {
        match self.worlds.first_mut().and_then(|m| m.states.first_mut()) {
            Some(s) => {
                s.pos[0] = f32::from_bits(s.pos[0].to_bits() ^ (1 << (bit % 32)));
                true
            }
            None => false,
        }
    }
}
