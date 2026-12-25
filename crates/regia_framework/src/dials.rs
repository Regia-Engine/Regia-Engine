// SPDX-License-Identifier: MPL-2.0
//! Built-in character and camera dials (ADR-16406).
//!
//! [`install`] binds the movement component, the rig and the director. With the `client` feature
//! it also binds the render camera's field of view. [`apply_framework_dials`] commits the queue
//! and copies before movement and before the rig update.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_tune::ecs::{self, SharedTune};
use regia_tune::{DialKind, DialSpec, Tunable, TuneError, TuneSet, TuneValue};
use tracing::debug_span;

#[cfg(feature = "client")]
use crate::camera::{CameraDirector, CameraMode, CameraRig, FirstPerson, Free, Overhead, Shake, ThirdPerson};
use crate::character::CharacterMovement;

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
                $(
                    if let Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) =
                        set.get(concat!($prefix, ".", stringify!($field)))
                    {
                        self.$field = value;
                    }
                )*
            }
        }
    };
}

// Step 0 where the default is not a dyadic step (0.3, 0.15, 0.9, 1.6, radians).
f32_pack!(
    CharacterMovement,
    "CTRL",
    "character",
    [
        radius,
        "Radius",
        "m",
        0.05,
        2.0,
        0.0,
        "thin",
        "wide",
        half_height,
        "Half height",
        "m",
        0.05,
        3.0,
        0.0,
        "short",
        "tall",
        max_walk_speed,
        "Walk speed",
        "m/s",
        0.0,
        40.0,
        0.5,
        "slow",
        "fast",
        sprint_speed_multiplier,
        "Run speed",
        "1",
        0.0,
        10.0,
        0.0,
        "walk",
        "sprint",
        acceleration,
        "Acceleration",
        "m/s2",
        0.0,
        200.0,
        0.5,
        "lazy",
        "sharp",
        braking_deceleration,
        "Braking",
        "m/s2",
        0.0,
        200.0,
        0.5,
        "glide",
        "stop",
        ground_friction,
        "Friction",
        "1",
        0.0,
        5.0,
        0.0,
        "ice",
        "grip",
        air_control,
        "Air control",
        "1",
        0.0,
        2.0,
        0.0,
        "none",
        "full",
        jump_velocity,
        "Jump",
        "m/s",
        -50.0,
        50.0,
        0.5,
        "low",
        "high",
        coyote_time,
        "Coyote time",
        "s",
        0.0,
        2.0,
        0.0,
        "strict",
        "forgiving",
        jump_buffer_time,
        "Jump buffer",
        "s",
        0.0,
        2.0,
        0.0,
        "strict",
        "early",
        gravity_scale,
        "Gravity",
        "1",
        -5.0,
        5.0,
        0.25,
        "float",
        "heavy",
        max_slope_angle,
        "Max slope",
        "rad",
        0.0,
        1.57,
        0.0,
        "flat",
        "steep",
        step_height,
        "Step height",
        "m",
        0.0,
        2.0,
        0.0,
        "low",
        "high",
        snap_to_ground_distance,
        "Ground snap",
        "m",
        0.0,
        2.0,
        0.25,
        "loose",
        "sticky",
        crouch_half_height,
        "Crouch height",
        "m",
        0.0,
        3.0,
        0.25,
        "low",
        "high",
        crouch_speed_multiplier,
        "Crouch speed",
        "1",
        0.0,
        2.0,
        0.25,
        "slow",
        "full",
        mass,
        "Mass",
        "kg",
        1.0,
        500.0,
        1.0,
        "light",
        "heavy",
        turn_rate,
        "Turn rate",
        "rad/s",
        0.0,
        50.0,
        0.0,
        "slow",
        "quick",
    ]
);

#[cfg(feature = "client")]
f32_pack!(
    ThirdPerson,
    "CAM",
    "camera.chase",
    [
        boom_length,
        "Follow distance",
        "m",
        0.0,
        50.0,
        0.25,
        "close",
        "far",
        lag_speed,
        "Follow lag",
        "1/s",
        0.0,
        100.0,
        0.25,
        "float",
        "snap",
        rotation_lag,
        "Rotation lag",
        "1/s",
        0.0,
        100.0,
        0.25,
        "float",
        "snap",
        min_pitch,
        "Min pitch",
        "rad",
        -3.0,
        0.0,
        0.0,
        "down",
        "level",
        max_pitch,
        "Max pitch",
        "rad",
        0.0,
        3.0,
        0.0,
        "level",
        "up",
        max_lean,
        "Max lean",
        "rad",
        0.0,
        1.0,
        0.0,
        "none",
        "hard",
        lean_gain,
        "Lean",
        "s",
        -2.0,
        2.0,
        0.0,
        "out",
        "in",
        lean_speed,
        "Lean speed",
        "1/s",
        0.0,
        100.0,
        0.25,
        "slow",
        "snappy",
        probe_radius,
        "Probe",
        "m",
        0.0,
        2.0,
        0.0,
        "off",
        "wide",
    ]
);

