// SPDX-License-Identifier: MPL-2.0
//! The walker's acceptance tests. Original tests.

use super::*;
use crate::ballistic::LowG;
use crate::golden::rate_gate::{RateGates, measure};
use crate::tick::TickRate;

const EARTH: WorldPhysics = WorldPhysics::EARTH;

/// A vacuum world of gravity `g` in low-g `mode`.
fn airless(g: f32, mode: LowG) -> WorldPhysics {
    WorldPhysics {
        gravity_m_s2: g,
        air_density_kg_m3: 0.0,
        vacuum: true,
        low_g: mode,
    }
}

fn rest_y(p: &WalkerParams, ground: f32) -> f32 {
    ground + p.radius + p.half_height
}

/// A cliff: ground 0 for `x < 0`, 100 m down beyond.
fn cliff(x: f32, _z: f32) -> f32 {
    if x < 0.0 { 0.0 } else { -100.0 }
}

/// Walks off the cliff at tick 0 (moving +X at 3 m/s from 1 cm before the edge), presses jump on
/// tick `press` only, and returns the tick the jump fired on, if any, within `ticks`.
fn coyote_run(rate: TickRate, press: u32, ticks: u32) -> Option<u32> {
    let p = WalkerParams::DEFAULT;
    let mover = HeightfieldMover::new(cliff);
    let mut s = WalkerState::at(&p, [-0.01, rest_y(&p, 0.0), 0.0], true);
    s.vel = [3.0, 0.0, 0.0];
    for tick in 0..ticks {
        let input = WalkerInput {
            move_x: 1.0,
            jump_pressed: tick == press,
            ..WalkerInput::default()
        };
        let r = step(&p, &EARTH, &mover, &mut s, &input, rate.dt());
        if tick == 0 {
            assert!(!s.grounded, "the walker leaves the ledge on tick 0");
        }
        if r.jumped {
            return Some(tick);
        }
    }
    None
}

/// The last press tick (after walking off on tick 0) whose jump still fires.
fn coyote_last_tick(rate: TickRate) -> u32 {
    let mut last = 0;
    for press in 1..60 {
        match coyote_run(rate, press, press + 2) {
            Some(fired) => {
                assert_eq!(fired, press, "a coyote jump fires on the press tick");
                assert_eq!(last + 1, press, "the window is contiguous");
                last = press;
            }
            None => {
                if last > 0 {
                    break;
                }
            }
        }
    }
    last
}

/// Drops the walker from 2 m onto flat ground, presses jump `early` ticks before the landing tick,
/// and returns the tick the jump fired on (or `None`), with the landing tick.
fn buffer_run(rate: TickRate, early: Option<u32>) -> (Option<u32>, u32) {
    let p = WalkerParams::DEFAULT;
    let mover = FlatMover::new(0.0);
    // First find the landing tick with no press.
    let landing = {
        let mut s = WalkerState::at(&p, [0.0, rest_y(&p, 2.0), 0.0], false);
        (0..1000)
            .find(|_| step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), rate.dt()).landed)
            .expect("lands")
    };
    let Some(early) = early else {
        return (None, landing);
    };
    let press = landing - early;
    let mut s = WalkerState::at(&p, [0.0, rest_y(&p, 2.0), 0.0], false);
    for tick in 0..landing + 40 {
        let input = WalkerInput {
            jump_pressed: tick == press,
            ..WalkerInput::default()
        };
        if step(&p, &EARTH, &mover, &mut s, &input, rate.dt()).jumped {
            return (Some(tick), landing);
        }
    }
    (None, landing)
}

/// The largest `early` (ticks before the landing tick) whose buffered press still fires.
fn buffer_last_early(rate: TickRate) -> u32 {
    let mut last = None;
    for early in 0..60 {
        let (fired, landing) = buffer_run(rate, Some(early));
        match fired {
            Some(tick) => {
                assert_eq!(
                    tick,
                    landing + 1,
                    "a buffered jump fires on the first grounded tick"
                );
                last = Some(early);
            }
            None => break,
        }
    }
    last.expect("a press on the landing tick fires")
}

