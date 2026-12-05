// SPDX-License-Identifier: MPL-2.0
//! KI-WD-017 (ADR-10738, cites ADR-10070 § 9): a mesh layer's material joins the frame warm.
//! Layer chunks stream in after the warm, so a double-sided or transmissive layer material is
//! never in the warm frame; before the fix the first view that drew such a chunk compiled its
//! cull-none and glass pipelines on the frame path. The layer stream now hands the resolved
//! layer materials to `FrameRenderer::set_warm_materials` and the frame warm builds their
//! variants. Its own test binary: the pipeline counter is per process. Lavapipe is enough.

use std::sync::Arc;

use regia_asset::AssetId;
use regia_render::pipeline_cache::pipelines_created;
use regia_render::{
    CpuMaterial, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMesh, LabScene, LabVertex,
    PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::mesh_layer::stream::{
    LAYER_WARM_MATERIALS_SOURCE, layer_chunk_material, layer_warm_materials,
};
use regia_terrain::{
    CdlodConfig, CookedChunkLod, CookedLayer, CookedLayerChunk, LayerChunkGrid, TerrainLayerStream,
    TerrainLayers, TerrainMap, TerrainMeshLayersCooked, TerrainSharedDraw, warm_terrain_pipelines,
};

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    }
}

fn map(n: u32, world: f32) -> TerrainMap {
    let heights = (0..n * n)
        .map(|i| 2.0 * ((i % n) as f32 * 0.19).sin() * ((i / n) as f32 * 0.13).cos())
        .collect();
    TerrainMap::from_heights(n, n, heights, world, 20.0, -10.0).expect("map")
}

/// A box of `size` metres at `at`.
fn chunk_box(at: [f32; 2], size: f32) -> regia_render::CpuMesh {
    let h = size * 0.5;
    let c = [
        [at[0] - h, 0.0, at[1] - h],
        [at[0] + h, 0.0, at[1] - h],
        [at[0] + h, 2.0, at[1] - h],
        [at[0] - h, 2.0, at[1] - h],
        [at[0] - h, 0.0, at[1] + h],
        [at[0] + h, 0.0, at[1] + h],
        [at[0] + h, 2.0, at[1] + h],
        [at[0] - h, 2.0, at[1] + h],
    ];
    let vertices = c
        .iter()
        .map(|p| LabVertex::from_pos_normal_uv(*p, [0.0, 1.0, 0.0], [p[0] * 0.25, p[2] * 0.25]))
        .collect();
    let indices = vec![
        0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 3, 7, 6, 3, 6, 2, 0, 4, 7, 0, 7, 3, 1, 2, 6, 1,
        6, 5,
    ];
    regia_render::CpuMesh { vertices, indices }
}

/// A double-sided rock and a glass layer material (the two variants ADR-10070 § 9 names).
fn layer_materials() -> Vec<Arc<CpuMaterial>> {
    vec![
        Arc::new(CpuMaterial {
            base_color: [0.4, 0.35, 0.3, 1.0],
            roughness: 0.8,
            double_sided: true,
            ..Default::default()
        }),
        Arc::new(CpuMaterial {
            base_color: [0.8, 0.9, 1.0, 1.0],
            roughness: 0.05,
            transmission: 0.9,
            ..Default::default()
        }),
    ]
}

/// Two layers over a 4 x 4 chunk grid of a 256 m map (64 m chunks), one LOD each, each with its
/// own cooked material id.
fn layers() -> TerrainMeshLayersCooked {
    let config = CdlodConfig::default();
    let grid = LayerChunkGrid::new(256.0, 2, config.grid_size, config.range_factor, [0.0, 0.0], 64.0);
    let layer = |name: &str| CookedLayer {
        id: name.into(),
        map_layer: 0,
        cast_shadows: true,
        collider: false,
        material: format!("materials/{name}.material.ron"),
        material_id: Some(AssetId::sub_asset(AssetId::default(), name)),
        chunks: (0..4)
            .flat_map(|z| (0..4).map(move |x| (x, z)))
            .map(|(x, z)| CookedLayerChunk {
                x,
                z,
                bounds: [[0.0; 3], [1.0; 3]],
                lods: vec![CookedChunkLod {
                    mesh: AssetId::sub_asset(AssetId::default(), &format!("{name}/{x}_{z}")),
                    triangles: 12,
                    bytes: 1000,
                    error_m: 0.0,
                }],
            })
            .collect(),
    };
    TerrainMeshLayersCooked {
        version: regia_terrain::mesh_layer::PRESENTATION_VERSION,
        chunk_importer: 0,
        grid,
        layers: vec![layer("rock_ds"), layer("glass")],
    }
}

