// SPDX-License-Identifier: MPL-2.0
//! Rendering and ECS publishing acceptance tests for re-meshed cloth tearing (ADR-17299):
//! changing topology through `ClothSim` and `GarmentSim`, and a dynamic GPU index/vertex buffer
//! with zero steady-state allocations or re-uploads.

#![cfg(feature = "client")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use regia_animation::components::spawn_skeleton;
use regia_animation::prelude::*;
use regia_animation::skeleton::LocalBind;
use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_ecs::ecs::system::RunSystemOnce;
use regia_framework::cloth::garment::{GarmentSim, GarmentState};
use regia_framework::cloth::{ClothGluePlugin, ClothGlueState, ClothRemeshTear, ClothSim};
use regia_physics::cloth::asset::{ClothSource, MapData, MeshRef, SimMeshInput};
use regia_physics::cloth::garment::lod::{GarmentAsset, GarmentLayerMesh, GarmentMeshes};
use regia_physics::cloth::garment::{
    GarmentLayerSource, GarmentSolverChoice, GarmentSource, PatternRestKind, RestDihedralMode,
    default_xpbd_fallback,
};
use regia_physics::cloth::{ClothAsset, ClothSet, RemeshTearParams};
use regia_render::{
    Camera, CpuMaterial, CpuMesh, ExtractedFrame, FrameRenderer, LabVertex, MeshRenderer, RenderDevice,
};
use regia_scene::{GlobalTransform, Transform};

fn sheet_mesh(cols: u32, rows: u32, spacing: f32) -> SimMeshInput {
    let mut mesh = SimMeshInput::default();
    for r in 0..=rows {
        for c in 0..=cols {
            mesh.positions
                .push(Vec3::new(c as f32 * spacing, r as f32 * spacing, 0.0));
            mesh.uvs.push([c as f32 / cols as f32, r as f32 / rows as f32]);
            mesh.joints.push([0; 4]);
            mesh.weights.push([1.0, 0.0, 0.0, 0.0]);
        }
    }
    let stride = cols + 1;
    for r in 0..rows {
        for c in 0..cols {
            let i = r * stride + c;
            mesh.triangles.push([i, i + 1, i + stride]);
            mesh.triangles.push([i + 1, i + stride + 1, i + stride]);
        }
    }
    mesh
}

fn unlit() -> Arc<CpuMaterial> {
    Arc::new(CpuMaterial {
        base_color: [0.8, 0.2, 0.2, 1.0],
        unlit: true,
        double_sided: true,
        ..CpuMaterial::default()
    })
}

