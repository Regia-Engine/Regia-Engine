// SPDX-License-Identifier: MPL-2.0
//! Tests of the dynamic ground vehicle (ADR-10567).
//!
//! The four acceptance runs (a straight launch, a turn at the grip limit, a suspension drop and a
//! two-vehicle contact) each fold every tick's state words into a digest and compare it with a
//! pinned value: the same test binary built for x86-64 and for aarch64 must reproduce the pins bit
//! for bit (run them on an aarch64 host or under qemu-aarch64).

use super::contact::{
    FleetContactConfig, FleetSetup, StaticBox, VehicleContactOther, obstacle_overlap, resolve_contacts,
    step_fleet, vehicle_overlap,
};
use super::*;
use crate::float::canonical;
use crate::golden::{self, DetScenario, GoldenMode, REPORT_PREFIX};
use crate::hover::host::FlatFloor;
use crate::tick::tick_dt;

/// FNV-1a 64 over every tick's canonical state words and gear.
struct Digest(u64);

impl Digest {
    fn new() -> Self {
        Digest(0xcbf2_9ce4_8422_2325)
    }

    fn byte(&mut self, b: u8) {
        self.0 ^= u64::from(b);
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
    }

    fn state(&mut self, s: &DynamicState) {
        for w in s.words() {
            for b in canonical(w).to_bits().to_le_bytes() {
                self.byte(b);
            }
        }
        self.byte(s.gear as u8);
    }
}

fn earth() -> WorldPhysics {
    WorldPhysics::EARTH
}

fn throttle(t: f32) -> WheeledInput {
    WheeledInput {
        throttle: t,
        ..WheeledInput::default()
    }
}

/// A floor tilted along Z: `y = grade * z` (rising toward +Z).
struct Tilt(f32);

impl FloorSampler for Tilt {
    fn floor(&self, _x: f32, z: f32) -> f32 {
        self.0 * z
    }
}

fn pin(name: &str, got: u64, pinned: u64) {
    assert_eq!(
        got,
        pinned,
        "{name}: digest {got:#018x} differs from the pin {pinned:#018x} on {}",
        golden::current_target()
    );
}

// ---- 1. Straight launch ------------------------------------------------------------------------

/// Recorded on aarch64-macos (ADR-10567); every target must reproduce it.
const STRAIGHT_LAUNCH_PIN: u64 = 0x3dfd_4c37_0502_b87e;

fn straight_launch() -> (Vec<DynamicState>, u64) {
    let p = DynamicParams::DEFAULT;
    let w = earth();
    let mut s = DynamicState::settled(&p, &w, &FlatFloor(0.0), 0.0, 0.0, 0.0);
    let mut d = Digest::new();
    let mut trace = Vec::with_capacity(600);
    for _ in 0..600 {
        let report = step(&p, &w, &FlatFloor(0.0), &mut s, &throttle(1.0), tick_dt());
        assert!(!report.recovered);
        d.state(&s);
        trace.push(s);
    }
    (trace, d.0)
}

#[test]
fn straight_launch_is_straight_shifts_up_and_pins_its_bits() {
    let (trace, digest) = straight_launch();
    let last = trace[trace.len() - 1];
    // Ten seconds of full throttle on a level floor: a road car's pace, several upshifts.
    let speed = -last.vel[2];
    assert!(speed > 25.0 && speed < 60.0, "speed {speed}");
    assert!(last.gear >= 3, "gear {}", last.gear);
    let mut shifts = 0;
    for pair in trace.windows(2) {
        assert!(
            pair[1].gear >= pair[0].gear,
            "the gearbox only shifts up under full throttle"
        );
        shifts += u32::from(pair[1].gear != pair[0].gear);
        assert!(
            -pair[1].vel[2] >= -pair[0].vel[2] - 0.05,
            "no speed dip beyond a shift"
        );
    }
    assert!(shifts >= 2, "{shifts} shifts");
    // Left and right are mirror images, so the car runs exactly straight and never rolls.
    for s in &trace {
        assert_eq!(s.pos[0], 0.0, "{s:?}");
        assert_eq!(s.yaw, 0.0);
        assert_eq!(s.roll, 0.0);
        assert!(s.engine_rpm <= DynamicParams::DEFAULT.redline_rpm * 1.05);
    }
    // The launch spins the driven (rear) wheels: drive slip, so slip_x < 0 early on.
    assert!(trace[10].wheels[2].slip_x < 0.0, "{:?}", trace[10].wheels[2]);
    // Squat: the nose pitches up under acceleration.
    assert!(
        trace[30].pitch > trace[0].pitch,
        "{} vs {}",
        trace[30].pitch,
        trace[0].pitch
    );
    // Same input, same bits.
    assert_eq!(straight_launch().1, digest);
    pin("straight_launch", digest, STRAIGHT_LAUNCH_PIN);
}

