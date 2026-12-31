// SPDX-License-Identifier: MPL-2.0
use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_physics::PhysicsPlugin;

use super::super::{ExplosionPlugin, explode};
use super::*;

const HZ: f64 = 60.0;

/// Rolling ground, 1.6 m from trough to crest, inside 1 km.
fn hills(x: f32, z: f32) -> f32 {
    0.5 * (x * 0.21).sin() + 0.3 * (z * 0.17 + 1.0).cos()
}

fn flat(_: f32, _: f32) -> f32 {
    0.0
}

/// An app with 1 km of ground as a heightfield of 4 m cells.
fn app(ground: fn(f32, f32) -> f32) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / HZ,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = HZ;
    app.insert_resource(fixed);
    app.add_plugins((PhysicsPlugin, ExplosionPlugin, BoulderPlugin));
    const N: usize = 251;
    let mut heights = vec![0.0; N * N];
    for j in 0..N {
        for i in 0..N {
            heights[i + j * N] = ground(j as f32 * 4.0 - 500.0, i as f32 * 4.0 - 500.0);
        }
    }
    app.world_mut().spawn((
        Transform::IDENTITY,
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::HeightField {
                nx: N,
                nz: N,
                heights,
                scale: Vec3::new(1_000.0, 1.0, 1_000.0),
            },
            friction: 0.8,
            ..Collider::default()
        },
    ));
    run(&mut app, 3);
    app
}

fn run(app: &mut App, steps: u32) {
    for _ in 0..steps {
        app.update();
    }
}

/// A charge on the ground at `(x, z)` of [`hills`] or the flat.
fn charge(at: Vec3, kg: f32, seed: u64) -> Explosion {
    Explosion {
        seed,
        ..Explosion::from_tnt(at, kg)
    }
}

fn blast(app: &mut App, at: Vec3, kg: f32, seed: u64) {
    explode(app.world_mut(), charge(at, kg, seed)).expect("valid");
}

fn set(app: &mut App, change: impl FnOnce(&mut BoulderSettings)) {
    change(&mut app.world_mut().resource_mut::<BoulderSettings>());
}

fn counts(app: &App) -> BoulderCounts {
    app.world().resource::<Boulders>().counts()
}

/// Runs until every rock sleeps, at most `limit` steps; the steps it took.
fn settle(app: &mut App, limit: u32) -> u32 {
    for step in 0..limit {
        app.update();
        let poses = boulder_poses(app.world());
        if !poses.is_empty() && poses.iter().all(|p| p.asleep) {
            return step;
        }
    }
    let awake: Vec<_> = boulder_poses(app.world())
        .into_iter()
        .filter(|p| !p.asleep)
        .collect();
    panic!("{} rocks still move after {limit} steps: {awake:?}", awake.len());
}

#[test]
fn rocks_fly_bounce_come_to_rest_and_stay() {
    let mut app = app(hills);
    blast(&mut app, Vec3::new(0.0, hills(0.0, 0.0), 0.0), 8_000.0, 11);
    run(&mut app, 2);
    let n = boulder_poses(app.world()).len();
    assert_eq!(n, 48);
    let (mut last, mut bounced, mut fastest) = (vec![0.0f32; n], 0, 0.0f32);
    for _ in 0..600 {
        app.update();
        for (p, last) in boulder_poses(app.world()).iter().zip(&mut last) {
            let handle = app.world().get::<BodyHandle>(p.entity).expect("body");
            let physics = app.world().resource::<PhysicsWorld>();
            let vy = physics.body_velocity(*handle).expect("body").0.y;
            bounced += u32::from(*last < -2.0 && vy > 0.3);
            *last = vy;
            fastest = fastest.max(p.speed);
        }
    }
    assert!(bounced > n as u32 / 4, "{bounced} bounces of {n} rocks");
    assert!(fastest > 15.0, "{fastest} m/s");
    settle(&mut app, 3_000);
    let rest = boulder_digest(&boulder_poses(app.world()));
    run(&mut app, 1_200);
    let poses = boulder_poses(app.world());
    assert_eq!(poses.len(), n, "they stay");
    assert_eq!(boulder_digest(&poses), rest, "and do not creep");
    assert!(poses.iter().any(|p| p.translation.length() > 20.0));
    assert_eq!(counts(&app).lost, 0);
    let stats = app.world().resource::<PhysicsWorld>().stats();
    assert_eq!(stats.awake_dynamic, 0, "nothing left for the solver");
}

