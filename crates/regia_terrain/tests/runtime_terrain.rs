// SPDX-License-Identifier: MPL-2.0
//! ADR-11035: `TerrainSharedDraw::new_runtime` compiles no offscreen (lab)
//! pipeline, with or without holes, and draws the shared frame exactly as `TerrainSharedDraw::new`.

use regia_render::{
    DirectionalLightUniform, FramePathKind, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    RenderDevice, SharedPassDraw, take_frame_path_events, trace_frame_path,
};
use regia_terrain::{
    CdlodConfig, HoleEllipse, HolesMask, TerrainLayers, TerrainMap, TerrainSharedDraw, synthetic_mountains,
};

const W: u32 = 96;
const H: u32 = 64;

/// The offscreen (lab) pipelines' labels (`TerrainGpu`'s offscreen set and its hole cut).
const OFFSCREEN_LABELS: [&str; 6] = [
    "terrain",
    "terrain (holes)",
    "terrain scatter",
    "terrain sun shadow",
    "terrain water",
    "terrain sky",
];

/// Serialises device creation and teardown across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU: {err}"),
    }
}

fn layers() -> TerrainLayers {
    TerrainLayers::from_ron(
        r#"
        TerrainLayers(
            version: 1,
            wetness_default: 0.0,
            layers: [
                LayerDesc(
                    name: "ground",
                    albedo: (0.30, 0.28, 0.22),
                    roughness: 0.9,
                    tiling: 4.0,
                    slope_min: 0.0,
                    slope_max: 1.6,
                    altitude_min: -1000.0,
                    altitude_max: 5000.0,
                    blend_sharpness: 0.15,
                    triplanar: false,
                ),
            ],
        )
        "#,
    )
    .expect("layers")
}

fn map() -> TerrainMap {
    let n = 129;
    let heights = synthetic_mountains(n, 512.0, 60.0, 11);
    TerrainMap::from_heights(n, n, heights, 512.0, 1.0, 0.0).expect("map")
}

/// A hole near the middle of the map (terrain space).
fn holes() -> HolesMask {
    HolesMask::new(vec![HoleEllipse {
        center: [256.0, 256.0],
        radius: [30.0, 18.0],
        rotation_radians: 0.3,
    }])
    .expect("holes")
}

/// Pipeline labels this thread creates while `f` runs.
fn created<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    trace_frame_path(true);
    let _ = take_frame_path_events();
    let out = f();
    let labels = take_frame_path_events()
        .iter()
        .filter(|event| event.kind == FramePathKind::Pipeline)
        .map(|event| event.label.clone())
        .collect();
    trace_frame_path(false);
    (out, labels)
}

fn offscreen(labels: &[String]) -> Vec<&String> {
    labels
        .iter()
        .filter(|label| OFFSCREEN_LABELS.contains(&label.as_str()))
        .collect()
}

#[test]
fn a_runtime_terrain_builds_no_offscreen_pipeline_with_or_without_holes() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let before = regia_terrain::terrain_offscreen_counters();
    // A fresh device: its pipeline cache holds nothing a lab terrain built.
    let device = device();
    let (draw, labels) = created(|| {
        let mut draw = TerrainSharedDraw::new_runtime(&device, map(), &layers(), CdlodConfig::default(), 0)
            .expect("runtime terrain");
        draw.set_holes(Some(&holes()));
        draw
    });
    assert!(
        offscreen(&labels).is_empty(),
        "new_runtime + set_holes built offscreen pipelines: {labels:?}"
    );
    assert!(!draw.offscreen_pipelines_built());
    assert!(draw.holes().is_some(), "the holes are set");
    let after = regia_terrain::terrain_offscreen_counters();
    assert_eq!(after.runtime_terrains, before.runtime_terrains + 1);
    assert_eq!(after.lazy_sets, before.lazy_sets);
    assert_eq!(after.eager_sets, before.eager_sets);

    // The lab constructor on another fresh device builds them.
    let lab_device = device_fresh();
    let (lab, labels) = created(|| {
        let mut draw = TerrainSharedDraw::new(&lab_device, map(), &layers(), CdlodConfig::default(), 0)
            .expect("lab terrain");
        draw.set_holes(Some(&holes()));
        draw
    });
    assert!(lab.offscreen_pipelines_built());
    let built = offscreen(&labels);
    assert!(
        built.iter().any(|l| l.as_str() == "terrain sky"),
        "the lab constructor built no offscreen set: {labels:?}"
    );
    assert_eq!(
        regia_terrain::terrain_offscreen_counters().eager_sets,
        after.eager_sets + 1
    );
    drop(lab);
    drop(draw);
}

fn device_fresh() -> RenderDevice {
    device()
}

fn lab_scene() -> LabScene {
    let (box_verts, box_idx) = regia_render::box_mesh([4.0, 4.0, 4.0]);
    let box_verts = regia_render::translate_mesh(&box_verts, [256.0, 80.0, 300.0]);
    LabScene {
        width: W,
        height: H,
        eye: [180.0, 140.0, 420.0],
        target: [256.0, 20.0, 256.0],
        fov_y: 0.9,
        near: 0.1,
        far: 3000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 14.5,
        ambient_lux: 8_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.3, -0.8, -0.4], [1.0, 0.97, 0.92], 110_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.5, 0.5, 0.5, 1.0],
            roughness: 0.6,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: box_verts,
            indices: box_idx,
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

/// Three frames of the shared pass with `draw` installed (prewarmed for the HDR target);
/// returns the last frame's pixels.
fn shared_frames(device: &RenderDevice, mut draw: TerrainSharedDraw) -> Vec<u8> {
    draw.set_holes(Some(&holes()));
    draw.prewarm(wgpu::TextureFormat::Rgba16Float);
    let mut renderer = FrameRenderer::new();
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    // The lab quality and no post stack: nothing in the frame depends on wall-clock time.
    let lab = lab_scene();
    let mut pixels = Vec::new();
    for _ in 0..3 {
        let scene = lab.as_frame_scene_with_quality(FrameQuality::LAB);
        pixels = renderer
            .render_offscreen(device, &scene)
            .unwrap_or_else(|err| panic!("frame: {err}"))
            .pixels;
    }
    pixels
}

/// The runtime terrain draws the shared frame exactly as the lab constructor's terrain, and its
/// frames and warm build no offscreen pipeline either (the warm skips the offscreen hole cut).
#[test]
fn a_runtime_terrain_draws_the_same_shared_frame_as_the_lab_terrain() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let runtime = TerrainSharedDraw::new_runtime(&device, map(), &layers(), CdlodConfig::default(), 0)
        .expect("runtime terrain");
    let lazy_before = regia_terrain::terrain_offscreen_counters().lazy_sets;
    let (runtime_pixels, labels) = created(|| shared_frames(&device, runtime));
    assert!(
        offscreen(&labels).is_empty(),
        "a runtime terrain's warm or frames built offscreen pipelines: {labels:?}"
    );
    assert_eq!(regia_terrain::terrain_offscreen_counters().lazy_sets, lazy_before);
    let lab =
        TerrainSharedDraw::new(&device, map(), &layers(), CdlodConfig::default(), 0).expect("lab terrain");
    let lab_pixels = shared_frames(&device, lab);
    assert_eq!(runtime_pixels.len(), lab_pixels.len());
    let differing = runtime_pixels
        .iter()
        .zip(&lab_pixels)
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(
        differing, 0,
        "the runtime terrain's shared frame differs from the lab terrain's in {differing} bytes"
    );
}
