// SPDX-License-Identifier: MPL-2.0
//! A map whose sample count is no `grid * 2^n + 1` draws its nodes over a padded square
//! ([`regia_terrain::quadtree_span`], ADR-8291). Everything that asks which node covers a hole or
//! an underside cell must use the same square: with the map's own width the node over the cell is
//! a different one, and the cell is neither cut nor roofed. Lavapipe, no goldens.

use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene,
    OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::{
    CdlodConfig, HoleShape, HolesMask, LayerDesc, QuadtreeFrame, TerrainLayers, TerrainMap, TerrainSharedDraw,
};

/// 1 m samples: 160 intervals, so the full-detail root covers 256 m.
const N: u32 = 161;
const WORLD_M: f32 = 160.0;
/// Centre of the cut, away from the map's centre (where both squares agree).
const CELL: [f32; 2] = [60.0, 60.0];
const SIZE: [u32; 2] = [64, 64];

fn terrain(device: &RenderDevice) -> TerrainSharedDraw {
    let map = TerrainMap::from_heights(N, N, vec![0.0; (N * N) as usize], WORLD_M, 1.0, 0.0).expect("map");
    let layers = TerrainLayers {
        layers: vec![LayerDesc::ground()],
        ..Default::default()
    };
    let draw =
        TerrainSharedDraw::new(device, map.clone(), &layers, CdlodConfig::default(), 2).expect("terrain");
    let span = QuadtreeFrame::draw(&map, draw.root_level(), draw.config().grid_size).span();
    assert!(
        span > WORLD_M * 1.2,
        "the fixture's quadtree is padded ({span} m)"
    );
    draw
}

fn mask() -> HolesMask {
    HolesMask::from_shapes(vec![HoleShape::Rect {
        center: CELL,
        half_extents: [6.0, 6.0],
        rotation_radians: 0.0,
    }])
    .expect("mask")
}

/// The centre pixel of a frame straight down (`eye_y > 0`) or up at [`CELL`].
fn centre(device: &RenderDevice, draw: TerrainSharedDraw, eye_y: f32) -> [u8; 3] {
    let post = PostSettings {
        exposure_ev: 12.0,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: SIZE[0],
        height: SIZE[1],
        eye: [CELL[0], eye_y, CELL[1]],
        target: [CELL[0] + 0.5, 0.0, CELL[1]],
        fov_y: 0.4,
        near: 0.1,
        far: 500.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.2, -1.0, 0.1], [1.0, 1.0, 1.0], 20_000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    let mut pixels = Vec::new();
    for _ in 0..2 {
        let mut frame = scene.as_frame_scene_with_quality(quality);
        frame.post = Some(&post);
        pixels = renderer.render_offscreen(device, &frame).expect("frame").pixels;
    }
    let i = ((SIZE[1] / 2 * SIZE[0] + SIZE[0] / 2) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2]]
}

#[test]
fn a_hole_is_cut_and_an_underside_drawn_on_a_padded_map() {
    let device = RenderDevice::headless().unwrap_or_else(|err| panic!("no headless GPU device: {err}"));
    // The airless sky is black: whatever is not ground reads as nothing.
    let ground = centre(&device, terrain(&device), 40.0);
    assert!(ground.iter().any(|c| *c > 20), "the ground is lit ({ground:?})");
    let mut cut = terrain(&device);
    cut.set_holes(Some(&mask()));
    let cut = centre(&device, cut, 40.0);
    assert!(
        cut.iter().all(|c| *c < 8),
        "the hole is not cut: {cut:?}, ground {ground:?}"
    );

    let mut roofed = terrain(&device);
    roofed.set_underside(Some(&mask()));
    let stats = roofed.stats();
    centre(&device, roofed, -40.0);
    assert!(stats.underside_nodes() > 0, "no node draws the underside");
}