// ---- 2. Turn at the grip limit -----------------------------------------------------------------

/// Recorded on aarch64-macos (ADR-10567); every target must reproduce it.
const GRIP_TURN_PIN: u64 = 0x3787_e303_af7d_049a;

/// Drive up to 20 m/s, then turn with `steer` (0..=1 of full lock) holding the speed with a
/// proportional throttle. Returns the mean lateral acceleration over the last two seconds (m/s²,
/// from the velocity change across each tick), the final state and the digest.
fn grip_turn(steer: f32) -> (f32, DynamicState, u64) {
    let p = DynamicParams::DEFAULT;
    let w = earth();
    let floor = FlatFloor(0.0);
    let mut s = DynamicState::settled(&p, &w, &floor, 0.0, 0.0, 0.0);
    let mut d = Digest::new();
    let dt = tick_dt();
    let mut lateral_sum = 0.0;
    let mut samples = 0;
    for tick in 0..900 {
        let u = s.forward_speed();
        let mut input = throttle(det_clamp((20.0 - u) * 0.5, 0.0, 1.0));
        if tick >= 300 {
            input.steer = steer;
        }
        let before = s.vel;
        let report = step(&p, &w, &floor, &mut s, &input, dt);
        assert!(!report.recovered);
        d.state(&s);
        if tick >= 780 {
            let ax = (s.vel[0] - before[0]) / dt;
            let az = (s.vel[2] - before[2]) / dt;
            // Acceleration across the velocity: |v x a| / |v|.
            let v = math::sqrt(s.vel[0] * s.vel[0] + s.vel[2] * s.vel[2]);
            lateral_sum += (s.vel[0] * az - s.vel[2] * ax).abs() / v;
            samples += 1;
        }
    }
    (lateral_sum / samples as f32, s, d.0)
}

#[test]
fn a_turn_at_the_grip_limit_saturates_near_mu_g_and_pins_its_bits() {
    let tire = DynamicParams::DEFAULT.tire;
    let mu_g = tire.mu * crate::site_physics::EARTH_G;
    // A steer sweep entered at 20 m/s with the speed held by a proportional throttle.
    let sweep = [0.05_f32, 0.1, 0.15, 0.2, 0.3, 0.4, 0.6, 0.8, 1.0];
    let runs: Vec<(f32, DynamicState)> = sweep
        .iter()
        .map(|&steer| {
            let (lateral, s, _) = grip_turn(steer);
            (lateral, s)
        })
        .collect();
    // No steer ever pulls more than the friction circle allows: mu g, to rounding.
    for (steer, (lateral, _)) in sweep.iter().zip(&runs) {
        assert!(
            *lateral <= mu_g * 1.01,
            "steer {steer}: lateral {lateral} past mu g {mu_g}"
        );
    }
    // A gentle steer stays in the linear range, near the kinematic answer v² tan(δ) / L.
    let kinematic = 20.0 * 20.0 * math::tan(0.05 * 0.6) / 2.7;
    let gentle = runs[0].0;
    assert!(
        gentle > 0.8 * kinematic && gentle < 1.05 * kinematic,
        "{gentle} vs {kinematic}"
    );
    // The peak of the sweep is the grip limit: within 80 % of mu g (the front axle saturates
    // first, so the understeering car leaves the rear's last margin unused).
    let (peak_index, peak) =
        runs.iter().map(|(l, _)| *l).enumerate().fold(
            (0, 0.0_f32),
            |best, (i, l)| if l > best.1 { (i, l) } else { best },
        );
    assert!(peak >= 0.8 * mu_g, "peak lateral {peak} under 0.8 mu g {mu_g}");
    assert!(
        peak_index > 0 && peak_index < sweep.len() - 1,
        "the peak is inside the sweep: {peak_index}"
    );
    // Past the limit more lock gives less: the front plows. Its slip is more than twice the rear's
    // and within 80 % of the brush curve's saturation slip 3 mu / Cy.
    let (full_lock, s) = runs[sweep.len() - 1];
    assert!(full_lock < peak, "{full_lock} vs {peak}");
    let front = det_max(s.wheels[0].slip_y.abs(), s.wheels[1].slip_y.abs());
    let rear = det_max(s.wheels[2].slip_y.abs(), s.wheels[3].slip_y.abs());
    assert!(front > 2.0 * rear, "understeer: front {front} rear {rear}");
    assert!(
        front > 0.8 * 3.0 * tire.mu / tire.cornering_stiffness,
        "front {front}"
    );
    assert!(
        s.yaw_rate < 0.0,
        "a right turn has a negative yaw rate: {}",
        s.yaw_rate
    );
    let digest = grip_turn(1.0).2;
    assert_eq!(grip_turn(1.0).2, digest);
    pin("grip_turn", digest, GRIP_TURN_PIN);
}