/// One frame (or the frame warm) with the default rock (material 0) and the layer materials
/// (1, 2).
fn frame(renderer: &mut FrameRenderer, device: &RenderDevice, meshes: Vec<LabMesh>, warm: bool) {
    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let mut materials = vec![layer_chunk_material().as_ref().clone()];
    materials.extend(layer_materials().iter().map(|m| m.as_ref().clone()));
    let scene = LabScene {
        width: 160,
        height: 90,
        eye: [0.0, 60.0, -150.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.5,
        far: 4000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.3, -0.8, 0.4], [1.0, 1.0, 1.0], 20_000.0),
        local_lights: Vec::new(),
        materials,
        meshes,
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    let mut scene = scene.as_frame_scene_with_quality(quality);
    scene.post = Some(&post);
    if warm {
        renderer
            .warm_scene(device, &scene, wgpu::TextureFormat::Rgba8UnormSrgb, true)
            .expect("warm");
    } else {
        renderer.render_offscreen(device, &scene).expect("frame");
    }
}

fn lab(mesh: &regia_render::CpuMesh, material: usize) -> LabMesh {
    LabMesh {
        vertices: mesh.vertices.clone(),
        indices: mesh.indices.clone(),
        material,
        ..LabMesh::unskinned()
    }
}

/// The level's own set piece, in the warm frame and in every view (default rock).
fn set_piece() -> LabMesh {
    lab(&chunk_box([0.0, 0.0], 8.0), 0)
}

/// Pipelines created by each of two identical views of the streamed layers after a frame warm
/// whose frame has no layer chunk (they stream in after it), on a fresh device. With
/// `hand_over` the layer materials are given to the renderer first, as the layer stream does.
fn views_after_warm(hand_over: bool) -> [u64; 2] {
    let device = device();
    let built = warm_terrain_pipelines(&device, &[wgpu::TextureFormat::Rgba16Float]).expect("terrain warm");
    assert!(built > 0);
    let draw = TerrainSharedDraw::new(
        &device,
        map(65, 256.0),
        &TerrainLayers::default(),
        CdlodConfig::default(),
        2,
    )
    .expect("terrain");
    let mut renderer = FrameRenderer::new();
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    let cooked = layers();
    if hand_over {
        let warm = layer_warm_materials(&cooked, &layer_materials());
        assert_eq!(warm.len(), 2, "one per distinct layer material");
        renderer.set_warm_materials(LAYER_WARM_MATERIALS_SOURCE, warm);
    }
    frame(&mut renderer, &device, vec![set_piece()], true);
    frame(&mut renderer, &device, vec![set_piece()], false);

    let mut stream = TerrainLayerStream::new(70.0, 8 * 1000);
    let mut fetch = |id: AssetId| -> Result<Arc<regia_render::CpuMesh>, String> {
        let (chunk, _) = cooked
            .layers
            .iter()
            .flat_map(|l| l.chunks.iter().map(move |c| (c, l)))
            .find(|(c, _)| c.lods.iter().any(|l| l.mesh == id))
            .ok_or("unknown chunk")?;
        let (mx, mz, size) = cooked.grid.chunk_rect(chunk.x, chunk.z);
        Ok(Arc::new(chunk_box(
            [mx + size * 0.5, mz + size * 0.5],
            size * 0.25,
        )))
    };
    let draws = stream.step(&cooked, &[[0.0, 0.0]], &mut fetch);
    let mut meshes = vec![set_piece()];
    let mut per_layer = [0usize; 2];
    for d in &draws {
        if let Some((_, mesh)) = d.draw.as_ref() {
            let layer = usize::from(d.key.layer);
            per_layer[layer] += 1;
            meshes.push(lab(mesh, 1 + layer));
        }
    }
    assert!(
        per_layer.iter().all(|&n| n > 0),
        "both layers stream in: {per_layer:?}"
    );
    let mut created = [0u64; 2];
    regia_render::log_pipeline_creates(true);
    for (view, slot) in created.iter_mut().enumerate() {
        let before = pipelines_created();
        frame(&mut renderer, &device, meshes.clone(), false);
        *slot = pipelines_created() - before;
        for (label, detail) in regia_render::take_pipeline_creates() {
            println!(
                "hand_over {hand_over} view {view}: created `{label}` ({:?}, warm worker {}, axes {:?})",
                detail.format,
                detail.warm_worker,
                detail.new_axes.names().collect::<Vec<_>>()
            );
        }
    }
    regia_render::log_pipeline_creates(false);
    created
}

/// KI-WD-017: zero pipeline creations across two identical views of the streamed double-sided
/// and glass layer chunks after the frame warm. The control (no hand-over, the v0.7 behavior)
/// shows the views do need pipelines the warm frame alone does not build.
#[test]
fn mesh_layer_material_warm_up_does_not_compile_on_first_view() {
    let warmed = views_after_warm(true);
    let control = views_after_warm(false);
    println!("pipelines created per view: with the layer materials warmed {warmed:?}, without {control:?}");
    assert!(
        control.iter().sum::<u64>() > 0,
        "the control must compile on a view (else this test proves nothing): {control:?}"
    );
    assert_eq!(
        warmed,
        [0, 0],
        "a view of the streamed layers compiled a pipeline after the warm"
    );
}
