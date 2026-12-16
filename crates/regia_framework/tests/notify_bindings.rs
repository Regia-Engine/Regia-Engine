// SPDX-License-Identifier: MPL-2.0
//! Acceptance checks for notify bindings (ADR-11403); deterministic clocks, no GPU.
#![cfg(feature = "client")]
use regia_animation::clip::{AnimationClip, ClipStep, Notify};
use regia_animation::events::AnimNotify;
use regia_app::{App, enable_fixed_step};
use regia_audio::{Audio, AudioPlugin, AudioSettings, SoundAsset, SoundAssets, SoundClip};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_framework::notify_bindings::{
    NotifyAction, NotifyAuthority, NotifyBindings, NotifyBindingsPlugin, NotifyMap, NotifyMaps, NotifyRow,
    NotifyRuntime,
};
use regia_scene::{GlobalTransform, Transform};

fn app(action: NotifyAction) -> (App, Entity) {
    let mut app = App::new();
    enable_fixed_step(&mut app, 60.0);
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_plugins((AudioPlugin, NotifyBindingsPlugin));
    let mut sounds = SoundAssets::default();
    let clip = SoundClip::new(vec![0.1; 480], 48_000).expect("clip");
    sounds.add("swing", SoundAsset::from_clip(&clip));
    app.insert_resource(sounds);
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", NotifyMap::new(vec![NotifyRow::new("Swing*", action)]))
        .expect("map");
    let rig = app
        .world_mut()
        .spawn((NotifyBindings { map: "test".into() }, GlobalTransform::IDENTITY))
        .id();
    (app, rig)
}
fn fire(app: &mut App, rig: Entity, name: &str) {
    app.world_mut().write_message(AnimNotify {
        entity: rig,
        name: name.into(),
        payload: Some("42".into()),
    });
}
fn clip_notifies(app: &mut App, rig: Entity, clip: &AnimationClip, step: ClipStep) {
    let mut fired = Vec::new();
    clip.notifies_in_step(&step, false, &mut fired);
    for notify in fired {
        app.world_mut().write_message(AnimNotify {
            entity: rig,
            name: notify.name,
            payload: notify.payload,
        });
    }
}
#[test]
fn notify_map_sound_row_plays_once_per_notify() {
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    });
    let mut clip = AnimationClip::empty("loop", 1.0);
    clip.notifies.push(Notify {
        time: 0.25,
        name: "Swing".into(),
        payload: None,
        duration: None,
    });
    clip_notifies(
        &mut app,
        rig,
        &clip,
        ClipStep {
            prev: 0.0,
            time: 0.0,
            loops: 3,
        },
    );
    app.update();
    app.update();
    assert_eq!(app.world().resource::<Audio>().played_count(), 3);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[0], 3);
}
#[test]
fn notify_map_vfx_attaches_to_socket() {
    use regia_animation::pose::translated;
    use regia_animation::{Skeleton, SkinnedMesh};
    use regia_vfx::VfxScene;
    use regia_vfx::scene::VfxLibrary;
    use std::sync::Arc;
    let (mut app, rig) = app(NotifyAction::Vfx {
        system: "sparks".into(),
        attach: true,
    });
    let skeleton = Arc::new(
        Skeleton::from_local_bind(vec!["hand_r".into()], vec![None], vec![translated(Vec3::ZERO)])
            .expect("skeleton"),
    );
    let position = Vec3::new(2.0, 3.0, 4.0);
    let hand = app
        .world_mut()
        .spawn(GlobalTransform(
            Transform::from_translation(position).compute_affine(),
        ))
        .id();
    app.world_mut()
        .entity_mut(rig)
        .insert(SkinnedMesh::new(skeleton, vec![hand]));
    let mut map = NotifyMap::new(vec![NotifyRow::new(
        "Swing*",
        NotifyAction::Vfx {
            system: "sparks".into(),
            attach: true,
        },
    )]);
    map.rows[0].socket = Some("hand_r".into());
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", map)
        .expect("map");
    let mut lib = VfxLibrary::new();
    let mut def = regia_vfx::combat::hit_metal(&regia_vfx::VfxMedium::earth());
    def.name = "sparks".into();
    lib.add(def).expect("vfx");
    app.insert_resource(VfxScene::new(lib));
    fire(&mut app, rig, "Swing");
    app.update();
    let id = app
        .world()
        .resource::<VfxScene>()
        .instances()
        .next()
        .expect("instance")
        .id();
    assert!(
        app.world()
            .resource::<VfxScene>()
            .instance(id)
            .expect("vfx")
            .origin()
            .distance(position)
            < 0.001
    );
    // A one-shot can stop spawning while its particles still live. Keep following
    // the socket until the scene retires its instance, including that tail.
    app.world_mut()
        .resource_mut::<VfxScene>()
        .instance_mut(id)
        .expect("tail")
        .stop();
    let moved = position + Vec3::X;
    *app.world_mut().get_mut::<GlobalTransform>(hand).expect("hand") =
        GlobalTransform(Transform::from_translation(moved).compute_affine());
    app.update();
    assert!(
        app.world()
            .resource::<VfxScene>()
            .instance(id)
            .expect("attached")
            .origin()
            .distance(moved)
            < 0.001
    );
}
#[test]
fn notify_map_lod_skips_far_tier() {
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    });
    let mut map = NotifyMap::new(vec![NotifyRow::new(
        "Swing*",
        NotifyAction::Sound {
            event: "swing".into(),
            bus: None,
        },
    )]);
    map.rows[0].lod_max = Some(1);
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", map)
        .expect("map");
    use regia_animation::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_locomotion};
    use regia_animation::{
        CrowdAgentDesc, CrowdAnimation, CrowdAnimator, CrowdArchetype, CrowdMember, CrowdSettings,
    };
    use std::sync::Arc;
    let skeleton = demo_humanoid(&DemoRig::default()).expect("crowd skeleton");
    let clips = demo_locomotion(&skeleton, &DemoGait::standard());
    let base = CrowdArchetype::new("notify-crowd", Arc::new(skeleton), clips).expect("archetype");
    let mut crowd = CrowdAnimator::new(CrowdSettings::default());
    let archetype = crowd.add_archetype(base);
    let agent = crowd
        .add_agent(CrowdAgentDesc {
            archetype,
            position: Vec3::X * 10000.0,
            ..Default::default()
        })
        .expect("crowd agent");
    crowd.set_viewer(Some(Vec3::ZERO));
    crowd.step();
    assert_eq!(crowd.agent_state(agent).expect("state").tier, 2);
    app.insert_resource(CrowdAnimation(crowd));
    app.world_mut().entity_mut(rig).insert(CrowdMember {
        agent,
        drive_transform: false,
    });
    fire(&mut app, rig, "Swing");
    app.update();
    app.update();
    assert_eq!(app.world().resource::<Audio>().played_count(), 0);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.lod, 1);
}
#[test]
fn notify_map_large_step_no_loss() {
    let (mut app, rig) = app(NotifyAction::Event { name: "hit".into() });
    let mut clip = AnimationClip::empty("swing", 1.0);
    for (time, name) in [(0.1, "Swing1"), (0.2, "Swing2"), (0.4, "Swing3")] {
        clip.notifies.push(Notify {
            time,
            name: name.into(),
            payload: None,
            duration: None,
        });
    }
    clip_notifies(
        &mut app,
        rig,
        &clip,
        ClipStep {
            prev: 0.0,
            time: 0.5,
            loops: 0,
        },
    );
    app.update();
    app.update();
    app.update();
    let rt = app.world().resource::<NotifyRuntime>();
    let names: Vec<_> = rt.log.iter().map(|r| r.notify.as_str()).collect();
    assert_eq!(names, ["Swing1", "Swing2", "Swing3"]);
    assert_eq!(rt.stats.triggered[4], 3);
}
#[test]
fn notify_map_footstep_equivalence() {
    use regia_audio::{FootstepBank, FootstepSet};
    use regia_framework::footsteps::{FootstepPlugin, FootstepWalker};
    fn walk(bound: bool) -> Vec<regia_audio::FootstepPlay> {
        let (mut app, rig) = app(NotifyAction::Sound {
            event: "footstep_bank".into(),
            bus: None,
        });
        let map = NotifyMap::new(vec![NotifyRow::new(
            "Footstep*",
            NotifyAction::Sound {
                event: "footstep_bank".into(),
                bus: None,
            },
        )]);
        app.world_mut()
            .resource_mut::<NotifyMaps>()
            .insert("test", map)
            .expect("map");
        let mut bank = FootstepBank::new();
        bank.sets.insert(
            bank.default_surface.clone(),
            FootstepSet::new(vec!["swing".to_string()]),
        );
        app.insert_resource(bank);
        app.add_plugins(regia_scene::ScenePlugin);
        app.add_plugins(FootstepPlugin);
        enable_fixed_step(&mut app, 2.0);
        app.world_mut().entity_mut(rig).insert((
            Transform::IDENTITY,
            FootstepWalker {
                weight_kg: 90.0,
                foot_offset_m: 0.1,
                ..Default::default()
            },
        ));
        if !bound {
            app.world_mut().entity_mut(rig).remove::<NotifyBindings>();
        }
        let mut clip = AnimationClip::empty("walk", 1.0);
        clip.notifies = vec![
            Notify {
                time: 0.25,
                name: "Footstep_L".into(),
                payload: None,
                duration: None,
            },
            Notify {
                time: 0.75,
                name: "Footstep_R".into(),
                payload: None,
                duration: None,
            },
        ];
        for (i, step) in [
            ClipStep {
                prev: 0.0,
                time: 0.5,
                loops: 0,
            },
            ClipStep {
                prev: 0.5,
                time: 0.0,
                loops: 1,
            },
            ClipStep {
                prev: 0.0,
                time: 0.5,
                loops: 0,
            },
        ]
        .into_iter()
        .enumerate()
        {
            *app.world_mut().get_mut::<Transform>(rig).expect("walker") =
                Transform::from_translation(Vec3::new(i as f32 * 0.7, 1.0, 0.0));
            clip_notifies(&mut app, rig, &clip, step);
            app.update();
        }
        app.update();
        assert_eq!(
            app.world().resource::<Audio>().played_count(),
            3,
            "both installed consumers still play once"
        );
        app.world().resource::<FootstepBank>().recent().cloned().collect()
    }
    assert_eq!(walk(true), walk(false));
}
#[test]
fn notify_map_event_fixed_step_only() {
    use regia_app::{FixedUpdate, PostUpdate};
    use regia_ecs::ecs::message::{MessageCursor, Messages};
    use regia_framework::notify_bindings::NotifyGameplayEvent;
    let (mut app, rig) = app(NotifyAction::Event { name: "hit".into() });
    let mut cursor = MessageCursor::<NotifyGameplayEvent>::default();
    fire(&mut app, rig, "Swing");
    app.world_mut().run_schedule(PostUpdate);
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        0
    );
    app.world_mut().run_schedule(FixedUpdate);
    let events: Vec<_> = cursor
        .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload.as_deref(), Some("42"));
    #[cfg(feature = "net")]
    {
        app.insert_resource(regia_net::NetMode::Client);
        app.world_mut()
            .entity_mut(rig)
            .insert(regia_net::NetRole::Predicted);
    }
    #[cfg(not(feature = "net"))]
    app.insert_resource(NotifyAuthority(false));
    fire(&mut app, rig, "Swing");
    app.world_mut().run_schedule(PostUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        0
    );
}