/// The largest charge launches rocks at over 200 m/s, 3.6 m a step.
#[test]
fn no_rock_passes_through_the_ground() {
    let mut app = app(hills);
    set(&mut app, |s| s.per_blast = 96);
    let mut fast = 0.0f32;
    let center = Vec3::new(0.0, hills(0.0, 0.0), 0.0);
    // `from_tnt` refuses the radius of a megaton-class charge; the reach does not matter here.
    let big = Explosion {
        radius: 500.0,
        ..charge(center, 1_000_000.0, 5)
    };
    explode(app.world_mut(), big).expect("valid");
    for _ in 0..1_500 {
        app.update();
        for p in boulder_poses(app.world()) {
            fast = fast.max(p.speed);
            let at = p.translation;
            if at.x.abs() < 495.0 && at.z.abs() < 495.0 {
                assert!(at.y > hills(at.x, at.z) - 0.3, "{:?} under the ground", p);
            }
        }
    }
    assert!(fast > 100.0, "{fast} m/s");
}

#[test]
fn a_later_blast_throws_resting_rocks_when_its_front_arrives() {
    let mut app = app(flat);
    set(&mut app, |s| s.per_blast = 12);
    blast(&mut app, Vec3::ZERO, 8_000.0, 3);
    settle(&mut app, 3_000);
    let before = boulder_poses(app.world());
    // The second charge throws nothing itself, so only the first blast's rocks are there.
    set(&mut app, |s| s.per_blast = 0);
    let center = Vec3::new(120.0, 0.0, 0.0);
    blast(&mut app, center, 8_000.0, 4);
    let clock = BlastFront::surface_burst(8_000.0);
    let start = app.world().resource::<Boulders>().step() + 1;
    let mut woke = vec![None; before.len()];
    for _ in 0..60 {
        app.update();
        let step = app.world().resource::<Boulders>().step() - start;
        for (p, woke) in boulder_poses(app.world()).iter().zip(&mut woke) {
            if p.speed > 0.5 && woke.is_none() {
                *woke = Some(step);
            }
        }
    }
    for (p, woke) in before.iter().zip(&woke) {
        let want = clock.arrival_step(f64::from(p.translation.distance(center)), HZ as f32);
        assert_eq!(*woke, Some(want), "rock {} at {}", p.rock.id, p.translation);
    }
    assert!(woke.iter().flatten().max() > woke.iter().flatten().min());
    assert_eq!(counts(&app).kicked, 12);
    assert_eq!(app.world().resource::<Boulders>().fronts(), 0);
    settle(&mut app, 3_000);
    let moved = boulder_poses(app.world());
    for (a, b) in before.iter().zip(&moved) {
        assert!(
            b.translation.x < a.translation.x - 1.0,
            "thrown away from the charge"
        );
    }
}

/// Rocks still in the air are pushed too, on top of the speed they have.
#[test]
fn a_blast_pushes_rocks_in_flight() {
    let mut app = app(flat);
    set(&mut app, |s| s.per_blast = 4);
    blast(&mut app, Vec3::ZERO, 8_000.0, 3);
    run(&mut app, 6);
    set(&mut app, |s| s.per_blast = 0);
    blast(&mut app, Vec3::new(30.0, 0.0, 0.0), 500.0, 4);
    run(&mut app, 12);
    assert_eq!(counts(&app).kicked, 4);
}

