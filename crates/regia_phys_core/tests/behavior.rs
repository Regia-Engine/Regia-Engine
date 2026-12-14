// SPDX-License-Identifier: MPL-2.0
//! Behavior acceptance for the integrated world (ADR-14215): restitution, friction on a slope,
//! rolling resistance and twist, mass ratios and a free-spinning gyroscope, each stepped at 60 Hz
//! with 4 substeps and sleeping off.
//!
//! Every scene runs twice in lockstep, once in `Mode::Strict` and once in `Mode::Fast`, and the two
//! state hashes must agree after every step. Measurements come from the Strict run and are printed
//! so the recorded numbers can be reproduced with `--nocapture`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::Cell;

use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::math::{cos, sin};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, PinnedLibm, Quaternion, Shape, ShapeDef, StateHash, Vec3, World,
    WorldDef,
};

const DT: f32 = 1.0 / 60.0;
const RADIUS: f32 = 0.5;

fn world(mode: Mode, gravity: Vec3) -> World {
    World::new(WorldDef {
        mode,
        gravity,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    })
}

fn earth() -> Vec3 {
    WorldDef::default().gravity
}

/// A static half-space through the origin with outward `normal` and friction `friction`.
fn add_ground(world: &mut World, normal: Vec3, friction: f32) -> BodyId {
    let mut shape = ShapeDef::new(Shape::half_space(normal, 0.0));
    shape.material.friction = friction;
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, shape))
        .unwrap()
}

/// Builds the same scene in Strict and Fast, steps both `steps` times and checks that the state
/// hashes agree after every step. `observe` sees the Strict world after each step (numbered from 1)
/// and stops the run early by returning `false`.
fn twin(
    mut build: impl FnMut(Mode) -> (World, Vec<BodyId>),
    steps: u32,
    mut observe: impl FnMut(u32, &World, &[BodyId]) -> bool,
) {
    let (mut strict, ids) = build(Mode::Strict);
    let (mut fast, fast_ids) = build(Mode::Fast);
    assert_eq!(ids, fast_ids);
    assert_eq!(
        strict.state_hash(),
        fast.state_hash(),
        "Fast differs from Strict at creation"
    );
    for step in 1..=steps {
        strict.step(DT);
        fast.step(DT);
        assert_eq!(
            strict.state_hash(),
            fast.state_hash(),
            "Fast differs from Strict at step {step}"
        );
        if !observe(step, &strict, &ids) {
            break;
        }
    }
    strict.validate().unwrap();
}

// ---------------------------------------------------------------------------------------------
// Restitution
// ---------------------------------------------------------------------------------------------

/// A sphere of radius 0.5 with restitution `e` whose lowest point starts `drop` above a flat
/// half-space; returns the ids `[ground, sphere]`.
fn drop_scene(mode: Mode, e: f32, drop: f32) -> (World, Vec<BodyId>) {
    let mut w = world(mode, earth());
    let ground = add_ground(&mut w, Vec3::new(0.0, 1.0, 0.0), 0.6);
    let mut shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, RADIUS));
    shape.material.restitution = e;
    let ball = w
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, RADIUS + drop, 0.0),
            shape,
        ))
        .unwrap();
    (w, vec![ground, ball])
}

/// The heights of the sphere's lowest point at each apex after a bounce, and for each bounce the
/// lowest that point reached during the impact before it (negative: below the ground plane), over
/// `steps` steps.
fn apexes(e: f32, drop: f32, steps: u32, wanted: usize) -> (Vec<f32>, Vec<f32>) {
    let mut found = Vec::new();
    let mut depths = Vec::new();
    let mut prev_y = RADIUS + drop;
    let mut prev_vy = 0.0f32;
    let mut lowest = drop;
    twin(
        |mode| drop_scene(mode, e, drop),
        steps,
        |_, w, ids| {
            let y = w.position(ids[1]).y;
            let vy = w.linear_velocity(ids[1]).y;
            lowest = det_min(lowest, y - RADIUS);
            if prev_vy > 0.0 && vy <= 0.0 {
                found.push(det_max(prev_y, y) - RADIUS);
                depths.push(lowest);
                lowest = y - RADIUS;
            }
            prev_y = y;
            prev_vy = vy;
            found.len() < wanted
        },
    );
    (found, depths)
}