#[test]
fn notify_map_filters_caps_and_payloads_are_observable() {
    use regia_framework::notify_bindings::NotifyView;
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    });
    let mut row = NotifyRow::new(
        "Swing*",
        NotifyAction::Sound {
            event: "swing".into(),
            bus: None,
        },
    );
    row.cooldown = 1.0;
    row.max_distance = Some(10.0);
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", NotifyMap::new(vec![row]))
        .expect("map");
    app.insert_resource(NotifyView(Vec3::X * 11.0));
    fire(&mut app, rig, "Swing");
    app.update();
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.distance, 1);
    app.insert_resource(NotifyView(Vec3::ZERO));
    fire(&mut app, rig, "Swing");
    fire(&mut app, rig, "Swing");
    app.update();
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.cooldown, 1);
    let row = NotifyRow::new(
        "Swing*",
        NotifyAction::Sound {
            event: "swing".into(),
            bus: None,
        },
    );
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", NotifyMap::new(vec![row]))
        .expect("map");
    app.world_mut().resource_mut::<NotifyRuntime>().caps[0] = 1;
    fire(&mut app, rig, "Swing");
    fire(&mut app, rig, "Swing");
    app.update();
    app.update();
    let rt = app.world().resource::<NotifyRuntime>();
    assert_eq!(rt.stats.cap, 1);
    assert_eq!(rt.stats.triggered[0], 2);
    assert_eq!(rt.log.back().expect("record").payload.as_deref(), Some("42"));
    assert_eq!(app.world().resource::<Audio>().played_count(), 2);
}
#[test]
fn notify_map_default_multiple_matches_and_missing_socket() {
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    });
    let sound = NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    };
    let mut missing = NotifyRow::new("Swing", sound.clone());
    missing.socket = Some("missing".into());
    let map = NotifyMap::new(vec![
        NotifyRow::new("Swing*", sound.clone()),
        NotifyRow::new("Swing", sound),
        missing,
    ]);
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", map)
        .expect("map");
    app.world_mut().resource_mut::<NotifyMaps>().default = Some("test".into());
    app.world_mut().entity_mut(rig).remove::<NotifyBindings>();
    fire(&mut app, rig, "Swing");
    app.update();
    app.update();
    assert_eq!(app.world().resource::<Audio>().played_count(), 2);
    let rt = app.world().resource::<NotifyRuntime>();
    assert_eq!(rt.stats.unavailable, 1);
    assert_eq!(
        rt.log.iter().map(|r| r.row.expect("row")).collect::<Vec<_>>(),
        [0, 1, 2]
    );
}
#[test]
fn notify_map_validates_new_family_and_nested_payloads() {
    use regia_framework::notify_bindings::notify_map_schema_fingerprint;
    let text = include_str!("../../../docs/formats/corpus/notify-map/v1.ron");
    // The fuzz registry packages the frozen copy inside regia_agent; both files must stay byte-identical.
    assert_eq!(
        text,
        include_str!("../../regia_agent/tests/fixtures/format-corpus/notify-map/v1.ron")
    );
    let map = NotifyMap::from_ron(text).expect("corpus");
    assert_eq!(
        NotifyMap::from_ron(&map.to_ron().expect("serialize")).expect("reload"),
        map
    );
    for invalid in [
        text.replace("format_version: 1", "format_version: 2"),
        text.replace("project_down_m: 0.5", "project_down_m: -1.0"),
        text.replace("system: \"dust\"", "typo: \"dust\""),
        text.replace("match: \"Swing*\"", "match: \"Sw*ing\""),
    ] {
        assert!(NotifyMap::from_ron(&invalid).is_err());
    }
    for body in [
        "rows: []",
        "rows: {\"future\": 1}",
        "rows: \"new layout\"",
        "future_field: true",
    ] {
        let text = format!("(format_version: 2, {body})");
        let error = NotifyMap::from_ron(&text).expect_err("newer format").to_string();
        assert!(error.contains("unsupported format_version 2"), "{error}");
    }
    let row = NotifyRow::new("Hit", NotifyAction::Event { name: "hit".into() });
    let mut map = NotifyMap::new(vec![row]);
    map.rows[0].lod_max = Some(1);
    assert!(map.validate().is_err(), "local LOD must not change gameplay");
    let fingerprint = notify_map_schema_fingerprint();
    for field in [
        "event",
        "bus",
        "system",
        "attach",
        "decal",
        "project_down_m",
        "preset",
        "radius",
        "name",
    ] {
        assert!(fingerprint.contains(field), "missing {field} in {fingerprint}");
    }
    println!("notify-map fingerprint: {fingerprint}");
}
#[cfg(feature = "net")]
#[test]
fn notify_map_network_client_and_prediction_replay_never_emit_gameplay() {
    use regia_app::{FixedUpdate, PostUpdate};
    use regia_ecs::ecs::message::{MessageCursor, Messages};
    use regia_framework::notify_bindings::NotifyGameplayEvent;
    use regia_net::{NetMode, NetRole};
    let (mut app, rig) = app(NotifyAction::Event { name: "hit".into() });
    app.insert_resource(NetMode::Client);
    app.world_mut().entity_mut(rig).insert(NetRole::Predicted);
    let mut cursor = MessageCursor::<NotifyGameplayEvent>::default();
    for _ in 0..3 {
        fire(&mut app, rig, "Swing");
        app.world_mut().run_schedule(PostUpdate);
        app.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        0
    );
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.authority, 3);
    app.insert_resource(NetMode::ListenServer);
    app.world_mut().entity_mut(rig).insert(NetRole::Authority);
    fire(&mut app, rig, "Swing");
    app.world_mut().run_schedule(PostUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        1
    );
}

