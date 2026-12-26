// SPDX-License-Identifier: MPL-2.0
//! Adding the conventional patch to a project gives an ordinary hull its drive sound.

#![cfg(feature = "client")]

use regia_app::prelude::*;
use regia_audio::{Audio, AudioPlugin, AudioSettings};
use regia_framework::det_hover::{DetHoverHull, DetHoverInput};
use regia_framework::hover_drive_audio::HoverDriveAudioPlugin;

#[test]
fn project_patch_attaches_without_a_game_sound_component() {
    use regia_audio::hover_drive::HoverDrive;

    // Listen past both the fixture's surge and the loop's 50 ms stop fade. A removed
    // patch can disappear from the readout while a detached mixer voice keeps playing.
    fn drive_peak(app: &mut App) -> f32 {
        let mut audio = app.world_mut().resource_mut::<Audio>();
        audio.tick(1.0 / 60.0);
        let settle = audio.output_sample_rate() as usize / 4;
        audio.render_offline(settle).expect("settle the mixer");
        let block = audio.render_offline(1024).expect("drive output");
        assert_eq!(block.len(), 2 * 1024);
        assert!(block.iter().all(|s| s.is_finite()));
        block.iter().map(|s| s.abs()).fold(0.0, f32::max)
    }

    let mut app = App::new();
    let plugin = HoverDriveAudioPlugin {
        assets: Some(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hover-drive/assets"),
        ),
    };
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    })
    .add_plugins((AudioPlugin, plugin));
    let craft = app.world_mut().spawn(DetHoverHull::DEFAULT).id();
    app.world_mut().run_schedule(FixedUpdate);
    let apply_thrust = |app: &mut App| {
        app.world_mut()
            .get_mut::<DetHoverInput>(craft)
            .expect("hull input")
            .throttle = 1.0;
        app.world_mut().run_schedule(FixedUpdate);
    };
    apply_thrust(&mut app);
    let patches = app.world().resource::<Audio>().patch_state();
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].entity, Some(craft.to_bits()));
    assert_eq!(patches[0].layers[1].fired_this_tick, 1);
    app.world_mut().run_schedule(FixedUpdate);
    let next = app.world().resource::<Audio>().patch_state();
    assert_eq!(
        (next[0].layers[1].fired_this_tick, next[0].layers[1].fired),
        (0, 1)
    );
    assert!(next[0].layers[0].pitch > patches[0].layers[0].pitch);
    assert!(next[0].layers[0].volume_db >= patches[0].layers[0].volume_db);
    assert!(drive_peak(&mut app) > 1e-6, "running drive is audible");
    // Removing a required component leaves the hull alive but stops its fixed step.
    app.world_mut().entity_mut(craft).remove::<DetHoverInput>();
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().resource::<Audio>().patch_state().is_empty());
    assert!(app.world().get::<HoverDrive>(craft).is_none());
    assert!(drive_peak(&mut app) < 1e-6, "drive loop survived input loss");
    app.world_mut().entity_mut(craft).insert(DetHoverInput::default());
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<Audio>().patch_state().len(), 1);
    assert_eq!(app.world().get::<HoverDrive>(craft).expect("drive").spool, 0.0);
    apply_thrust(&mut app);
    assert!(drive_peak(&mut app) > 1e-6, "restored drive responds to thrust");
    app.world_mut().despawn(craft);
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().resource::<Audio>().patch_state().is_empty());
}

#[test]
#[ignore = "reports CPU time on the measuring host"]
fn hover_drive_cpu_cost() {
    use std::hint::black_box;
    use std::time::Instant;

    let mut model = regia_audio::hover_drive::HoverDrive::default();
    let cpu = regia_core::profiling::thread_cpu_time();
    for i in 0..100_000 {
        let input = regia_audio::hover_drive::HoverDriveInput {
            energy: 0.9,
            thrust: black_box((i % 200) as f32 / 200.0),
            load: 0.6,
            airspeed: 45.0,
        };
        model.step(input, 0.18, 0.45, 1.0 / 60.0);
        black_box(&model);
    }
    if let Some((start, end)) = cpu.zip(regia_core::profiling::thread_cpu_time()) {
        eprintln!(
            "one craft, model only, 100000 ticks: CPU {:.9} ms/frame",
            (end - start).as_secs_f64() / 100.0
        );
    }
    let mut app = App::new();
    app.set_schedule_executor(regia_app::ScheduleExecutor::SingleThreaded);
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    })
    .add_plugins((
        AudioPlugin,
        HoverDriveAudioPlugin {
            assets: Some(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hover-drive/assets"),
            ),
        },
    ));
    let craft = app.world_mut().spawn(DetHoverHull::DEFAULT).id();
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.update();
    assert_eq!(
        app.world()
            .resource::<regia_app::ScheduleExecutorSetting>()
            .applied(),
        regia_app::ScheduleExecutor::SingleThreaded
    );
    assert_eq!(app.world().resource::<Audio>().patch_state().len(), 1);
    for with_mix in [false, true] {
        let ticks = if with_mix { 600 } else { 10_000 };
        let start = Instant::now();
        let cpu = regia_core::profiling::thread_cpu_time();
        for i in 0..ticks {
            let demand = (i % 200) as f32 / 200.0;
            app.world_mut()
                .get_mut::<DetHoverInput>(craft)
                .expect("input")
                .throttle = black_box(demand);
            app.world_mut().run_schedule(FixedUpdate);
            let mut audio = app.world_mut().resource_mut::<Audio>();
            audio.tick(1.0 / 60.0);
            if with_mix {
                black_box(audio.render_offline(800).expect("offline block"));
            }
        }
        let scale = 1000.0 / f64::from(ticks);
        let wall_ms = start.elapsed().as_secs_f64() * scale;
        let cpu_ms = cpu
            .zip(regia_core::profiling::thread_cpu_time())
            .map(|(start, end)| (end - start).as_secs_f64() * scale);
        eprintln!(
            "one craft, single-thread fixed schedule, controls plus PCM={with_mix}, {ticks} frames: CPU {cpu_ms:?} ms/frame, elapsed {wall_ms:.6} ms/frame"
        );
    }
}