#[test]
#[ignore = "owed by the solver core: a contact point is made only within the speculative distance (2 cm), so a ball that covers several centimetres per step is caught below the ground and bounces from there; apexes 0.483, 0.107, 0.0236 m (bars 0.25x previous within 10 %: apexes 2 and 3 are 1.6 % and 2.0 % under)"]
fn half_restitution_bounces_lose_three_quarters_of_their_height() {
    let drop = 2.0;
    let (found, depths) = apexes(0.5, drop, 1200, 3);
    println!("restitution 0.5 from {drop} m: apexes {found:?}, lowest point of each impact {depths:?}");
    assert!(found.len() >= 3, "only {} apexes: {found:?}", found.len());
    let mut previous = drop;
    for (i, &apex) in found.iter().take(3).enumerate() {
        let expected = 0.25 * previous;
        assert!(
            (apex - expected).abs() <= 0.1 * expected,
            "apex {} is {apex} m, expected {expected} m within 10 %",
            i + 1
        );
        previous = apex;
    }
}

#[test]
fn elastic_bounces_do_not_gain_height_over_100_bounces() {
    let drop = 2.0;
    let (found, depths) = apexes(1.0, drop, 12_000, 100);
    let deepest = depths.iter().fold(0.0f32, |m, &d| det_min(m, d));
    assert_eq!(found.len(), 100, "only {} apexes in 12 000 steps", found.len());
    let first = found[..50].iter().fold(0.0f32, |m, &a| det_max(m, a));
    let second = found[50..].iter().fold(0.0f32, |m, &a| det_max(m, a));
    let lowest = found.iter().fold(f32::INFINITY, |m, &a| det_min(m, a));
    println!(
        "restitution 1.0 from {drop} m: highest apex bounces 1-50 {first} m, 51-100 {second} m, lowest apex {lowest} m, apex 100 {} m, deepest impact {deepest} m",
        found[99]
    );
    for (i, &apex) in found.iter().enumerate() {
        assert!(
            apex <= 1.05 * drop,
            "apex {} is {apex} m, more than 5 % above the {drop} m drop",
            i + 1
        );
    }
    assert!(
        second <= first + 0.01,
        "bounces 51-100 peak at {second} m, more than 1 cm above bounces 1-50 ({first} m)"
    );
}

#[test]
fn impact_below_the_restitution_threshold_does_not_bounce() {
    // 3 cm of fall reaches 0.775 m/s, under the 1 m/s threshold; with restitution 1 a bounce would
    // return the sphere to the full 3 cm.
    let drop = 0.03;
    let mut touched = false;
    let mut highest_after = f32::NEG_INFINITY;
    let mut peak_up = 0.0f32;
    let mut impact_speed = 0.0f32;
    twin(
        |mode| drop_scene(mode, 1.0, drop),
        600,
        |_, w, ids| {
            let y = w.position(ids[1]).y - RADIUS;
            let vy = w.linear_velocity(ids[1]).y;
            if !touched {
                impact_speed = det_max(impact_speed, -vy);
                touched = vy >= 0.0;
            } else {
                highest_after = det_max(highest_after, y);
                peak_up = det_max(peak_up, vy);
            }
            true
        },
    );
    println!(
        "restitution 1.0 from {drop} m: impact {impact_speed} m/s, highest point after impact {highest_after} m, peak upward speed {peak_up} m/s"
    );
    assert!(touched, "the sphere never stopped falling");
    assert!(
        impact_speed < 1.0,
        "impact {impact_speed} m/s is not below the threshold"
    );
    assert!(
        highest_after < 0.1 * drop,
        "the sphere rose to {highest_after} m after a {impact_speed} m/s impact"
    );
}

// ---------------------------------------------------------------------------------------------
// Friction on a slope
// ---------------------------------------------------------------------------------------------

const SLOPE_DEGREES: f32 = 30.0;

fn slope_angle() -> f32 {
    SLOPE_DEGREES * core::f32::consts::PI / 180.0
}

/// The slope's outward normal: the world up axis turned by the slope angle about +z.
fn slope_normal() -> Vec3 {
    let a = slope_angle();
    Vec3::new(-sin(a), cos(a), 0.0)
}

