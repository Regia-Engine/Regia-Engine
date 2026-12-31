// SPDX-License-Identifier: MPL-2.0
//! Recorder tests: zero cost while idle, bitwise seek against a live run, segments on restart,
//! the byte cap, the pushed channels and the alignment helpers.

use std::collections::BTreeMap;
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_scene::Transform;

use super::*;
use crate::components::{Collider, ColliderShape, Joint, JointKind, RigidBody, Velocity};
use crate::plugin::PhysicsPlugin;
use crate::world::PhysicsWorld;

fn app(record_plugin: bool) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    if record_plugin {
        app.add_plugins(PhysicsRecorderPlugin);
    }
    app
}

fn ground(app: &mut App) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(10.0, 0.5, 10.0),
                },
                ..Collider::default()
            },
        ))
        .id()
}

fn ball(app: &mut App, at: Vec3, velocity: Vec3, radius: f32) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius },
                ..Collider::default()
            },
            Velocity {
                linear: velocity,
                angular: Vec3::ZERO,
            },
        ))
        .id()
}

/// A small pile: three balls dropped on the ground, one thrown sideways into them.
fn scene(app: &mut App) -> Vec<Entity> {
    ground(app);
    let mut out = Vec::new();
    for i in 0..3 {
        out.push(ball(
            app,
            Vec3::new(0.3 * i as f32, 1.0 + i as f32, 0.0),
            Vec3::ZERO,
            0.4,
        ));
    }
    out.push(ball(
        app,
        Vec3::new(-4.0, 0.5, 0.0),
        Vec3::new(6.0, 0.0, 0.0),
        0.3,
    ));
    out
}

fn step_count(app: &App) -> u64 {
    app.world().resource::<PhysicsWorld>().step_count
}

fn recorder(app: &App) -> &PhysicsRecorder {
    app.world().resource::<PhysicsRecorder>()
}

fn recorder_mut(app: &mut App) -> Mut<'_, PhysicsRecorder> {
    app.world_mut().resource_mut::<PhysicsRecorder>()
}

/// Runs updates until the world has stepped `steps` more times.
fn run_steps(app: &mut App, steps: u64) {
    let target = step_count(app) + steps;
    let mut guard = 0;
    while step_count(app) < target {
        app.update();
        guard += 1;
        assert!(guard < steps * 4 + 16, "the world stopped stepping");
    }
}

#[test]
fn idle_recorder_pushes_allocate_nothing() {
    let mut rec = PhysicsRecorder::default();
    let entity = Entity::from_raw_u32(7).unwrap_or(Entity::PLACEHOLDER);
    let before = crate::alloc_count::allocations();
    for _ in 0..100 {
        rec.record_query_with(|| QueryRecord {
            kind: RecordedQueryKind::Ray,
            tag: "never".to_owned(),
            origin: Vec3::ZERO,
            direction: Vec3::X,
            max_distance: 1.0,
            filter_mask: u32::MAX,
            hits: vec![],
        });
        rec.draw_line("never", Vec3::ZERO, Vec3::X, [1.0; 4], Some(entity));
        rec.draw_text("never", Vec3::ZERO, "label", [1.0; 4], None);
        rec.record_character_with(|| CharacterRecord {
            entity,
            desired: Vec3::X,
            applied: Vec3::X,
            grounded: true,
            translation: Vec3::ZERO,
        });
    }
    assert_eq!(
        crate::alloc_count::allocations() - before,
        0,
        "idle pushes allocate"
    );
    // Recording with the pushed channels off costs nothing either.
    rec.start(RecordChannels::NONE, "test");
    let before = crate::alloc_count::allocations();
    for _ in 0..100 {
        rec.draw_sphere("off", Vec3::ZERO, 1.0, [1.0; 4], None);
        rec.record_query_with(|| QueryRecord {
            kind: RecordedQueryKind::Overlap,
            tag: "off".to_owned(),
            origin: Vec3::ZERO,
            direction: Vec3::ZERO,
            max_distance: 0.0,
            filter_mask: 1,
            hits: vec![],
        });
    }
    assert_eq!(
        crate::alloc_count::allocations() - before,
        0,
        "channel-off pushes allocate"
    );
    assert_eq!(rec.stats().dropped, 0);
}

#[test]
fn idle_recorder_never_captures() {
    let mut rec_app = app(true);
    scene(&mut rec_app);
    let mut plain = app(false);
    scene(&mut plain);
    run_steps(&mut rec_app, 30);
    run_steps(&mut plain, 30);
    let rec = recorder(&rec_app);
    assert_eq!(rec.state(), RecorderState::Idle);
    assert_eq!(rec.stats().captures, 0, "the capture system ran while idle");
    assert!(rec.capture().is_none());
    assert_eq!(
        rec_app.world().resource::<PhysicsWorld>().state_digest(),
        plain.world().resource::<PhysicsWorld>().state_digest(),
        "an idle recorder does not change the physics world"
    );
    // Stopping a recording also stops the capture system from running.
    recorder_mut(&mut rec_app).start(RecordChannels::default(), "stop-check");
    run_steps(&mut rec_app, 3);
    assert!(recorder_mut(&mut rec_app).stop());
    let captures_at_stop = recorder(&rec_app).stats().captures;
    assert!(captures_at_stop >= 3);
    run_steps(&mut rec_app, 15);
    assert_eq!(
        recorder(&rec_app).state(),
        RecorderState::Stopped(StopReason::User)
    );
    assert_eq!(
        recorder(&rec_app).stats().captures,
        captures_at_stop,
        "the capture system ran after stop"
    );
}

