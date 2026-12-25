// SPDX-License-Identifier: MPL-2.0
//! Built-in dials for the lockstep hull, track, projectile and aim numbers (ADR-16406).
//!
//! Each pack implements [`Tunable`]. A caller seeds once, then [`Tunable::apply`] copies the
//! committed live values before the next step. This crate has no ECS plugin: the copy is the
//! caller's `apply`.

use regia_tune::{DialKind, DialSpec, Tunable, TuneError, TuneSet, TuneValue};

use crate::ai::{AiCadence, AimParams, ChannelId};
use crate::ground_vehicle::tracked::TrackedParams;
use crate::hover::HoverParams;
use crate::projectile::ProjectileParams;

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

fn bool_spec(id: &str, group: &str, label: &str, low: &str, high: &str) -> DialSpec {
    DialSpec::new(id, group, DialKind::Bool)
        .label(label)
        .hints(low, high)
        .quick()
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
            /// Copies committed live values when `live` is true, otherwise the shipped baseline.
            ///
            /// A dial that is not registered leaves its field unchanged. Queued edits are ignored
            /// until the next commit, because both reads use the stored side rather than the queue.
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

// Ranges are the field docs on `HoverParams`. Step 0 keeps a default that is not a multiple of
// a dyadic step bit-exact when a later edit snaps. A step above 0 is on the shipped value's grid.
f32_pack!(
    HoverParams,
    "HOVER",
    "hover.hull",
    [
        ride_height,
        "Ride height",
        "m",
        0.0,
        50.0,
        0.25,
        "low",
        "high",
        coast_drag,
        "Coast drag",
        "m/s2",
        0.0,
        1000.0,
        0.25,
        "glide",
        "stop",
        thrust_drag,
        "Thrust drag",
        "m/s2",
        0.0,
        1000.0,
        0.25,
        "free",
        "heavy",
        height_spring,
        "Lift spring",
        "1/s2",
        0.0,
        400.0,
        0.5,
        "soft",
        "stiff",
        height_damper,
        "Lift damping",
        "1/s",
        0.0,
        50.0,
        0.25,
        "loose",
        "tight",
        lean_pitch_per_throttle,
        "Tilt per throttle",
        "rad",
        -10.0,
        10.0,
        0.0,
        "nose up",
        "nose down",
        lean_pitch_per_speed,
        "Tilt per speed",
        "rad",
        -10.0,
        10.0,
        0.0,
        "level",
        "pitched",
        lean_roll_per_strafe,
        "Tilt per strafe",
        "rad",
        -10.0,
        10.0,
        0.0,
        "flat",
        "banked",
        lean_roll_per_yaw_rate,
        "Tilt per yaw",
        "rad",
        -10.0,
        10.0,
        0.0,
        "flat",
        "banked",
        max_forward_speed,
        "Max speed",
        "m/s",
        0.0,
        1000.0,
        0.5,
        "slow",
        "fast",
        max_reverse_speed,
        "Max reverse",
        "m/s",
        0.0,
        1000.0,
        0.5,
        "slow",
        "fast",
        max_strafe_speed,
        "Strafe speed",
        "m/s",
        0.0,
        1000.0,
        0.5,
        "slow",
        "fast",
        thrust_accel,
        "Acceleration",
        "m/s2",
        0.0,
        1000.0,
        0.5,
        "lazy",
        "sharp",
        brake_accel,
        "Brake",
        "m/s2",
        0.0,
        1000.0,
        0.5,
        "long",
        "short",
        yaw_rate_at_rest,
        "Turn rate",
        "rad/s",
        0.0,
        50.0,
        0.25,
        "slow",
        "quick",
        yaw_rate_at_speed,
        "Turn at speed",
        "rad/s",
        0.0,
        50.0,
        0.25,
        "slow",
        "quick",
        yaw_response,
        "Yaw response",
        "1/s",
        0.0,
        1000.0,
        0.25,
        "slow",
        "snappy",
        jump_speed,
        "Jump",
        "m/s",
        0.0,
        1000.0,
        0.5,
        "low",
        "high",
        lateral_drag,
        "Lateral drag",
        "m/s2",
        0.0,
        1000.0,
        0.25,
        "slide",
        "grip",
        thrust_taper,
        "Thrust taper",
        "1",
        0.0,
        1.0,
        0.25,
        "flat",
        "eased",
        yaw_release_response,
        "Yaw release",
        "1/s",
        0.0,
        1000.0,
        0.25,
        "holds",
        "centers",
        yaw_response_at_speed,
        "Yaw at speed",
        "1/s",
        0.0,
        1000.0,
        0.25,
        "slow",
        "snappy",
        yaw_deadband,
        "Yaw deadband",
        "rad/s",
        0.0,
        50.0,
        0.25,
        "direct",
        "soft",
        roll_slip,
        "Roll from slip",
        "rad",
        -10.0,
        10.0,
        0.0,
        "flat",
        "banked",
        hover_lead,
        "Lookahead",
        "s",
        0.0,
        10.0,
        0.25,
        "hug",
        "preview",
        slope_pull,
        "Slope pull",
        "1",
        0.0,
        4.0,
        0.25,
        "none",
        "heavy",
        accel_drag_high,
        "Fast-stop drag",
        "m/s2",
        0.0,
        1000.0,
        0.25,
        "drift",
        "drop",
        drag_knee,
        "Drag knee",
        "m/s",
        0.0,
        1000.0,
        0.5,
        "low",
        "high",
        turbo_scale,
        "Boost scale",
        "1",
        0.0,
        100.0,
        0.25,
        "off",
        "boost",
        lat_grip,
        "Strafe grip",
        "1/s",
        0.0,
        1000.0,
        0.25,
        "ice",
        "rail",
        turn_bleed,
        "Turn bleed",
        "1/rad",
        0.0,
        100.0,
        0.25,
        "keep",
        "scrub",
        strafe_thrust_share,
        "Strafe share",
        "1",
        0.0,
        10.0,
        0.25,
        "weak",
        "full",
        reverse_thrust_share,
        "Reverse share",
        "1",
        0.0,
        10.0,
        0.25,
        "weak",
        "full",
        coast_drop,
        "Release drop",
        "m/s",
        0.0,
        1000.0,
        0.25,
        "none",
        "dump",
        coast_drop_share,
        "Release share",
        "1",
        0.0,
        10.0,
        0.25,
        "flat",
        "scaled",
        roll_bank,
        "Turn bank",
        "rad",
        -10.0,
        10.0,
        0.0,
        "flat",
        "banked",
        coast_drop_tau,
        "Release time",
        "s",
        0.001,
        100.0,
        0.0,
        "snappy",
        "slow",
        roll_spring_omega,
        "Roll frequency",
        "rad/s",
        0.001,
        20.0,
        0.25,
        "slow",
        "fast",
        roll_spring_zeta,
        "Roll damping",
        "1",
        0.0,
        1.25,
        0.0,
        "ring",
        "dead",
        cushion_compress_damp_share,
        "Compress damp",
        "1",
        0.0,
        1.0,
        0.25,
        "soft",
        "full",
        cushion_terrain_share,
        "Terrain share",
        "1",
        0.0,
        1.0,
        0.0,
        "level",
        "follow",
        cushion_pitch_omega,
        "Pitch frequency",
        "rad/s",
        0.0,
        20.0,
        0.25,
        "slow",
        "fast",
        cushion_pitch_zeta,
        "Pitch damping",
        "1",
        0.0,
        1.25,
        0.0,
        "ring",
        "dead",
        cushion_reach_full_m,
        "Cushion reach",
        "m",
        0.0,
        100.0,
        0.25,
        "short",
        "long",
        cushion_reach_band_m,
        "Reach fade",
        "m",
        0.001,
        100.0,
        0.25,
        "sharp",
        "wide",
    ]
);

f32_pack!(
    ProjectileParams,
    "GUN",
    "projectile",
    [
        gravity_scale,
        "Gravity scale",
        "1",
        0.0,
        100.0,
        0.25,
        "flat",
        "heavy",
        drag_per_m,
        "Drag",
        "1/m",
        0.0,
        10.0,
        0.0,
        "clean",
        "thick",
        linear_drag_per_s,
        "Linear drag",
        "1/s",
        0.0,
        1000.0,
        0.25,
        "clean",
        "thick",
        wind_response,
        "Wind",
        "1",
        0.0,
        1.0,
        0.25,
        "ignore",
        "follow",
        radius_m,
        "Radius",
        "m",
        0.0,
        100.0,
        0.25,
        "point",
        "wide",
        lifetime_s,
        "Lifetime",
        "s",
        0.0,
        86400.0,
        0.25,
        "brief",
        "long",
        max_range_m,
        "Range",
        "m",
        0.0,
        10000000.0,
        0.0,
        "short",
        "far",
        restitution,
        "Bounce",
        "1",
        0.0,
        1.0,
        0.25,
        "dead",
        "live",
        friction,
        "Hit friction",
        "1",
        0.0,
        1.0,
        0.25,
        "slide",
        "grab",
        stop_speed_m_s,
        "Stop speed",
        "m/s",
        0.0,
        100000.0,
        0.5,
        "slide",
        "stick",
    ]
);

/// Shipped aim cone: the wide end of the built-in profiles (lead scale 1, spread 35 mrad).
pub const AIM_SHIPPED: AimParams = AimParams {
    lead_error_scale: 1.0,
    tracking_lag_ticks: 20,
    spread_mrad: 35.0,
};

f32_pack!(
    AimParams,
    "GUN",
    "aim",
    [
        lead_error_scale,
        "Lead error",
        "1",
        0.0,
        4.0,
        0.25,
        "exact",
        "wide",
        spread_mrad,
        "Spread",
        "mrad",
        0.0,
        200.0,
        0.5,
        "tight",
        "wide",
    ]
);

impl Tunable for TrackedParams {
    fn dials() -> Vec<DialSpec> {
        let mut specs = tracked_numbers(TrackedParams::DEFAULT).0;
        specs.push(bool_spec(
            "track.pivot_turn",
            "TRACK",
            "Pivot turn",
            "brake",
            "spin",
        ));
        specs
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let (specs, values) = tracked_numbers(*self);
        for (spec, value) in specs.into_iter().zip(values) {
            set.register_f32(spec, value)?;
        }
        set.register_bool(
            bool_spec("track.pivot_turn", "TRACK", "Pivot turn", "brake", "spin"),
            self.pivot_turn,
        )?;
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        take_f32(set, "track.separation_m", &mut self.separation_m);
        take_f32(set, "track.max_track_speed_m_s", &mut self.max_track_speed_m_s);
        take_f32(set, "track.friction_accel_m_s2", &mut self.friction_accel_m_s2);
        take_f32(set, "track.coast_drag_m_s2", &mut self.coast_drag_m_s2);
        if let Some(TuneValue::Bool(value)) = set.get("track.pivot_turn") {
            self.pivot_turn = value;
        }
        take_f32(set, "track.grade_limit_deg", &mut self.grade_limit_deg);
        take_f32(set, "track.grade_speed_loss", &mut self.grade_speed_loss);
        take_f32(set, "track.half_length_m", &mut self.half_length_m);
    }
}

fn take_f32(set: &TuneSet, id: &str, slot: &mut f32) {
    if let Some(TuneValue::F32(value) | TuneValue::Multiplier(value)) = set.get(id) {
        *slot = value;
    }
}

fn tracked_numbers(params: TrackedParams) -> (Vec<DialSpec>, [f32; 7]) {
    let specs = vec![
        f32_spec(
            "track.separation_m",
            "TRACK",
            "Separation",
            "m",
            (0.01, 20.0, 0.25),
            ("narrow", "wide"),
        ),
        f32_spec(
            "track.max_track_speed_m_s",
            "TRACK",
            "Track speed",
            "m/s",
            (0.25, 100.0, 0.25),
            ("slow", "fast"),
        ),
        f32_spec(
            "track.friction_accel_m_s2",
            "TRACK",
            "Track accel",
            "m/s2",
            (0.25, 1000.0, 0.25),
            ("lazy", "sharp"),
        ),
        f32_spec(
            "track.coast_drag_m_s2",
            "TRACK",
            "Coast drag",
            "m/s2",
            (0.0, 1000.0, 0.25),
            ("glide", "stop"),
        ),
        f32_spec(
            "track.grade_limit_deg",
            "TRACK",
            "Grade limit",
            "deg",
            (1.0, 89.0, 0.5),
            ("flat", "steep"),
        ),
        f32_spec(
            "track.grade_speed_loss",
            "TRACK",
            "Grade loss",
            "1",
            (0.0, 1.0, 0.25),
            ("keep", "stall"),
        ),
        f32_spec(
            "track.half_length_m",
            "TRACK",
            "Half length",
            "m",
            (0.01, 20.0, 0.25),
            ("short", "long"),
        ),
    ];
    (
        specs,
        [
            params.separation_m,
            params.max_track_speed_m_s,
            params.friction_accel_m_s2,
            params.coast_drag_m_s2,
            params.grade_limit_deg,
            params.grade_speed_loss,
            params.half_length_m,
        ],
    )
}

/// Seeds `value` when `id` is not registered yet. A second pack keeps the first registration.
pub fn seed_absent(
    set: &mut TuneSet,
    id: &str,
    seed: impl FnOnce(&mut TuneSet) -> Result<(), TuneError>,
) -> Result<(), TuneError> {
    if set.get(id).is_some() {
        return Ok(());
    }
    seed(set)
}

/// Seeds the lockstep packs. An id that is already registered is left as it is.
pub fn seed(set: &mut TuneSet) -> Result<(), TuneError> {
    seed_absent(set, "hover.hull.ride_height", |set| {
        HoverParams::DEFAULT_HULL.seed(set)
    })?;
    seed_absent(set, "track.separation_m", |set| TrackedParams::DEFAULT.seed(set))?;
    seed_absent(set, "projectile.gravity_scale", |set| {
        ProjectileParams::DEFAULT.seed(set)
    })?;
    seed_absent(set, "aim.spread_mrad", |set| AIM_SHIPPED.seed(set))?;
    // The solver engine, gearbox and belt live in the physics core. Seed them here so a world
    // that installs the physics pack also has those dials.
    regia_phys_core::vehicle::seed_drivetrain(set)?;
    seed_cadence(set)?;
    Ok(())
}

fn i32_spec(id: &str, label: &str, span: (f64, f64, f64), hints: (&str, &str)) -> DialSpec {
    let (min, max, step) = span;
    let (low, high) = hints;
    DialSpec::new(id, "AI", DialKind::I32)
        .label(label)
        .unit("ticks")
        .range(min, max)
        .step(step)
        .hints(low, high)
}

fn cadence_specs() -> [DialSpec; 2] {
    [
        i32_spec(
            "ai.cadence.decide_ticks",
            "Decide period",
            (1.0, 240.0, 1.0),
            ("often", "rare"),
        ),
        i32_spec(
            "ai.cadence.sight_ticks",
            "Sight period",
            (1.0, 240.0, 1.0),
            ("often", "rare"),
        ),
    ]
}

fn copy_period(set: &TuneSet, cadence: &mut AiCadence, id: &str, channel: ChannelId, current: u32) {
    let Some(TuneValue::I32(value)) = set.get(id) else {
        return;
    };
    let ticks = u32::try_from(value.clamp(1, 240)).unwrap_or(1);
    if current != ticks {
        let _ = cadence.set_ticks(channel, ticks);
    }
}

impl Tunable for AiCadence {
    fn dials() -> Vec<DialSpec> {
        cadence_specs().to_vec()
    }

    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError> {
        let values = [
            i32::try_from(self.decision_ticks()).unwrap_or(i32::MAX),
            i32::try_from(self.sight_ticks()).unwrap_or(i32::MAX),
        ];
        for (spec, value) in cadence_specs().into_iter().zip(values) {
            set.register_i32(spec, value)?;
        }
        Ok(())
    }

    fn apply(&mut self, set: &TuneSet) {
        // The lockstep step does not read this set. A caller applies the cadence, then builds
        // the schedule. A replay that does not call apply stays on the cadence it already holds.
        let decide = self.decision_ticks();
        let sight = self.sight_ticks();
        copy_period(set, self, "ai.cadence.decide_ticks", ChannelId::DECIDE, decide);
        copy_period(set, self, "ai.cadence.sight_ticks", ChannelId::SIGHT, sight);
    }
}

/// Seeds the decide and sight periods from [`AiCadence::default`].
///
/// An id that is already registered is left as it is, including its shipped baseline.
/// `max_per_tick`, the phase rule, and the tier list are not dials. The lockstep step does not
/// read this set. A caller applies the cadence, then builds the schedule. A replay that does not
/// call apply stays on the cadence it already holds.
pub fn seed_cadence(set: &mut TuneSet) -> Result<(), TuneError> {
    seed_absent(set, "ai.cadence.decide_ticks", |set| {
        AiCadence::default().seed(set)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ground_vehicle::tracked::yaw_closed_form;
    use crate::projectile::{NoHits, ProjectileState, step};
    use crate::site_physics::WorldPhysics;
    use regia_tune::{TuneSet, TuneSource, TuneValue};

    fn edited(id: &str, value: f32, seed: impl FnOnce(&mut TuneSet) -> Result<(), TuneError>) -> TuneSet {
        let mut set = TuneSet::with_live_edit(true);
        seed(&mut set).expect("seed");
        set.set(id, TuneValue::F32(value), TuneSource::Agent)
            .expect("set");
        set.apply_pending(1);
        set
    }

    fn bits_twice(run: impl Fn() -> f32) {
        let a = run().to_bits();
        let b = run().to_bits();
        assert_eq!(a, b);
    }

    #[test]
    fn track_dial_changes_yaw_and_repeats() {
        let shipped = yaw_closed_form(TrackedParams::DEFAULT.separation_m, 0.0, 4.0, 1.0);
        let set = edited("track.separation_m", 4.0, |set| TrackedParams::DEFAULT.seed(set));
        let mut params = TrackedParams::DEFAULT;
        params.apply(&set);
        let moved = yaw_closed_form(params.separation_m, 0.0, 4.0, 1.0);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        bits_twice(|| yaw_closed_form(params.separation_m, 0.0, 4.0, 1.0));
    }

    #[test]
    fn projectile_gravity_changes_the_drop_and_repeats() {
        let drop = |scale: f32| {
            let mut params = ProjectileParams::DEFAULT;
            params.gravity_scale = scale;
            let mut state = ProjectileState::launch([0.0, 10.0, 0.0], [20.0, 0.0, 0.0], None);
            let world = WorldPhysics::EARTH;
            let mut hits = NoHits;
            for _ in 0..30 {
                step(&params, &world, [0.0; 3], &mut state, 1.0 / 60.0, &mut hits);
            }
            state.pos[1]
        };
        let shipped = drop(1.0);
        let set = edited("projectile.gravity_scale", 2.0, |set| {
            ProjectileParams::DEFAULT.seed(set)
        });
        let mut params = ProjectileParams::DEFAULT;
        params.apply(&set);
        let moved = drop(params.gravity_scale);
        assert_ne!(shipped.to_bits(), moved.to_bits());
        bits_twice(|| drop(params.gravity_scale));
    }

    #[test]
    fn aim_spread_changes_the_cone_and_repeats() {
        let cone = |spread_mrad: f32| spread_mrad * 0.001 * 400.0;
        let shipped = cone(AIM_SHIPPED.spread_mrad);
        let set = edited("aim.spread_mrad", 70.0, |set| AIM_SHIPPED.seed(set));
        let mut aim = AIM_SHIPPED;
        aim.apply(&set);
        assert_ne!(shipped.to_bits(), cone(aim.spread_mrad).to_bits());
        bits_twice(|| cone(aim.spread_mrad));
    }

    #[test]
    fn hull_thrust_dial_is_deterministic() {
        let set = edited("hover.hull.thrust_accel", 30.0, |set| {
            HoverParams::DEFAULT_HULL.seed(set)
        });
        let mut hull = HoverParams::DEFAULT_HULL;
        hull.apply(&set);
        assert_eq!(hull.thrust_accel.to_bits(), 30.0f32.to_bits());
        let mut again = HoverParams::DEFAULT_HULL;
        again.apply(&set);
        assert_eq!(hull.thrust_accel.to_bits(), again.thrust_accel.to_bits());
        assert_ne!(
            HoverParams::DEFAULT_HULL.thrust_accel.to_bits(),
            hull.thrust_accel.to_bits()
        );
    }

    #[test]
    fn cadence_seeds_round_trips_and_leaves_the_schedule_const() {
        let mut set = TuneSet::with_live_edit(true);
        seed_cadence(&mut set).expect("seed");
        assert!(set.get("ai.cadence.decide_ticks").is_some());
        assert!(!set.is_tuned());
        let mut cadence = AiCadence::default();
        let before_decide = cadence.decision_ticks();
        let before_sight = cadence.sight_ticks();
        cadence.apply(&set);
        assert_eq!(cadence.decision_ticks(), before_decide);
        assert_eq!(cadence.sight_ticks(), before_sight);
        set.set("ai.cadence.decide_ticks", TuneValue::I32(20), TuneSource::Agent)
            .expect("set");
        assert!(!set.is_tuned());
        cadence.apply(&set);
        assert_eq!(cadence.decision_ticks(), before_decide);
        set.apply_pending(1);
        assert!(set.is_tuned());
        cadence.apply(&set);
        assert_eq!(cadence.decision_ticks(), 20);
        assert_eq!(cadence.sight_ticks(), before_sight);
        cadence.apply(&set);
        assert_eq!(cadence.decision_ticks(), 20);
        assert_eq!(crate::ai::AiSchedule::DECISION_TICKS, 10);
        set.set("ai.cadence.decide_ticks", TuneValue::I32(0), TuneSource::Agent)
            .expect("set zero");
        set.apply_pending(2);
        cadence.apply(&set);
        assert_eq!(cadence.decision_ticks(), 1);
        let dir = {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("regia-cadence-dials-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            dir
        };
        let path = dir.join("shipped.tune.ron");
        set.save_as_shipped(&path).expect("save");
        assert!(!set.is_tuned());
        let text = std::fs::read_to_string(&path).expect("read");
        let mut fresh = TuneSet::with_live_edit(true);
        seed_cadence(&mut fresh).expect("seed again");
        fresh.load_shipped_str(&text).expect("load");
        assert_eq!(fresh.get("ai.cadence.decide_ticks"), Some(TuneValue::I32(1)));
        assert!(!fresh.is_tuned());
        seed(&mut fresh).expect("full seed keeps the loaded period");
        assert_eq!(fresh.get("ai.cadence.decide_ticks"), Some(TuneValue::I32(1)));
    }
}