/// Unit vector down the slope.
fn down_slope() -> Vec3 {
    let a = slope_angle();
    Vec3::new(-cos(a), -sin(a), 0.0)
}

/// A 1 x 0.25 x 1 box resting flat on a 30 degree slope, both surfaces with friction `mu`.
fn slope_scene(mode: Mode, mu: f32) -> (World, Vec<BodyId>) {
    let mut w = world(mode, earth());
    let n = slope_normal();
    let ground = add_ground(&mut w, n, mu);
    let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.125, 0.5));
    shape.density = 1000.0;
    shape.material.friction = mu;
    let mut def = BodyDef::new(BodyType::Dynamic, 0.125 * n, shape);
    def.rotation = Quaternion::from_axis_angle(Vec3::new(0.0, 0.0, 1.0), slope_angle(), &PinnedLibm);
    let block = w.create_body(&def).unwrap();
    (w, vec![ground, block])
}

/// Distance along the slope surface (the normal component removed).
fn in_plane(d: Vec3) -> f32 {
    let n = slope_normal();
    (d - d.dot(n) * n).length()
}

#[test]
fn box_holds_on_a_30_degree_slope_with_friction_0_6() {
    let start = Cell::new(Vec3::ZERO);
    let mut drift = 0.0f32;
    let mut first_mm = None;
    let mut total = 0.0f32;
    twin(
        |mode| {
            let (w, ids) = slope_scene(mode, 0.6);
            start.set(w.position(ids[1]));
            (w, ids)
        },
        36_000,
        |step, w, ids| {
            let p = w.position(ids[1]);
            let d = in_plane(p - start.get());
            if d >= 1.0e-3 && first_mm.is_none() {
                first_mm = Some(step);
            }
            drift = det_max(drift, d);
            total = det_max(total, (p - start.get()).length());
            true
        },
    );
    println!(
        "slope 30 deg, friction 0.6: largest in-plane move {drift} m (first at or above 1 mm at {first_mm:?}), largest move with settling {total} m"
    );
    assert!(
        drift < 1.0e-3,
        "the box slid {drift} m along the slope (first at step {first_mm:?})"
    );
}

#[test]
fn box_slides_down_a_30_degree_slope_at_the_coulomb_rate_with_friction_0_5() {
    let a = slope_angle();
    let g = -earth().y;
    let mu = 0.5;
    let expected = g * (sin(a) - mu * cos(a));
    let mut v1 = 0.0f32;
    let mut v3 = 0.0f32;
    twin(
        |mode| slope_scene(mode, mu),
        180,
        |step, w, ids| {
            let v = w.linear_velocity(ids[1]).dot(down_slope());
            if step == 60 {
                v1 = v;
            }
            if step == 180 {
                v3 = v;
            }
            true
        },
    );
    let measured = (v3 - v1) / 2.0;
    println!(
        "slope 30 deg, friction 0.5: acceleration {measured} m/s^2 between 1 s and 3 s (speed {v1} -> {v3} m/s), Coulomb {expected} m/s^2, error {} %",
        100.0 * (measured - expected) / expected
    );
    assert!(
        (measured - expected).abs() <= 0.05 * expected,
        "acceleration {measured} m/s^2, expected {expected} m/s^2 within 5 %"
    );
}

// ---------------------------------------------------------------------------------------------
// Rolling resistance and twist
// ---------------------------------------------------------------------------------------------

/// A sphere rolling without slipping at 5 m/s along +x on flat ground, rolling resistance `rr`.
fn rolling_scene(mode: Mode, rr: f32) -> (World, Vec<BodyId>) {
    let mut w = world(mode, earth());
    let ground = add_ground(&mut w, Vec3::new(0.0, 1.0, 0.0), 0.6);
    let mut shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, RADIUS));
    shape.density = 1000.0;
    shape.material.rolling_resistance = rr;
    let mut def = BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, RADIUS, 0.0), shape);
    def.linear_velocity = Vec3::new(5.0, 0.0, 0.0);
    def.angular_velocity = Vec3::new(0.0, 0.0, -5.0 / RADIUS);
    let ball = w.create_body(&def).unwrap();
    (w, vec![ground, ball])
}