#[test]
fn coyote_and_buffer_windows_fire_on_their_ticks() {
    let hz60 = TickRate::DEFAULT;
    let hz120 = TickRate::new(120).expect("120 Hz");
    // Coyote 0.15 s: the press ticks after walking off whose ground jump is still accepted.
    let coyote60 = coyote_last_tick(hz60);
    let coyote120 = coyote_last_tick(hz120);
    assert_eq!(
        (coyote60, coyote120),
        (9, 17),
        "coyote windows in ticks at 60 and 120 Hz"
    );
    // Buffer 0.15 s: how many ticks before the landing tick a press still fires on touchdown.
    let buffer60 = buffer_last_early(hz60);
    let buffer120 = buffer_last_early(hz120);
    assert_eq!(
        (buffer60, buffer120),
        (8, 16),
        "buffer windows in ticks at 60 and 120 Hz"
    );
    // The rate gate: both windows cover the same time within one 60 Hz tick.
    let secs = |ticks: u32, rate: TickRate| ticks as f32 * rate.dt();
    for (a, b) in [(coyote60, coyote120), (buffer60, buffer120)] {
        let gap = (secs(a, hz60) - secs(b, hz120)).abs();
        assert!(gap <= hz60.dt() + 1.0e-6, "windows differ by {gap} s");
    }
    // A walker with no coyote window cannot jump once it has left the ground.
    let p0 = WalkerParams {
        coyote_time: 0.0,
        ..WalkerParams::DEFAULT
    };
    let mover = HeightfieldMover::new(cliff);
    let mut s = WalkerState::at(&p0, [-0.01, rest_y(&p0, 0.0), 0.0], true);
    s.vel = [3.0, 0.0, 0.0];
    step(&p0, &EARTH, &mover, &mut s, &WalkerInput::default(), hz60.dt());
    let jump = WalkerInput {
        jump_pressed: true,
        ..WalkerInput::default()
    };
    assert!(!step(&p0, &EARTH, &mover, &mut s, &jump, hz60.dt()).jumped);
    // And the F-02 rate gates on the walker itself.
    let report = measure(
        &mut WalkerRateModel::new(WalkerParams::DEFAULT),
        &RateGates::default(),
    );
    assert!(
        report.failures(&RateGates::default()).is_empty(),
        "{:?}",
        report.failures(&RateGates::default())
    );
}

/// Walks +X for `ticks` from `x = 0` on `height`, returning the end state.
fn walk_x(p: &WalkerParams, height: fn(f32, f32) -> f32, ticks: u32) -> WalkerState {
    let mover = HeightfieldMover::new(height);
    let mut s = WalkerState::at(p, [0.0, rest_y(p, height(0.0, 0.0)), 0.0], true);
    let input = WalkerInput {
        move_x: 1.0,
        ..WalkerInput::default()
    };
    for _ in 0..ticks {
        step(p, &EARTH, &mover, &mut s, &input, 1.0 / 60.0);
    }
    s
}

#[test]
fn stairs_and_slopes_via_the_mover() {
    let p = WalkerParams {
        step_height: 0.35,
        max_slope_angle: 45.0_f32.to_radians(),
        ..WalkerParams::DEFAULT
    };
    // A 0.3 m step climbs.
    let low = walk_x(&p, |x, _| if x < 1.0 { 0.0 } else { 0.3 }, 60);
    assert!(low.pos[0] > 3.0, "climbed the 0.3 m step: x {}", low.pos[0]);
    assert!(low.grounded);
    assert!((low.pos[1] - rest_y(&p, 0.3)).abs() < 1.0e-4, "y {}", low.pos[1]);
    // A 0.6 m step blocks: the walker stands at its foot, grounded, and its speed reads 0.
    let high = walk_x(&p, |x, _| if x < 1.0 { 0.0 } else { 0.6 }, 60);
    assert!(high.pos[0] < 1.0, "blocked by the 0.6 m step: x {}", high.pos[0]);
    assert!(high.grounded);
    assert!((high.pos[1] - rest_y(&p, 0.0)).abs() < 1.0e-4);
    assert!(
        high.vel[0] < 1.0,
        "a wall leaves the achieved speed: {}",
        high.vel[0]
    );

    // A 50° slope (falling towards +X) with a 45° limit: a walker standing on it slides down.
    let tan50 = math::sin(50.0_f32.to_radians()) / math::cos(50.0_f32.to_radians());
    let slope = move |x: f32, _z: f32| -tan50 * x;
    let slide = |max_slope_deg: f32| {
        let p = WalkerParams {
            max_slope_angle: max_slope_deg.to_radians(),
            ..p
        };
        let mover = HeightfieldMover::new(slope);
        let mut s = WalkerState::at(&p, [0.0, rest_y(&p, 0.0), 0.0], true);
        for _ in 0..60 {
            step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), 1.0 / 60.0);
        }
        (p, s)
    };
    let (p45, slid) = slide(45.0);
    assert!(slid.pos[0] > 1.0, "slid down the 50° slope: x {}", slid.pos[0]);
    assert!(!slid.grounded && slid.mode == WalkerMode::Falling);
    assert!(
        (slid.pos[1] - rest_y(&p45, slope(slid.pos[0], 0.0))).abs() < 0.05,
        "the slide follows the surface: y {} at x {}",
        slid.pos[1],
        slid.pos[0]
    );
    assert!(
        slid.vel[0] > 1.0 && slid.vel[1] < -1.0,
        "slide velocity {:?}",
        slid.vel
    );
    // Control: with a 55° limit the same slope is walkable and the walker stands still.
    let (_, stood) = slide(55.0);
    assert!(
        stood.pos[0].abs() < 1.0e-3,
        "stood on the slope: x {}",
        stood.pos[0]
    );
    assert!(stood.grounded && stood.mode == WalkerMode::Walking);
    // Walking up the 50° slope from flat ground is blocked at its foot.
    let foot = walk_x(&p, |x, _| if x < 1.0 { 0.0 } else { tan50_at(x - 1.0) }, 60);
    assert!(foot.pos[0] < 1.05, "a 50° rise blocks: x {}", foot.pos[0]);
}