#[test]
fn seek_matches_live_run_bitwise() {
    // The recorded run.
    let mut rec_app = app(true);
    let rec_bodies = scene(&mut rec_app);
    recorder_mut(&mut rec_app).start(RecordChannels::ALL, "rec");
    run_steps(&mut rec_app, 600);
    // The live run, no recorder: poses read from the world after every step.
    let mut live_app = app(false);
    let live_bodies = scene(&mut live_app);
    let mut live: BTreeMap<u64, Vec<(Vec3, Quat)>> = BTreeMap::new();
    let mut guard = 0;
    while step_count(&live_app) < step_count(&rec_app) {
        live_app.update();
        guard += 1;
        assert!(guard < 2_500, "live run stalled");
        let world = live_app.world().resource::<PhysicsWorld>();
        let poses = live_bodies
            .iter()
            .map(|&e| {
                let handle = world.body_handle_of(e).expect("live body");
                crate::convert::from_rapier_pose(world.bodies[handle].position())
            })
            .collect();
        live.insert(world.step_count, poses);
    }
    let capture = recorder(&rec_app).capture().expect("capture");
    assert_eq!(capture.segments.len(), 1, "one segment");
    assert!(capture.frames.len() >= 600, "{} frames", capture.frames.len());
    let mut compared = 0;
    for (&step, poses) in &live {
        for (i, &(t, r)) in poses.iter().enumerate() {
            let recorded = capture
                .body_at(None, step, rec_bodies[i])
                .unwrap_or_else(|| panic!("body {i} at step {step}"));
            assert_eq!(
                recorded.translation.to_array().map(f32::to_bits),
                t.to_array().map(f32::to_bits)
            );
            assert_eq!(
                recorded.rotation.to_array().map(f32::to_bits),
                r.to_array().map(f32::to_bits)
            );
            compared += 1;
        }
    }
    assert!(compared >= 600 * 4, "{compared} poses compared");
    // Recording does not perturb the simulation.
    assert_eq!(
        rec_app.world().resource::<PhysicsWorld>().state_digest(),
        live_app.world().resource::<PhysicsWorld>().state_digest()
    );
    // A seek to step 300 finds the frame with every channel's step stamp.
    let frame = capture.frame_at(None, 300).expect("step 300");
    assert_eq!(frame.step, 300);
    assert!(frame.dt > 0.0);
}

#[test]
fn tunneling_shows_as_a_crossing_without_contacts() {
    // A fast small ball without the CCD flag toward a thin kinematic wall: fast bodies always
    // sweep fixed geometry, but not kinematic bodies, so this pair jumps the wall in one step.
    let mut app = app(true);
    let wall = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            RigidBody::kinematic(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.02, 2.0, 2.0),
                },
                ..Collider::default()
            },
        ))
        .id();
    let bullet = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(-10.0, 2.0, 0.0)),
            RigidBody {
                gravity_scale: 0.0,
                ccd: false,
                ..RigidBody::dynamic()
            },
            Collider {
                shape: ColliderShape::Sphere { radius: 0.02 },
                ..Collider::default()
            },
            Velocity {
                linear: Vec3::new(400.0, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();
    recorder_mut(&mut app).start(RecordChannels::ALL, "tunnel");
    run_steps(&mut app, 12);
    let capture = recorder(&app).capture().expect("capture");
    // Find the step pair where the bullet goes from one side of the wall to the other.
    let crossing = capture.frames.windows(2).find(|w| {
        let a = w[0].body(bullet).map(|b| b.translation.x);
        let b = w[1].body(bullet).map(|b| b.translation.x);
        matches!((a, b), (Some(a), Some(b)) if a < 0.0 && b > 0.0)
    });
    let pair = crossing.expect("the bullet crossed the wall between two recorded steps");
    let track: Vec<_> = capture
        .frames
        .iter()
        .map(|f| (f.step, f.body(bullet).map(|b| b.translation.x)))
        .collect();
    for frame in pair {
        let touching: Vec<_> = frame.contacts_of(wall).filter(|c| c.distance <= 0.0).collect();
        assert!(
            touching.is_empty(),
            "no touching contact with the wall at step {}: {touching:?}; bullet track {track:?}",
            frame.step
        );
    }
    assert!(
        capture.shape_at(None, pair[1].step, wall).is_some(),
        "the wall is in the shape table"
    );
}

#[test]
fn queries_channel_on_and_off() {
    let mut app = app(true);
    let target = ball(&mut app, Vec3::new(0.0, 1.0, 0.0), Vec3::ZERO, 0.5);
    let push = |app: &mut App, tag: &str| {
        let tag = tag.to_owned();
        recorder_mut(app).record_query_with(|| QueryRecord {
            kind: RecordedQueryKind::Ray,
            tag,
            origin: Vec3::new(0.0, 5.0, 0.0),
            direction: Vec3::NEG_Y,
            max_distance: 10.0,
            filter_mask: u32::MAX,
            hits: vec![QueryHit {
                entity: Some(target),
                point: Vec3::new(0.0, 1.5, 0.0),
                normal: Vec3::Y,
                distance: 3.5,
            }],
        });
    };
    // Off by default.
    recorder_mut(&mut app).start(RecordChannels::default(), "off");
    run_steps(&mut app, 2);
    push(&mut app, "ai.sight");
    let off = recorder(&app).capture().expect("capture");
    assert!(
        off.frames.iter().all(|f| f.queries.is_empty()),
        "queries recorded while off"
    );
    // On: the query lands on the last captured step.
    let mut channels = RecordChannels::default();
    assert!(channels.enable("queries"));
    recorder_mut(&mut app).start(channels, "on");
    push(&mut app, "early"); // before the first frame: the first frame takes it
    run_steps(&mut app, 2);
    push(&mut app, "ai.sight");
    push(&mut app, "weapons.trace");
    let on = recorder(&app).capture().expect("capture");
    let first = &on.frames[0];
    assert_eq!(first.queries.len(), 1);
    assert_eq!(first.queries[0].tag, "early");
    let last = on.frames.last().expect("frame");
    let filter = QueryFilterSpec {
        tag_prefix: Some("ai.".to_owned()),
        hit_entity: Some(target),
        ..QueryFilterSpec::default()
    };
    let hits: Vec<_> = last.queries_matching(&filter).collect();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].hits[0].distance, 3.5);
    let none = QueryFilterSpec {
        hit: Some(false),
        ..QueryFilterSpec::default()
    };
    assert_eq!(last.queries_matching(&none).count(), 0);
}