#[cfg(feature = "client")]
f32_pack!(
    Overhead,
    "CAM",
    "camera.overhead",
    [
        height, "Height", "m", 1.0, 200.0, 0.5, "low", "high", pitch, "Pitch", "rad", -4.0, 1.0, 0.0, "down",
        "level", lag_speed, "Lag", "1/s", 0.0, 100.0, 0.25, "float", "snap",
    ]
);

#[cfg(feature = "client")]
f32_pack!(
    FirstPerson,
    "CAM",
    "camera.eye",
    [bob, "Bob", "m", 0.0, 1.0, 0.25, "still", "bounce",]
);

#[cfg(feature = "client")]
f32_pack!(
    Free,
    "CAM",
    "camera.free",
    [
        speed,
        "Speed",
        "m/s",
        0.0,
        200.0,
        0.25,
        "slow",
        "fast",
        sprint_multiplier,
        "Sprint",
        "1",
        1.0,
        20.0,
        0.25,
        "off",
        "boost",
        accel,
        "Acceleration",
        "1/s",
        0.0,
        100.0,
        0.25,
        "glide",
        "snap",
    ]
);

#[cfg(feature = "client")]
f32_pack!(
    Shake,
    "CAM",
    "camera.shake",
    [
        amplitude,
        "Shake",
        "m",
        0.0,
        5.0,
        0.0,
        "still",
        "hard",
        frequency_hz,
        "Shake rate",
        "Hz",
        0.0,
        60.0,
        0.25,
        "slow",
        "fast",
        duration_secs,
        "Shake time",
        "s",
        0.0,
        10.0,
        0.25,
        "short",
        "long",
        falloff,
        "Shake falloff",
        "1",
        0.0,
        8.0,
        0.25,
        "hold",
        "snap",
    ]
);

#[cfg(feature = "client")]
impl Tunable for CameraRig {
    fn dials() -> Vec<DialSpec> {
        let mut specs = ThirdPerson::dials();
        specs.extend(Overhead::dials());
        specs.extend(FirstPerson::dials());
        specs.extend(Free::dials());
        specs
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        // One registration of each mode's engine defaults, not the mode this rig happens to hold.
        ThirdPerson::default().seed(set)?;
        Overhead::default().seed(set)?;
        FirstPerson::default().seed(set)?;
        Free::default().seed(set)?;
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        match &mut self.mode {
            // `Reflect` also names `apply`. The dial copy is the `Tunable` one.
            CameraMode::ThirdPerson(mode) => Tunable::apply(mode, set),
            CameraMode::Overhead(mode) => Tunable::apply(mode, set),
            CameraMode::FirstPerson(mode) => Tunable::apply(mode, set),
            CameraMode::Free(mode) => Tunable::apply(mode, set),
        }
    }
}

#[cfg(feature = "client")]
impl Tunable for CameraDirector {
    fn dials() -> Vec<DialSpec> {
        Shake::dials()
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        Shake::default().seed(set)
    }

    fn apply(&mut self, set: &TuneSet) {
        self.apply_shake_dials(set);
    }
}

fn seed_absent(set: &mut TuneSet, id: &str, seed: impl FnOnce(&mut TuneSet) -> Result<(), TuneError>) {
    if set.get(id).is_some() {
        return;
    }
    let _ = seed(set);
}

/// Seeds character and camera dials from the engine defaults.
pub fn seed(set: &mut TuneSet) -> Result<(), TuneError> {
    seed_absent(set, "character.radius", |set| {
        CharacterMovement::default().seed(set)
    });
    #[cfg(feature = "client")]
    seed_absent(set, "camera.chase.boom_length", |set| {
        CameraRig::default().seed(set)
    });
    #[cfg(feature = "client")]
    seed_absent(set, "camera.shake.amplitude", |set| Shake::default().seed(set));
    #[cfg(feature = "client")]
    seed_absent(set, "camera.fov", |set| regia_render::Camera::default().seed(set));
    Ok(())
}