/// A `ClothSim` whose solver tears via remeshing publishes the updated vertices and triangle
/// indices to its `MeshRenderer`, emits `ClothRemeshTear` messages, and holds a steady `mesh_key`
/// with zero new `Arc` allocations once settled.
#[test]
fn cloth_sim_publishes_remeshed_torn_topology_and_emits_messages() {
    let mut app = App::new();
    app.add_plugins((
        regia_app::MinimalPlugins,
        regia_scene::ScenePlugin,
        AnimationPlugin,
        ClothGluePlugin,
    ));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));

    let mesh = sheet_mesh(6, 6, 0.1);
    let ron = r#"(format_version: 1, name: "tear_flag", sim_mesh: (source: "flag.glb", node: "Flag"),
            params: (substeps: 4, iterations: 1, gravity_scale: 0.0, stretch_compliance: 0.002, shear_compliance: 0.002))"#;
    let source = ClothSource::from_ron_str(ron).expect("parse");
    let asset = Arc::new(ClothAsset::cook(&source, &mesh, None, &[]).expect("cook"));

    let section = app
        .world_mut()
        .spawn((
            MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices: Vec::new(),
                    indices: Vec::new(),
                }),
                unlit(),
            ),
            Transform::IDENTITY,
        ))
        .id();
    let mut sim = ClothSim::new(asset);
    sim.section = Some(section);
    let cloth = app.world_mut().spawn((sim, Transform::IDENTITY)).id();

    // First couple of frames build the solver and publish the untorn section.
    for _ in 0..3 {
        app.update();
    }
    let solver_name = app
        .world()
        .get::<ClothGlueState>(cloth)
        .expect("state")
        .solver()
        .to_owned();
    let initial_verts = app
        .world()
        .get::<MeshRenderer>(section)
        .expect("renderer")
        .mesh
        .vertices
        .len();
    assert_eq!(initial_verts, 49);

    {
        let mut set = app.world_mut().resource_mut::<ClothSet>();
        let solver = set.get_mut(&solver_name).expect("solver");
        for i in (0..=6).chain(42..=48) {
            solver.pin(i).expect("pin");
        }
        solver
            .set_remesh_tear(Some(RemeshTearParams {
                enabled: true,
                toughness: 1.30,
                max_splits_per_step: 4,
                max_added_particles: 256,
                min_edge_length: 0.005,
                snap_fraction: 0.12,
                fallback_per_edge: true,
                max_fallback_per_step: 4,
            }))
            .expect("remesh");
    }

    let mut tear_messages = 0usize;
    let mut cursor = regia_ecs::ecs::message::MessageCursor::<ClothRemeshTear>::default();
    for _ in 0..50 {
        {
            let mut set = app.world_mut().resource_mut::<ClothSet>();
            let solver = set.get_mut(&solver_name).expect("solver");
            for i in 42..=48 {
                let pos = solver.particles()[i].position;
                solver
                    .set_position(i, pos + Vec3::new(0.005, 0.02, 0.0))
                    .expect("pull");
            }
        }
        app.update();
        let msgs = app.world().resource::<Messages<ClothRemeshTear>>();
        for msg in cursor.read(msgs) {
            assert_eq!(msg.entity, cloth);
            assert!(msg.topology_version > 0);
            tear_messages += 1;
        }
        if tear_messages >= 2 {
            break;
        }
    }
    assert!(tear_messages >= 2, "expected ClothRemeshTear ECS messages");

    let published = app
        .world()
        .get::<MeshRenderer>(section)
        .expect("renderer")
        .mesh
        .clone();
    assert!(
        published.vertices.len() > initial_verts,
        "published section mesh must include remesh-added vertices ({} <= {initial_verts})",
        published.vertices.len()
    );
    assert!(published.indices.len().is_multiple_of(3));
    assert!(!published.indices.is_empty());
    for &idx in &published.indices {
        assert!((idx as usize) < published.vertices.len());
    }
    let key = regia_render::mesh_key(&published);
    drop(published);

    // Steady state after tearing keeps the exact same aliased cache key.
    for _ in 0..10 {
        app.update();
        let cur = &app.world().get::<MeshRenderer>(section).expect("renderer").mesh;
        assert_eq!(regia_render::mesh_key(cur), key, "cache key must stay stable");
    }
}