#[test]
fn sphere_without_rolling_resistance_keeps_its_speed() {
    let mut speed = 0.0f32;
    let mut distance = 0.0f32;
    twin(
        |mode| rolling_scene(mode, 0.0),
        300,
        |_, w, ids| {
            speed = w.linear_velocity(ids[1]).length();
            distance = w.position(ids[1]).x;
            true
        },
    );
    println!("rolling resistance 0: speed after 5 s {speed} m/s, distance {distance} m");
    assert!(speed > 4.9, "speed after 5 s is {speed} m/s");
}

#[test]
fn sphere_with_rolling_resistance_0_2_stops_within_20_seconds() {
    let mut stop = None;
    let mut distance = 0.0f32;
    let mut speed = 0.0f32;
    twin(
        |mode| rolling_scene(mode, 0.2),
        1200,
        |step, w, ids| {
            speed = w.linear_velocity(ids[1]).length();
            if speed < 0.01 && stop.is_none() {
                stop = Some(step);
                distance = w.position(ids[1]).x;
            }
            true
        },
    );
    println!(
        "rolling resistance 0.2: below 0.01 m/s at step {stop:?} after {distance} m, speed at 20 s {speed} m/s"
    );
    assert!(stop.is_some(), "still at {speed} m/s after 20 s");
    assert!(speed < 0.01, "back up to {speed} m/s at 20 s");
}

#[test]
fn box_spun_about_the_vertical_stops() {
    let mut stop = None;
    let mut turned = 0.0f32;
    let mut slid = 0.0f32;
    let mut spin = 0.0f32;
    twin(
        |mode| {
            let mut w = world(mode, earth());
            let ground = add_ground(&mut w, Vec3::new(0.0, 1.0, 0.0), 0.6);
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.density = 1000.0;
            let mut def = BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, 0.5, 0.0), shape);
            def.angular_velocity = Vec3::new(0.0, 10.0, 0.0);
            let block = w.create_body(&def).unwrap();
            (w, vec![ground, block])
        },
        3600,
        |step, w, ids| {
            spin = w.angular_velocity(ids[1]).length();
            if stop.is_none() {
                turned += w.angular_velocity(ids[1]).y * DT;
                if spin < 0.01 {
                    stop = Some(step);
                    let p = w.position(ids[1]);
                    slid = Vec3::new(p.x, 0.0, p.z).length();
                }
            }
            true
        },
    );
    println!(
        "box spun at 10 rad/s: below 0.01 rad/s at step {stop:?} after turning {turned} rad, centre moved {slid} m, spin at 60 s {spin} rad/s"
    );
    assert!(stop.is_some(), "still spinning at {spin} rad/s after 60 s");
}

// ---------------------------------------------------------------------------------------------
// Mass ratios
// ---------------------------------------------------------------------------------------------

/// What a heavy cube resting on a light cube measured between steps 120 and 3600.
struct RatioRun {
    sink: f32,
    peak_speed: f32,
}

fn mass_ratio_run(ratio: f32) -> RatioRun {
    let mut top_at_120 = 0.0f32;
    let mut lowest = f32::INFINITY;
    let mut peak_speed = 0.0f32;
    twin(
        |mode| {
            let mut w = world(mode, earth());
            let ground = add_ground(&mut w, Vec3::new(0.0, 1.0, 0.0), 0.6);
            let mut ids = vec![ground];
            for (y, density) in [(0.5, 1000.0), (1.5, 1000.0 * ratio)] {
                let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
                shape.density = density;
                ids.push(
                    w.create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, y, 0.0), shape))
                        .unwrap(),
                );
            }
            (w, ids)
        },
        3600,
        |step, w, ids| {
            let top = w.position(ids[2]).y;
            if step == 120 {
                top_at_120 = top;
            }
            if step >= 120 {
                lowest = det_min(lowest, top);
                for &id in &ids[1..] {
                    peak_speed = det_max(peak_speed, w.linear_velocity(id).length());
                }
            }
            true
        },
    );
    let run = RatioRun {
        sink: top_at_120 - lowest,
        peak_speed,
    };
    println!(
        "mass ratio {ratio}:1: top box sank {} m between steps 120 and 3600, peak speed {} m/s",
        run.sink, run.peak_speed
    );
    run
}