#[test]
fn restart_opens_a_second_segment() {
    let mut app = app(true);
    scene(&mut app);
    recorder_mut(&mut app).start(RecordChannels::default(), "restart");
    run_steps(&mut app, 20);
    // Play restarts: every entity goes, a fresh world replaces the old one, the scene respawns.
    let all: Vec<Entity> = app
        .world_mut()
        .query_filtered::<Entity, With<RigidBody>>()
        .iter(app.world())
        .collect();
    for e in all {
        app.world_mut().despawn(e);
    }
    app.update();
    app.world_mut().insert_resource(PhysicsWorld::default());
    let second = scene(&mut app);
    run_steps(&mut app, 10);
    let rec = recorder(&app);
    assert_eq!(rec.state(), RecorderState::Recording, "the recorder kept going");
    let capture = rec.capture().expect("capture");
    assert_eq!(capture.segments.len(), 2, "{:?}", capture.segments);
    let seg = capture.segments[1];
    assert!(
        seg.first_step <= 2,
        "the new world counts from its start: {seg:?}"
    );
    assert!(capture.body_at(Some(1), seg.last_step, second[0]).is_some());
    assert!(
        capture.frame_at(Some(0), 20).is_some(),
        "the first segment is kept"
    );
    // The new world's colliders are written to the shape table again.
    let shapes: usize = capture.frames[seg.first_frame..]
        .iter()
        .map(|f| f.shapes.len())
        .sum();
    assert!(shapes >= 5, "{shapes} shape records in the second segment");
}

#[test]
fn user_draws_filter_by_tag() {
    let mut app = app(true);
    let b = ball(&mut app, Vec3::new(0.0, 1.0, 0.0), Vec3::ZERO, 0.5);
    recorder_mut(&mut app).start(RecordChannels::default(), "draws");
    run_steps(&mut app, 1);
    {
        let mut rec = recorder_mut(&mut app);
        rec.draw_sphere("ai.sight", Vec3::ZERO, 2.0, [0.0, 1.0, 0.0, 1.0], Some(b));
        rec.draw_arrow("ai.path", Vec3::ZERO, Vec3::X, [1.0; 4], Some(b));
        rec.draw_box("trigger", Vec3::ZERO, Vec3::ONE, Quat::IDENTITY, [1.0; 4], None);
        rec.draw_text("ai.state", Vec3::Y, "chase", [1.0; 4], Some(b));
    }
    let capture = recorder(&app).capture().expect("capture");
    let frame = capture.frames.last().expect("frame");
    let ai: Vec<_> = frame.user_draws("ai.").collect();
    assert_eq!(ai.len(), 3);
    assert!(ai.iter().all(|d| d.entity == Some(b)));
    assert_eq!(frame.user_draws("").count(), 4);
    assert_eq!(
        frame.user_draws("trigger").next().map(|d| d.shape.kind()),
        Some("box")
    );
    let text = frame.user_draws("ai.state").next().expect("label");
    assert_eq!(
        text.shape,
        UserShape::Text {
            at: Vec3::Y,
            text: "chase".to_owned()
        }
    );
}