#[test]
fn a_wall_shields_a_rock_and_a_bump_does_not() {
    for (height, shielded) in [(2.0f32, 0), (60.0, 1)] {
        let mut app = app(flat);
        set(&mut app, |s| s.per_blast = 1);
        blast(&mut app, Vec3::ZERO, 8_000.0, 3);
        settle(&mut app, 3_000);
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(40.0, 0.0, 0.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box {
                    half_extents: Vec3::new(0.5, height, 50.0),
                },
                ..Collider::default()
            },
        ));
        run(&mut app, 2);
        set(&mut app, |s| s.per_blast = 0);
        blast(&mut app, Vec3::new(80.0, 0.0, 0.0), 8_000.0, 4);
        run(&mut app, 40);
        assert_eq!(counts(&app).shielded, shielded, "a {height} m wall");
        assert_eq!(counts(&app).kicked, 1 - shielded);
    }
}

/// What blew up shields nothing, a collider on a child of it included.
#[test]
fn the_source_shields_no_rock() {
    for ignored in [false, true] {
        let mut app = app(flat);
        set(&mut app, |s| s.per_blast = 1);
        blast(&mut app, Vec3::ZERO, 8_000.0, 3);
        settle(&mut app, 3_000);
        let at = Vec3::new(80.0, 0.0, 0.0);
        let source = app
            .world_mut()
            .spawn((Transform::from_translation(at), RigidBody::static_body()))
            .with_child((
                Transform::from_translation(Vec3::new(-20.0, 0.0, 0.0)),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(0.5, 60.0, 50.0),
                    },
                    ..Collider::default()
                },
            ))
            .id();
        run(&mut app, 3);
        set(&mut app, |s| s.per_blast = 0);
        let shot = Explosion {
            ignore: ignored.then_some(source),
            ..charge(at, 8_000.0, 4)
        };
        explode(app.world_mut(), shot).expect("valid");
        run(&mut app, 40);
        assert_eq!(counts(&app).kicked, u64::from(ignored));
        assert_eq!(counts(&app).shielded, u64::from(!ignored));
    }
}

/// Three blasts, the last two over the rocks of the first.
fn film(seed: u64) -> (u64, usize) {
    let mut app = app(hills);
    for (i, x) in [0.0f32, 60.0, -35.0].into_iter().enumerate() {
        blast(
            &mut app,
            Vec3::new(x, hills(x, 5.0), 5.0),
            8_000.0,
            seed + i as u64,
        );
        run(&mut app, 240);
    }
    settle(&mut app, 4_000);
    let poses = boulder_poses(app.world());
    (boulder_digest(&poses), poses.len())
}

#[test]
fn the_same_seed_gives_the_same_rest_poses_bit_for_bit() {
    let first = film(100);
    assert_eq!(first.1, 144);
    assert_eq!(film(100), first);
    assert_ne!(film(200).0, first.0);
}

fn ids(app: &App) -> Vec<u64> {
    boulder_poses(app.world()).iter().map(|p| p.rock.id).collect()
}

#[test]
fn the_oldest_and_farthest_make_room() {
    let mut app = app(flat);
    set(&mut app, |s| (s.per_blast, s.max) = (8, 20));
    app.world_mut().resource_mut::<BoulderViews>().follow_cameras = false;
    for i in 0..2 {
        blast(&mut app, Vec3::ZERO, 8_000.0, i);
        run(&mut app, 300);
    }
    let old = boulder_poses(app.world());
    let third = Vec3::new(15.0, 0.0, 0.0);
    blast(&mut app, third, 8_000.0, 9);
    run(&mut app, 2);
    // 16 + 8 - 20: the four of blast 0 farthest from the new burst go.
    let mut first: Vec<_> = old.iter().filter(|p| p.rock.blast == 0).collect();
    first.sort_by(|a, b| {
        b.translation
            .distance(third)
            .total_cmp(&a.translation.distance(third))
    });
    let gone: Vec<u64> = first[..4].iter().map(|p| p.rock.id).collect();
    let left = ids(&app);
    assert_eq!(left.len(), 20);
    assert!(gone.iter().all(|id| !left.contains(id)), "{gone:?} of {left:?}");
    assert_eq!((counts(&app).removed, counts(&app).refused), (4, 0));
}

