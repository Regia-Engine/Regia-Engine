// SPDX-License-Identifier: MIT-0
//! Two halves of a ceramic block, posed by a host tick counter.

use std::sync::Arc;
use std::time::Duration;

use regia::core::math::{Quat, Vec3};
use regia::framework::destruction_draw::{
    BreakHeat, DestructionChunkMeshes, DestructionDrawPlugin, DestructionLodMeshes, DestructionMeshSet,
    DestructionMeshes, HostChunk, HostChunkHeat,
};
use regia::framework::destruction_fx::{
    DestructionFxPlugin, DestructionFxTable, HostBreakMoment, HostChunkSocket, play_destruction_fx,
};
use regia::prelude::*;
use regia_render::{Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, MeshRenderer};
use regia_scene::{ScenePlugin, Transform};
use regia_vfx::format::{RangeDef, SpawnMode, VelocityMode, VfxSystemDef};
use regia_vfx::{VfxPlugin, VfxRuntimePlugin, VfxScene, scene::VfxLibrary, showcase};

const ASSET: &str = "ceramic_block";

/// Installs two asset-space meshes, an FX table and the host's repeatable 60 Hz pose script.
///
/// # Errors
/// The sample effect table or a built-in VFX definition failed validation.
pub fn install(app: &mut App) -> Result<(), String> {
    let table = DestructionFxTable::from_ron(
        r#"(format_version:1,name:"kiln",rows:[(tag:"ceramic",vfx:Some("impact"))])"#,
    )
    .map_err(|e| e.to_string())?;
    let mut library = VfxLibrary::new();
    for def in [ceramic_embers(), showcase::impact()] {
        library.add(def).map_err(|e| e.to_string())?;
    }
    app.insert_resource(VfxScene::new(library)).add_plugins((
        ScenePlugin,
        DestructionDrawPlugin,
        DestructionFxPlugin { table: Some(table) },
        VfxPlugin,
        VfxRuntimePlugin,
    ));
    let set = DestructionMeshSet {
        chunks: [-1.0, 1.0].into_iter().map(block_half).collect(),
        surface_material: Arc::new(CpuMaterial {
            base_color: [0.10, 0.28, 0.36, 1.0],
            ..Default::default()
        }),
        cut_material: Arc::new(CpuMaterial {
            base_color: [0.07, 0.07, 0.07, 1.0],
            ..Default::default()
        }),
    };
    app.world_mut()
        .resource_mut::<DestructionMeshes>()
        .register(ASSET, set);
    app.world_mut().resource_mut::<HostChunkHeat>().0.insert(
        ASSET.into(),
        BreakHeat {
            heat_emissive: [1.0, 0.12, 0.01],
            heat_seconds: 2.0,
        },
    );
    for (chunk, side) in [(0, -1.0), (1, 1.0)] {
        let host = app
            .world_mut()
            .spawn(HostChunk {
                asset: ASSET.into(),
                chunk,
                lod: 0,
                broken_at: Duration::ZERO,
            })
            .id();
        app.world_mut().spawn((
            ChildOf(host),
            Transform::from_translation(Vec3::new(0.75 * side, 0.88, 0.0)),
            HostChunkSocket {
                system: "ceramic_embers".into(),
                seed: u64::from(chunk) + 10,
                lifetime_secs: 1.6,
            },
        ));
    }
    app.world_mut().spawn((
        Transform {
            translation: Vec3::new(0.0, 1.3, 7.0),
            rotation: Quat::from_rotation_x(-0.13),
            ..Default::default()
        },
        Camera {
            exposure_ev: Some(13.0),
            clear: ClearMode::Color([0.025, 0.04, 0.065, 1.0]),
            ..Default::default()
        },
    ));
    // A charcoal backdrop keeps the small incandescent particles visible against the horizon.
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, 1.0, -4.0)),
        MeshRenderer::new(
            Arc::new(crate::view::box_mesh(Vec3::new(14.0, 9.0, 0.1))),
            Arc::new(CpuMaterial {
                base_color: [0.008, 0.012, 0.018, 1.0],
                ..Default::default()
            }),
        ),
    ));
    app.world_mut().spawn(DirectionalLight {
        direction: [0.2, -0.6, -1.0],
        color: [1.0; 3],
        illuminance: 18_000.0,
        cast_shadows: false,
        static_shadow: false,
    });
    app.add_systems(FixedUpdate, pose_pieces.before(play_destruction_fx));
    Ok(())
}

/// A narrow spray of hot ceramic embers, in meters, for this two-meter block.
fn ceramic_embers() -> VfxSystemDef {
    let mut system = showcase::sparks();
    system.name = "ceramic_embers".into();
    let emitter = &mut system.emitters[0];
    emitter.spawn.mode = SpawnMode::Rate(150.0);
    emitter.init.size = RangeDef { min: 0.10, max: 0.18 };
    emitter.init.velocity.mode = VelocityMode::Directional {
        dir: (0.0, 1.0, 0.0),
        spread: 28.0,
        speed: RangeDef { min: 8.0, max: 13.0 },
    };
    emitter.render.emissive = 8.0;
    system
}

/// Each half has five exterior faces and one cut face at x = 0 in the original block.
fn block_half(side: f32) -> DestructionChunkMeshes {
    let mut block = crate::view::box_mesh(Vec3::new(0.75, 0.9, 0.6));
    for vertex in &mut block.vertices {
        vertex.position[0] += side * 0.75;
    }
    let (cut, surface): (Vec<_>, Vec<_>) = block
        .indices
        .into_iter()
        .partition(|&i| block.vertices[i as usize].normal[0] == -side);
    DestructionChunkMeshes {
        lods: vec![DestructionLodMeshes {
            surface: Some(Arc::new(CpuMesh {
                vertices: block.vertices.clone(),
                indices: surface,
            })),
            cut: Some(Arc::new(CpuMesh {
                vertices: block.vertices,
                indices: cut,
            })),
        }],
    }
}

fn pose_pieces(
    mut tick: Local<u32>,
    time: Res<Time>,
    mut pieces: Query<(&mut HostChunk, &mut Transform)>,
    mut moments: MessageWriter<HostBreakMoment>,
) {
    let phase = *tick % 240;
    if phase == 0 {
        moments.write(HostBreakMoment {
            position: [0.0, 0.9, 0.0],
            normal: [0.0, 1.0, 0.0],
            magnitude: 1.0,
            fx_tag: "ceramic".into(),
            seed: 17,
        });
    }
    let opening = (phase as f32 / 12.0).min(1.0);
    for (mut host, mut pose) in &mut pieces {
        let side = if host.chunk == 0 { -1.0 } else { 1.0 };
        if phase == 0 {
            host.broken_at = time.elapsed();
        }
        let pivot = Vec3::X * side * 0.75;
        pose.rotation = Quat::from_rotation_y(side * opening * 0.95);
        pose.translation = pivot + Vec3::X * side * opening * 0.75 - pose.rotation * pivot;
    }
    *tick = (phase + 1) % 240;
}