#[test]
fn cap_reached_stops_and_keeps_steps() {
    let mut app = app(true);
    scene(&mut app);
    recorder_mut(&mut app).set_cap_bytes(16 * 1024);
    recorder_mut(&mut app).start(RecordChannels::ALL, "cap");
    run_steps(&mut app, 200);
    let rec = recorder(&app);
    assert_eq!(rec.state(), RecorderState::Stopped(StopReason::CapReached));
    let capture = rec.capture().expect("capture");
    assert!(!capture.frames.is_empty(), "steps before the cap are kept");
    assert!(
        capture.bytes <= capture.cap_bytes,
        "{} > {}",
        capture.bytes,
        capture.cap_bytes
    );
    let frames = capture.frames.len();
    let last = capture.segments[0].last_step;
    assert!(capture.frame_at(None, last).is_some());
    run_steps(&mut app, 10);
    assert_eq!(
        recorder(&app).capture().map(|c| c.frames.len()),
        Some(frames),
        "stopped means stopped"
    );
    assert_eq!(rec_status_state(&app), "stopped");
}

fn rec_status_state(app: &App) -> &'static str {
    recorder(app).status().state.as_str()
}

#[test]
fn joints_channel_records_kind_anchors_and_breaks() {
    let mut app = app(true);
    ground(&mut app);
    let anchor = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 4.0, 0.0)),
            RigidBody::static_body(),
            Collider::default(),
        ))
        .id();
    let bob = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(1.0, 4.0, 0.0)),
            RigidBody::dynamic(),
            Collider::default(),
            Joint {
                kind: JointKind::Spherical { cone_limit: None },
                connected: anchor,
                anchor: Vec3::new(-1.0, 0.0, 0.0),
                connected_anchor: Vec3::ZERO,
                break_force: 0.0,
            },
        ))
        .id();
    let fragile = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 3.0, 0.0)),
            RigidBody::dynamic(),
            Collider::default(),
            Joint {
                kind: JointKind::Fixed,
                connected: anchor,
                anchor: Vec3::new(0.0, 1.0, 0.0),
                connected_anchor: Vec3::ZERO,
                break_force: 0.1,
            },
        ))
        .id();
    let mut channels = RecordChannels::default();
    channels.enable("joints");
    recorder_mut(&mut app).start(channels, "joints");
    run_steps(&mut app, 30);
    let capture = recorder(&app).capture().expect("capture");
    let last = capture.frames.last().expect("frame");
    let joint = last.joint(bob).expect("joint record");
    assert_eq!(joint.kind, RecordedJointKind::Spherical);
    assert_eq!(joint.body1, Some(bob));
    assert_eq!(joint.body2, Some(anchor));
    assert!(!joint.broken);
    assert!(joint.error < 0.05, "anchor gap {}", joint.error);
    assert!(joint.linear_impulse.length() > 0.0, "the joint holds the bob up");
    let snapped = last.joint(fragile).expect("broken joint record");
    assert_eq!(snapped.kind, RecordedJointKind::Fixed);
    assert!(snapped.broken, "fragile joint broke under gravity");
}

#[test]
fn shapes_written_once_until_they_change() {
    let mut app = app(true);
    let b = ball(&mut app, Vec3::new(0.0, 3.0, 0.0), Vec3::ZERO, 0.5);
    recorder_mut(&mut app).start(RecordChannels::default(), "shapes");
    run_steps(&mut app, 5);
    let count = |app: &App| {
        recorder(app).capture().map_or(0, |c| {
            c.frames
                .iter()
                .flat_map(|f| &f.shapes)
                .filter(|s| s.collider == b)
                .count()
        })
    };
    assert_eq!(count(&app), 1, "the shape is written once");
    app.world_mut().entity_mut(b).insert(Collider {
        shape: ColliderShape::Sphere { radius: 1.5 },
        ..Collider::default()
    });
    run_steps(&mut app, 3);
    assert_eq!(count(&app), 2, "a changed shape is written again");
    let capture = recorder(&app).capture().expect("capture");
    let last = capture.segments[0].last_step;
    let shape = capture.shape_at(None, last, b).expect("shape");
    assert_eq!(shape.shape, "Ball");
    assert!(
        (shape.half_extents.x - 1.5).abs() < 1e-5,
        "{:?}",
        shape.half_extents
    );
}

#[test]
fn channels_parse_and_name() {
    let mut c = RecordChannels::NONE;
    for name in CHANNEL_NAMES {
        assert!(c.enable(name), "{name}");
    }
    assert_eq!(c, RecordChannels::ALL);
    assert!(!c.enable("wheels"));
    assert_eq!(
        RecordChannels::default().names(),
        vec!["bodies", "shapes", "contacts", "user"]
    );
}

#[test]
fn alignment_by_step_and_wall_clock() {
    let frame = |step: u64, wall: f64| StepFrame {
        step,
        wall_secs: wall,
        ..StepFrame::default()
    };
    let mut server = Capture::new(1, "server", RecordChannels::default(), DEFAULT_CAP_BYTES);
    let mut client = Capture::new(2, "client", RecordChannels::default(), DEFAULT_CAP_BYTES);
    for s in 1..=10 {
        assert!(server.push_frame(frame(s, 100.0 + s as f64 * 0.1)));
    }
    for s in 4..=12 {
        assert!(client.push_frame(frame(s, 100.05 + s as f64 * 0.1)));
    }
    let by_step = align_by_step(&[&server, &client], None, 5);
    assert_eq!(
        by_step.iter().map(|f| f.map(|f| f.step)).collect::<Vec<_>>(),
        vec![Some(5), Some(5)]
    );
    let early = align_by_step(&[&server, &client], None, 2);
    assert_eq!(early[1], None, "the client has no step 2");
    let by_wall = align_by_wall_clock(&[&server, &client], 100.52);
    assert_eq!(
        by_wall.iter().map(|f| f.map(|f| f.step)).collect::<Vec<_>>(),
        vec![Some(5), Some(4)]
    );
    assert_eq!(align_by_wall_clock(&[&client], 100.0)[0], None);
}

