// SPDX-License-Identifier: MPL-2.0
//! Host-driven rendering and playback with a manually advanced clock.

#![cfg(feature = "destruction-fx")]

use std::sync::Arc;
use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_framework::destruction_draw::{
    BreakHeat, DestructionChunkMeshes, DestructionDrawPlugin, DestructionLodMeshes, DestructionMeshSet,
    DestructionMeshes, HostChunk, HostChunkHeat,
};
use regia_framework::destruction_fx::{DestructionFxPlayer, DestructionFxTable, HostBreakMoment};
use regia_render::{CpuMaterial, CpuMesh, MeshRenderer, RenderOverride};
use regia_scene::{GlobalTransform, ScenePlugin, Transform};

fn host_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    app.add_plugins((ScenePlugin, DestructionDrawPlugin));
    app
}

#[test]
fn two_hosts_share_geometry_and_cool_independently() {
    let mut app = host_app();
    let mesh = Arc::new(CpuMesh {
        vertices: vec![],
        indices: vec![],
    });
    let surface = Arc::new(CpuMaterial::default());
    let cut = Arc::new(CpuMaterial::default());
    let set = DestructionMeshSet {
        chunks: vec![DestructionChunkMeshes {
            lods: vec![DestructionLodMeshes {
                surface: Some(mesh.clone()),
                cut: Some(mesh.clone()),
            }],
        }],
        surface_material: surface.clone(),
        cut_material: cut.clone(),
    };
    app.world_mut()
        .resource_mut::<DestructionMeshes>()
        .register("tile", set);
    app.world_mut().resource_mut::<HostChunkHeat>().0.insert(
        "tile".into(),
        BreakHeat {
            heat_emissive: [1.0, 0.5, 0.0],
            heat_seconds: 2.0,
        },
    );
    let hosts = [0, 1].map(|s| {
        app.world_mut()
            .spawn((
                HostChunk {
                    asset: "tile".into(),
                    chunk: 0,
                    lod: 9,
                    broken_at: Duration::from_secs(s),
                },
                Transform::from_translation(Vec3::X * s as f32),
            ))
            .id()
    });
    let now = Duration::from_secs(1);
    app.world_mut().resource_mut::<Time>().set_clocks(now, now);
    app.update();
    let world = app.world_mut();
    let mut rows = world.query::<(&ChildOf, &MeshRenderer, &GlobalTransform, Option<&RenderOverride>)>();
    assert_eq!(rows.iter(world).count(), 4);
    for (parent, draw, pose, heat) in rows.iter(world) {
        let second = parent.parent() == hosts[1];
        assert_eq!(pose.translation().x, if second { 1.0 } else { 0.0 });
        assert!(Arc::ptr_eq(&mesh, &draw.mesh));
        if Arc::ptr_eq(&cut, &draw.material) {
            let k = if second { 1.0 } else { 0.5 };
            assert_eq!(heat.and_then(|h| h.emissive), Some([k, 0.5 * k, 0.0]));
        } else {
            assert!(Arc::ptr_eq(&surface, &draw.material));
            assert!(heat.is_none());
        }
    }
    let now = Duration::from_secs(3);
    world.resource_mut::<Time>().set_clocks(now, now);
    world.entity_mut(hosts[1]).remove::<HostChunk>();
    app.update();
    let world = app.world_mut();
    assert_eq!(rows.iter(world).count(), 2);
    assert!(rows.iter(world).all(|r| r.3.is_none()));
    world.resource_mut::<DestructionMeshes>().remove("tile");
    app.update();
    assert_eq!(rows.iter(app.world()).count(), 0);
}

#[test]
fn plain_moments_use_the_table_filter_normal_and_seed() {
    let table = DestructionFxTable::from_ron(
        r#"(format_version:1,name:"fx",rows:[(tag:"split",min_magnitude:2.0,max_per_step:1)])"#,
    )
    .expect("table");
    let mut player = DestructionFxPlayer::new(table).expect("player");
    let moment = HostBreakMoment {
        position: [1.0, 2.0, 3.0],
        normal: [0.0, 0.0, 4.0],
        magnitude: 3.0,
        fx_tag: "split".into(),
        seed: 47,
    };
    let weak = HostBreakMoment {
        magnitude: 1.0,
        ..moment.clone()
    };
    let plays = player.plan_host([&weak, &moment, &moment]);
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].normal, [0.0, 0.0, 1.0]);
    assert_eq!(plays[0].position, moment.position);
    assert_eq!(plays[0].seed, moment.seed);
    assert_eq!(player.stats().filtered, 1);
    assert_eq!(player.stats().dropped_tag_cap, 1);
}

