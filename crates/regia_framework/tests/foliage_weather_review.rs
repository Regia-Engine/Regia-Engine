// SPDX-License-Identifier: MPL-2.0
//! The weather review's visible-debris regression.
#![cfg(feature = "client")]

use std::sync::Arc;

use regia_physics::destruction::{Authority, Destruction};
use regia_physics::world::PhysicsWorld;
use regia_render::foliage_dynamics::PlantDynamics;

/// Spec 141 § 10.3: the detached subtree must have a drawable representation, not
/// just an invisible collider. The source entity supplies a CPU mesh and material.
#[test]
fn review_foliage_weather_spawns_drawable_debris() {
    use regia_app::prelude::*;
    use regia_ecs::ecs::message::Messages;
    use regia_framework::destruction_draw::{
        DestructionDrawPlugin, DestructionDrawSet, DestructionDrawStats,
    };
    use regia_framework::foliage_breaks::{FoliageWeatherPlugin, FoliageWeatherTotals};
    use regia_physics::destruction::{
        DestructionBroke, DestructionFxMessage, NavmeshInvalidated, step_destruction,
    };
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_render::foliage_dynamics::{FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel};
    use regia_render::{Camera, CpuMaterial, CpuMesh, LabVertex, MeshRenderer};
    use regia_scene::Transform;
    use regia_scene::propagate::propagate_transforms;

    let model = PlantDynamics::from_bytes(include_bytes!(
        "../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin"
    ))
    .expect("corpus model");
    let child = model.bones.len() - 1;
    let mut vertices = vec![
        LabVertex::from_pos_normal_uv([-0.1, 0.7, 0.0], [0.0, 0.0, 1.0], [0.0; 2]),
        LabVertex::from_pos_normal_uv([0.1, 0.7, 0.0], [0.0, 0.0, 1.0], [0.0; 2]),
        LabVertex::from_pos_normal_uv([0.0, 1.1, 0.0], [0.0, 0.0, 1.0], [0.0; 2]),
    ];
    for v in &mut vertices {
        v.joints = [child as u32, 0, 0, 0];
        v.weights = [1.0, 0.0, 0.0, 0.0];
    }
    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins((FoliageDynamicsPlugin, FoliageWeatherPlugin, DestructionDrawPlugin));
    app.insert_resource(Destruction::new(Authority::Server));
    app.insert_resource(PhysicsWorld::default());
    app.insert_resource(FixedTime::default());
    app.world_mut().init_resource::<Messages<DestructionBroke>>();
    app.world_mut().init_resource::<Messages<DestructionFxMessage>>();
    app.world_mut().init_resource::<Messages<NavmeshInvalidated>>();
    app.add_systems(Update, step_destruction.before(DestructionDrawSet));
    app.world_mut().spawn((Transform::default(), Camera::default()));
    let plant = app
        .world_mut()
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, -4.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::new(model)),
            MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices,
                    indices: vec![0, 1, 2],
                }),
                Arc::new(CpuMaterial::default()),
            ),
        ))
        .id();
    app.update();
    app.world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .break_bone(plant, child as u16, 1, ([0.0, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0]))
        .expect("break visible branch");
    app.update();
    app.update(); // The Update draw stage sees the body spawned in PostUpdate.
    app.update(); // Flush the body's root and any deferred draw entities.
    assert_eq!(app.world().resource::<FoliageWeatherTotals>().debris, 1);
    {
        let d = app.world().resource::<Destruction>();
        let (id, _) = d.world.instances().next().expect("debris instance");
        assert!(
            d.root_entity(id).is_some(),
            "the destruction body has its ECS root"
        );
        assert!(d.physics.is_free_body(id), "the physics body exists");
    }
    let stats = app.world().resource::<DestructionDrawStats>().clone();
    let world = app.world_mut();
    let mut meshes = world.query::<(Entity, &MeshRenderer)>();
    let debris_draws = meshes
        .iter(world)
        .filter(|(entity, draw)| *entity != plant && !draw.mesh.indices.is_empty())
        .count();
    assert!(
        debris_draws > 0,
        "the branch left its source palette but has no drawable debris mesh: {stats:?}"
    );
}