fn tan50_at(d: f32) -> f32 {
    d * math::sin(50.0_f32.to_radians()) / math::cos(50.0_f32.to_radians())
}

#[test]
fn suit_flight_has_no_thrust_in_vacuum_when_atmosphere_driven() {
    let fan = WalkerParams {
        suit: Some(SuitFlight {
            atmosphere_driven: true,
            ..SuitFlight::ROCKET
        }),
        ..WalkerParams::DEFAULT
    };
    let rocket = WalkerParams {
        suit: Some(SuitFlight::ROCKET),
        ..WalkerParams::DEFAULT
    };
    let fly = WalkerInput {
        fly_held: true,
        ..WalkerInput::default()
    };
    let run = |p: &WalkerParams, world: &WorldPhysics| {
        let mover = FlatMover::new(0.0);
        let mut s = WalkerState::standing(p, [0.0, 0.0]);
        let mut thrust_ticks = 0;
        for _ in 0..30 {
            if step(p, world, &mover, &mut s, &fly, 1.0 / 60.0).thrusting {
                thrust_ticks += 1;
            }
        }
        (s, thrust_ticks)
    };
    let vacuum = airless(1.62, LowG::Governor);
    let (s, thrust) = run(&fan, &vacuum);
    assert_eq!(thrust, 0, "no air, no fan thrust");
    assert_eq!(s.pos[1], rest_y(&fan, 0.0), "the walker stays on the ground");
    assert!(s.grounded && s.mode == WalkerMode::Walking);
    assert_eq!(s.fuel_left, SuitFlight::ROCKET.fuel_s, "no fuel burnt");
    // Control: the same suit in Earth air flies, and so does a rocket in vacuum.
    let (s, thrust) = run(&fan, &EARTH);
    assert_eq!(thrust, 30);
    assert!(s.pos[1] > rest_y(&fan, 0.0) + 0.5, "flew: y {}", s.pos[1]);
    assert_eq!(s.mode, WalkerMode::Flying);
    let (s, thrust) = run(&rocket, &vacuum);
    assert_eq!(thrust, 30);
    assert!(s.pos[1] > rest_y(&rocket, 0.0) + 0.5);
    // The climb never passes max_climb_m_s.
    assert!(s.vel[1] <= SuitFlight::ROCKET.max_climb_m_s);
    // Thin air scales the fan: Mars-like air (0.6) gives half the thrust of Earth air (1.2).
    assert_eq!(lowg::air_thrust_scale(0.6, false), 0.5);
}