#[test]
fn animation_plugin_routes_looping_clips_without_double_delivery() {
    use regia_animation::pose::translated;
    use regia_animation::{AnimationPlugin, Animator, Skeleton, SkinnedMesh};
    use std::sync::Arc;
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    });
    app.add_plugins(AnimationPlugin);
    let skeleton = Arc::new(
        Skeleton::from_local_bind(vec!["root".into()], vec![None], vec![translated(Vec3::ZERO)])
            .expect("skeleton"),
    );
    let hand = app
        .world_mut()
        .spawn((Transform::IDENTITY, GlobalTransform::IDENTITY))
        .id();
    let mut clip = AnimationClip::empty("loop", 1.0);
    clip.notifies.push(Notify {
        time: 0.25,
        name: "Swing".into(),
        payload: None,
        duration: None,
    });
    app.world_mut().entity_mut(rig).insert((
        Transform::IDENTITY,
        SkinnedMesh::new(skeleton, vec![hand]),
        Animator::single(clip, true),
    ));
    for _ in 0..181 {
        app.update();
    }
    assert_eq!(app.world().resource::<Audio>().played_count(), 3);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[0], 3);
}

#[test]
fn notify_map_event_budget_is_independent_of_cosmetics_and_rechecks_authority() {
    use regia_app::{FixedUpdate, PostUpdate};
    use regia_ecs::ecs::message::{MessageCursor, Messages};
    use regia_framework::notify_bindings::NotifyGameplayEvent;
    let (mut app, rig) = app(NotifyAction::Event { name: "hit".into() });
    let map = NotifyMap::new(vec![
        NotifyRow::new(
            "Swing*",
            NotifyAction::Sound {
                event: "swing".into(),
                bus: None,
            },
        ),
        NotifyRow::new("Swing*", NotifyAction::Event { name: "hit".into() }),
    ]);
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", map)
        .expect("map");
    app.world_mut().resource_mut::<NotifyRuntime>().caps[0] = 0;
    fire(&mut app, rig, "Swing");
    app.world_mut().run_schedule(PostUpdate);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.cap, 1);
    app.insert_resource(NotifyAuthority(false));
    app.world_mut().run_schedule(FixedUpdate);
    let mut cursor = MessageCursor::<NotifyGameplayEvent>::default();
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        0
    );
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.authority, 1);
    app.insert_resource(NotifyAuthority(true));
    fire(&mut app, rig, "Swing");
    app.world_mut().run_schedule(PostUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        1
    );
}

