// SPDX-License-Identifier: MPL-2.0
//! Built-in hover and wheeled-vehicle dials (ADR-16406).
//!
//! [`install`] binds the craft and car components and seeds the shared set from the engine
//! defaults. [`apply_physics_dials`] commits the queue and copies those values before the drive
//! systems. An ECS-free caller uses [`Tunable::apply`] on its own config, or [`feel_hull`] and
//! [`feel_car`] for a feel run.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_detsim::hover::HoverParams;
use regia_tune::ecs::{self, SharedTune};
use regia_tune::{DialKind, DialSpec, Tunable, TuneError, TuneSet, TuneValue};
use tracing::debug_span;

use crate::hover::{HoverConfig, HoverController};
use crate::vehicle::{VehicleConfig, VehicleController, WheelConfig};

fn f32_spec(
    id: &str,
    group: &str,
    label: &str,
    unit: &str,
    span: (f64, f64, f64),
    hints: (&str, &str),
) -> DialSpec {
    let (min, max, step) = span;
    let (low, high) = hints;
    DialSpec::new(id, group, DialKind::F32)
        .label(label)
        .unit(unit)
        .range(min, max)
        .step(step)
        .hints(low, high)
}

macro_rules! f32_pack {
    ($ty:ty, $group:literal, $prefix:literal, [$($field:ident, $label:literal, $unit:literal, $min:expr, $max:expr, $step:expr, $low:literal, $high:literal,)*]) => {
        impl Tunable for $ty {
            fn dials() -> Vec<DialSpec> {
                vec![
                    $(
                        f32_spec(
                            concat!($prefix, ".", stringify!($field)),
                            $group,
                            $label,
                            $unit,
                            ($min, $max, $step),
                            ($low, $high),
                        ),
                    )*
                ]
            }

            fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
                $(
                    set.register_f32(
                        f32_spec(
                            concat!($prefix, ".", stringify!($field)),
                            $group,
                            $label,
                            $unit,
                            ($min, $max, $step),
                            ($low, $high),
                        ),
                        self.$field,
                    )?;
                )*
                Ok(())
            }

            fn apply(&mut self, set: &TuneSet) {
                self.apply_side(set, true);
            }
        }

        impl $ty {
            /// Registers each dial of the pack whose id is not registered yet, from `self`.
            fn seed_missing(&self, set: &mut TuneSet) {
                $(
                    if set.get(concat!($prefix, ".", stringify!($field))).is_none() {
                        let _ = set.register_f32(
                            f32_spec(
                                concat!($prefix, ".", stringify!($field)),
                                $group,
                                $label,
                                $unit,
                                ($min, $max, $step),
                                ($low, $high),
                            ),
                            self.$field,
                        );
                    }
                )*
            }

            /// Copies committed live values when `live` is true, otherwise the shipped baseline.
            ///
            /// A missing dial leaves the field unchanged. Queued edits stay queued.
            pub fn apply_side(&mut self, set: &TuneSet, live: bool) {
                $(
                    let stored = if live {
                        set.get(concat!($prefix, ".", stringify!($field)))
                    } else {
                        set.shipped(concat!($prefix, ".", stringify!($field)))
                    };
                    if let Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) = stored {
                        self.$field = value;
                    }
                )*
            }
        }
    };
}

// Step 0 keeps a default that is not a dyadic multiple bit-exact when a later edit snaps.
f32_pack!(
    HoverConfig,
    "HOVER",
    "hover",
    [
        chassis_mass,
        "Mass",
        "kg",
        1.0,
        1000000.0,
        1.0,
        "light",
        "heavy",
        hover_height,
        "Height",
        "m",
        0.25,
        20.0,
        0.25,
        "low",
        "high",
        stiffness,
        "Lift",
        "1/s2",
        0.0,
        1000.0,
        1.0,
        "soft",
        "stiff",
        damping,
        "Damping",
        "1/s",
        0.0,
        100.0,
        1.0,
        "loose",
        "tight",
        max_thruster_force,
        "Thruster force",
        "N",
        0.0,
        10000000.0,
        100.0,
        "weak",
        "strong",
        max_drive_force,
        "Acceleration",
        "N",
        0.0,
        10000000.0,
        100.0,
        "lazy",
        "sharp",
        max_brake_force,
        "Brake",
        "N",
        0.0,
        10000000.0,
        100.0,
        "long",
        "short",
        max_yaw_torque,
        "Turn rate",
        "N.m",
        0.0,
        1000000.0,
        10.0,
        "slow",
        "quick",
        lateral_grip,
        "Strafe",
        "1/s",
        0.0,
        1000.0,
        1.0,
        "ice",
        "rail",
        angular_damping,
        "Yaw damping",
        "1/s",
        0.0,
        100.0,
        1.0,
        "loose",
        "tight",
    ]
);