#[test]
fn fuel_runs_out_and_recharges_on_ground() {
    let p = WalkerParams {
        suit: Some(SuitFlight::ROCKET),
        ..WalkerParams::DEFAULT
    };
    let mover = FlatMover::new(0.0);
    let mut s = WalkerState::standing(&p, [0.0, 0.0]);
    let dt = TickRate::DEFAULT.dt();
    let fly = WalkerInput {
        fly_held: true,
        ..WalkerInput::default()
    };
    let mut thrust_ticks = 0;
    for _ in 0..240 {
        if step(&p, &EARTH, &mover, &mut s, &fly, dt).thrusting {
            thrust_ticks += 1;
        }
    }
    // 3 s of fuel at 60 Hz: 180 thrust ticks (one more if the sum of dt rounds under 3 s).
    assert!((180..=181).contains(&thrust_ticks), "thrust ticks {thrust_ticks}");
    assert_eq!(s.fuel_left, 0.0);
    assert!(!s.grounded, "out of fuel in the air");
    // Hold the button down to the ground: no thrust without fuel, and no recharge in the air.
    let mut landed_at = None;
    for tick in 0..600 {
        let r = step(&p, &EARTH, &mover, &mut s, &fly, dt);
        assert!(!r.thrusting);
        if r.landed {
            landed_at = Some(tick);
            break;
        }
        assert_eq!(s.fuel_left, 0.0, "no recharge in the air");
    }
    assert!(landed_at.is_some(), "lands");
    // On the ground the tank refills in recharge_s (4 s): half after 2 s, full after 4 s.
    let idle = WalkerInput::default();
    for _ in 0..120 {
        step(&p, &EARTH, &mover, &mut s, &idle, dt);
    }
    assert!(
        (s.fuel_left - 1.5).abs() < 0.03,
        "fuel after 2 s on the ground: {}",
        s.fuel_left
    );
    for _ in 0..130 {
        step(&p, &EARTH, &mover, &mut s, &idle, dt);
    }
    assert_eq!(s.fuel_left, 3.0, "full, and never above the tank");
    // A refilled tank flies again.
    assert!(step(&p, &EARTH, &mover, &mut s, &fly, dt).thrusting);
}

#[test]
fn landing_speed_reports_the_impact() {
    let p = WalkerParams::DEFAULT;
    let mover = FlatMover::new(0.0);
    let mut s = WalkerState::at(&p, [0.0, rest_y(&p, 10.0), 0.0], false);
    assert_eq!(s.landed_speed, 0.0);
    let landing =
        (0..1000).find(|_| step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), 1.0 / 60.0).landed);
    assert!(landing.is_some(), "lands");
    let expected = math::sqrt(2.0 * 9.81 * 10.0);
    assert!(
        (s.landed_speed - expected).abs() <= 0.01 * expected,
        "landed at {} m/s, sqrt(2 g h) = {expected}",
        s.landed_speed
    );
    assert!(s.grounded && s.vel[1] == 0.0 && s.mode == WalkerMode::Walking);
    // It stays the last landing's speed while walking on.
    let speed = s.landed_speed;
    for _ in 0..30 {
        step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), 1.0 / 60.0);
    }
    assert_eq!(s.landed_speed, speed);
    // A hop lands at its launch speed.
    let jump = WalkerInput {
        jump_pressed: true,
        ..WalkerInput::default()
    };
    step(&p, &EARTH, &mover, &mut s, &jump, 1.0 / 60.0);
    while !step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), 1.0 / 60.0).landed {}
    assert!(
        (s.landed_speed - 8.0).abs() < 0.2,
        "hop landing {}",
        s.landed_speed
    );
}