// ---- 3. Suspension drop ------------------------------------------------------------------------

/// Recorded on aarch64-macos (ADR-10567); every target must reproduce it.
const SUSPENSION_DROP_PIN: u64 = 0x20d1_9e98_f4ff_e3a6;

#[test]
fn a_suspension_drop_lands_settles_to_the_static_sag_and_pins_its_bits() {
    let p = DynamicParams::DEFAULT;
    let w = earth();
    let floor = FlatFloor(0.0);
    let rest = DynamicState::settled(&p, &w, &floor, 0.0, 0.0, 0.0);
    let mut s = rest;
    s.pos[1] += 1.0;
    for wheel in &mut s.wheels {
        wheel.compression = 0.0;
        wheel.load = 0.0;
    }
    let mut d = Digest::new();
    let mut peak = 0.0_f32;
    let mut lowest_hardpoint = f32::INFINITY;
    let mut airborne_ticks = 0;
    for _ in 0..300 {
        let report = step(&p, &w, &floor, &mut s, &WheeledInput::default(), tick_dt());
        assert!(!report.recovered);
        d.state(&s);
        for wheel in &s.wheels {
            peak = det_max(peak, wheel.compression);
        }
        airborne_ticks += u32::from(s.wheels.iter().all(|w| w.load == 0.0));
        lowest_hardpoint = det_min(lowest_hardpoint, s.pos[1] - p.front_axle_m * s.pitch.abs());
    }
    // About 0.45 s of free fall at 60 Hz.
    assert!((20..=32).contains(&airborne_ticks), "{airborne_ticks}");
    // The 4.4 m/s landing reaches the bump stop but never bottoms the chassis.
    assert!(peak > p.travel_m && peak < p.rest_length_m, "peak {peak}");
    assert!(lowest_hardpoint > p.wheel_radius_m);
    // Settled: each wheel at its static sag within 1 %, no vertical motion, the rest pitch.
    let loads = p.static_loads(w.gravity_m_s2);
    for (wheel, load) in s.wheels.iter().zip(loads) {
        let sag = load / p.spring_n_m;
        assert!((wheel.compression - sag).abs() < 0.01 * sag, "{wheel:?} vs {sag}");
    }
    assert!(s.vel[1].abs() < 1e-3, "{}", s.vel[1]);
    assert!(
        (s.pos[1] - rest.pos[1]).abs() < 2e-3,
        "{} vs {}",
        s.pos[1],
        rest.pos[1]
    );
    assert!((s.pitch - rest.pitch).abs() < 1e-3);
    assert_eq!(s.pos[0], 0.0, "a level drop stays put");
    pin("suspension_drop", d.0, SUSPENSION_DROP_PIN);
}

// ---- 4. Two-vehicle contact --------------------------------------------------------------------

/// Recorded on aarch64-macos (ADR-10567); every target must reproduce it.
const HEAD_ON_PIN: u64 = 0x5e39_7a8b_2ef4_e640;

/// A settled car at `(x, z)` facing `yaw`, rolling forward at `speed`.
fn rolling(p: &DynamicParams, x: f32, z: f32, yaw: f32, speed: f32) -> DynamicState {
    let mut s = DynamicState::settled(p, &earth(), &FlatFloor(0.0), x, z, yaw);
    let (fx, fz) = super::super::nose(yaw);
    s.vel = [fx * speed, 0.0, fz * speed];
    for wheel in &mut s.wheels {
        wheel.spin = speed / p.wheel_radius_m;
    }
    s
}