f32_pack!(
    VehicleConfig,
    "VEHICLE",
    "vehicle",
    [
        chassis_mass,
        "Mass",
        "kg",
        1.0,
        1000000.0,
        1.0,
        "light",
        "heavy",
        max_engine_force,
        "Engine force",
        "N",
        0.0,
        10000000.0,
        10.0,
        "lazy",
        "sharp",
        max_brake_force,
        "Brake",
        "N",
        0.0,
        10000000.0,
        10.0,
        "long",
        "short",
        rolling_resistance,
        "Rolling drag",
        "N",
        0.0,
        1000000.0,
        1.0,
        "glide",
        "drag",
        max_steer_angle,
        "Steer lock",
        "rad",
        0.0,
        1.5,
        0.25,
        "narrow",
        "wide",
    ]
);

f32_pack!(
    WheelConfig,
    "VEHICLE",
    "vehicle.wheel",
    [
        radius,
        "Radius",
        "m",
        0.05,
        2.0,
        0.0,
        "small",
        "large",
        suspension_rest_length,
        "Rest length",
        "m",
        0.0,
        2.0,
        0.0,
        "short",
        "long",
        suspension_travel,
        "Travel",
        "m",
        0.0,
        2.0,
        0.25,
        "stiff",
        "long",
        suspension_stiffness,
        "Spring",
        "1/s2",
        0.0,
        1000.0,
        1.0,
        "soft",
        "stiff",
        suspension_compression_damping,
        "Bump damp",
        "1/s",
        0.0,
        100.0,
        0.0,
        "loose",
        "tight",
        suspension_relaxation_damping,
        "Rebound damp",
        "1/s",
        0.0,
        100.0,
        0.0,
        "loose",
        "tight",
        max_suspension_force,
        "Spring force",
        "N",
        0.0,
        10000000.0,
        100.0,
        "weak",
        "strong",
        friction_slip,
        "Grip",
        "1",
        0.0,
        100.0,
        0.5,
        "slide",
        "hook",
        side_friction_stiffness,
        "Cornering",
        "1",
        0.0,
        10.0,
        0.25,
        "loose",
        "sharp",
    ]
);

impl Tunable for HoverController {
    fn dials() -> Vec<DialSpec> {
        HoverConfig::dials()
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        // The pack baseline is the engine craft, not whichever entity happens to spawn first.
        HoverConfig::default().seed(set)
    }

    fn apply(&mut self, set: &TuneSet) {
        self.craft.apply_dials(set);
    }
}

impl Tunable for VehicleController {
    fn dials() -> Vec<DialSpec> {
        let mut specs = VehicleConfig::dials();
        specs.extend(WheelConfig::dials());
        specs
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        VehicleConfig::default().seed(set)?;
        WheelConfig::default().seed(set)?;
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        self.vehicle.apply_dials(set);
    }
}

fn stored_f32(set: &TuneSet, id: &str, live: bool) -> Option<f32> {
    let stored = if live { set.get(id) } else { set.shipped(id) };
    match stored {
        Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) => Some(value),
        _ => None,
    }
}

/// Scales `slot` by live/shipped of `id`. A missing dial, or a zero baseline, leaves `slot`.
fn scale_by_dial(slot: &mut f32, set: &TuneSet, id: &str, engine_default: f32, live: bool) {
    let Some(value) = stored_f32(set, id, live) else {
        return;
    };
    let baseline = stored_f32(set, id, false).unwrap_or(engine_default);
    if baseline == 0.0 {
        return;
    }
    *slot *= value / baseline;
}

/// The hull a feel scenario flies.
///
/// Hull dials (`hover.hull.*`) are copied first. Craft dials then scale the matching hull
/// numbers by live/shipped, so a change to lift, damping, acceleration, strafe or turn rate
/// moves the feel run. The shipped side of an unchanged set stays the engine hull.
#[must_use]
pub fn feel_hull(set: &TuneSet) -> HoverParams {
    hull_from(set, true)
}

/// The hull at the shipped baseline. See [`feel_hull`].
#[must_use]
pub fn feel_hull_shipped(set: &TuneSet) -> HoverParams {
    hull_from(set, false)
}