#[test]
fn walker_ignores_nan_input() {
    let p = WalkerParams::DEFAULT;
    let mover = FlatMover::new(0.0);
    let base = WalkerState::standing(&p, [0.0, 0.0]);
    // A NaN or infinite axis reads 0, a NaN yaw the current yaw.
    for poison in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -f32::NAN] {
        let mut clean = base;
        let mut dirty = base;
        let clean_in = WalkerInput {
            move_x: 0.5,
            jump_pressed: true,
            ..WalkerInput::default()
        };
        let dirty_in = WalkerInput {
            move_z: poison,
            yaw: poison,
            ..clean_in
        };
        for _ in 0..30 {
            step(&p, &EARTH, &mover, &mut clean, &clean_in, 1.0 / 60.0);
            step(&p, &EARTH, &mover, &mut dirty, &dirty_in, 1.0 / 60.0);
        }
        assert!(dirty.is_finite());
        assert_eq!(format!("{clean:?}"), format!("{dirty:?}"), "poison {poison}");
    }
    // A bad dt changes nothing.
    for dt in [0.0, -1.0 / 60.0, f32::NAN, f32::INFINITY] {
        let mut s = base;
        let r = step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), dt);
        assert!(r.skipped);
        assert_eq!(format!("{s:?}"), format!("{base:?}"));
    }
    // A poisoned state recovers to rest, finite, on the same tick on every peer.
    let mut s = base;
    s.vel[1] = f32::NAN;
    s.coyote_left = f32::INFINITY;
    let r = step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), 1.0 / 60.0);
    assert!(r.recovered && s.is_finite());
    assert_eq!(s.pos, base.pos);
    let mut s = base;
    s.pos[0] = f32::NAN;
    assert!(step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), 1.0 / 60.0).recovered);
    assert!(s.is_finite());
    // Absurd but finite settings never latch a NaN.
    let wild = WalkerParams {
        acceleration: 1.0e30,
        max_walk_speed: 1.0e30,
        sprint_speed_multiplier: 1.0e30,
        ..p
    };
    let mut s = base;
    let run = WalkerInput {
        move_x: 1.0,
        sprint: true,
        ..WalkerInput::default()
    };
    for _ in 0..10 {
        step(&wild, &EARTH, &mover, &mut s, &run, 1.0 / 60.0);
        assert!(s.is_finite(), "{s:?}");
    }
}

#[test]
fn low_g_apex_jumps_keep_mode_a_and_fly_mode_b() {
    let p = WalkerParams {
        jump: JumpRule::Apex { earth_apex_m: 2.25 },
        ..WalkerParams::DEFAULT
    };
    let apex = |world: &WorldPhysics| {
        let mover = FlatMover::new(0.0);
        let mut s = WalkerState::standing(&p, [0.0, 0.0]);
        let jump = WalkerInput {
            jump_pressed: true,
            ..WalkerInput::default()
        };
        step(&p, world, &mover, &mut s, &jump, 1.0 / 120.0);
        let mut top = s.pos[1];
        for _ in 0..20_000 {
            if step(&p, world, &mover, &mut s, &WalkerInput::default(), 1.0 / 120.0).landed {
                break;
            }
            top = det_max(top, s.pos[1]);
        }
        top - rest_y(&p, 0.0)
    };
    let a = apex(&airless(1.62, LowG::Governor));
    let b = apex(&airless(1.62, LowG::Physical));
    let earth = apex(&EARTH);
    assert!((earth - 2.25).abs() < 0.1, "Earth apex {earth}");
    assert!((a - 2.25).abs() < 0.1, "mode A keeps the Earth apex: {a}");
    let row = lowg::arc_row_for(LowG::Physical, 1.62, 2.25);
    assert!(
        (b - row.apex_m).abs() < 0.05 * row.apex_m,
        "mode B apex {b} vs {}",
        row.apex_m
    );
}