#[test]
fn notify_map_decal_uses_existing_prefabs_and_projects_to_physics() {
    use regia_physics::{Collider, ColliderShape, PhysicsPlugin, RigidBody};
    use regia_vfx::{DecalLibrary, DecalPool};
    let (mut app, rig) = app(NotifyAction::Decal {
        decal: "scorch".into(),
        project_down_m: 2.0,
    });
    app.add_plugins(PhysicsPlugin);
    app.insert_resource(DecalLibrary::builtin());
    app.insert_resource(DecalPool::new(8));
    app.world_mut().spawn((
        Transform::from_translation(-Vec3::Y * 0.5),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            ..Default::default()
        },
    ));
    *app.world_mut().get_mut::<GlobalTransform>(rig).expect("rig") =
        GlobalTransform(Transform::from_translation(Vec3::Y).compute_affine());
    app.update();
    app.update();
    fire(&mut app, rig, "Swing");
    app.update();
    let pool = app.world().resource::<DecalPool>();
    assert_eq!(pool.len(), 1);
    assert!(pool.decals()[0].position.length() < 0.001);
    assert!((pool.decals()[0].rotation * Vec3::Z).distance(Vec3::Y) < 0.001);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[2], 1);
}
#[test]
fn notify_map_decal_from_a_position_inside_the_floor_lands_on_the_top_face() {
    use regia_physics::{Collider, ColliderShape, PhysicsPlugin, RigidBody};
    use regia_vfx::{DecalLibrary, DecalPool};
    let (mut app, rig) = app(NotifyAction::Decal {
        decal: "scorch".into(),
        project_down_m: 2.0,
    });
    app.add_plugins(PhysicsPlugin);
    app.insert_resource(DecalLibrary::builtin());
    app.insert_resource(DecalPool::new(8));
    app.world_mut().spawn((
        Transform::from_translation(-Vec3::Y * 0.5),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            ..Default::default()
        },
    ));
    // A contact point 2 cm below the floor's top face, deeper than the raycast's start slop.
    *app.world_mut().get_mut::<GlobalTransform>(rig).expect("rig") =
        GlobalTransform(Transform::from_translation(-Vec3::Y * 0.02).compute_affine());
    app.update();
    app.update();
    fire(&mut app, rig, "Swing");
    app.update();
    let pool = app.world().resource::<DecalPool>();
    assert_eq!(pool.len(), 1);
    let decal = &pool.decals()[0];
    assert!(decal.position.length() < 0.001, "decal at {:?}", decal.position);
    assert!((decal.rotation * Vec3::Z).distance(Vec3::Y) < 0.001);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[2], 1);
}
#[test]
fn notify_map_camera_shake_emits_the_spatial_preset() {
    use regia_ecs::ecs::message::{MessageCursor, Messages};
    use regia_framework::camera::sensor::ShakeEmit;
    let (mut app, rig) = app(NotifyAction::CameraShake {
        preset: "impact".into(),
        radius: 10.0,
    });
    app.add_message::<ShakeEmit>();
    fire(&mut app, rig, "Swing");
    app.update();
    let mut cursor = MessageCursor::<ShakeEmit>::default();
    let emits: Vec<_> = cursor
        .read(app.world().resource::<Messages<ShakeEmit>>())
        .collect();
    assert_eq!(emits.len(), 1);
    assert_eq!(emits[0].origin, Some(Vec3::ZERO));
    assert_eq!(emits[0].falloff_radius_m, 10.0);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[3], 1);
}