/// A `GarmentSim` with remeshed tearing enabled publishes its updated split topology and emits
/// `ClothRemeshTear` messages.
#[test]
fn garment_sim_publishes_remeshed_torn_topology() {
    let mut app = App::new();
    app.add_plugins((
        regia_app::MinimalPlugins,
        regia_scene::ScenePlugin,
        AnimationPlugin,
        ClothGluePlugin,
    ));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));

    let skeleton = Arc::new(
        Skeleton::from_local_bind(
            vec!["root".into(), "pull".into()],
            vec![None, Some(0)],
            vec![
                LocalBind::default(),
                LocalBind {
                    translation: Vec3::new(0.0, 0.5, 0.0),
                    ..LocalBind::default()
                },
            ],
        )
        .expect("skeleton"),
    );
    let binding = spawn_skeleton(app.world_mut(), skeleton);
    let pull_joint = binding.joints[1];
    let owner = app.world_mut().spawn((Transform::IDENTITY, binding)).id();

    let mut mesh = sheet_mesh(5, 5, 0.1);
    for (i, pos) in mesh.positions.iter().enumerate() {
        if pos.y >= 0.49 {
            mesh.joints[i] = [1, 0, 0, 0];
            mesh.weights[i] = [1.0, 0.0, 0.0, 0.0];
        }
    }
    let mut source = GarmentSource {
        format_version: 1,
        name: "tear_garment".to_owned(),
        skeleton: None,
        solver: GarmentSolverChoice::Xpbd,
        model: None,
        layers: vec![GarmentLayerSource {
            name: "cloth".to_owned(),
            layer_index: 0,
            sim_mesh: MeshRef {
                source: "g.glb".to_owned(),
                node: "G".to_owned(),
            },
            render_mesh: None,
            layer_gap: 0.004,
            pattern_rest: PatternRestKind::RestMesh3d,
            rest_dihedrals: RestDihedralMode::Flat,
            maps: BTreeMap::from([(
                "pin".to_owned(),
                MapData::Sparse {
                    default: 0.0,
                    entries: (0..=5).chain(30..=35).map(|v| (v as u32, 1.0)).collect(),
                },
            )]),
            attach_slack: 0.0,
            attach_damping: 0.0,
            joint_pins: Vec::new(),
        }],
        stitches: Vec::new(),
        tets: None,
        collision: Default::default(),
        learned_params: Default::default(),
        xpbd_fallback: default_xpbd_fallback(),
        lods: Vec::new(),
    };
    source.xpbd_fallback.gravity_scale = 0.0;
    let meshes = GarmentMeshes {
        layers: vec![GarmentLayerMesh {
            sim: mesh,
            render: None,
        }],
        ..Default::default()
    };
    let asset = Arc::new(GarmentAsset::cook(&source, &meshes, None).expect("cook"));
    let section = app
        .world_mut()
        .spawn((
            MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices: Vec::new(),
                    indices: Vec::new(),
                }),
                unlit(),
            ),
            Transform::IDENTITY,
        ))
        .id();
    let mut sim = GarmentSim::new(asset);
    sim.skinned_mesh = Some(owner);
    sim.section = Some(section);
    sim.remesh_tear = Some(RemeshTearParams {
        enabled: true,
        toughness: 1.25,
        max_splits_per_step: 4,
        max_added_particles: 256,
        min_edge_length: 0.005,
        snap_fraction: 0.12,
        fallback_per_edge: true,
        max_fallback_per_step: 4,
    });
    let garment_entity = app.world_mut().spawn((sim, Transform::IDENTITY)).id();

    let mut tear_count = 0usize;
    let mut cursor = regia_ecs::ecs::message::MessageCursor::<ClothRemeshTear>::default();
    for frame in 0..60 {
        app.world_mut()
            .get_mut::<Transform>(pull_joint)
            .expect("joint")
            .translation = Vec3::new(0.01 * frame as f32, 0.5 + 0.025 * frame as f32, 0.0);
        app.update();
        let msgs = app.world().resource::<Messages<ClothRemeshTear>>();
        for msg in cursor.read(msgs) {
            if msg.entity == garment_entity {
                tear_count += 1;
            }
        }
        if tear_count >= 2 {
            break;
        }
    }
    assert!(tear_count >= 2, "expected GarmentSim remesh tears");
    let state = app.world().get::<GarmentState>(garment_entity).expect("state");
    let live_particles = state.preview().expect("preview").particle_count();
    let mesh_verts = app
        .world()
        .get::<MeshRenderer>(section)
        .expect("renderer")
        .mesh
        .vertices
        .len();
    assert_eq!(mesh_verts, live_particles);
    assert!(live_particles > 36);
}