#[test]
fn a_rock_in_view_is_never_removed() {
    let mut app = app(flat);
    set(&mut app, |s| (s.per_blast, s.max) = (8, 8));
    blast(&mut app, Vec3::ZERO, 8_000.0, 1);
    run(&mut app, 300);
    let before = ids(&app);
    let all = BoulderView {
        eye: Vec3::new(0.0, 5.0, -300.0),
        forward: Vec3::Z,
        half_angle: 1.0,
        far: 1_000.0,
    };
    *app.world_mut().resource_mut::<BoulderViews>() = BoulderViews {
        follow_cameras: false,
        views: vec![all],
    };
    blast(&mut app, Vec3::new(20.0, 0.0, 0.0), 8_000.0, 2);
    run(&mut app, 3);
    assert_eq!(ids(&app), before);
    assert_eq!((counts(&app).removed, counts(&app).refused), (0, 8));
    // Looking away frees them.
    app.world_mut().resource_mut::<BoulderViews>().views[0].forward = Vec3::NEG_Z;
    blast(&mut app, Vec3::new(20.0, 0.0, 0.0), 8_000.0, 3);
    run(&mut app, 3);
    assert_eq!(ids(&app).len(), 8);
    assert!(ids(&app).iter().all(|id| !before.contains(id)));
}

#[test]
fn the_view_cone_counts_a_rock_at_its_edge() {
    let view = BoulderView {
        eye: Vec3::ZERO,
        forward: Vec3::NEG_Z,
        half_angle: 0.5,
        far: 100.0,
    };
    assert!(view.sees(Vec3::new(0.0, 0.0, -50.0), 1.0));
    assert!(!view.sees(Vec3::new(0.0, 0.0, 50.0), 1.0));
    assert!(!view.sees(Vec3::new(0.0, 0.0, -102.0), 1.0));
    assert!(view.sees(Vec3::new(0.0, 0.0, 0.5), 1.0), "the eye is in it");
    let edge = 50.0 * 0.5f32.tan();
    assert!(view.sees(Vec3::new(edge + 1.0, 0.0, -50.0), 1.0));
    assert!(!view.sees(Vec3::new(edge + 1.3, 0.0, -50.0), 1.0));
    let around = BoulderView {
        half_angle: 3.0,
        ..view
    };
    assert!(around.sees(Vec3::new(0.0, 0.0, 50.0), 1.0));
}

#[test]
fn a_replica_throws_and_pushes_nothing() {
    let mut app = app(flat);
    set(&mut app, |s| s.per_blast = 4);
    blast(&mut app, Vec3::ZERO, 8_000.0, 1);
    settle(&mut app, 3_000);
    let before = boulder_digest(&boulder_poses(app.world()));
    app.world_mut().resource_mut::<ExplosionSettings>().authority = Authority::Replica;
    blast(&mut app, Vec3::new(20.0, 0.0, 0.0), 8_000.0, 2);
    run(&mut app, 60);
    let poses = boulder_poses(app.world());
    assert_eq!(boulder_digest(&poses), before);
    let counts = counts(&app);
    assert_eq!((counts.thrown, counts.kicked, counts.skipped_replica), (4, 0, 1));
}