#[test]
fn notify_map_sound_cue_honors_the_row_bus_override() {
    use regia_audio::{CueEntry, SoundCue};
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "cue".into(),
        bus: Some("Master".into()),
    });
    let asset = app
        .world()
        .resource::<SoundAssets>()
        .by_name("swing")
        .expect("asset")
        .clone();
    let mut cue = SoundCue::new("cue", vec![CueEntry { asset, weight: 1.0 }]);
    cue.bus = Some("missing_authored_bus".into());
    app.world_mut().resource_mut::<Audio>().register_cue(cue);
    fire(&mut app, rig, "Swing");
    app.update();
    app.update();
    assert_eq!(app.world().resource::<Audio>().played_count(), 1);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[0], 1);
}

#[test]
fn notify_map_sound_rejected_by_the_mixer_is_unavailable_and_spends_no_cooldown_or_cap() {
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "swing".into(),
        bus: Some("missing_row_bus".into()),
    });
    let mut row = NotifyRow::new(
        "Swing*",
        NotifyAction::Sound {
            event: "swing".into(),
            bus: Some("missing_row_bus".into()),
        },
    );
    row.cooldown = 10.0;
    let mut ok = row.clone();
    ok.action = NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    };
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", NotifyMap::new(vec![row, ok]))
        .expect("map");
    app.world_mut().resource_mut::<NotifyRuntime>().caps[0] = 1;
    fire(&mut app, rig, "Swing");
    app.update();
    app.update();
    fire(&mut app, rig, "Swing");
    app.update();
    app.update();
    let rt = app.world().resource::<NotifyRuntime>();
    let outcomes = rt.log.iter().map(|r| r.outcome.as_str()).collect::<Vec<_>>();
    // The rejected row never starts its cooldown, so the second notify retries it; the
    // accepted row still fits the one-sound cap because the rejection spent none of it.
    assert_eq!(outcomes, ["unavailable", "triggered", "unavailable", "cooldown"]);
    assert_eq!(rt.stats.triggered[0], 1);
    assert_eq!(rt.stats.unavailable, 2);
    assert_eq!(rt.stats.cap, 0);
    assert_eq!(app.world().resource::<Audio>().played_count(), 1);
}