fn head_on() -> (Vec<[DynamicState; 2]>, u32, u64) {
    let p = [DynamicParams::DEFAULT; 2];
    let setup = FleetSetup {
        params: &p,
        obstacles: &[],
        config: FleetContactConfig::DEFAULT,
    };
    let mut states = [
        rolling(&p[0], 0.0, 0.0, 0.0, 10.0),
        rolling(&p[1], 0.3, -20.0, core::f32::consts::PI, 10.0),
    ];
    let inputs = [WheeledInput::default(); 2];
    let mut contacts = Vec::with_capacity(16);
    let mut d = Digest::new();
    let mut trace = Vec::new();
    let mut first_contact = 0;
    for tick in 0..240 {
        let stats = step_fleet(
            &setup,
            &earth(),
            &FlatFloor(0.0),
            &mut states,
            &inputs,
            tick_dt(),
            &mut contacts,
        )
        .expect("valid fleet");
        assert_eq!(stats.recovered, 0);
        if stats.contacts > 0 && first_contact == 0 {
            first_contact = tick;
            assert!(contacts[0].closing_m_s > 15.0, "{:?}", contacts[0]);
            assert_eq!(contacts[0].other, VehicleContactOther::Vehicle(1));
        }
        for s in &states {
            d.state(s);
        }
        trace.push(states);
    }
    (trace, first_contact, d.0)
}

#[test]
fn a_two_vehicle_contact_stops_the_closing_keeps_them_apart_and_pins_its_bits() {
    let p = DynamicParams::DEFAULT;
    let (trace, first_contact, digest) = head_on();
    // 20 m apart nose to nose (15.6 m between the boxes) closing at 20 m/s: contact near 0.78 s.
    assert!(
        (40..=52).contains(&first_contact),
        "first contact at tick {first_contact}"
    );
    let after = trace[first_contact as usize];
    // After the contact pass the pair no longer closes along Z.
    assert!(
        after[0].vel[2] >= after[1].vel[2] - 1e-3,
        "{:?} {:?}",
        after[0].vel,
        after[1].vel
    );
    // The cars never sink more than a few centimeters into each other afterwards.
    for states in &trace[first_contact as usize..] {
        let depth = vehicle_overlap(&p, &states[0], &p, &states[1]);
        assert!(depth < 0.05, "overlap {depth}");
    }
    // The 0.3 m offset turns them: the impulse acts off the centers.
    let last = trace[trace.len() - 1];
    assert!(last[0].yaw != 0.0 && last[0].yaw_rate.abs() + last[0].yaw.abs() > 1e-3);
    assert_eq!(head_on().2, digest);
    pin("head_on", digest, HEAD_ON_PIN);
}

#[test]
fn the_contact_pass_keeps_momentum_and_a_side_hit_pushes_the_struck_car() {
    let p = [DynamicParams::DEFAULT; 2];
    let setup = FleetSetup {
        params: &p,
        obstacles: &[],
        config: FleetContactConfig::DEFAULT,
    };
    // A at the origin nose -Z at 12 m/s; B broadside 4.3 m ahead (nose -X), at rest: overlapping.
    let mut states = [
        rolling(&p[0], 0.0, 0.0, 0.0, 12.0),
        rolling(&p[1], 0.6, -3.05, core::f32::consts::FRAC_PI_2, 0.0),
    ];
    let depth = vehicle_overlap(&p[0], &states[0], &p[1], &states[1]);
    assert!(depth > 0.0, "the test starts overlapped");
    let momentum = |s: &[DynamicState; 2]| {
        [
            p[0].mass_kg * s[0].vel[0] + p[1].mass_kg * s[1].vel[0],
            p[0].mass_kg * s[0].vel[2] + p[1].mass_kg * s[1].vel[2],
        ]
    };
    let before = momentum(&states);
    let mut contacts = Vec::new();
    let n = resolve_contacts(&setup, &mut states, &mut contacts).expect("valid");
    assert!(n >= 1);
    let after = momentum(&states);
    for (a, b) in after.iter().zip(before) {
        assert!((a - b).abs() < 1e-3 * 1400.0 * 12.0, "{before:?} -> {after:?}");
    }
    assert!(
        states[1].vel[2] < -1.0,
        "B is pushed along A's travel: {:?}",
        states[1].vel
    );
    assert!(states[0].vel[2] > -12.0, "A slows: {:?}", states[0].vel);
    assert!(states[1].yaw_rate != 0.0, "an off-center side hit spins B");
    assert!(contacts[0].impulse > 0.0 && contacts[0].depth > 0.0);
    let left = vehicle_overlap(&p[0], &states[0], &p[1], &states[1]);
    assert!(left < depth, "the push reduced the overlap: {left} vs {depth}");
}