#[test]
fn bodies_are_sorted_by_entity_regardless_of_insertion_order() {
    let mut app = app(true);
    ground(&mut app);
    // Pre-allocate two entities and attach RigidBody+Collider to the higher-id one first so
    // rapier's arena slot order is the opposite of `Entity::to_bits()` order.
    let e1 = app.world_mut().spawn_empty().id();
    let e2 = app.world_mut().spawn_empty().id();
    let (lo, hi) = if e1.to_bits() < e2.to_bits() {
        (e1, e2)
    } else {
        (e2, e1)
    };
    app.world_mut().entity_mut(hi).insert((
        Transform::from_translation(Vec3::new(-1.0, 2.0, 0.0)),
        RigidBody::dynamic(),
        Collider {
            shape: ColliderShape::Sphere { radius: 0.4 },
            ..Collider::default()
        },
        Velocity::default(),
    ));
    run_steps(&mut app, 2);
    app.world_mut().entity_mut(lo).insert((
        Transform::from_translation(Vec3::new(1.0, 2.0, 0.0)),
        RigidBody::dynamic(),
        Collider {
            shape: ColliderShape::Sphere { radius: 0.4 },
            ..Collider::default()
        },
        Velocity::default(),
    ));
    run_steps(&mut app, 2);

    recorder_mut(&mut app).start(RecordChannels::ALL, "sorted");
    run_steps(&mut app, 2);
    let capture = recorder(&app).capture().expect("capture");
    let frame = &capture.frames[0];
    assert!(frame.bodies.len() >= 3);
    assert!(
        frame
            .bodies
            .windows(2)
            .all(|w| w[0].entity.to_bits() < w[1].entity.to_bits()),
        "bodies not sorted by entity: {:?}",
        frame
            .bodies
            .iter()
            .map(|b| b.entity.to_bits())
            .collect::<Vec<_>>()
    );
    assert!(
        frame
            .shapes
            .windows(2)
            .all(|w| w[0].collider.to_bits() < w[1].collider.to_bits()),
        "shapes not sorted by collider"
    );
    assert!(
        frame
            .broadphase
            .windows(2)
            .all(|w| w[0].collider.map(Entity::to_bits) <= w[1].collider.map(Entity::to_bits)),
        "broadphase not sorted by collider"
    );
}

#[test]
fn pushed_records_respect_cap_bytes_before_and_after_first_step() {
    // After a captured step: an oversized push stops the recorder without exceeding cap_bytes.
    let mut app = app(true);
    ball(&mut app, Vec3::new(0.0, 2.0, 0.0), Vec3::ZERO, 0.4);
    recorder_mut(&mut app).set_cap_bytes(MIN_CAP_BYTES);
    recorder_mut(&mut app).start(RecordChannels::default(), "push-cap-after");
    run_steps(&mut app, 1);
    let payload = "x".repeat(MIN_CAP_BYTES as usize * 2);
    recorder_mut(&mut app).draw_text("big", Vec3::ZERO, &payload, [1.0; 4], None);
    let rec = recorder(&app);
    assert_eq!(rec.state(), RecorderState::Stopped(StopReason::CapReached));
    let capture = rec.capture().expect("capture");
    assert!(
        capture.bytes <= capture.cap_bytes,
        "pushed record crossed cap: {} > {}",
        capture.bytes,
        capture.cap_bytes
    );
    assert!(
        capture.frames.last().expect("frame").user.is_empty(),
        "oversized pushed record was stored"
    );
    assert!(rec.stats().dropped >= 1);

    // Before the first step: pending records are also bounded by cap_bytes.
    let mut rec = PhysicsRecorder::default();
    rec.set_cap_bytes(MIN_CAP_BYTES);
    rec.start(RecordChannels::default(), "push-cap-pending");
    rec.draw_text("big", Vec3::ZERO, &payload, [1.0; 4], None);
    assert_eq!(rec.state(), RecorderState::Stopped(StopReason::CapReached));
    assert!(rec.stats().dropped >= 1);
}

#[test]
fn malformed_segment_bounds_return_none_without_panicking() {
    let mut capture = Capture::new(1, "bad", RecordChannels::default(), DEFAULT_CAP_BYTES);
    capture.segments.push(SegmentInfo {
        index: 0,
        first_frame: 5,
        frames: 10,
        first_step: 1,
        last_step: 10,
    });
    assert!(capture.frame_at(Some(0), 1).is_none());
    assert!(capture.shape_at(Some(0), 1, Entity::PLACEHOLDER).is_none());
}