#[test]
fn double_jump_crouch_and_facing() {
    let p = WalkerParams {
        max_jumps: 2,
        ..WalkerParams::DEFAULT
    };
    let mover = FlatMover::new(0.0);
    let mut s = WalkerState::standing(&p, [0.0, 0.0]);
    let jump = WalkerInput {
        jump_pressed: true,
        ..WalkerInput::default()
    };
    assert!(step(&p, &EARTH, &mover, &mut s, &jump, 1.0 / 60.0).jumped);
    for _ in 0..10 {
        step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), 1.0 / 60.0);
    }
    assert!(
        step(&p, &EARTH, &mover, &mut s, &jump, 1.0 / 60.0).jumped,
        "air jump"
    );
    assert_eq!(s.jumps_used, 2);
    assert!(
        !step(&p, &EARTH, &mover, &mut s, &jump, 1.0 / 60.0).jumped,
        "no third jump"
    );

    // Crouch under a low ceiling: it stays crouched until there is room to stand.
    let low = FlatMover {
        ground_y: 0.0,
        ceiling_y: Some(2.0),
    };
    let mut s = WalkerState::standing(&p, [0.0, 0.0]);
    let crouch = WalkerInput {
        crouch: true,
        ..WalkerInput::default()
    };
    step(&p, &EARTH, &low, &mut s, &crouch, 1.0 / 60.0);
    assert!(s.crouched);
    step(&p, &EARTH, &low, &mut s, &WalkerInput::default(), 1.0 / 60.0);
    assert!(s.crouched, "no headroom (head at 2.4 m under a 2 m roof)");
    let open = FlatMover::new(0.0);
    step(&p, &EARTH, &open, &mut s, &WalkerInput::default(), 1.0 / 60.0);
    assert!(!s.crouched);
    // Crouched walking is at crouch speed.
    let mut s = WalkerState::standing(&p, [0.0, 0.0]);
    let sneak = WalkerInput {
        move_z: -1.0,
        crouch: true,
        ..WalkerInput::default()
    };
    for _ in 0..120 {
        step(&p, &EARTH, &open, &mut s, &sneak, 1.0 / 60.0);
    }
    assert!((s.vel[2] + 3.0).abs() < 1.0e-4, "crouch speed {}", s.vel[2]);
    assert!(s.yaw.abs() < 1.0e-6, "facing -Z is yaw 0: {}", s.yaw);
    // Facing turns towards the movement at turn_rate and wraps into (-π, π].
    let mut s = WalkerState::standing(&p, [0.0, 0.0]);
    let right = WalkerInput {
        move_x: 1.0,
        ..WalkerInput::default()
    };
    step(&p, &EARTH, &open, &mut s, &right, 1.0 / 60.0);
    assert!(
        (s.yaw + p.turn_rate / 60.0).abs() < 1.0e-5,
        "one tick of turn: {}",
        s.yaw
    );
    for _ in 0..30 {
        step(&p, &EARTH, &open, &mut s, &right, 1.0 / 60.0);
    }
    assert!((s.yaw + PI / 2.0).abs() < 1.0e-5, "faces +X: {}", s.yaw);
    assert!((wrap_angle(3.0 * PI) - PI).abs() < 1.0e-5 || (wrap_angle(3.0 * PI) + PI).abs() < 1.0e-5);
    assert!(wrap_angle(3.0 * PI) > -PI && wrap_angle(3.0 * PI) <= PI);
    assert!((wrap_angle(-3.5 * PI) - 0.5 * PI).abs() < 1.0e-5);
}

#[test]
fn validate_names_the_bad_field_and_sanitized_keeps_valid_bits() {
    assert_eq!(WalkerParams::DEFAULT.validate(), Ok(()));
    let rocket = WalkerParams {
        suit: Some(SuitFlight::ROCKET),
        jump: JumpRule::Apex { earth_apex_m: 2.25 },
        ..WalkerParams::DEFAULT
    };
    assert_eq!(rocket.validate(), Ok(()));
    assert_eq!(format!("{:?}", rocket.sanitized()), format!("{rocket:?}"));
    let bad = |p: WalkerParams| p.validate().expect_err("invalid");
    let e = bad(WalkerParams {
        radius: 0.0,
        ..WalkerParams::DEFAULT
    });
    assert_eq!((e.field, e.kind.code()), ("radius", "out_of_range"));
    let e = bad(WalkerParams {
        coyote_time: f32::NAN,
        ..WalkerParams::DEFAULT
    });
    assert_eq!((e.field, e.kind.code()), ("coyote_time", "not_finite"));
    let e = bad(WalkerParams {
        step_height: -0.0,
        ..WalkerParams::DEFAULT
    });
    assert_eq!((e.field, e.kind.code()), ("step_height", "negative_zero"));
    let e = bad(WalkerParams {
        suit: Some(SuitFlight {
            fuel_s: -1.0,
            ..SuitFlight::ROCKET
        }),
        ..WalkerParams::DEFAULT
    });
    assert_eq!((e.field, e.kind.code()), ("suit.fuel_s", "out_of_range"));
    let e = bad(WalkerParams {
        crouch_half_height: 2.0,
        ..WalkerParams::DEFAULT
    });
    assert_eq!(e.field, "crouch_half_height");
    assert!(
        e.to_string()
            .starts_with("out_of_range: walker field `crouch_half_height`")
    );
    // Sanitized settings validate.
    let wild = WalkerParams {
        radius: f32::NAN,
        acceleration: -5.0,
        crouch_half_height: 7.0,
        turn_rate: f32::INFINITY,
        jump: JumpRule::Velocity(f32::NAN),
        suit: Some(SuitFlight {
            thrust_m_s2: 1.0e9,
            ..SuitFlight::ROCKET
        }),
        ..WalkerParams::DEFAULT
    };
    assert_eq!(wild.sanitized().validate(), Ok(()));
}