#[test]
fn notify_map_fixed_delivery_caps_a_backlog_from_frames_without_ticks() {
    use regia_app::{FixedUpdate, PostUpdate};
    use regia_ecs::ecs::message::{MessageCursor, Messages};
    use regia_framework::notify_bindings::NotifyGameplayEvent;
    let (mut app, rig) = app(NotifyAction::Event { name: "hit".into() });
    app.world_mut().resource_mut::<NotifyRuntime>().caps[4] = 1;
    for _ in 0..3 {
        fire(&mut app, rig, "Swing");
        app.world_mut().run_schedule(PostUpdate);
    }
    let mut cursor = MessageCursor::<NotifyGameplayEvent>::default();
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        0
    );
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        1
    );
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .count(),
        0
    );
    let rt = app.world().resource::<NotifyRuntime>();
    assert_eq!(rt.stats.cap, 2);
    assert_eq!(
        rt.log.iter().map(|r| r.outcome.as_str()).collect::<Vec<_>>(),
        ["triggered", "cap", "cap"]
    );
}

#[test]
fn notify_map_distance_uses_the_synced_listener_without_host_glue() {
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    });
    let mut row = NotifyRow::new(
        "Swing*",
        NotifyAction::Sound {
            event: "swing".into(),
            bus: None,
        },
    );
    row.max_distance = Some(10.0);
    app.world_mut()
        .resource_mut::<NotifyMaps>()
        .insert("test", NotifyMap::new(vec![row]))
        .expect("map");
    let listener = app
        .world_mut()
        .spawn((
            regia_audio::AudioListener::default(),
            GlobalTransform(Transform::from_translation(Vec3::X * 11.0).compute_affine()),
        ))
        .id();
    fire(&mut app, rig, "Swing");
    app.update();
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.distance, 1);
    *app.world_mut()
        .get_mut::<GlobalTransform>(listener)
        .expect("listener") = GlobalTransform::IDENTITY;
    fire(&mut app, rig, "Swing");
    app.update();
    app.update();
    assert_eq!(app.world().resource::<Audio>().played_count(), 1);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[0], 1);
}