#[test]
fn align_by_step_lines_up_two_captures() {
    let frame = |step: u64| StepFrame {
        step,
        dt: 0.02,
        ..StepFrame::default()
    };
    let mut left = Capture::new(1, "left", RecordChannels::default(), DEFAULT_CAP_BYTES);
    let mut right = Capture::new(2, "right", RecordChannels::default(), DEFAULT_CAP_BYTES);
    for step in 1..=3 {
        assert!(left.push_frame(frame(step)));
    }
    for step in 2..=4 {
        assert!(right.push_frame(frame(step)));
    }
    let lined = align_by_step(&[&left, &right], None, 2);
    assert_eq!(lined[0].map(|frame| frame.step), Some(2));
    assert_eq!(lined[1].map(|frame| frame.step), Some(2));
    assert!(align_by_step(&[&right], None, 1)[0].is_none());
}

fn body_frame(step: u64, translation: Vec3) -> StepFrame {
    let entity = Entity::from_raw_u32(7).unwrap_or(Entity::PLACEHOLDER);
    StepFrame {
        step,
        dt: 0.02,
        wall_secs: 0.0,
        bodies: vec![BodyRecord {
            entity,
            kind: RecordedBodyKind::Dynamic,
            translation,
            rotation: Quat::IDENTITY,
            linvel: Vec3::ZERO,
            angvel: Vec3::ZERO,
            sleeping: false,
            mass: 1.0,
        }],
        ..StepFrame::default()
    }
}

#[test]
fn physrec_round_trip_keeps_two_segments_and_poses() {
    let pose = Vec3::new(1.25, -0.5, 3.0);
    let later = Vec3::new(9.0, 0.25, -1.0);
    let mut capture = Capture::new(3, "editor", RecordChannels::default(), 4096);
    assert!(capture.push_frame(body_frame(1, pose)));
    assert!(capture.push_frame(body_frame(2, pose)));
    assert!(capture.push_frame(body_frame(1, later)));
    assert_eq!(capture.segments.len(), 2);
    let bytes = write_physrec(&capture).expect("encode");
    let read = read_physrec(&bytes).expect("decode");
    assert_eq!(read.segments.len(), 2);
    assert_eq!(read.frames.len(), 3);
    assert_eq!(read.frames[0].bodies[0].translation.x.to_bits(), pose.x.to_bits());
    assert_eq!(read.frames[0].bodies[0].translation.y.to_bits(), pose.y.to_bits());
    assert_eq!(read.frames[0].bodies[0].translation.z.to_bits(), pose.z.to_bits());
    assert_eq!(
        read.frames[2].bodies[0].translation.x.to_bits(),
        later.x.to_bits()
    );
    assert_eq!(read.segments[1].first_step, 1);
    let again = write_physrec(&read).expect("re-encode");
    assert_eq!(again, bytes);
}

#[test]
fn physrec_refuses_truncated_and_bad_magic() {
    assert_eq!(read_physrec(&[]).expect_err("empty").code(), "physrec_truncated");
    assert_eq!(
        read_physrec(b"RG").expect_err("short").code(),
        "physrec_truncated"
    );
    assert_eq!(
        read_physrec(b"XXXX").expect_err("magic").code(),
        "physrec_bad_magic"
    );
    let mut future = canonical_physrec_bytes();
    future[4] = 2;
    assert_eq!(
        read_physrec(&future).expect_err("version").code(),
        "physrec_bad_version"
    );
    let good = canonical_physrec_bytes();
    let cut = &good[..good.len() / 2];
    let err = read_physrec(cut).expect_err("cut");
    assert!(
        err.code() == "physrec_truncated" || err.code() == "physrec_corrupt",
        "{}",
        err.code()
    );
}

#[test]
fn cap_stopped_capture_still_opens() {
    let mut capture = Capture::new(4, "cap", RecordChannels::default(), 1024);
    let mut step = 1u64;
    while capture.push_frame(body_frame(step, Vec3::new(step as f32, 0.0, 0.0))) {
        step += 1;
        assert!(step < 10_000, "the cap never stopped the capture");
    }
    assert!(!capture.frames.is_empty());
    let bytes = write_physrec(&capture).expect("encode");
    let read = read_physrec(&bytes).expect("decode");
    assert_eq!(read.frames.len(), capture.frames.len());
    assert_eq!(read.frames[0].bodies[0].translation.x.to_bits(), 1.0f32.to_bits());
}

#[test]
fn idle_recorder_with_two_thousand_bodies_allocates_nothing() {
    let mut app = app(true);
    for i in 0..2000 {
        let x = (i % 40) as f32 * 0.6;
        let z = (i / 40) as f32 * 0.6;
        ball(&mut app, Vec3::new(x, 2.0, z), Vec3::ZERO, 0.2);
    }
    run_steps(&mut app, 1);
    assert_eq!(
        recorder(&app).stats().captures,
        0,
        "an idle recorder stores no steps"
    );
    let before = crate::alloc_count::allocations();
    {
        let inbox = app.world().resource::<CaptureInbox>();
        assert!(!inbox.queries_armed());
        assert!(!inbox.characters_armed());
        assert!(!inbox.user_armed());
    }
    let mut idle = PhysicsRecorder::default();
    let entity = Entity::from_raw_u32(7).unwrap_or(Entity::PLACEHOLDER);
    for _ in 0..100 {
        idle.record_query_with(|| QueryRecord {
            kind: RecordedQueryKind::Ray,
            tag: "idle".to_owned(),
            origin: Vec3::ZERO,
            direction: Vec3::X,
            max_distance: 1.0,
            filter_mask: u32::MAX,
            hits: Vec::new(),
        });
        idle.record_character_with(|| CharacterRecord {
            entity,
            desired: Vec3::X,
            applied: Vec3::X,
            grounded: false,
            translation: Vec3::ZERO,
        });
    }
    assert_eq!(
        crate::alloc_count::allocations() - before,
        0,
        "idle pushes and inbox checks allocate"
    );
}