#[test]
fn bound_energy_drives_the_model_and_a_remote_thrust_flag_reaches_the_patch() {
    use regia_audio::hover_drive::HoverDrive;
    use regia_framework::det_hover::DetHoverState;
    use regia_framework::hover_drive_audio::{DEFAULT_DRIVE_PATCH, HoverDriveSound};

    #[derive(Component, Default, Reflect)]
    #[reflect(Component, Default)]
    struct Battery {
        level: f32,
    }

    let path = regia_test_utils::unique_temp_dir("hover-drive-binding");
    std::fs::create_dir_all(path.join("audio")).expect("asset dir");
    let patch = r#"(version: 3, name: "drive", parameters: [
        (name: "energy", min: 0.0, max: 1.0, binding: Some((component: "Battery", field: "level"))),
        (name: "thrust", min: 0.0, max: 1.0),
    ], layers: [(name: "motor", sound: Some("placeholder:whine_3000"))])"#;
    regia_test_utils::write_atomic(&path.join(DEFAULT_DRIVE_PATCH), patch.as_bytes()).expect("publish patch");
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    })
    .register_type::<Battery>()
    .add_plugins((
        AudioPlugin,
        HoverDriveAudioPlugin {
            assets: Some(path.clone()),
        },
    ));
    let craft = app
        .world_mut()
        .spawn((
            DetHoverHull::DEFAULT,
            Battery { level: 0.75 },
            HoverDriveSound {
                spool_up_secs: 0.0,
                ..Default::default()
            },
        ))
        .id();
    #[cfg(feature = "net")]
    app.world_mut().entity_mut(craft).insert((
        regia_framework::net_hover::NetHover::for_hull(&DetHoverHull::DEFAULT, 0),
        regia_net::NetRole::Proxy,
        regia_scene::Transform::from_translation(regia_core::math::Vec3::X * 8.0),
    ));
    #[cfg(not(feature = "net"))]
    {
        app.world_mut()
            .get_mut::<DetHoverInput>(craft)
            .expect("input")
            .throttle = 1.0;
    }
    app.world_mut()
        .get_mut::<DetHoverState>(craft)
        .expect("state")
        .0
        .state
        .thrusting = true;
    app.world_mut().run_schedule(FixedUpdate);
    let m = app.world().get::<HoverDrive>(craft).expect("drive");
    assert_eq!((m.energy, m.thrust, m.spool), (0.75, 1.0, 0.75));
    #[cfg(feature = "net")]
    assert!(
        app.world().resource::<Audio>().patch_state()[0]
            .hearing
            .expect("proxy path")
            .pan
            > 0.0
    );
    app.world_mut().get_mut::<Battery>(craft).expect("battery").level = 0.25;
    app.world_mut().run_schedule(FixedUpdate);
    let after = app.world().get::<HoverDrive>(craft).expect("drive");
    assert_eq!(after.energy, 0.25);
    assert!(after.spool > 0.25 && after.spool < 0.75);
    std::fs::remove_dir_all(path).expect("clean fixture");
}

#[test]
fn reflected_scene_hull_loads_its_drive_from_the_assets_mount() {
    use regia_audio::hover_drive::HoverDrive;
    use regia_platform::{DirMount, MountPoint, Vfs};
    use regia_scene::format::SceneFile;
    use regia_scene::spawn::{SpawnOptions, spawn_scene};

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hover-drive");
    let mut vfs = Vfs::new();
    vfs.mount(MountPoint::Assets, DirMount::read_only(root.join("assets")));
    let mut app = App::new();
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    })
    .insert_resource(vfs)
    .add_plugins((
        AudioPlugin,
        HoverDriveAudioPlugin {
            assets: Some(root.join("no-loose-assets")),
        },
    ));
    let scene = SceneFile::from_ron_str(include_str!("fixtures/hover-drive/craft.level.ron")).expect("scene");
    app.add_plugins(regia_framework::det_hover::DetHoverPlugin);
    regia_app::enable_fixed_step(&mut app, 60.0);
    let spawned = spawn_scene(app.world_mut(), &scene, &SpawnOptions::default()).expect("spawn scene");
    assert!(spawned.warnings.is_empty(), "{:?}", spawned.warnings);
    app.update();
    let mut hulls = app
        .world_mut()
        .query_filtered::<&HoverDrive, With<DetHoverHull>>();
    assert_eq!(hulls.single(app.world()).expect("scene craft").energy, 0.8);
    assert_eq!(
        app.world()
            .resource::<regia_framework::det_hover::DetHoverStats>()
            .hulls,
        1
    );
    let states = app.world().resource::<Audio>().patch_state();
    assert_eq!(states.len(), 1);
    let craft = Entity::from_bits(states[0].entity.expect("attached"));
    app.world_mut()
        .get_mut::<DetHoverInput>(craft)
        .expect("hull command")
        .throttle = 1.0;
    for _ in 0..12 {
        app.update();
    }
    let drive = app.world().get::<HoverDrive>(craft).expect("running drive");
    assert!(drive.airspeed > 0.0 && drive.spool > 0.0);
    assert_eq!(
        app.world().resource::<Audio>().patch_state()[0].layers[1].fired,
        1
    );
}