#[test]
fn a_car_driven_into_a_wall_stops_at_it() {
    let p = [DynamicParams::DEFAULT];
    let wall = [StaticBox {
        center: [0.0, -25.0],
        yaw: core::f32::consts::FRAC_PI_2,
        half_length_m: 10.0,
        half_width_m: 0.5,
        y_min: -1.0,
        y_max: 3.0,
    }];
    let setup = FleetSetup {
        params: &p,
        obstacles: &wall,
        config: FleetContactConfig::DEFAULT,
    };
    let mut states = [rolling(&p[0], 0.0, 0.0, 0.0, 15.0)];
    let mut contacts = Vec::new();
    let mut hit = false;
    for _ in 0..240 {
        let stats = step_fleet(
            &setup,
            &earth(),
            &FlatFloor(0.0),
            &mut states,
            &[throttle(0.3)],
            tick_dt(),
            &mut contacts,
        )
        .expect("valid");
        if stats.contacts > 0 {
            hit = true;
            assert_eq!(contacts[0].other, VehicleContactOther::Obstacle(0));
        }
        assert!(obstacle_overlap(&p[0], &states[0], &wall[0]) < 0.1);
        // The nose never passes the wall's face (z = -24.5) by more than the overlap allowance.
        assert!(
            states[0].pos[2] - p[0].half_length_m > -24.6,
            "{:?}",
            states[0].pos
        );
    }
    assert!(hit);
}

// ---- World contact on slopes -------------------------------------------------------------------

/// The transient tire's tread deflection holds a braked car on a slope like a stiff spring. The
/// steady brush tire alone, with its low-speed slip floor, crept 8.1 cm in these 5 s.
#[test]
fn a_braked_car_holds_on_a_slope_and_a_free_one_rolls_down() {
    let p = DynamicParams::DEFAULT;
    let w = earth();
    let slope = Tilt(0.18); // about 10.2°, rising toward +Z: the car faces downhill at yaw 0.
    let start = DynamicState::settled(&p, &w, &slope, 0.0, 0.0, 0.0);
    let mut held = start;
    let hold = WheeledInput {
        brake: 1.0,
        handbrake: true,
        ..WheeledInput::default()
    };
    let mut free = start;
    let mut after_settle = start;
    for tick in 0..300 {
        assert!(!step(&p, &w, &slope, &mut held, &hold, tick_dt()).recovered);
        assert!(!step(&p, &w, &slope, &mut free, &WheeledInput::default(), tick_dt()).recovered);
        if tick == 59 {
            after_settle = held;
        }
    }
    let dist = |a: &DynamicState, b: &DynamicState| {
        let (dx, dz) = (a.pos[0] - b.pos[0], a.pos[2] - b.pos[2]);
        math::sqrt(dx * dx + dz * dz)
    };
    // The springs and treads take the slope's load in the first second (a few millimeters), and
    // then the car stays put: no creep.
    let settle = dist(&after_settle, &start);
    let creep = dist(&held, &after_settle);
    assert!(settle < 0.02, "settling moved the braked car {settle} m");
    assert!(creep < 1e-3, "the braked car crept {creep} m in 4 s");
    assert!(
        held.forward_speed().abs() < 1e-4,
        "speed {}",
        held.forward_speed()
    );
    assert!(
        held.wheels.iter().all(|w| w.spin == 0.0),
        "the brakes hold every wheel still"
    );
    // A rolling car with engine braking only: gravity along the slope wins.
    assert!(free.pos[2] < -5.0 && free.forward_speed() > 2.0, "{:?}", free.pos);
}

#[test]
fn reverse_throttle_backs_up_and_a_wheel_off_the_floor_carries_no_load() {
    let p = DynamicParams::DEFAULT;
    let w = earth();
    let mut s = DynamicState::settled(&p, &w, &FlatFloor(0.0), 0.0, 0.0, 0.0);
    for _ in 0..120 {
        step(&p, &w, &FlatFloor(0.0), &mut s, &throttle(-1.0), tick_dt());
    }
    assert_eq!(s.gear, -1);
    assert!(s.forward_speed() < -3.0 && s.pos[2] > 1.0, "{s:?}");
    // Forward throttle while reversing brakes first.
    let u = s.forward_speed();
    step(&p, &w, &FlatFloor(0.0), &mut s, &throttle(1.0), tick_dt());
    assert_eq!(s.gear, -1, "still reversing above the switch speed");
    assert!(s.forward_speed() > u);
    // A floor that is NaN under the car: every wheel off the ground, falling.
    struct Hole;
    impl FloorSampler for Hole {
        fn floor(&self, _x: f32, _z: f32) -> f32 {
            f32::NAN
        }
    }
    let report = step(&p, &w, &Hole, &mut s, &WheeledInput::default(), tick_dt());
    assert!(!report.recovered);
    assert!(s.wheels.iter().all(|w| w.load == 0.0 && w.compression == 0.0));
    assert!(s.vel[1] < 0.0);
}

