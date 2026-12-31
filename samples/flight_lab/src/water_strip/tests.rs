// SPDX-License-Identifier: MIT-0
//! Free heave, pitch and yaw on the same craft the strip displays.

use super::*;
use regia_physics::PhysicsPose;
use regia_physics::aero::attitude;
use regia_physics::aero::shell_body::AeroShellState;

fn trial(kind: Craft) -> (App, Entity) {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, PhysicsPlugin, AeroShellPlugin))
        .insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ))
        .add_systems(FixedUpdate, drive.before(sync_velocity_and_forces));
    app.world_mut().spawn(lake());
    let id = launch(app.world_mut(), kind, 0.0).expect("closed shapes");
    (app, id)
}

fn pose(app: &App, id: Entity) -> (Vec3, Quat) {
    let pose = app.world().get::<PhysicsPose>(id).expect("stepped");
    (pose.translation, pose.rotation)
}

#[test]
fn boat_planes_at_speed() {
    let (mut app, boat) = trial(Craft::Boat);
    let mut measure = |speed| {
        app.world_mut().get_mut::<Cruise>(boat).expect("motor").0 = speed;
        let mut average = Vec3::ZERO;
        for tick in 0..420 {
            app.update();
            if tick >= 360 {
                let (p, q) = pose(&app, boat);
                let velocity = app.world().get::<Velocity>(boat).expect("body");
                average += Vec3::new(p.y, attitude(q).1, -velocity.linear.z) / 60.0;
            }
        }
        average
    };
    let slow = measure(0.5);
    let fast = measure(9.5);
    eprintln!("boat [height m, trim rad, speed m/s] slow {slow:?}, fast {fast:?}");
    assert!(slow.z < 1.0 && fast.z > 6.0);
    assert!(fast.x - slow.x > 0.04, "rise {slow:?} -> {fast:?}");
    assert!((fast.y - slow.y).abs() > 0.003, "trim {slow:?} -> {fast:?}");
    assert!(fast.y.abs() < 0.35, "stable trim");
}

#[test]
fn seaplane_lands_without_a_bounce_above() {
    let (mut app, plane) = trial(Craft::Seaplane);
    let mut contact = None;
    let mut peak = 0.0_f32;
    for _ in 0..480 {
        app.update();
        let Some(state) = app.world().get::<AeroShellState>(plane) else {
            continue;
        };
        if let Some(report) = state.report()
            && report.submerged_share > 0.0
        {
            contact.get_or_insert_with(|| pose(&app, plane).0.y);
        }
        if let Some(height) = contact {
            peak = peak.max(pose(&app, plane).0.y - height);
        }
    }
    let (position, rotation) = pose(&app, plane);
    eprintln!("seaplane contact {contact:?}, peak above contact {peak} m, rest {position:?}");
    assert!(contact.is_some() && peak < 0.15, "maximum rebound is 15 cm");
    assert!((0.15..0.65).contains(&position.y), "afloat on pontoons");
    assert!(attitude(rotation).1.abs() < 0.20);
    assert!(
        app.world()
            .get::<Velocity>(plane)
            .expect("velocity")
            .linear
            .y
            .abs()
            < 0.10
    );
}

#[test]
fn a_submerged_rudder_turns_the_body_both_ways() {
    let heading = |angle: f32| {
        let (mut app, sub) = trial(Craft::Submersible);
        app.world_mut()
            .get_mut::<AeroShellBody>(sub)
            .expect("shell")
            .parts[0]
            .angle = angle;
        for _ in 0..120 {
            app.update();
        }
        let (p, q) = pose(&app, sub);
        assert!(p.y < -1.0);
        attitude(q).0
    };
    let (left, right) = (heading(-0.18), heading(0.18));
    eprintln!("fin headings {left}, {right} rad");
    assert!(left * right < 0.0 && (left - right).abs() > 0.05);
}

#[test]
fn water_strip_publishes_three_wet_shells_to_the_agent() {
    use regia_agent::{LocalReply, call_local};
    use serde_json::json;

    let mut app = App::new();
    app.add_plugins((MinimalPlugins, WaterStripPlugin))
        .insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
    for _ in 0..120 {
        app.update();
    }
    let world = app.world_mut();
    let craft: Vec<_> = world
        .query_filtered::<Entity, With<Cruise>>()
        .iter(world)
        .collect();
    assert_eq!(craft.len(), 3);
    let mut shapes = Vec::new();
    for id in craft {
        let LocalReply::Done(result) = call_local(
            world,
            "physics.aero_shell",
            json!({"entity": id.to_bits(), "limit": 1}),
            None,
        ) else {
            panic!("expected immediate shell inspection");
        };
        let row = result.expect("live shell");
        assert_eq!(row["owner"], "shell", "{row}");
        assert!(row["problem"].is_null() && row["last_error"].is_null(), "{row}");
        assert!(row["submerged_share"].as_f64().is_some_and(|x| x > 0.0), "{row}");
        assert!(
            row["hydrostatic_force"][1].as_f64().is_some_and(|f| f > 0.0),
            "{row}"
        );
        shapes.push(row["shape"].as_str().expect("named shape").to_owned());
    }
    shapes.sort();
    assert_eq!(shapes, ["Fin steering", "Planing boat", "Twin float seaplane"]);
}