fn cast_scene_query(query: crate::PhysicsQuery) {
    let _ = query.raycast(
        Vec3::new(0.0, 3.0, 0.0),
        Vec3::new(0.0, -1.0, 0.0),
        10.0,
        crate::QueryFilter::new(),
    );
}

#[test]
fn scene_queries_land_in_the_queries_channel() {
    use regia_app::FixedUpdate;

    let mut app = app(true);
    ground(&mut app);
    let channels = RecordChannels {
        queries: true,
        ..RecordChannels::default()
    };
    recorder_mut(&mut app).start(channels, "queries");
    let channels = recorder(&app).capture().expect("capture").channels;
    app.world()
        .resource::<CaptureInbox>()
        .sync_armed_flags(true, channels);
    app.add_systems(
        FixedUpdate,
        cast_scene_query.after(crate::PhysicsStep).before(sync_inbox),
    );
    run_steps(&mut app, 1);
    let capture = recorder(&app).capture().expect("capture");
    assert!(
        capture
            .frames
            .iter()
            .any(|frame| frame.queries.iter().any(|query| query.tag == "scene_query")),
        "the scene query is on a recorded step"
    );
}

fn batch_scene_queries(query: crate::PhysicsQuery) {
    // More rays than one chunk, so worker threads answer them. Each has its own length.
    let rays: Vec<crate::RayQuery> = (0..40)
        .map(|i| crate::RayQuery::new(Vec3::new(0.0, 3.0, 0.0), Vec3::NEG_Y, 10.0 + i as f32))
        .collect();
    let _ = query.raycast_batch(&rays, &crate::BatchOptions::new().layers(0b1));
}

/// A batch records one query per ray in input order, whatever thread answered it.
#[test]
fn batched_queries_are_recorded_in_input_order() {
    use regia_app::FixedUpdate;

    let mut app = app(true);
    ground(&mut app);
    let channels = RecordChannels {
        queries: true,
        ..RecordChannels::default()
    };
    recorder_mut(&mut app).start(channels, "queries");
    let channels = recorder(&app).capture().expect("capture").channels;
    app.world()
        .resource::<CaptureInbox>()
        .sync_armed_flags(true, channels);
    app.add_systems(
        FixedUpdate,
        batch_scene_queries.after(crate::PhysicsStep).before(sync_inbox),
    );
    run_steps(&mut app, 1);
    let capture = recorder(&app).capture().expect("capture");
    let recorded = capture
        .frames
        .iter()
        .find(|frame| !frame.queries.is_empty())
        .expect("a step with queries");
    let lengths: Vec<f32> = recorded.queries.iter().map(|query| query.max_distance).collect();
    let asked: Vec<f32> = (0..40).map(|i| 10.0 + i as f32).collect();
    assert_eq!(lengths, asked);
    assert!(
        recorded
            .queries
            .iter()
            .all(|query| query.filter_mask == 0b1 && query.kind == RecordedQueryKind::Ray),
        "every record carries the batch's kind and mask"
    );
}

#[test]
fn canonical_physrec_matches_the_corpus_fixture() {
    let frozen =
        include_bytes!("../../../../crates/regia_agent/tests/fixtures/format-corpus/physrec/v1.physrec");
    assert_eq!(
        canonical_physrec_bytes().as_slice(),
        frozen.as_slice(),
        "the fuzz fixture and the corpus file are the same bytes"
    );
}

#[test]
fn physrec_round_trip_keeps_query_hits_with_none_entity() {
    let mut capture = Capture::new(5, "queries", RecordChannels::ALL, DEFAULT_CAP_BYTES);
    let hits = (0..6)
        .map(|i| QueryHit {
            entity: None,
            point: Vec3::new(i as f32, 0.5, -1.0),
            normal: Vec3::Y,
            distance: i as f32 * 0.5,
        })
        .collect();
    let frame = StepFrame {
        step: 1,
        dt: 1.0 / 60.0,
        queries: vec![QueryRecord {
            kind: RecordedQueryKind::Ray,
            tag: "scene_query".to_owned(),
            origin: Vec3::ZERO,
            direction: Vec3::NEG_Y,
            max_distance: 10.0,
            filter_mask: u32::MAX,
            hits,
        }],
        ..StepFrame::default()
    };
    assert!(capture.push_frame(frame));
    let bytes = write_physrec(&capture).expect("encode");
    let decoded = read_physrec(&bytes).expect("decode hits with None entity");
    assert_eq!(decoded.frames.len(), 1);
    assert_eq!(decoded.frames[0].queries.len(), 1);
    assert_eq!(decoded.frames[0].queries[0].hits.len(), 6);
    assert_eq!(write_physrec(&decoded).expect("re-encode"), bytes);
}