// ---- Review: gearbox and direction change (ADR-10567) ------------------------------------------

/// ADR-10567 reads the shift rpm from the signed road speed (forward speed over the wheel radius
/// through the gear). A negative forward speed is below `downshift_rpm`, so a forward gear steps
/// down. `|forward speed|` shifts the other way: second gear at 30 m/s backward (about 7300 rpm
/// on the absolute value, above `upshift_rpm`) steps up to third.
#[test]
fn a_forward_gear_rolling_backward_downshifts_on_the_signed_road_speed() {
    let p = DynamicParams::DEFAULT;
    let w = earth();
    let floor = FlatFloor(0.0);
    let mut s = rolling(&p, 0.0, 0.0, 0.0, -30.0);
    s.gear = 2;
    let before = s.forward_speed();
    let report = step(&p, &w, &floor, &mut s, &WheeledInput::default(), tick_dt());
    assert!(!report.recovered);
    assert!(s.forward_speed() < -1.0, "still rolling backward (was {before})");
    assert_eq!(
        s.gear, 1,
        "signed road speed is below downshift_rpm, so second gear steps down, not up"
    );
}

/// ADR-10567: a negative throttle brakes a car rolling forward faster than
/// [`DIRECTION_SWITCH_M_S`], and a positive throttle mirrors that. The brake is the service pedal
/// at `|throttle|`, and the gear stays put until the roll drops under the threshold. Today the
/// brake runs only when the gear is already the opposite one, so a neutral car rolling at 8 m/s
/// selects reverse or first and applies drive instead.
#[test]
fn throttle_against_a_fast_roll_brakes_instead_of_selecting_the_other_gear() {
    let p = DynamicParams::DEFAULT;
    let w = earth();
    let floor = FlatFloor(0.0);
    // (signed road speed, throttle). `rolling` leaves the gearbox in neutral.
    for (speed, asked) in [(8.0_f32, -1.0_f32), (-8.0, 1.0)] {
        let start = rolling(&p, 0.0, 0.0, 0.0, speed);
        assert_eq!(start.gear, 0, "the case starts in neutral");
        assert!(start.forward_speed().abs() > DIRECTION_SWITCH_M_S);
        let mut by_throttle = start;
        let mut by_brake = start;
        let throttle_report = step(&p, &w, &floor, &mut by_throttle, &throttle(asked), tick_dt());
        let brake_report = step(
            &p,
            &w,
            &floor,
            &mut by_brake,
            &WheeledInput {
                brake: 1.0,
                ..WheeledInput::default()
            },
            tick_dt(),
        );
        assert!(!throttle_report.recovered && !brake_report.recovered);
        assert!(
            by_brake.forward_speed().abs() < start.forward_speed().abs(),
            "speed {speed}: the brake pedal slows the roll"
        );
        assert_eq!(
            by_throttle.gear, 0,
            "speed {speed}: braking the roll keeps neutral, got gear {}",
            by_throttle.gear
        );
        assert_eq!(
            by_throttle.words().map(f32::to_bits),
            by_brake.words().map(f32::to_bits),
            "speed {speed}: a full opposite throttle is the brake pedal, not drive in the other gear"
        );
    }
}

/// `book/COVERAGE.md` names the grip-limit test `saturates_at_mu_g`. The test that exists is
/// `saturates_near_mu_g`.
#[test]
fn coverage_names_the_grip_limit_test_that_exists() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../book/COVERAGE.md");
    let coverage = std::fs::read_to_string(path).expect(path);
    assert!(
        !coverage.contains("saturates_at_mu_g"),
        "COVERAGE.md names a_turn_at_the_grip_limit_saturates_at_mu_g; the test is saturates_near_mu_g"
    );
    assert!(
        coverage.contains("a_turn_at_the_grip_limit_saturates_near_mu_g_and_pins_its_bits"),
        "COVERAGE.md dropped the grip-limit test name"
    );
}

/// `book/agents/det-ground-vehicles.md` names the grip-limit test `saturates_at_mu_g`. The test
/// that exists is `saturates_near_mu_g`.
#[test]
fn the_book_names_the_grip_limit_test_that_exists() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../book/agents/det-ground-vehicles.md"
    );
    let book = std::fs::read_to_string(path).expect(path);
    assert!(
        !book.contains("saturates_at_mu_g"),
        "det-ground-vehicles.md names a_turn_at_the_grip_limit_saturates_at_mu_g; the test is saturates_near_mu_g"
    );
    assert!(
        book.contains("a_turn_at_the_grip_limit_saturates_near_mu_g_and_pins_its_bits"),
        "det-ground-vehicles.md dropped the grip-limit test name"
    );
}