fn hull_from(set: &TuneSet, live: bool) -> HoverParams {
    let mut hull = HoverParams::DEFAULT_HULL;
    hull.apply_side(set, live);
    let craft = HoverConfig::default();
    scale_by_dial(
        &mut hull.height_spring,
        set,
        "hover.stiffness",
        craft.stiffness,
        live,
    );
    scale_by_dial(&mut hull.height_damper, set, "hover.damping", craft.damping, live);
    scale_by_dial(
        &mut hull.thrust_accel,
        set,
        "hover.max_drive_force",
        craft.max_drive_force,
        live,
    );
    scale_by_dial(
        &mut hull.lat_grip,
        set,
        "hover.lateral_grip",
        craft.lateral_grip,
        live,
    );
    // One turn-rate dial scales both yaw rates. Each scale reads the hull value already copied.
    scale_by_dial(
        &mut hull.yaw_rate_at_rest,
        set,
        "hover.max_yaw_torque",
        craft.max_yaw_torque,
        live,
    );
    scale_by_dial(
        &mut hull.yaw_rate_at_speed,
        set,
        "hover.max_yaw_torque",
        craft.max_yaw_torque,
        live,
    );
    hull
}

/// The car a feel scenario drives: chassis scalars, then the shared wheel scalars on every wheel.
#[must_use]
pub fn feel_car(set: &TuneSet) -> VehicleConfig {
    car_from(set, true)
}

/// The car at the shipped baseline. See [`feel_car`].
#[must_use]
pub fn feel_car_shipped(set: &TuneSet) -> VehicleConfig {
    car_from(set, false)
}

fn car_from(set: &TuneSet, live: bool) -> VehicleConfig {
    let mut car = VehicleConfig::default();
    car.apply_side(set, live);
    for wheel in &mut car.wheels {
        wheel.apply_side(set, live);
    }
    car
}

/// Seeds the craft, the car, the shared wheel and the lockstep packs.
///
/// An id that is already registered is left as it is, including its shipped baseline.
pub fn seed(set: &mut TuneSet) -> Result<(), TuneError> {
    HoverConfig::default().seed_missing(set);
    VehicleConfig::default().seed_missing(set);
    WheelConfig::default().seed_missing(set);
    regia_detsim::dials::seed(set)
}

/// Binds the hover and vehicle components and seeds the shared set.
///
/// Does not call [`regia_tune::ecs::TunePlugin::install`], which would replace a set another
/// pack or the game already stored. After the seed, the current generation is marked copied so
/// the first tick does not overwrite authored components with the engine defaults.
pub fn install(world: &mut World) {
    ecs::ensure_shared(world);
    ecs::bind_component::<HoverController>(world);
    ecs::bind_component::<VehicleController>(world);
    if let Some(shared) = world.get_resource::<SharedTune>() {
        let tune = Arc::clone(&shared.0);
        let mut set = match tune.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = seed(&mut set);
    }
    ecs::arm_current(world);
}

/// Tick counter passed to [`regia_tune::ecs::apply_tunables`].
#[derive(Resource)]
struct DialClock(u64);

/// Commits queued dials and copies them onto bound components.
///
/// A second call in the same generation is a no-op. The drive systems read the copied config
/// on this tick.
pub fn apply_physics_dials(world: &mut World) {
    let _span = debug_span!("tune_packs.physics").entered();
    if world.get_resource::<DialClock>().is_none() {
        world.insert_resource(DialClock(0));
    }
    let tick = {
        let mut clock = world.resource_mut::<DialClock>();
        let tick = clock.0;
        clock.0 = clock.0.wrapping_add(1);
        tick
    };
    ecs::apply_tunables(world, tick);
}

#[cfg(test)]
mod tests {
    use regia_core::math::{Quat, Vec3};
    use regia_feel::Recording;
    use regia_tune::{TuneSet, TuneSource, TuneValue};

    use super::*;

    /// Each id is checked on its own: a game that registered one dial of a pack first still gets
    /// the rest of the pack, and keeps its own value and baseline for the one it registered.
    #[test]
    fn seeding_fills_the_rest_of_a_partly_registered_pack() {
        for (id, other) in [
            ("hover.chassis_mass", "hover.max_drive_force"),
            ("hover.max_drive_force", "hover.chassis_mass"),
            ("vehicle.chassis_mass", "vehicle.max_engine_force"),
            ("vehicle.wheel.radius", "vehicle.wheel.friction_slip"),
        ] {
            let mut set = TuneSet::with_live_edit(true);
            set.register_f32(
                f32_spec(id, "GAME", "Own", "", (0.0, 1.0e7, 0.0), ("low", "high")),
                7.0,
            )
            .expect("register");
            seed(&mut set).expect("seed");
            assert_eq!(set.get(id), Some(TuneValue::F32(7.0)), "{id} is kept");
            assert_eq!(
                set.shipped(id),
                Some(TuneValue::F32(7.0)),
                "{id} baseline is kept"
            );
            assert!(set.get(other).is_some(), "{other} is seeded next to {id}");
        }
    }

