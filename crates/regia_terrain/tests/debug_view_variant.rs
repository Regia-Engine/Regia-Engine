// SPDX-License-Identifier: MPL-2.0
//! The terrain plain debug views compile out of the shared colour pass while `debug_view == 0`
//! (ADR-14360).
//!
//! `shade()` in `terrain.wgsl` holds sixteen plain debug-view branches at the end of the function
//! (views 1–17), plus `shared_debug_on()` (views 12–13), `vt_geo_debug()` (view 96) and the
//! surface-cost probe (view 98). Compiling them into the shipped `debug_view == 0` shader keeps
//! over twenty debug-only values live across the lighting stage. Wrapping them behind
//! `// @debug-views-begin` / `-end` / `-off` markers lets the shared pass compile
//! `without_debug_views` when `debug_view == 0` and swap to the full debug-view shader when any
//! non-zero view is requested.

use std::sync::OnceLock;

use regia_render::pipeline_cache::pipelines_created;
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FrameQuality, FrameRenderer, GiMode,
    LabScene, OutdoorParams, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw,
    SsaoMode,
};
use regia_terrain::gpu::{
    shared_source, without_aniso_footprint, without_cloud_map, without_cost_views, without_debug_views,
    without_grass_far, without_ground_look, without_surface_weather,
};
use regia_terrain::{
    CdlodConfig, LayerDesc, LayerTextures, MaterialParams, Rgba8Image, TerrainLayers, TerrainMap,
    TerrainMaterial, TerrainRelief, TerrainSharedDraw,
};

const TERRAIN_WGSL: &str = include_str!("../src/gpu/terrain.wgsl");

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn marker_lines(source: &str, marker: &str) -> bool {
    source.lines().any(|line| line.trim_start().starts_with(marker))
}

fn parse_and_validate(name: &str, source: &str) -> naga::Module {
    let module = match naga::front::wgsl::parse_str(source) {
        Ok(module) => module,
        Err(err) => panic!("{name}: {}", err.emit_to_string(source)),
    };
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    validator
        .validate(&module)
        .unwrap_or_else(|err| panic!("{name}: naga validation: {err:?}"));
    module
}

fn function_globals(module: &naga::Module, name: &str) -> Vec<String> {
    let f = module
        .functions
        .iter()
        .find(|(_, f)| f.name.as_deref() == Some(name))
        .map(|(_, f)| f)
        .unwrap_or_else(|| panic!("no function `{name}`"));
    let mut out: Vec<String> = f
        .expressions
        .iter()
        .filter_map(|(_, e)| match e {
            naga::Expression::GlobalVariable(h) => module.global_variables[*h].name.clone(),
            _ => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

#[test]
fn without_debug_views_strips_markers_and_validates_all_shared_variants() {
    for hw_height in [false, true] {
        for lights in [false, true] {
            let full = shared_source(hw_height, lights);
            let stripped = without_debug_views(&without_cloud_map(&without_surface_weather(
                &without_cost_views(&without_ground_look(&without_grass_far(&full))),
            )));
            assert!(!marker_lines(&stripped, "// @debug-views"));
            assert!(!stripped.contains("sim_height_w(in_world.xz)"));
            let module = parse_and_validate(&format!("shared({hw_height},{lights})"), &stripped);
            assert!(
                function_globals(&module, "shared_debug_on").is_empty(),
                "shared_debug_on must be constant false when stripped"
            );
            assert!(
                function_globals(&module, "vt_geo_debug").is_empty(),
                "vt_geo_debug must be constant false when stripped"
            );
            assert!(
                !function_globals(&module, "shade")
                    .iter()
                    .any(|g| g == "sim_height_texture"),
                "shade must not reference sim_height_texture when debug views are stripped"
            );
        }
    }
    // Commutes with every other terrain shader stripper.
    let base = shared_source(false, true);
    assert_eq!(
        without_debug_views(&without_cost_views(&base)),
        without_cost_views(&without_debug_views(&base))
    );
    assert_eq!(
        without_debug_views(&without_ground_look(&base)),
        without_ground_look(&without_debug_views(&base))
    );
    assert_eq!(
        without_debug_views(&without_surface_weather(&base)),
        without_surface_weather(&without_debug_views(&base))
    );
    assert_eq!(
        without_debug_views(&without_cloud_map(&base)),
        without_cloud_map(&without_debug_views(&base))
    );
    assert_eq!(
        without_debug_views(&without_grass_far(&base)),
        without_grass_far(&without_debug_views(&base))
    );
    assert_eq!(
        without_debug_views(&without_aniso_footprint(&base)),
        without_aniso_footprint(&without_debug_views(&base))
    );
}

#[test]
fn the_stripper_handles_unmarked_and_broken_sources() {
    let plain = "fn a() -> bool {\n    return true;\n}\n";
    assert_eq!(without_debug_views(plain), plain);
    let open = "fn a() -> bool {\n    // @debug-views-begin\n    return true;\n}\n";
    assert_eq!(without_debug_views(open), open, "unbalanced: unchanged");
    let marked = "fn a() -> bool {\n    // @debug-views-begin\n    return t();\n    // @debug-views-end\n    // @debug-views-off return false;\n}\n";
    assert_eq!(
        without_debug_views(marked),
        "fn a() -> bool {\n    return false;\n}\n"
    );
    assert_ne!(without_debug_views(TERRAIN_WGSL), TERRAIN_WGSL);
}

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU device (lavapipe?): {err}"),
    })
}