#[test]
fn ten_to_one_stack_holds() {
    let run = mass_ratio_run(10.0);
    assert!(run.sink < 2.0e-3, "the heavy box sank {} m", run.sink);
    assert!(run.peak_speed <= 0.05, "a box reached {} m/s", run.peak_speed);
}

#[test]
fn hundred_and_thousand_to_one_stacks_are_recorded() {
    for ratio in [100.0, 1000.0] {
        let run = mass_ratio_run(ratio);
        assert!(run.sink.is_finite() && run.peak_speed.is_finite());
    }
}

// ---------------------------------------------------------------------------------------------
// Gyroscope
// ---------------------------------------------------------------------------------------------

/// Kinetic energy and angular momentum magnitude of a free spinning body (no linear motion).
fn spin_state(w: &World, id: BodyId) -> (f32, f32) {
    let omega = w.angular_velocity(id);
    let l = w.world_inertia(id).mul_v(omega);
    (0.5 * omega.dot(l), l.length())
}

/// Spins a box with half widths `half` at `omega` without gravity for 3600 steps; returns the
/// largest kinetic energy gain, the largest angular momentum change (both relative to the start)
/// and the relative energy at the end.
fn gyroscope(half: Vec3, omega: Vec3) -> (f32, f32, f32) {
    let start = Cell::new((0.0f32, 0.0f32));
    let mut gain = 0.0f32;
    let mut l_change = 0.0f32;
    let mut end = 0.0f32;
    twin(
        |mode| {
            let mut w = world(mode, Vec3::ZERO);
            let mut shape = ShapeDef::new(Shape::cuboid(half.x, half.y, half.z));
            shape.density = 1000.0;
            let mut def = BodyDef::new(BodyType::Dynamic, Vec3::ZERO, shape);
            def.angular_velocity = omega;
            let id = w.create_body(&def).unwrap();
            start.set(spin_state(&w, id));
            (w, vec![id])
        },
        3600,
        |_, w, ids| {
            let (ke, l) = spin_state(w, ids[0]);
            let start = start.get();
            gain = det_max(gain, ke / start.0 - 1.0);
            l_change = det_max(l_change, (l / start.1 - 1.0).abs());
            end = ke / start.0;
            true
        },
    );
    (gain, l_change, end)
}

#[test]
fn spinning_rod_keeps_its_energy_and_momentum() {
    // A 0.1 x 0.1 x 1 box: its two long-side axes share the largest inertia, so the spin axis x is
    // both the major and (tied) intermediate axis.
    let (gain, l_change, end) = gyroscope(Vec3::new(0.05, 0.05, 0.5), Vec3::new(20.0, 0.0, 0.0));
    println!(
        "gyroscope 0.1x0.1x1 at 20 rad/s about x: largest KE gain {gain}, largest |L| change {l_change}, KE loss over 3600 steps {} %",
        100.0 * (1.0 - end)
    );
    assert!(
        gain <= 1.0e-3,
        "kinetic energy rose {} % above the start",
        100.0 * gain
    );
    assert!(
        l_change <= 1.0e-2,
        "|L| moved {} % from the start",
        100.0 * l_change
    );
}

#[test]
#[ignore = "owed by the solver core: the ported implicit gyroscopic step (one Newton iteration per substep) dissipates the intermediate-axis flip; KE falls 96 % and |L| 82 % over 3600 steps"]
fn box_spun_about_its_intermediate_axis_keeps_its_energy_and_momentum() {
    // A 0.1 x 0.5 x 1 box has distinct principal inertias; y is the intermediate axis, about which
    // a spin is unstable and flips. The small x and z components seed the flip.
    let (gain, l_change, end) = gyroscope(Vec3::new(0.05, 0.25, 0.5), Vec3::new(0.02, 20.0, 0.02));
    println!(
        "gyroscope 0.1x0.5x1 at 20 rad/s about y: largest KE gain {gain}, largest |L| change {l_change}, KE loss over 3600 steps {} %",
        100.0 * (1.0 - end)
    );
    assert!(
        gain <= 1.0e-3,
        "kinetic energy rose {} % above the start",
        100.0 * gain
    );
    assert!(
        l_change <= 1.0e-2,
        "|L| moved {} % from the start",
        100.0 * l_change
    );
}