/// Spec 141 § 10.3: each broken subtree must get its own asset name and non-empty chunk
/// LOD references so distinct debris bodies do not alias one mesh set.
#[test]
fn review_distinct_foliage_breaks_have_unique_asset_names_and_chunk_lods() {
    use regia_app::prelude::*;
    use regia_ecs::ecs::message::Messages;
    use regia_framework::destruction_draw::{
        DestructionDrawPlugin, DestructionDrawSet, DestructionDrawStats,
    };
    use regia_framework::foliage_breaks::{FoliageWeatherPlugin, FoliageWeatherTotals};
    use regia_physics::destruction::{
        DestructionBroke, DestructionFxMessage, NavmeshInvalidated, step_destruction,
    };
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_render::foliage_dynamics::{FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel};
    use regia_render::{Camera, CpuMaterial, CpuMesh, LabVertex, MeshRenderer};
    use regia_scene::Transform;
    use regia_scene::propagate::propagate_transforms;

    let model = Arc::new(
        PlantDynamics::from_bytes(include_bytes!(
            "../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin"
        ))
        .expect("corpus model"),
    );
    let child = model.bones.len() - 1;
    let make_mesh = |bone: usize| {
        let mut vertices = vec![
            LabVertex::from_pos_normal_uv([-0.1, 0.7, 0.0], [0.0, 0.0, 1.0], [0.0; 2]),
            LabVertex::from_pos_normal_uv([0.1, 0.7, 0.0], [0.0, 0.0, 1.0], [0.0; 2]),
            LabVertex::from_pos_normal_uv([0.0, 1.1, 0.0], [0.0, 0.0, 1.0], [0.0; 2]),
        ];
        for v in &mut vertices {
            v.joints = [bone as u32, 0, 0, 0];
            v.weights = [1.0, 0.0, 0.0, 0.0];
        }
        MeshRenderer::new(
            Arc::new(CpuMesh {
                vertices,
                indices: vec![0, 1, 2],
            }),
            Arc::new(CpuMaterial::default()),
        )
    };

    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins((FoliageDynamicsPlugin, FoliageWeatherPlugin, DestructionDrawPlugin));
    app.insert_resource(Destruction::new(Authority::Server));
    app.insert_resource(PhysicsWorld::default());
    app.insert_resource(FixedTime::default());
    app.world_mut().init_resource::<Messages<DestructionBroke>>();
    app.world_mut().init_resource::<Messages<DestructionFxMessage>>();
    app.world_mut().init_resource::<Messages<NavmeshInvalidated>>();
    app.add_systems(Update, step_destruction.before(DestructionDrawSet));
    app.world_mut().spawn((Transform::default(), Camera::default()));
    let plant_a = app
        .world_mut()
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::new(-2.0, 0.0, -4.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
            make_mesh(child),
        ))
        .id();
    let plant_b = app
        .world_mut()
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::new(2.0, 0.0, -4.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
            make_mesh(child),
        ))
        .id();
    app.update();
    app.world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .break_bone(
            plant_a,
            child as u16,
            1,
            ([-2.0, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0]),
        )
        .expect("break plant a");
    app.world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .break_bone(plant_b, child as u16, 2, ([2.0, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0]))
        .expect("break plant b");
    for _ in 0..3 {
        app.update();
    }
    assert_eq!(app.world().resource::<FoliageWeatherTotals>().debris, 2);
    let d = app.world().resource::<Destruction>();
    let names: Vec<String> = d
        .world
        .instances()
        .map(|(_, inst)| {
            assert!(
                !inst.asset().chunks[0].lods.is_empty(),
                "debris chunk {} has no lods",
                inst.asset().name
            );
            inst.asset().name.clone()
        })
        .collect();
    assert_eq!(names.len(), 2);
    assert_ne!(
        names[0], names[1],
        "distinct breaks must not share one asset name: {names:?}"
    );
    let stats = app.world().resource::<DestructionDrawStats>();
    assert_eq!(
        stats.missing_sets, 0,
        "debris assets must have registered mesh sets: {stats:?}"
    );
}