#[test]
fn only_a_ground_burst_throws_and_a_shared_budget_caps_it() {
    let mut app = app(flat);
    blast(&mut app, Vec3::new(0.0, 30.0, 0.0), 8_000.0, 1);
    blast(&mut app, Vec3::ZERO, 0.2, 1);
    run(&mut app, 3);
    assert_eq!(counts(&app), BoulderCounts::default());
    app.world_mut()
        .insert_resource(DebrisBudget::try_new(5.0, 7.0).expect("caps"));
    blast(&mut app, Vec3::ZERO, 8_000.0, 1);
    blast(&mut app, Vec3::new(50.0, 0.0, 0.0), 8_000.0, 2);
    run(&mut app, 3);
    let counts = counts(&app);
    assert_eq!((counts.thrown, counts.refused), (7, 96 - 7));
}

#[test]
fn a_rock_despawned_elsewhere_or_out_of_the_world_is_forgotten() {
    let mut app = app(flat);
    set(&mut app, |s| s.per_blast = 3);
    blast(&mut app, Vec3::ZERO, 8_000.0, 1);
    settle(&mut app, 3_000);
    let poses = boulder_poses(app.world());
    app.world_mut().despawn(poses[0].entity);
    app.world_mut().entity_mut(poses[1].entity).insert((
        Transform::from_translation(Vec3::new(0.0, -600.0, 0.0)),
        regia_physics::Teleport,
    ));
    run(&mut app, 3);
    assert_eq!(ids(&app), [2]);
    assert_eq!(counts(&app).lost, 1);
    assert!(app.world().get_entity(poses[1].entity).is_err());
}

#[test]
fn rocks_go_with_their_level() {
    let mut app = app(flat);
    let level = LevelMember(77).level();
    let mut manager = LevelManager::default();
    manager.record_spawned(&regia_scene::level::Level::from_scene_file(
        level,
        Default::default(),
    ));
    app.world_mut().insert_resource(manager);
    let current = app.world().resource::<LevelManager>().current();
    assert_eq!(current, Some(level));
    set(&mut app, |s| s.per_blast = 1);
    blast(&mut app, Vec3::ZERO, 8_000.0, 1);
    run(&mut app, 3);
    let rock = boulder_poses(app.world())[0].entity;
    assert_eq!(
        app.world().get::<LevelMember>(rock).map(LevelMember::level),
        current
    );
}

#[test]
fn the_floating_origin_moves_the_fronts() {
    let mut boulders = Boulders::default();
    boulders.fronts.push(Front {
        explosion: charge(Vec3::new(10.0, 0.0, 0.0), 1.0, 0),
        clock: BlastFront::new(1.0),
        step: 0,
        waiting: vec![0],
    });
    let mut app = App::new();
    app.insert_resource(boulders)
        .add_message::<OriginShifted>()
        .add_systems(Update, shift_boulder_fronts);
    app.world_mut().write_message(OriginShifted {
        rebase: regia_scene::floating_origin::Rebase {
            cell_delta: [1, 0, 0],
            shift: [8.0, 0.0, 0.0],
        },
        origin_cell: [1, 0, 0],
    });
    app.update();
    let center = app.world().resource::<Boulders>().fronts[0].explosion.center;
    assert_eq!(center, Vec3::new(2.0, 0.0, 0.0));
}

#[test]
fn settings_are_checked() {
    for s in [
        BoulderSettings::CHEAP,
        BoulderSettings::MEDIUM,
        BoulderSettings::HIGH,
        BoulderSettings::ULTRA,
    ] {
        assert!(s.is_valid());
        assert_eq!(s.glow, None, "cold rock is the default");
    }
    let hot = |start_k, hot_share| BoulderSettings {
        glow: Some(BoulderGlow { start_k, hot_share }),
        ..BoulderSettings::HIGH
    };
    assert!(hot(1_400.0, 1.0).is_valid());
    for bad in [
        hot(f32::NAN, 0.1),
        hot(300.0, 0.1),
        hot(1_400.0, 0.0),
        hot(1_400.0, 1.1),
        BoulderSettings {
            min_size_m: 0.0,
            ..BoulderSettings::HIGH
        },
        BoulderSettings {
            max: MAX_BOULDERS + 1,
            ..BoulderSettings::HIGH
        },
    ] {
        assert!(!bad.is_valid(), "{bad:?}");
    }
}