#[test]
fn physrec_refuses_zero_frame_capture() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RGPR");
    bytes.extend_from_slice(&PHYSREC_VERSION.to_le_bytes());
    bytes.extend_from_slice(&1u64.to_le_bytes()); // id
    bytes.extend_from_slice(&0u32.to_le_bytes()); // empty source
    bytes.push(1); // bodies channel
    bytes.extend_from_slice(&4096u64.to_le_bytes()); // cap_bytes
    bytes.extend_from_slice(&0u32.to_le_bytes()); // frame_count = 0
    assert_eq!(
        read_physrec(&bytes).expect_err("zero frames").code(),
        "capture_empty"
    );
}

#[test]
fn pushed_record_crossing_cap_keeps_capture_within_cap_and_reopens() {
    let mut app = app(true);
    ball(&mut app, Vec3::new(0.0, 2.0, 0.0), Vec3::ZERO, 0.5);
    recorder_mut(&mut app).set_cap_bytes(MIN_CAP_BYTES);
    recorder_mut(&mut app).start(RecordChannels::default(), "push_cap");
    run_steps(&mut app, 1);
    // Push large text draws until the cap stops recording.
    let big = "x".repeat(512);
    for _ in 0..8 {
        recorder_mut(&mut app).draw_text("big", Vec3::ZERO, &big, [1.0; 4], None);
    }
    let rec = recorder(&app);
    assert_eq!(rec.state(), RecorderState::Stopped(StopReason::CapReached));
    assert!(rec.stats().dropped >= 1, "the overflowing record is dropped");
    let capture = rec.capture().expect("capture");
    assert!(
        capture.bytes <= capture.cap_bytes,
        "capture stayed within cap: {} <= {}",
        capture.bytes,
        capture.cap_bytes
    );
    let bytes = write_physrec(capture).expect("encode");
    let decoded = read_physrec(&bytes).expect("cap-stopped capture reopens");
    assert_eq!(decoded.frames.len(), capture.frames.len());
}

#[test]
fn read_physrec_file_refuses_oversized_file_without_reading_it() {
    let dir = regia_test_utils::unique_temp_dir("physrec_oversize");
    let path = dir.join("huge.physrec");
    let file = std::fs::File::create(&path).expect("create sparse file");
    file.set_len(MAX_PHYSREC_FILE_BYTES + 1).expect("set_len");
    drop(file);
    let err = read_physrec_file(&path).expect_err("oversized file refused");
    assert_eq!(err.code(), "physrec_corrupt");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn disarmed_inbox_and_scene_query_allocate_nothing() {
    let mut app = app(true);
    ground(&mut app);
    run_steps(&mut app, 1);
    let entity = Entity::from_raw_u32(7).unwrap_or(Entity::PLACEHOLDER);
    let inbox = app.world().resource::<CaptureInbox>();
    assert!(!inbox.queries_armed());
    assert!(!inbox.characters_armed());
    assert!(!inbox.user_armed());
    let before = crate::alloc_count::allocations();
    for _ in 0..100 {
        inbox.push_character(CharacterRecord {
            entity,
            desired: Vec3::X,
            applied: Vec3::X,
            grounded: true,
            translation: Vec3::ZERO,
        });
    }
    assert_eq!(
        crate::alloc_count::allocations() - before,
        0,
        "disarmed inbox push_character allocates"
    );
    // Running PhysicsQuery::raycast with a disarmed CaptureInbox allocates nothing for recording.
    use regia_ecs::ecs::system::{IntoSystem, System};
    let mut sys = IntoSystem::into_system(cast_scene_query);
    sys.initialize(app.world_mut());
    // Warm up system state once.
    let _ = sys.run((), app.world_mut());
    let before = crate::alloc_count::allocations();
    for _ in 0..50 {
        let _ = sys.run((), app.world_mut());
    }
    assert_eq!(
        crate::alloc_count::allocations() - before,
        0,
        "disarmed PhysicsQuery::raycast allocates"
    );
}

/// The contacts channel holds the solver's contacts: a ball resting on the ground shows one
/// between the two, at the ground's surface, carrying the ball's weight.
#[test]
fn a_resting_ball_records_its_contact() {
    let mut app = app(true);
    let floor = ground(&mut app);
    let body = ball(&mut app, Vec3::new(0.0, 0.5, 0.0), Vec3::ZERO, 0.5);
    run_steps(&mut app, 60);
    recorder_mut(&mut app).start(RecordChannels::default(), "contacts");
    run_steps(&mut app, 2);
    let last = step_count(&app);
    let capture = recorder(&app).capture().expect("capture");
    let frame = capture.frame_at(None, last).expect("a recorded frame");
    assert_eq!(frame.contacts.len(), 1, "{:?}", frame.contacts);
    let contact = &frame.contacts[0];
    let pair = [contact.collider1, contact.collider2];
    assert!(
        pair.contains(&Some(floor)) && pair.contains(&Some(body)),
        "{pair:?}"
    );
    let bodies = [contact.body1, contact.body2];
    assert!(
        bodies.contains(&Some(floor)) && bodies.contains(&Some(body)),
        "{bodies:?}"
    );
    assert!(contact.point.length() < 0.05, "{:?}", contact.point);
    assert!(contact.normal.y.abs() > 0.99, "{:?}", contact.normal);
    assert!(contact.impulse > 0.0, "{}", contact.impulse);
}