/// GPU dynamic index/vertex buffer check: after initial upload and capacity growth for changing
/// cloth topology, further topology changes within capacity and steady-state frames perform zero
/// new GPU uploads and zero mesh-arena growth.
#[test]
fn dynamic_gpu_index_buffer_handles_changing_topology_without_steady_state_upload() {
    let device = match RenderDevice::headless() {
        Ok(d) => d,
        Err(err) => panic!("no headless GPU available: {err}"),
    };
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, regia_scene::ScenePlugin));

    let make_verts = |n: usize, offset: f32| -> Vec<LabVertex> {
        (0..n)
            .map(|i| {
                let x = (i % 8) as f32 * 0.1 + offset;
                let y = (i / 8) as f32 * 0.1;
                LabVertex::from_pos_normal_uv([x, y, 0.0], [0.0, 0.0, 1.0], [x, y])
            })
            .collect()
    };

    let mut cpu = Arc::new(CpuMesh {
        vertices: make_verts(16, 0.0),
        indices: vec![0, 1, 8, 1, 9, 8, 1, 2, 9, 2, 10, 9],
    });
    let section = app
        .world_mut()
        .spawn((MeshRenderer::new(Arc::clone(&cpu), unlit()), Transform::IDENTITY))
        .id();
    let cam_pos = Vec3::new(0.4, 0.4, 2.5);
    app.world_mut().spawn((
        Camera::default(),
        Transform::from_translation(cam_pos),
        GlobalTransform(Affine3A::from_translation(cam_pos)),
    ));
    app.world_mut().init_resource::<ExtractedFrame>();

    let mut renderer = FrameRenderer::new();
    let render_frame = |app: &mut App, renderer: &mut FrameRenderer| {
        app.world_mut()
            .run_system_once(regia_render::extract_frame)
            .expect("extract");
        let extracted = app.world().resource::<ExtractedFrame>().clone();
        renderer.release_meshes(&extracted.released_mesh_keys);
        let scene = extracted.frame_scene(0, 64, 64);
        renderer.render_offscreen(&device, &scene).expect("render");
    };

    // Leaves `cpu` as the mesh's only owner: the component and the last extracted frame both hold it.
    let release_mesh = |app: &mut App| {
        app.world_mut().get_mut::<MeshRenderer>(section).expect("r").mesh = Arc::new(CpuMesh {
            vertices: Vec::new(),
            indices: Vec::new(),
        });
        app.world_mut().insert_resource(ExtractedFrame::default());
    };

    // Frame 0: initial untorn upload.
    render_frame(&mut app, &mut renderer);
    let uploads_after_init = renderer.cache_stats().mesh_uploads;
    assert!(uploads_after_init >= 1);

    // Frame 1: first remesh tear grows vertices 16 -> 18 and indices 12 -> 18 (allocates dynamic headroom).
    release_mesh(&mut app);
    regia_render::with_unique_mesh_mut(&mut cpu, |m| {
        m.vertices = make_verts(18, 0.01);
        m.indices = vec![0, 1, 8, 1, 9, 8, 1, 2, 9, 2, 10, 9, 2, 3, 10, 3, 11, 10];
    })
    .expect("unique");
    regia_render::note_mesh_content_changed(&cpu);
    app.world_mut().get_mut::<MeshRenderer>(section).expect("r").mesh = Arc::clone(&cpu);
    render_frame(&mut app, &mut renderer);
    let uploads_after_grow = renderer.cache_stats().mesh_uploads;
    let arena_after_grow = renderer.mesh_arena_stats();

    // Frame 2: second tear changes indices & vertices within capacity (18 -> 20 verts, 18 -> 24 indices)
    // and frame 3 shrinks indices (per-edge fallback drops a triangle: 24 -> 21 indices).
    for (vcount, icount, off) in [
        (20usize, 24usize, 0.02f32),
        (20, 21, 0.03),
        (20, 21, 0.04),
        (20, 21, 0.05),
        (20, 21, 0.06),
    ] {
        release_mesh(&mut app);
        regia_render::with_unique_mesh_mut(&mut cpu, |m| {
            m.vertices = make_verts(vcount, off);
            m.indices.clear();
            for t in 0..(icount / 3) {
                let b = (t as u32) % (vcount as u32 - 2);
                m.indices.extend_from_slice(&[b, b + 1, b + 2]);
            }
        })
        .expect("unique");
        regia_render::note_mesh_content_changed(&cpu);
        app.world_mut().get_mut::<MeshRenderer>(section).expect("r").mesh = Arc::clone(&cpu);
        render_frame(&mut app, &mut renderer);
    }

    assert_eq!(
        renderer.cache_stats().mesh_uploads,
        uploads_after_grow,
        "in-capacity topology changes and steady-state updates must not reallocate GPU mesh buffers"
    );
    let arena_final = renderer.mesh_arena_stats();
    assert_eq!(
        (arena_final.0.chunks, arena_final.1.chunks),
        (arena_after_grow.0.chunks, arena_after_grow.1.chunks),
        "mesh arena chunks must stay steady"
    );
}