#[cfg(feature = "client")]
mod client {
    use super::*;
    use crate::explosion::boulders::look::GlowStep;
    use regia_render::MeshRenderer;
    use regia_vfx::debris_mesh::{DebrisClass, DebrisMesh};
    use regia_vfx::{DebrisBursts, DebrisMeshLibrary, DebrisPlugin};

    #[test]
    fn hot_rocks_dim_smallest_first_and_cold_rocks_do_not_glow() {
        let mut app = app(flat);
        blast(&mut app, Vec3::ZERO, 8_000.0, 1);
        run(&mut app, 3);
        let cold = boulder_poses(app.world())[0].entity;
        assert!(app.world().get::<GlowStep>(cold).is_none());
        let emits = |app: &App, e: Entity| {
            let m = &app.world().get::<MeshRenderer>(e).expect("drawn").material;
            m.emissive_intensity * m.emissive[0]
        };
        assert_eq!(emits(&app, cold), 0.0);

        set(&mut app, |s| s.glow = Some(BoulderGlow::default()));
        blast(&mut app, Vec3::new(100.0, 0.0, 0.0), 8_000.0, 1);
        run(&mut app, 3);
        let hot: Vec<_> = boulder_poses(app.world())
            .into_iter()
            .filter(|p| p.rock.glow.is_some())
            .collect();
        let (big, small) = (hot[0].entity, hot[hot.len() - 1].entity);
        let start = emits(&app, big);
        assert!(start > 0.0 && emits(&app, small) <= start);
        run(&mut app, 600);
        assert!(emits(&app, big) < start);
        assert!(emits(&app, small) < emits(&app, big), "the small one is darker");
        // Dark for good: past the smallest rock's glow it wears the cold material again.
        let seconds = law::glow_seconds(1_400.0, hot[hot.len() - 1].rock.size_m, 0.05);
        run(&mut app, (seconds * 60.0) as u32);
        assert_eq!(emits(&app, small), 0.0);
        assert!(app.world().get::<GlowStep>(small).is_none());
        assert!(emits(&app, big) > 0.0);
    }

    #[test]
    fn small_stones_join_the_closed_form_debris() {
        let mut app = app(flat);
        add_stones(&mut app);
        // A replica plays them as well.
        app.world_mut().resource_mut::<ExplosionSettings>().authority = Authority::Replica;
        blast(&mut app, Vec3::ZERO, 8_000.0, 1);
        run(&mut app, 2);
        assert_eq!(app.world().resource::<DebrisBursts>().len(), 1);
        assert_eq!(counts(&app).thrown, 0);
    }

    fn add_stones(app: &mut App) {
        app.add_plugins(DebrisPlugin);
        let look = app.world().resource::<look::BoulderLook>();
        let stone = DebrisMesh {
            mesh: std::sync::Arc::new(regia_render::CpuMesh {
                vertices: Vec::new(),
                indices: Vec::new(),
            }),
            material: std::sync::Arc::clone(&look.rock),
            hot_material: None,
        };
        app.world_mut()
            .resource_mut::<DebrisMeshLibrary>()
            .add(DebrisClass::Stone, stone);
    }