/// [`WalkerStep`] through the character family's trait gives the bits of [`step`] called directly,
/// and the walker state snapshots and hashes every word.
#[test]
fn walker_step_is_a_member_of_the_character_family() {
    let p = WalkerParams {
        step_height: 0.35,
        ..WalkerParams::DEFAULT
    };
    let mover = HeightfieldMover::new(|x, _| if x < 1.0 { 0.0 } else { 0.3 });
    let world = WalkerWorld {
        physics: &EARTH,
        mover: &mover,
    };
    let start = WalkerState::at(&p, [0.0, rest_y(&p, 0.0), 0.0], true);
    let (mut direct, mut family) = (start, start);
    let mut walker = WalkerStep;
    for tick in 0..120u32 {
        let input = WalkerInput {
            move_x: 1.0,
            move_z: if tick > 60 { 0.5 } else { 0.0 },
            jump_pressed: tick == 90,
            ..WalkerInput::default()
        };
        let a = step(&p, &EARTH, &mover, &mut direct, &input, 1.0 / 60.0);
        let b = regia_phys_core::character::CharacterStep::step(
            &mut walker,
            &p,
            &world,
            &mut family,
            &input,
            1.0 / 60.0,
        );
        assert_eq!(a, b, "tick {tick}");
        assert_eq!(direct.state_hash(), family.state_hash(), "tick {tick}");
    }
    assert!(family.pos[0] > 2.0, "walked over the step: {:?}", family.pos);

    let bytes = crate::state::snapshot(&family, 120).expect("snapshot");
    let (tick, back): (u64, WalkerState) = crate::state::restore(&bytes).expect("restore");
    assert_eq!(tick, 120);
    assert_eq!(back, family);
    let mut moved = family;
    moved.coyote_left += 0.25;
    assert_ne!(
        moved.state_hash(),
        family.state_hash(),
        "the hash reads every word"
    );
}

#[test]
fn zero_jump_buffer_fires_on_press_tick_without_double_firing() {
    let dt = TickRate::DEFAULT.dt();
    let p = WalkerParams {
        jump_buffer_time: 0.0,
        max_jumps: 2,
        ..WalkerParams::DEFAULT
    };
    let mover = FlatMover::new(0.0);
    let mut s = WalkerState::at(&p, [0.0, rest_y(&p, 0.0), 0.0], true);

    let jump = WalkerInput {
        jump_pressed: true,
        ..WalkerInput::default()
    };
    let r1 = step(&p, &EARTH, &mover, &mut s, &jump, dt);
    assert!(r1.jumped, "grounded jump with buffer 0 fires on press tick");
    assert_eq!(s.jumps_used, 1);
    assert_eq!(s.buffer_left, 0.0);

    // Next tick with jump released must not double-fire even with max_jumps = 2.
    let r2 = step(&p, &EARTH, &mover, &mut s, &WalkerInput::default(), dt);
    assert!(!r2.jumped, "consumed jump must not double-fire");
    assert_eq!(s.jumps_used, 1);

    // Pressing jump mid-air with buffer 0 and max_jumps = 1 must not buffer into touchdown.
    let p1 = WalkerParams {
        jump_buffer_time: 0.0,
        max_jumps: 1,
        ..WalkerParams::DEFAULT
    };
    let mut falling = WalkerState::at(&p1, [0.0, rest_y(&p1, 0.25), 0.0], false);
    let mut landed = false;
    for tick in 0..40u32 {
        let input = WalkerInput {
            jump_pressed: tick == 1,
            ..WalkerInput::default()
        };
        let r = step(&p1, &EARTH, &mover, &mut falling, &input, dt);
        assert!(
            !r.jumped,
            "airborne press with zero buffer must not fire on tick {tick}"
        );
        if r.landed {
            landed = true;
            // One extra tick after landing confirms no stale buffer fires.
            let next = step(&p1, &EARTH, &mover, &mut falling, &WalkerInput::default(), dt);
            assert!(!next.jumped, "no buffered jump after landing");
            break;
        }
    }
    assert!(landed, "falling walker lands");
}