#[test]
fn socket_tracks_pose_fades_and_stops_with_its_chunk() {
    use regia_framework::destruction_fx::{DestructionFxPlugin, HostChunkSocket};
    use regia_vfx::VfxScene;
    use regia_vfx::scene::VfxLibrary;

    let mut app = host_app();
    app.add_plugins(DestructionFxPlugin::default());
    let mut lib = VfxLibrary::new();
    let def = regia_vfx::plume::plume(regia_vfx::plume::PlumeKind::Duct);
    let system = def.name.clone();
    lib.add(def).expect("register plume");
    app.insert_resource(VfxScene::new(lib));
    let host = app
        .world_mut()
        .spawn((
            HostChunk {
                asset: "tile".into(),
                chunk: 0,
                lod: 0,
                broken_at: Duration::ZERO,
            },
            Transform::default(),
        ))
        .id();
    app.world_mut().spawn((
        ChildOf(host),
        Transform::from_translation(Vec3::X),
        HostChunkSocket {
            system,
            lifetime_secs: 2.0,
            seed: 5,
        },
    ));
    app.update();
    let id = app
        .world()
        .resource::<VfxScene>()
        .instances()
        .next()
        .expect("spawn")
        .id();
    let now = Duration::from_secs(1);
    app.world_mut().resource_mut::<Time>().set_clocks(now, now);
    app.world_mut().entity_mut(host).insert(Transform {
        translation: Vec3::X * 4.0,
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        scale: Vec3::splat(2.0),
    });
    app.update();
    let fx = app
        .world()
        .resource::<VfxScene>()
        .instance(id)
        .expect("same instance");
    assert!((fx.origin() - Vec3::new(4.0, 2.0, 0.0)).length() < 1e-5);
    let (right, up, forward) = fx.axes();
    assert!((right - Vec3::Y).length() < 1e-5);
    assert!((up - Vec3::NEG_X).length() < 1e-5);
    assert!((forward - Vec3::NEG_Z).length() < 1e-5);
    assert_eq!(fx.intensity(), 0.5);
    app.world_mut().despawn(host);
    app.update();
    assert!(
        !app.world()
            .resource::<VfxScene>()
            .instance(id)
            .expect("tail")
            .is_active()
    );
}

#[test]
fn late_registration_lod_changes_and_replacement_reconcile_without_moving_the_host() {
    let mut app = host_app();
    let host = app
        .world_mut()
        .spawn(HostChunk {
            asset: "late".into(),
            chunk: 0,
            lod: 5,
            broken_at: Duration::ZERO,
        })
        .id();
    let make_set = |mesh: Arc<CpuMesh>| DestructionMeshSet {
        chunks: vec![DestructionChunkMeshes {
            lods: vec![
                DestructionLodMeshes {
                    surface: Some(mesh.clone()),
                    cut: Some(mesh.clone()),
                },
                DestructionLodMeshes {
                    surface: Some(mesh),
                    cut: None,
                },
            ],
        }],
        surface_material: Arc::new(CpuMaterial::default()),
        cut_material: Arc::new(CpuMaterial::default()),
    };
    let mesh = Arc::new(CpuMesh {
        vertices: vec![],
        indices: vec![],
    });
    let mut draws = app.world_mut().query::<(Entity, &MeshRenderer)>();
    app.update();
    assert_eq!(draws.iter(app.world()).count(), 0);
    app.world_mut()
        .resource_mut::<DestructionMeshes>()
        .register("late", make_set(mesh.clone()));
    app.update();
    let (lod_one, renderer) = draws.single(app.world()).expect("only the LOD 1 surface");
    assert!(Arc::ptr_eq(&renderer.mesh, &mesh));
    app.world_mut()
        .entity_mut(host)
        .get_mut::<HostChunk>()
        .expect("host")
        .lod = 0;
    app.update();
    assert_eq!(draws.iter(app.world()).count(), 2);
    assert!(app.world().get_entity(lod_one).is_err());
    let replacement = Arc::new(CpuMesh {
        vertices: vec![],
        indices: vec![],
    });
    app.world_mut()
        .resource_mut::<DestructionMeshes>()
        .register("late", make_set(replacement.clone()));
    app.update();
    assert_eq!(draws.iter(app.world()).count(), 2);
    assert!(
        draws
            .iter(app.world())
            .all(|(_, draw)| Arc::ptr_eq(&draw.mesh, &replacement))
    );
    app.world_mut()
        .entity_mut(host)
        .get_mut::<HostChunk>()
        .expect("host")
        .chunk = 99;
    app.update();
    assert_eq!(draws.iter(app.world()).count(), 0);
    assert!(app.world().get_entity(host).is_ok());
}