const W: u32 = 160;
const H: u32 = 90;

fn ground() -> TerrainSharedDraw {
    let map = TerrainMap::from_heights(129, 129, vec![0.0; 129 * 129], 128.0, 80.0, -40.0).expect("plane");
    let stack = TerrainLayers {
        layers: vec![LayerDesc {
            name: "ground".into(),
            albedo: [1.0, 1.0, 1.0],
            roughness: 1.0,
            slope_min: 0.0,
            slope_max: 1.6,
            altitude_min: -100.0,
            altitude_max: 100.0,
            triplanar: false,
            ..LayerDesc::ground()
        }],
        ..Default::default()
    };
    let v = regia_terrain::linear_to_srgb8(0.3);
    let mut draw = TerrainSharedDraw::new(device(), map, &stack, CdlodConfig::default(), 3).expect("terrain");
    draw.set_material(
        &TerrainMaterial {
            layers: vec![Some(LayerTextures {
                albedo: Rgba8Image::solid(64, 64, [v, v, v, 255]),
                normal: Rgba8Image::neutral_normal(64),
                height: Rgba8Image::neutral_height(64),
                orm: Rgba8Image::solid(64, 64, [255, 200, 0, 255]),
                use_orm: false,
            })],
            macro_set: None,
            params: MaterialParams::default(),
        },
        &[],
    )
    .expect("material");
    draw.set_relief(TerrainRelief::off());
    draw
}

fn frame(renderer: &mut FrameRenderer) -> Vec<u8> {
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
        directional: DirectionalLightUniform::new([0.2, -0.7, 0.6], [1.0, 1.0, 1.0], 20_000.0),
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
    let mut scene = scene.as_frame_scene_with_quality(quality);
    scene.post = Some(&post);
    renderer.render_offscreen(device(), &scene).expect("frame").pixels
}

fn differing(a: &[u8], b: &[u8]) -> usize {
    let (a, b) = (a.as_chunks::<4>().0, b.as_chunks::<4>().0);
    a.iter().zip(b).filter(|(p, q)| p[..3] != q[..3]).count()
}

/// Switching to plain debug view 3 (albedo) builds the debug-view pipeline once and changes the
/// image; switching back to 0 and to 3 again compiles nothing and reproduces both images
/// byte for byte.
#[test]
fn plain_debug_view_switches_pipelines_once_and_preserves_view_zero() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let draw = ground();
    let view = draw.debug_view_handle();
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    });
    renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
    for _ in 0..3 {
        frame(&mut renderer);
    }
    let off = frame(&mut renderer);

    let before = pipelines_created();
    view.set(3);
    for _ in 0..3 {
        frame(&mut renderer);
    }
    let on = frame(&mut renderer);
    let first_on = pipelines_created() - before;
    assert!(
        first_on >= 1,
        "first non-zero debug view builds the debug-view colour pipeline"
    );

    let before = pipelines_created();
    view.set(0);
    for _ in 0..3 {
        frame(&mut renderer);
    }
    let off_again = frame(&mut renderer);
    view.set(3);
    for _ in 0..3 {
        frame(&mut renderer);
    }
    let on_again = frame(&mut renderer);
    let switches = pipelines_created() - before;
    assert_eq!(switches, 0, "subsequent switches reuse cached pipelines");
    assert!(
        differing(&off, &on) * 20 > (W * H) as usize,
        "view 3 must draw differently from shaded view 0"
    );
    assert_eq!(differing(&off, &off_again), 0, "view 0 reproduces byte for byte");
    assert_eq!(differing(&on, &on_again), 0, "view 3 reproduces byte for byte");
}