    /// What the small stones add to the frame of the blast and to the frames after it.
    #[test]
    #[ignore = "a measurement; run with --release"]
    fn perf_small_stones() {
        for (name, stones) in [
            ("none", 0),
            ("cheap", 48),
            ("medium", 192),
            ("high", 384),
            ("ultra", 768),
        ] {
            let (mut first, mut later) = (Vec::new(), Vec::new());
            for seed in 0..7 {
                let mut app = app(hills);
                add_stones(&mut app);
                set(&mut app, |s| (s.per_blast, s.small_stones) = (0, stones));
                blast(&mut app, Vec3::ZERO, 8_000.0, seed);
                let mut ms: Vec<f64> = (0..60)
                    .map(|_| {
                        let t = std::time::Instant::now();
                        app.update();
                        t.elapsed().as_secs_f64() * 1e3
                    })
                    .collect();
                first.push(ms.drain(..2).sum::<f64>());
                later.extend(ms);
            }
            first.sort_by(f64::total_cmp);
            later.sort_by(f64::total_cmp);
            println!(
                "{name}: {stones} stones; blast frames {:.3} ms, later p50 {:.3} ms",
                first[first.len() / 2],
                later[later.len() / 2]
            );
        }
    }
}

/// Arrivals of the shared front clock that the kicks depend on, also scaled to sound at 4 degrees C.
#[test]
#[ignore = "a print-out, not a check"]
fn print_the_clock() {
    let front = BlastFront::surface_burst(8_000.0);
    for d in [500.0, 1_000.0, 2_000.0, 3_000.0] {
        // Sound at 4 degrees C against the clock's one speed.
        let cold = f64::from(regia_core::SPEED_OF_SOUND_M_S) / (331.3 * (277.15f64 / 273.15).sqrt());
        let t = front.arrival_seconds(d);
        println!(
            "{d} m: {t:.3} s; at 4 C {:.3} s; free air {:.3} s, at 4 C {:.3} s",
            t * cold,
            BlastFront::new(8_000.0).arrival_seconds(d),
            BlastFront::new(8_000.0).arrival_seconds(d) * cold
        );
    }
}

/// The step cost of each level under three blasts over the cap's rocks, and of the rocks asleep.
#[test]
#[ignore = "a measurement; run with --release"]
fn perf_three_blasts() {
    use std::time::Instant;
    for (name, level) in [
        ("cheap", BoulderSettings::CHEAP),
        ("medium", BoulderSettings::MEDIUM),
        ("high", BoulderSettings::HIGH),
        ("ultra", BoulderSettings::ULTRA),
    ] {
        let mut app = app(hills);
        let mut idle = Vec::new();
        let time = |app: &mut App, steps: u32, into: &mut Vec<f64>| {
            for _ in 0..steps {
                let t = Instant::now();
                app.update();
                into.push(t.elapsed().as_secs_f64() * 1e3);
            }
        };
        time(&mut app, 300, &mut idle);
        *app.world_mut().resource_mut::<BoulderSettings>() = BoulderSettings {
            min_size_m: 0.3,
            per_blast: level.max.div_ceil(3).min(190),
            ..level
        };
        let mut busy = Vec::new();
        for (i, x) in [0.0f32, 60.0, -35.0].into_iter().enumerate() {
            blast(&mut app, Vec3::new(x, hills(x, 5.0), 5.0), 8_000.0, i as u64);
            time(&mut app, 180, &mut busy);
        }
        let rocks = boulder_poses(app.world()).len();
        let settled = settle(&mut app, 6_000);
        let mut asleep = Vec::new();
        time(&mut app, 300, &mut asleep);
        for v in [&mut idle, &mut busy, &mut asleep] {
            v.sort_by(f64::total_cmp);
        }
        let q = |v: &[f64], p: f64| v[((v.len() - 1) as f64 * p) as usize];
        println!(
            "{name}: {rocks} rocks; frame ms p50/p95/max: empty {:.3}/{:.3}/{:.3}, blasts {:.3}/{:.3}/{:.3}, asleep {:.3}/{:.3}/{:.3}; at rest {settled} steps after the last",
            q(&idle, 0.5),
            q(&idle, 0.95),
            q(&idle, 1.0),
            q(&busy, 0.5),
            q(&busy, 0.95),
            q(&busy, 1.0),
            q(&asleep, 0.5),
            q(&asleep, 0.95),
            q(&asleep, 1.0),
        );
    }
}