/// [`wrap_angle`]'s arithmetic with a pass count: one whole-turn reduction, then turn by turn. The
/// bits every angle inside the limit must keep. `None` when the turn-by-turn part passes 8 turns.
fn wrap_by_turns(a: f32) -> Option<f32> {
    let mut a = a;
    if a > PI || a <= -PI {
        let turns = (a / (2.0 * PI)) as i64 as f32;
        a -= turns * 2.0 * PI;
    }
    for _ in 0..8 {
        if a > PI {
            a -= 2.0 * PI;
        } else if a <= -PI {
            a += 2.0 * PI;
        } else {
            return Some(a);
        }
    }
    None
}

/// Below the limit no angle changes a bit, and the result is in `(-π, π]`. Every power of two up
/// to the limit is sampled, with the values next to each end.
#[test]
fn wrap_angle_keeps_its_bits_below_the_limit() {
    let mut a = f32::MIN_POSITIVE;
    let mut checked = 0_u32;
    while a < WRAP_ANGLE_LIMIT {
        for v in [a, a.next_down(), a.next_up(), -a, -a.next_down(), -a.next_up()] {
            let wrapped = wrap_angle(v);
            assert_eq!(Some(wrapped.to_bits()), wrap_by_turns(v).map(f32::to_bits), "{v}");
            assert!(wrapped > -PI && wrapped <= PI, "{v} wraps to {wrapped}");
            checked += 1;
        }
        // An odd stride, so the sampled mantissas differ from one power of two to the next.
        a = f32::from_bits(a.to_bits() + 4_099);
    }
    assert!(checked > 1_000_000, "{checked}");
    let last = WRAP_ANGLE_LIMIT.next_down();
    assert_eq!(Some(wrap_angle(last)), wrap_by_turns(last));
    assert_eq!(wrap_angle(PI).to_bits(), PI.to_bits());
    assert_eq!(wrap_angle(-PI).to_bits(), PI.to_bits());
    assert_eq!(wrap_angle(-0.0).to_bits(), (-0.0_f32).to_bits());
}

/// A finite yaw so large that one turn is below its ulp has no phase left: it reads 0 instead of
/// looping without progress. Non-finite angles still come back as they are.
#[test]
fn wrap_angle_returns_for_a_huge_finite_angle() {
    for a in [WRAP_ANGLE_LIMIT, 4.0e15, 1.0e20, f32::MAX] {
        assert_eq!(wrap_angle(a), 0.0, "{a}");
        assert_eq!(wrap_angle(-a), 0.0, "-{a}");
    }
    assert!(wrap_angle(f32::NAN).is_nan());
    assert_eq!(wrap_angle(f32::NEG_INFINITY), f32::NEG_INFINITY);
}

/// The three ways a huge yaw reaches the tick (the look input, the turn towards movement and the
/// recovery of a poisoned state) all finish the tick with a yaw in range.
#[test]
fn a_huge_finite_yaw_does_not_stall_the_tick() {
    let mover = FlatMover::new(0.0);
    let controller = WalkerParams {
        facing: Facing::Controller,
        ..WalkerParams::DEFAULT
    };
    let mut looking = WalkerState::standing(&controller, [0.0, 0.0]);
    let look = WalkerInput {
        yaw: 1.0e20,
        ..WalkerInput::default()
    };
    step(&controller, &EARTH, &mover, &mut looking, &look, 1.0 / 60.0);
    assert_eq!(looking.yaw, 0.0);

    let p = WalkerParams::DEFAULT;
    let right = WalkerInput {
        move_x: 1.0,
        ..WalkerInput::default()
    };
    let mut turning = WalkerState::standing(&p, [0.0, 0.0]);
    turning.yaw = -1.0e20;
    for _ in 0..60 {
        step(&p, &EARTH, &mover, &mut turning, &right, 1.0 / 60.0);
    }
    assert!(
        (turning.yaw + PI / 2.0).abs() < 1.0e-5,
        "faces +X: {}",
        turning.yaw
    );

    let mut poisoned = WalkerState::standing(&p, [0.0, 0.0]);
    poisoned.yaw = 1.0e20;
    poisoned.vel[0] = f32::NAN;
    let report = step(
        &p,
        &EARTH,
        &mover,
        &mut poisoned,
        &WalkerInput::default(),
        1.0 / 60.0,
    );
    assert!(report.recovered);
    assert_eq!(poisoned.yaw, 0.0);
}