#[test]
fn physics_and_host_messages_share_one_fixed_step_budget() {
    use regia_framework::destruction_fx::{DestructionFxPlugin, DestructionFxState};
    use regia_physics::destruction::{DestructibleId, DestructionFx, DestructionFxMessage, FxKind};

    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, 60.0);
    let table =
        DestructionFxTable::from_ron(r#"(format_version:1,name:"fx",max_per_step:1,rows:[(tag:"x")])"#)
            .expect("table");
    app.add_plugins(DestructionFxPlugin { table: Some(table) });
    app.world_mut().write_message(DestructionFxMessage(DestructionFx {
        destructible: DestructibleId(1),
        kind: FxKind::Collapse,
        position: [0.0; 3],
        magnitude: 1.0,
        fx_tag: "x".into(),
        seed: 12,
    }));
    app.world_mut().write_message(HostBreakMoment {
        position: [0.0; 3],
        normal: [0.0; 3],
        magnitude: 1.0,
        fx_tag: "x".into(),
        seed: 13,
    });
    app.update();
    let player = &app.world().resource::<DestructionFxState>().player;
    assert_eq!(player.plays().len(), 1);
    assert_eq!(player.plays()[0].seed, 12);
    assert_eq!(player.plays()[0].normal, [0.0, 1.0, 0.0]);
    assert_eq!(player.stats().dropped_step_cap, 1);
}

#[test]
fn socket_emits_from_this_frames_pose_and_expires_while_the_host_lives() {
    use regia_framework::destruction_fx::{DestructionFxPlugin, HostChunkSocket};
    use regia_vfx::format::{ShapeDef, SpawnMode};
    use regia_vfx::scene::VfxLibrary;
    use regia_vfx::{VfxPlugin, VfxScene};

    let mut app = host_app();
    let step = Duration::from_millis(25);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(step));
    app.add_plugins((VfxPlugin, DestructionFxPlugin::default()));
    let mut effect = regia_vfx::showcase::sparks();
    effect.emitters[0].init.shape = ShapeDef::Point;
    effect.emitters[0].init.velocity.mode = regia_vfx::format::VelocityMode::Directional {
        dir: (0.0, 1.0, 0.0),
        spread: 0.0,
        speed: 1.0.into(),
    };
    effect.emitters[0].spawn.mode = SpawnMode::Rate(400.0);
    let mut library = VfxLibrary::new();
    library.add(effect).expect("register sparks");
    app.insert_resource(VfxScene::new(library));
    let host = app
        .world_mut()
        .spawn(HostChunk {
            broken_at: step,
            ..Default::default()
        })
        .id();
    app.world_mut().spawn((
        ChildOf(host),
        Transform::from_translation(Vec3::Y),
        HostChunkSocket {
            system: "sparks".into(),
            lifetime_secs: 0.075,
            seed: 1,
        },
    ));
    app.update();
    let drain = |app: &mut App| {
        let mut jobs = Vec::new();
        for fx in app.world_mut().resource_mut::<VfxScene>().instances_mut() {
            fx.drain_jobs(&mut jobs);
        }
        jobs
    };
    assert!(!drain(&mut app).is_empty());
    app.world_mut().entity_mut(host).insert(Transform {
        translation: Vec3::X * 7.0,
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        ..Default::default()
    });
    app.update();
    let jobs = drain(&mut app);
    assert!(!jobs.is_empty());
    for job in jobs {
        assert!((Vec3::from_array(job.position) - Vec3::X * 6.0).length() < 1e-5);
        assert!((Vec3::from_array(job.velocity) - Vec3::NEG_X).length() < 1e-5);
    }
    for _ in 0..3 {
        app.update();
    }
    assert!(app.world().get_entity(host).is_ok());
    assert!(
        app.world()
            .resource::<VfxScene>()
            .instances()
            .all(|fx| !fx.is_active())
    );
}