#[test]
fn notify_map_public_agent_edits_are_atomic_undoable_and_report_fixed_actions() {
    use regia_framework::notify_bindings::NotifyGameplayEvent;
    use regia_test_utils::regia::agent::{AgentSettings, LocalReply, call_local};
    use serde_json::{Value, json};

    fn rpc(app: &mut App, method: &str, params: Value) -> Value {
        match call_local(app.world_mut(), method, params, Some("notify-bindings-test")) {
            LocalReply::Done(result) => result.expect("successful public agent request"),
            LocalReply::Pending(_) => panic!("notify binding methods must answer synchronously"),
        }
    }

    let root = regia_test_utils::unique_temp_dir("notify-bindings-public-agent");
    std::fs::create_dir_all(&root).expect("temporary project");
    let mut app = App::new();
    enable_fixed_step(&mut app, 60.0);
    app.insert_resource(AgentSettings {
        project_dir: Some(root.clone()),
    });
    app.add_plugins(NotifyBindingsPlugin);
    let asset = "anim/hero.notifymap.ron";
    let map = NotifyMap::new(vec![NotifyRow::new(
        "Swing*",
        NotifyAction::Event {
            name: "strike".into(),
        },
    )]);
    rpc(
        &mut app,
        "anim.notify_map_edit",
        json!({"asset":asset,"edit":{"op":"set","ron":map.to_ron().expect("map text")}}),
    );
    let original = std::fs::read(root.join(asset)).expect("published map");
    let read = rpc(
        &mut app,
        "anim.notify_map_get",
        json!({"asset":"anim\\hero.notifymap.ron"}),
    );
    assert_eq!(read["asset"], asset);
    assert_eq!(read["map"]["rows"].as_array().expect("rows").len(), 1);
    rpc(
        &mut app,
        "anim.notify_map_edit",
        json!({"asset":asset,"edit":{"op":"add_row","row":NotifyRow::new("Jump", NotifyAction::Event {name:"jump".into()})}}),
    );
    let before_invalid = std::fs::read(root.join(asset)).expect("two-row map");
    let invalid = call_local(
        app.world_mut(),
        "anim.notify_map_edit",
        json!({"asset":asset,"edit":{"op":"set_row","index":0,"row":{"match":"Sw*ing","action":{"Event":{"name":"invalid"}}}}}),
        Some("notify-bindings-test"),
    );
    match invalid {
        LocalReply::Done(Err(error)) => {
            assert_eq!(
                error.data.expect("structured error")["error_code"],
                "notify_map_invalid"
            );
        }
        other => panic!("invalid edit must fail through the protocol: {other:?}"),
    }
    assert_eq!(
        std::fs::read(root.join(asset)).expect("unchanged file"),
        before_invalid
    );
    rpc(
        &mut app,
        "anim.notify_map_edit",
        json!({"asset":asset,"edit":{"op":"undo"}}),
    );
    assert_eq!(std::fs::read(root.join(asset)).expect("exact undo"), original);
    let preview = rpc(
        &mut app,
        "anim.notify_map_edit",
        json!({"asset":asset,"dry_run":true,"edit":{"op":"remove_row","index":0}}),
    );
    assert_eq!(preview["saved"], false);
    assert_eq!(
        std::fs::read(root.join(asset)).expect("dry run preserves file"),
        original
    );
    rpc(
        &mut app,
        "anim.notify_map_edit",
        json!({"asset":asset,"edit":{"op":"set_default"}}),
    );
    assert_eq!(rpc(&mut app, "anim.notify_map_get", json!({}))["default"], asset);
    let rig = app.world_mut().spawn_empty().id();
    rpc(
        &mut app,
        "scene.add_component",
        json!({"entity":rig.to_bits(),"component":"NotifyBindings","value":{"map":asset}}),
    );
    assert_eq!(
        app.world()
            .get::<NotifyBindings>(rig)
            .expect("reflected binding")
            .map,
        asset
    );
    app.world_mut().write_message(AnimNotify {
        entity: rig,
        name: "Swing1".into(),
        payload: Some("sword17".into()),
    });
    app.world_mut().run_schedule(regia_app::PostUpdate);
    let pending = rpc(
        &mut app,
        "anim.notify_log",
        json!({"entity":rig.to_bits(),"frames":120}),
    );
    assert_eq!(pending["log"][0]["outcome"], "pending");
    let mut cursor = regia_ecs::ecs::message::MessageCursor::<NotifyGameplayEvent>::default();
    assert_eq!(cursor.read(app.world().resource()).count(), 0);
    app.world_mut().run_schedule(regia_app::FixedUpdate);
    let events: Vec<_> = cursor.read(app.world().resource()).cloned().collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].name, "strike");
    assert_eq!(events[0].payload.as_deref(), Some("sword17"));
    let delivered = rpc(
        &mut app,
        "anim.notify_log",
        json!({"entity":rig.to_bits(),"frames":120}),
    );
    assert_eq!(delivered["log"][0]["outcome"], "triggered");
    assert_eq!(delivered["log"][0]["payload"], "sword17");
    rpc(
        &mut app,
        "anim.notify_map_edit",
        json!({"asset":asset,"edit":{"op":"undo"}}),
    );
    assert!(app.world().resource::<NotifyMaps>().default.is_none());
    rpc(
        &mut app,
        "anim.notify_map_edit",
        json!({"asset":asset,"edit":{"op":"undo"}}),
    );
    assert!(app.world().resource::<NotifyMaps>().get(asset).is_none());
    assert!(!root.join(asset).exists());
    drop(app);
    std::fs::remove_dir_all(root).expect("temporary project cleanup");
}