/// Binds character and camera copies and seeds the shared set.
///
/// Does not replace a set that is already in the world. Arming after the seed keeps authored
/// components until a later commit changes the generation.
pub fn install(world: &mut World) {
    ecs::ensure_shared(world);
    ecs::bind_component::<CharacterMovement>(world);
    #[cfg(feature = "client")]
    ecs::bind_component::<CameraRig>(world);
    #[cfg(feature = "client")]
    ecs::bind_resource::<CameraDirector>(world);
    #[cfg(feature = "client")]
    ecs::bind_component::<regia_render::Camera>(world);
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

/// Tick counter for [`apply_framework_dials`].
#[derive(Resource)]
struct DialClock(u64);

/// Commits queued dials and copies them onto the bound character and camera values.
pub fn apply_framework_dials(world: &mut World) {
    let _span = debug_span!("tune_packs.framework").entered();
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
    use super::*;
    use regia_tune::{TuneSource, TuneValue};

    fn edited(id: &str, value: f32, seed: impl FnOnce(&mut TuneSet) -> Result<(), TuneError>) -> TuneSet {
        let mut set = TuneSet::with_live_edit(true);
        seed(&mut set).expect("seed");
        set.set(id, TuneValue::F32(value), TuneSource::Agent)
            .expect("set");
        set.apply_pending(1);
        set
    }

    #[test]
    fn walk_speed_changes_the_distance_and_repeats() {
        let distance = |speed: f32| {
            let set = edited("character.max_walk_speed", speed, |set| {
                CharacterMovement::default().seed(set)
            });
            let mut movement = CharacterMovement::default();
            Tunable::apply(&mut movement, &set);
            let dt = 1.0 / 60.0;
            let mut v = 0.0_f32;
            let mut x = 0.0_f32;
            for _ in 0..60 {
                v = (v + movement.acceleration * dt).min(movement.max_walk_speed);
                x += v * dt;
            }
            x
        };
        let shipped = distance(6.0);
        let moved = distance(12.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        assert_eq!(moved.to_bits(), distance(12.0).to_bits());
    }

    #[cfg(feature = "client")]
    #[test]
    fn follow_distance_changes_the_lag_and_repeats() {
        let place = |boom: f32| {
            let set = edited("camera.chase.boom_length", boom, |set| {
                ThirdPerson::default().seed(set)
            });
            let mut mode = ThirdPerson::default();
            Tunable::apply(&mut mode, &set);
            let dt = 1.0 / 60.0;
            let mut current = 0.0_f32;
            for _ in 0..30 {
                let blend = 1.0 - (-mode.lag_speed * dt).exp();
                current += (mode.boom_length - current) * blend;
            }
            current
        };
        let shipped = place(5.0);
        let moved = place(10.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        assert_eq!(moved.to_bits(), place(10.0).to_bits());
    }

    #[cfg(feature = "client")]
    #[test]
    fn shake_falloff_changes_the_amplitude_and_repeats() {
        let level = |falloff: f32| {
            let set = edited("camera.shake.falloff", falloff, |set| Shake::default().seed(set));
            let mut shake = Shake::default();
            Tunable::apply(&mut shake, &set);
            let t = 0.5_f32;
            shake.amplitude * (1.0 - t).powf(shake.falloff)
        };
        let shipped = level(1.0);
        let moved = level(2.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        assert_eq!(moved.to_bits(), level(2.0).to_bits());
    }

    #[test]
    fn ecs_keeps_authored_walk_speed_until_a_dial_commits() {
        let mut world = World::new();
        let movement = CharacterMovement {
            max_walk_speed: 4.0,
            ..CharacterMovement::default()
        };
        let entity = world.spawn(movement).id();
        install(&mut world);
        apply_framework_dials(&mut world);
        let kept = world
            .get::<CharacterMovement>(entity)
            .expect("movement")
            .max_walk_speed;
        assert_eq!(kept.to_bits(), 4.0f32.to_bits());
        {
            let shared = world.get_resource::<SharedTune>().expect("set");
            let tune = Arc::clone(&shared.0);
            let mut set = tune.lock().expect("lock");
            set.set("character.max_walk_speed", TuneValue::F32(9.0), TuneSource::Agent)
                .expect("set");
        }
        apply_framework_dials(&mut world);
        let copied = world
            .get::<CharacterMovement>(entity)
            .expect("movement")
            .max_walk_speed;
        assert_eq!(copied.to_bits(), 9.0f32.to_bits());
    }
}