// ---- Guards and validation ---------------------------------------------------------------------

#[test]
fn bad_dt_nan_input_and_poisoned_state_follow_the_guard_rules() {
    let p = DynamicParams::DEFAULT;
    let w = earth();
    let floor = FlatFloor(0.0);
    let start = DynamicState::settled(&p, &w, &floor, 1.0, 2.0, 0.3);
    for dt in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let mut s = start;
        assert_eq!(
            step(&p, &w, &floor, &mut s, &throttle(1.0), dt),
            GroundReport::default()
        );
        assert_eq!(s, start);
    }
    let nan_input = WheeledInput {
        throttle: f32::NAN,
        brake: f32::INFINITY,
        steer: f32::NEG_INFINITY,
        handbrake: false,
    };
    let (mut a, mut b) = (start, start);
    for _ in 0..30 {
        step(&p, &w, &floor, &mut a, &nan_input, tick_dt());
        step(&p, &w, &floor, &mut b, &WheeledInput::default(), tick_dt());
    }
    assert_eq!(a.words().map(f32::to_bits), b.words().map(f32::to_bits));
    let mut poisoned = start;
    poisoned.vel[0] = f32::NAN;
    let report = step(&p, &w, &floor, &mut poisoned, &throttle(1.0), tick_dt());
    assert!(report.recovered);
    assert!(poisoned.words().iter().all(|v| v.is_finite()));
    assert_eq!((poisoned.pos[0], poisoned.pos[2], poisoned.yaw), (1.0, 2.0, 0.3));
    // An overflow rests at the pose before the step, on the same tick.
    let mut huge = start;
    huge.vel = [3.0e38, 0.0, 3.0e38];
    let report = step(&p, &w, &floor, &mut huge, &throttle(1.0), tick_dt());
    assert!(report.recovered);
    assert!(huge.words().iter().all(|v| v.is_finite()));
}

#[test]
fn validate_names_the_first_bad_field() {
    assert!(DynamicParams::DEFAULT.validate().is_ok());
    for p in GroundVehicleDynamicMix::types() {
        assert!(p.validate().is_ok(), "{p:?}");
    }
    let check = |p: DynamicParams, field: &str, code: &str| {
        let e = p.validate().expect_err(field);
        assert_eq!((e.field, e.kind.code()), (field, code), "{e}");
    };
    let d = DynamicParams::DEFAULT;
    check(DynamicParams { mass_kg: 0.0, ..d }, "mass_kg", "out_of_range");
    check(
        DynamicParams {
            mass_kg: f32::NAN,
            ..d
        },
        "mass_kg",
        "not_finite",
    );
    check(
        DynamicParams {
            wheel_radius_m: 0.001,
            ..d
        },
        "wheel_radius_m",
        "out_of_range",
    );
    check(DynamicParams { travel_m: 0.5, ..d }, "travel_m", "out_of_range");
    check(
        DynamicParams {
            tire: TireParams { mu: 0.0, ..d.tire },
            ..d
        },
        "tire.mu",
        "out_of_range",
    );
    let mut curve = d.torque_curve;
    curve[3][0] = curve[2][0];
    check(
        DynamicParams {
            torque_curve: curve,
            ..d
        },
        "torque_curve",
        "out_of_range",
    );
    check(
        DynamicParams {
            gears: [3.4, 2.1, 2.1, 1.1, 0.87],
            ..d
        },
        "gears",
        "out_of_range",
    );
    check(
        DynamicParams {
            downshift_rpm: 5000.0,
            ..d
        },
        "downshift_rpm",
        "out_of_range",
    );
    check(
        DynamicParams {
            upshift_rpm: 7000.0,
            ..d
        },
        "upshift_rpm",
        "out_of_range",
    );
    check(DynamicParams { substeps: 0, ..d }, "substeps", "out_of_range");
    check(
        DynamicParams {
            substeps: MAX_SUBSTEPS + 1,
            ..d
        },
        "substeps",
        "out_of_range",
    );
    let bad_box = StaticBox {
        center: [0.0, 0.0],
        yaw: 0.0,
        half_length_m: 1.0,
        half_width_m: 1.0,
        y_min: 1.0,
        y_max: 1.0,
    };
    assert_eq!(bad_box.validate().expect_err("flat").field, "obstacle.y_max");
}

