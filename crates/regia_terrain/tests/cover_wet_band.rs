// SPDX-License-Identifier: MPL-2.0
//! Paired image checks of generated cover rasters through the shared terrain color pass.
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, GiMode,
    LabScene, OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
    SsaoMode,
};
use regia_terrain::cover::{self, TerrainCoverMaps, WetBandSettings};
use regia_terrain::water_body::shore::ShoreField;
use regia_terrain::{CdlodConfig, LayerDesc, TerrainLayers, TerrainMap, TerrainRelief, TerrainSharedDraw};
const W: u32 = 160;
const H: u32 = 90;
fn render(device: &RenderDevice, draw: TerrainSharedDraw) -> Vec<u8> {
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..Default::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    let post = PostSettings {
        exposure_ev: 11.0,
        ..PostSettings::golden_deterministic()
    };
    let scene = LabScene {
        width: W,
        height: H,
        eye: [0.0, 12.0, -40.0],
        target: [0.0, 0.0, 10.0],
        fov_y: 0.9,
        near: 0.1,
        far: 2000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: true,
        exposure_ev: 11.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(post.clone()),
        directional: DirectionalLightUniform::new([0.2, -0.7, 0.6], [1.0; 3], 20000.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.taau = false;
    quality.ssao = SsaoMode::Off;
    quality.gi = GiMode::Ambient;
    quality.screen_space_gi = false;
    quality.gi_probes = false;
    quality.ssr = false;
    quality.volumetric_fog = false;
    quality.volumetric_clouds = false;
    quality.cloud_reprojection = false;
    let mut frame = scene.as_frame_scene_with_quality(quality);
    frame.post = Some(&post);
    let mut pixels = Vec::new();
    for _ in 0..4 {
        pixels = renderer.render_offscreen(device, &frame).expect("frame").pixels;
    }
    pixels
}
fn delta(a: &[u8], b: &[u8], x0: u32, x1: u32) -> f32 {
    let mut sum = 0.0;
    let mut n = 0;
    for y in 50..80 {
        for x in x0..x1 {
            let i = ((y * W + x) * 4) as usize;
            for (a, b) in a[i..i + 3].iter().zip(&b[i..i + 3]) {
                sum += f32::from(*a) - f32::from(*b);
                n += 1;
            }
        }
    }
    sum / n as f32
}
#[test]
fn generated_wet_band_darkens_only_the_shore_and_clear_restores_dry_bytes() {
    let device = RenderDevice::headless().expect("lavapipe device");
    let heights = (0..129 * 129)
        .map(|i| ((i % 129) as f32 - 64.0) * 0.1 + 1.0)
        .collect();
    let map = TerrainMap::from_heights(129, 129, heights, 128.0, 20.0, -10.0).expect("map");
    let shore = ShoreField::bake_terrain(
        &map,
        0.0,
        map.world_min(),
        map.world_max(),
        regia_terrain::water_body::shore::DEFAULT_SWELL_PERIOD,
    )
    .expect("shore");
    let wet = cover::wet_band(&map, &shore, &WetBandSettings::default()).expect("wet");
    let maps = TerrainCoverMaps {
        wetness: Some(wet),
        ..Default::default()
    };
    let image = maps.packed(&map).expect("packed");
    let layers = TerrainLayers {
        layers: vec![LayerDesc {
            albedo: [0.3; 3],
            roughness: 1.0,
            slope_min: 0.0,
            slope_max: 1.6,
            altitude_min: -100.0,
            altitude_max: 100.0,
            ..LayerDesc::ground()
        }],
        ..Default::default()
    };
    let make = || {
        let mut draw = TerrainSharedDraw::new(&device, map.clone(), &layers, CdlodConfig::default(), 3)
            .expect("terrain");
        draw.set_relief(TerrainRelief::off());
        draw
    };
    let dry = render(&device, make());
    let mut draw = make();
    draw.set_cover_maps(Some(&image)).expect("cover");
    let covered = render(&device, draw);
    if let Some(directory) = std::env::var_os("REGIA_COVER_ARTIFACT_DIR") {
        let directory = std::path::Path::new(&directory);
        std::fs::create_dir_all(directory).expect("artifact directory");
        for (name, pixels) in [("shore-dry.png", &dry), ("shore-wet.png", &covered)] {
            let mut encoded = Vec::new();
            let mut encoder = png::Encoder::new(&mut encoded, W, H);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .expect("PNG header")
                .write_image_data(pixels)
                .expect("PNG pixels");
            let temporary = directory.join(format!("{name}.tmp"));
            std::fs::write(&temporary, encoded).expect("artifact");
            std::fs::rename(temporary, directory.join(name)).expect("publish artifact");
        }
    }

    // The camera looks along +Z: the low, wet negative-X shore is on the image's right.
    let darkening = delta(&dry, &covered, 115, 150);
    let inland = delta(&dry, &covered, 10, 45);
    eprintln!("shore darkening {darkening}, inland delta {inland}");
    assert!(darkening > 3.0, "wet shoreline must darken: {darkening}");
    assert!(inland.abs() < 0.1, "dry inland keeps its pixels: {inland}");
    let mut draw = make();
    draw.set_cover_maps(Some(&image)).expect("cover");
    draw.set_cover_maps(None).expect("clear");
    assert_eq!(render(&device, draw), dry, "removing maps restores dry bytes");
    let snow = cover::snow(
        &map,
        &cover::SnowSettings::default(),
        cover::CoverInputs::default(),
    )
    .expect("snow");
    let sand = cover::sand(
        &map,
        &cover::SandSettings::default(),
        cover::CoverInputs::default(),
    )
    .expect("sand");
    for (name, maps) in [
        (
            "snow",
            TerrainCoverMaps {
                snow: Some(snow),
                ..Default::default()
            },
        ),
        (
            "sand",
            TerrainCoverMaps {
                sand: Some(sand),
                ..Default::default()
            },
        ),
    ] {
        let image = maps.packed(&map).expect("cover image");
        let mut draw = make();
        draw.set_cover_maps(Some(&image)).expect("cover upload");
        let pixels = render(&device, draw);
        assert_ne!(pixels, dry, "{name} coverage reaches the ground look");
        if name == "snow" {
            assert!(delta(&pixels, &dry, 40, 120) > 5.0, "snow brightens the ground");
        } else {
            let mut warm_shift = 0_i64;
            for y in 50..80 {
                for x in 40..120 {
                    let i = ((y * W + x) * 4) as usize;
                    warm_shift += i64::from(pixels[i]) - i64::from(pixels[i + 2]) - i64::from(dry[i])
                        + i64::from(dry[i + 2]);
                }
            }
            assert!(warm_shift > 3 * 30 * 80, "sand gives the ground its warm tint");
        }
    }
}