#[test]
fn notify_map_authored_montage_points_and_window_openings_deliver_once() {
    use regia_animation::montage_player::{MontageEvent, MontageEventKind, MontageId};
    use regia_ecs::ecs::message::{MessageCursor, Messages};
    use regia_framework::notify_bindings::NotifyGameplayEvent;
    let (mut app, rig) = app(NotifyAction::Event { name: "hit".into() });
    app.add_message::<MontageEvent>();
    for kind in [
        MontageEventKind::Notify {
            name: "SwingPoint".into(),
            payload: Some("point payload".into()),
        },
        MontageEventKind::WindowBegin {
            name: "SwingWindow".into(),
            payload: Some("window payload".into()),
        },
        MontageEventKind::WindowEnd {
            name: "SwingWindow".into(),
            interrupted: false,
        },
        MontageEventKind::BranchPoint {
            name: "SwingBranch".into(),
        },
    ] {
        app.world_mut().write_message(MontageEvent {
            entity: rig,
            id: MontageId(1),
            montage: "attack".into(),
            kind,
        });
    }
    app.world_mut().run_schedule(regia_app::PostUpdate);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[4], 0);
    assert!(app.world().resource::<Messages<NotifyGameplayEvent>>().is_empty());
    app.world_mut().run_schedule(regia_app::FixedUpdate);
    let mut cursor = MessageCursor::<NotifyGameplayEvent>::default();
    let delivered: Vec<_> = cursor
        .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
        .map(|event| (event.notify.clone(), event.payload.clone()))
        .collect();
    assert_eq!(
        delivered,
        vec![
            ("SwingPoint".into(), Some("point payload".into())),
            ("SwingWindow".into(), Some("window payload".into())),
        ]
    );
    app.world_mut().run_schedule(regia_app::PostUpdate);
    app.world_mut().run_schedule(regia_app::FixedUpdate);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[4], 2);
    assert!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .next()
            .is_none()
    );
    assert!(app.world().resource::<Messages<AnimNotify>>().is_empty());

    // Both source streams use one frame budget, with clip records first.
    app.world_mut().resource_mut::<NotifyRuntime>().caps[4] = 1;
    fire(&mut app, rig, "SwingClip");
    app.world_mut().write_message(MontageEvent {
        entity: rig,
        id: MontageId(1),
        montage: "attack".into(),
        kind: MontageEventKind::Notify {
            name: "SwingCapped".into(),
            payload: None,
        },
    });
    app.world_mut().run_schedule(regia_app::PostUpdate);
    app.world_mut().run_schedule(regia_app::FixedUpdate);
    let names: Vec<_> = cursor
        .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
        .map(|event| event.notify.clone())
        .collect();
    assert_eq!(names, vec!["SwingClip".to_string()]);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.cap, 1);

    app.insert_resource(NotifyAuthority(false));
    app.world_mut().write_message(MontageEvent {
        entity: rig,
        id: MontageId(1),
        montage: "attack".into(),
        kind: MontageEventKind::Notify {
            name: "SwingDenied".into(),
            payload: None,
        },
    });
    app.world_mut().run_schedule(regia_app::PostUpdate);
    app.world_mut().run_schedule(regia_app::FixedUpdate);
    assert!(
        cursor
            .read(app.world().resource::<Messages<NotifyGameplayEvent>>())
            .next()
            .is_none()
    );
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.triggered[4], 3);
    assert_eq!(app.world().resource::<NotifyRuntime>().stats.authority, 1);
}

#[test]
fn notify_map_montage_ingress_does_not_republish_legacy_footsteps() {
    use regia_animation::montage_player::{MontageEvent, MontageEventKind, MontageId};
    use regia_audio::{FootstepBank, FootstepSet};
    use regia_ecs::ecs::message::Messages;
    use regia_framework::footsteps::{FootstepPlugin, FootstepWalker};
    let (mut app, rig) = app(NotifyAction::Sound {
        event: "swing".into(),
        bus: None,
    });
    app.add_message::<MontageEvent>().add_plugins(FootstepPlugin);
    let mut bank = FootstepBank::new();
    bank.notify_prefix = "Swing".into();
    bank.default_surface = "surface".into();
    bank.sets
        .insert("surface".into(), FootstepSet::new(vec!["swing".to_string()]));
    app.insert_resource(bank);
    app.world_mut().entity_mut(rig).insert(FootstepWalker::default());
    for mapped in [true, false] {
        if !mapped {
            app.world_mut().entity_mut(rig).remove::<NotifyBindings>();
        }
        app.world_mut().write_message(MontageEvent {
            entity: rig,
            id: MontageId(1),
            montage: "attack".into(),
            kind: MontageEventKind::Notify {
                name: "Swing".into(),
                payload: None,
            },
        });
        app.world_mut().run_schedule(regia_app::PostUpdate);
        // A manually driven PostUpdate queues sounds; the normal Update drain is not run here.
        app.world_mut().resource_mut::<Audio>().drain();
        assert_eq!(app.world().resource::<Audio>().played_count(), 1);
        assert_eq!(app.world().resource::<FootstepBank>().played(), 0);
        assert!(app.world().resource::<Messages<AnimNotify>>().is_empty());
    }
}