#[test]
fn the_torque_curve_and_ratios_read_as_documented() {
    let p = DynamicParams::DEFAULT;
    assert_eq!(curve_torque(&p, 500.0), 180.0);
    assert_eq!(curve_torque(&p, 1500.0), 210.0);
    assert!(curve_torque(&p, 6799.0) > 0.0);
    assert_eq!(curve_torque(&p, 6800.0), 0.0);
    assert_eq!(curve_torque(&p, f32::NAN), 0.0);
    assert_eq!(overall_ratio(&p, 1), 3.4 * 3.9);
    assert_eq!(overall_ratio(&p, -1), -(3.2 * 3.9));
    assert_eq!(overall_ratio(&p, 0), 0.0);
    assert_eq!(overall_ratio(&p, 6), 0.0);
}

// ---- The golden scenario -----------------------------------------------------------------------

/// Measured on x86_64-linux after the signed-shift and
/// throttle-against-roll fix (ADR-10567). The earlier pin `0x765cd1de355775df` included those
/// gearbox bugs and is not the reference. Every target must reproduce this pin.
const DYNAMIC_MIX_RUN_PIN: u64 = 0xe99a_cb0d_eed6_aee1;

#[test]
fn ground_vehicle_dynamic_mix_is_repeatable_collides_and_pins_its_run_hash() {
    let mut a = GroundVehicleDynamicMix::new();
    let run = a.default_run();
    let first = golden::record(&mut a, &run);
    assert!(a.contacts() > 0, "the mix must collide");
    assert_eq!(a.recovered_steps(), 0, "the mix never takes the recovery");
    let mut moved = 0;
    for w in 0..4 {
        for s in a.vehicles(w) {
            assert!(s.words().iter().all(|v| v.is_finite()));
            moved += u32::from(s.pos[0].abs() + (s.pos[2] + 9.0).abs() > 15.0);
        }
    }
    assert!(moved > 4, "{moved} vehicles left the start area");
    let mut b = GroundVehicleDynamicMix::new();
    let second = golden::record(&mut b, &run);
    assert_eq!(first, second);
    pin(
        "ground_vehicle_dynamic_mix",
        golden::run_hash(&first.tick_hashes),
        DYNAMIC_MIX_RUN_PIN,
    );
}

/// The committed golden (`goldens/ground_vehicle_dynamic_mix.detgold`) is recorded with
/// `REGIA_BLESS=1` (ADR-10567); without it this reports `golden_missing`.
#[test]
fn ground_vehicle_dynamic_mix_matches_its_committed_golden() {
    let mut scenario = GroundVehicleDynamicMix::new();
    let report = golden::check_golden(
        &mut scenario,
        &golden::engine_golden_dir(),
        GoldenMode::from_env(),
    );
    println!("{REPORT_PREFIX}{}", report.to_json());
    assert!(report.passed(), "{report}");
}

/// Parameters `validate` accepts have finite inverse mass and yaw inertia, so the contact pass
/// moves two overlapping vehicles to finite places.
#[test]
fn a_mass_or_inertia_without_a_finite_inverse_is_refused() {
    let d = DynamicParams::DEFAULT;
    for (mass_kg, yaw_inertia_kg_m2) in [
        (1.0e-40, d.yaw_inertia_kg_m2),
        (d.mass_kg, 1.0e-40),
        (1.0e-6, 1.0e-9),
    ] {
        let p = [DynamicParams {
            mass_kg,
            yaw_inertia_kg_m2,
            ..d
        }; 2];
        if p[0].validate().is_err() {
            assert!(mass_kg < 1.0e-6 || yaw_inertia_kg_m2 < 1.0e-9);
            continue;
        }
        let mut states = [
            rolling(&p[0], 0.0, 0.0, 0.0, 12.0),
            rolling(&p[1], 0.6, -3.05, core::f32::consts::FRAC_PI_2, 0.0),
        ];
        let setup = FleetSetup {
            params: &p,
            obstacles: &[],
            config: FleetContactConfig::DEFAULT,
        };
        let n = resolve_contacts(&setup, &mut states, &mut Vec::new()).expect("valid");
        assert!(n >= 1);
        for s in &states {
            assert!(
                s.pos.iter().chain(&s.vel).all(|v| v.is_finite()) && s.yaw_rate.is_finite(),
                "mass {mass_kg} inertia {yaw_inertia_kg_m2}: {:?} {:?} {}",
                s.pos,
                s.vel,
                s.yaw_rate
            );
        }
    }
}