    /// A zero shipped baseline has no ratio, so the scaled slot keeps its value.
    #[test]
    fn a_zero_baseline_leaves_the_scaled_slot() {
        let mut set = TuneSet::with_live_edit(true);
        set.register_f32(
            f32_spec(
                "hover.damping",
                "HOVER",
                "Damping",
                "1/s",
                (0.0, 100.0, 0.0),
                ("l", "h"),
            ),
            0.0,
        )
        .expect("register");
        let mut slot = 5.0;
        scale_by_dial(&mut slot, &set, "hover.damping", 4.0, false);
        assert_eq!(slot, 5.0);
        scale_by_dial(&mut slot, &set, "hover.damping", 4.0, true);
        assert_eq!(slot, 5.0);
    }
    use crate::PhysicsWorld;
    use crate::feel::run_scenario_with;
    use crate::hover::spawn_hovercraft;

    fn edited(id: &str, value: f32) -> TuneSet {
        let mut set = TuneSet::with_live_edit(true);
        seed(&mut set).expect("seed");
        set.set(id, TuneValue::F32(value), TuneSource::Agent)
            .expect("set");
        set.apply_pending(1);
        set
    }

    fn speed_bits(rec: &Recording) -> Vec<u64> {
        let index = rec.channel_index("speed").expect("speed");
        rec.rows.iter().map(|row| row.values[index].to_bits()).collect()
    }

    #[test]
    fn hover_drive_force_changes_accel_and_repeats() {
        let set = edited("hover.max_drive_force", 12_000.0);
        let shipped = run_scenario_with(
            "hover-accel",
            "shipped",
            &feel_hull_shipped(&set),
            &VehicleConfig::default(),
        )
        .expect("shipped");
        let live_run = || {
            run_scenario_with("hover-accel", "live", &feel_hull(&set), &VehicleConfig::default())
                .expect("live")
        };
        let live = live_run();
        let again = live_run();
        // The end sample can sit on the same speed cap. The series still moves while one hull
        // reaches that cap sooner.
        assert_ne!(speed_bits(&shipped), speed_bits(&live));
        assert_eq!(live, again);
        let mut a = Vec::new();
        let mut b = Vec::new();
        live.write(&mut a).expect("write");
        again.write(&mut b).expect("write");
        assert_eq!(a, b);
    }

    #[test]
    fn vehicle_engine_force_changes_the_push_and_repeats() {
        let push = |force: f32| {
            let set = edited("vehicle.max_engine_force", force);
            let car = feel_car(&set);
            // One fixed step of drive force over mass, the quantity the simple drivetrain applies.
            car.max_engine_force / car.chassis_mass * (1.0 / 60.0)
        };
        let shipped = push(3_000.0);
        let moved = push(6_000.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        assert_eq!(moved.to_bits(), push(6_000.0).to_bits());
    }

    #[test]
    fn wheel_spring_changes_the_force_and_repeats() {
        let spring = |stiffness: f32| {
            let set = edited("vehicle.wheel.suspension_stiffness", stiffness);
            let car = feel_car(&set);
            let wheel = &car.wheels[0];
            // The wheel push is stiffness * compression * chassis mass.
            wheel.suspension_stiffness * 0.1 * car.chassis_mass
        };
        let shipped = spring(30.0);
        let moved = spring(60.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        assert_eq!(moved.to_bits(), spring(60.0).to_bits());
    }

    #[test]
    fn ecs_keeps_authored_hover_until_a_dial_commits() {
        let mut world = World::new();
        world.insert_resource(PhysicsWorld::default());
        let config = HoverConfig {
            max_drive_force: 7_000.0,
            ..HoverConfig::default()
        };
        let entity =
            spawn_hovercraft(&mut world, config, Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY).expect("spawn");
        install(&mut world);
        apply_physics_dials(&mut world);
        let kept = world
            .get::<HoverController>(entity)
            .expect("craft")
            .craft
            .config()
            .max_drive_force;
        assert_eq!(kept.to_bits(), 7_000.0f32.to_bits());
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let tune = Arc::clone(&shared.0);
            let mut set = tune.lock().expect("lock");
            set.set(
                "hover.max_drive_force",
                TuneValue::F32(12_000.0),
                TuneSource::Agent,
            )
            .expect("set");
        }
        apply_physics_dials(&mut world);
        let copied = world
            .get::<HoverController>(entity)
            .expect("craft")
            .craft
            .config()
            .max_drive_force;
        assert_eq!(copied.to_bits(), 12_000.0f32.to_bits());
    }
}
