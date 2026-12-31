// SPDX-License-Identifier: MPL-2.0
//! Surface weather on the far scatter's impostor cards (spec 99 § 6.4), through `FrameRenderer`
//! (lavapipe): the same rocks drawn all as meshes and all as cards must take snow, wetness and the
//! rain's extinction alike, or a rock loses its weather at the mesh hand-over. A dry frame keeps
//! the card draw it always had.

use std::sync::Arc;

use regia_render::{
    DirectionalLightUniform, FogSettings, FrameMesh, FrameQuality, FrameRenderer, GiMode, LabScene,
    PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, SharedPassDraw, SsaoMode,
    SurfaceWeatherFrame, WeatherResponse,
};
use regia_terrain::{
    CdlodConfig, ImpostorLayer, ImpostorSettings, RockStyle, ScatterField, ScatterLibrary, ScatterSet,
    ScatterSource, ScatterView, TerrainLayers, TerrainMap, TerrainSharedDraw, procedural_rock,
};

const W: u32 = 320;
const H: u32 = 180;
const FOV: f32 = 0.9;
const DRY: SurfaceWeatherFrame = SurfaceWeatherFrame::DRY;
const SNOW: SurfaceWeatherFrame = SurfaceWeatherFrame {
    snow_cover: 1.0,
    ..SurfaceWeatherFrame::DRY
};
const WET: SurfaceWeatherFrame = SurfaceWeatherFrame {
    wetness: 1.0,
    ..SurfaceWeatherFrame::DRY
};

/// Serialises device use across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn device() -> RenderDevice {
    RenderDevice::headless().unwrap_or_else(|err| panic!("no GPU: {err}"))
}

/// Boulders without cast shadows; `cards` puts the hand-over under the nearest rock, else past the
/// farthest. The fade range moves no rock.
fn set(cards: bool) -> String {
    let (start, end) = if cards { (1.0, 2.0) } else { (5000.0, 5100.0) };
    format!(
        r#"
ScatterSet(
    version: 2,
    seed: 31,
    classes: [
        ScatterClass(
            name: "boulders",
            meshes: [
                ScatterMeshRef(mesh: "rock_a", weight: 1.0, min_scale: 3.0, max_scale: 6.0, scale_bias: 1.5),
                ScatterMeshRef(mesh: "rock_b", weight: 1.0, min_scale: 3.0, max_scale: 6.0, scale_bias: 1.5),
            ],
            cell_size: 10.0,
            density: 0.5,
            slope_max: 0.8,
            contact_ao: 0.0,
            cast_shadows: false,
            fade_start: {start:.1},
            fade_end: {end:.1},
        ),
    ],
)
"#
    )
}

fn layers() -> TerrainLayers {
    TerrainLayers::from_ron(
        r#"TerrainLayers(version: 1, wetness_default: 0.0, layers: [
            LayerDesc(name: "dust", albedo: (0.62, 0.50, 0.38), roughness: 0.92, tiling: 2.0,
                slope_min: 0.0, slope_max: 1.6, altitude_min: -1000.0, altitude_max: 5000.0,
                blend_sharpness: 0.15, triplanar: false),
        ])"#,
    )
    .unwrap_or_else(|err| panic!("layers: {err}"))
}

/// 1 km of ground rising away from the camera (toward -Z), so far rocks face it.
fn map() -> TerrainMap {
    let n = 257u32;
    let world = 1024.0f32;
    let mut heights = Vec::with_capacity((n * n) as usize);
    for row in 0..n {
        for _ in 0..n {
            heights.push(-0.1 * (row as f32 / (n - 1) as f32 - 0.5) * world);
        }
    }
    TerrainMap::from_heights(n, n, heights, world, 1.0, 0.0).unwrap_or_else(|err| panic!("map: {err}"))
}

struct Rig {
    device: RenderDevice,
    renderer: FrameRenderer,
    field: ScatterField,
    layer: ImpostorLayer,
    map: TerrainMap,
    post: PostSettings,
}

impl Rig {
    /// The rocks as cards (`cards`) or as meshes, their material taking the weather by `response`;
    /// `warm` turns the weather warm on.
    fn new(device: RenderDevice, cards: bool, response: WeatherResponse, warm: bool) -> Self {
        let map = map();
        let layers = layers();
        let set = ScatterSet::from_ron(&set(cards), Some(&layers)).unwrap_or_else(|err| panic!("set: {err}"));
        let mut library = ScatterLibrary::new();
        let colour = [0.30, 0.24, 0.20];
        for (name, seed, style) in [
            ("rock_a", 1, RockStyle::angular(colour)),
            ("rock_b", 2, RockStyle::rounded(colour)),
        ] {
            let mut rock = procedural_rock(seed, style);
            rock.material.weather = response;
            library.insert(name.into(), rock);
        }
        let source = ScatterSource {
            map: Arc::new(map.clone()),
            holes: None,
            layers: Some(layers.clone()),
            density_maps: regia_terrain::DensityMaps::new(),
        };
        let settings = ImpostorSettings {
            grid: 8,
            cell: 32,
            ..ImpostorSettings::default()
        };
        let mut field =
            ScatterField::new(&set, source, &library, 0xB7).unwrap_or_else(|err| panic!("field: {err}"));
        field.set_background_streaming(false);
        field.set_impostors(Some(settings));
        let mut draw = TerrainSharedDraw::new(&device, map.clone(), &layers, CdlodConfig::default(), 5)
            .unwrap_or_else(|err| panic!("terrain: {err}"));
        draw.set_warm_surface_weather(warm);
        let atlas = field.bake_impostors(Some(settings));
        let layer = ImpostorLayer::new(&device.device, &device.queue, &atlas);
        draw.set_impostors(Some(&layer));
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
        let post = PostSettings {
            auto_exposure: false,
            exposure_ev: 14.0,
            bloom: false,
            taa: false,
            ..PostSettings::default()
        };
        Self {
            device,
            renderer,
            field,
            layer,
            map,
            post,
        }
    }

    fn frame(&mut self, weather: SurfaceWeatherFrame, rocks: bool) -> Vec<u8> {
        self.renderer.set_surface_weather(weather);
        // Looking down on the rocks, so their upward faces show.
        let eye = [0.0, self.map.sample_bilinear(0.0, 420.0) + 45.0, 420.0];
        let target = [0.0, self.map.sample_bilinear(0.0, 300.0), 300.0];
        self.field.set_enabled(rocks);
        self.field.update(eye);
        self.layer.update(&self.device.queue, &self.field);
        let lab = LabScene {
            width: W,
            height: H,
            eye,
            target,
            fov_y: FOV,
            near: 0.1,
            far: 3000.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 9_000.0,
            double_sided: false,
            post: Some(self.post.clone()),
            directional: DirectionalLightUniform::new([0.45, -0.6, -0.65], [1.0, 0.95, 0.88], 60_000.0),
            local_lights: Vec::new(),
            materials: Vec::new(),
            meshes: Vec::new(),
        };
        let mut quality =
            FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
        // No temporal or screen-space history: a held frame draws the same bytes, so a comparison
        // sees the weather and nothing else.
        quality.taau = false;
        quality.render_scale_permille = 1000;
        quality.ssao = SsaoMode::Off;
        quality.gi = GiMode::Ambient;
        quality.screen_space_gi = false;
        quality.gi_probes = false;
        quality.ssr = false;
        quality.volumetric_fog = false;
        quality.volumetric_clouds = false;
        quality.cloud_reprojection = false;
        let mut scene = lab.as_frame_scene_with_quality(quality);
        scene.post = Some(&self.post);
        // No fog, but the rain's veil takes its mode: the sky in-scatter, as weather frames set it.
        // (With a flat color the ground scales the veil by a constant and meshes by the exposure.)
        scene.fog = FogSettings {
            enabled: false,
            sky_inscatter: true,
            ..FogSettings::default()
        };
        let view = ScatterView::look_at(eye, target, FOV, W as f32 / H as f32, 0.1, 3000.0)
            .with_sun([-0.45, 0.6, 0.65]);
        let mut meshes: Vec<FrameMesh<'_>> = Vec::new();
        self.field.collect(&view, &mut meshes);
        scene.meshes.extend(meshes);
        self.renderer
            .render_offscreen(&self.device, &scene)
            .unwrap_or_else(|err| panic!("frame: {err}"))
            .pixels
    }

    /// Three frames, the last returned (the shared draw's caches settle).
    fn settled(&mut self, weather: SurfaceWeatherFrame, rocks: bool) -> Vec<u8> {
        for _ in 0..2 {
            self.frame(weather, rocks);
        }
        self.frame(weather, rocks)
    }
}

/// sRGB byte to linear.
fn linear(byte: u8) -> f32 {
    let c = f32::from(byte) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Mean linear luminance over the pixels `px`.
fn mean_luma(image: &[u8], px: &[usize]) -> f32 {
    let sum: f32 = px
        .iter()
        .map(|&i| {
            0.2126 * linear(image[i * 4])
                + 0.7152 * linear(image[i * 4 + 1])
                + 0.0722 * linear(image[i * 4 + 2])
        })
        .sum();
    sum / px.len().max(1) as f32
}

/// The rocks as meshes and as cards, and the pixels both cover (dry frames against bare ground).
struct Pair {
    meshes: Rig,
    cards: Rig,
    rock: Vec<usize>,
    dry: (f32, f32),
}

impl Pair {
    fn new(response: WeatherResponse) -> Self {
        let device = device();
        let mut meshes = Rig::new(device.clone(), false, response, false);
        let mut cards = Rig::new(device, true, response, false);
        let bare = meshes.settled(DRY, false);
        let (m, c) = (meshes.settled(DRY, true), cards.settled(DRY, true));
        let covers = |image: &[u8], i: usize| {
            let d: i32 = (0..3)
                .map(|k| (i32::from(image[i * 4 + k]) - i32::from(bare[i * 4 + k])).abs())
                .sum();
            d > 18
        };
        let rock: Vec<usize> = (0..(W * H) as usize)
            .filter(|&i| covers(&m, i) && covers(&c, i))
            .collect();
        assert!(rock.len() > 500, "only {} rock pixels in both", rock.len());
        let dry = (mean_luma(&m, &rock), mean_luma(&c, &rock));
        assert!(
            (dry.1 / dry.0 - 1.0).abs() < 0.12,
            "dry cards {} against dry meshes {}",
            dry.1,
            dry.0
        );
        Self {
            meshes,
            cards,
            rock,
            dry,
        }
    }

    /// How much `weather` scales the rocks' brightness: `(meshes, cards)`.
    fn gain(&mut self, weather: SurfaceWeatherFrame) -> (f32, f32) {
        let m = self.meshes.settled(weather, true);
        let c = self.cards.settled(weather, true);
        let gain = (
            mean_luma(&m, &self.rock) / self.dry.0,
            mean_luma(&c, &self.rock) / self.dry.1,
        );
        println!("{weather:?}: meshes ×{:.3}, cards ×{:.3}", gain.0, gain.1);
        gain
    }
}

#[test]
fn cards_take_the_snow_the_meshes_take() {
    let _gpu = serial();
    let (mesh, card) = Pair::new(WeatherResponse::DEFAULT).gain(SNOW);
    assert!(mesh > 1.3, "snow barely shows on the mesh rocks: ×{mesh}");
    assert!(
        (card / mesh - 1.0).abs() < 0.15,
        "snow scales the cards ×{card}, the meshes ×{mesh}"
    );
}

#[test]
fn cards_darken_wet_like_the_meshes() {
    let _gpu = serial();
    let (mesh, card) = Pair::new(WeatherResponse {
        porosity: Some(1.0),
        ..WeatherResponse::DEFAULT
    })
    .gain(WET);
    assert!(mesh < 0.85, "wetness barely shows on the mesh rocks: ×{mesh}");
    assert!(
        (card / mesh - 1.0).abs() < 0.15,
        "wetness scales the cards ×{card}, the meshes ×{mesh}"
    );
}

/// Rain between the eye and the rock fades both alike.
#[test]
fn cards_fade_into_the_rain_like_the_meshes() {
    let _gpu = serial();
    let mut pair = Pair::new(WeatherResponse::DEFAULT);
    for rig in [&mut pair.meshes, &mut pair.cards] {
        rig.renderer.set_precipitation_extinction(0.01);
    }
    let (mesh, card) = pair.gain(DRY);
    assert!(
        (mesh - 1.0).abs() > 0.1,
        "the rain barely shows on the mesh rocks: ×{mesh}"
    );
    assert!(
        (card / mesh - 1.0).abs() < 0.1,
        "the rain scales the cards ×{card}, the meshes ×{mesh}"
    );
}

/// The material's own response reaches the cards: a rock that holds no snow stays bare.
#[test]
fn cards_follow_the_materials_weather_response() {
    let _gpu = serial();
    let none = WeatherResponse {
        snow: 0.0,
        ..WeatherResponse::DEFAULT
    };
    let held = Pair::new(WeatherResponse::DEFAULT).gain(SNOW).1;
    let bare = Pair::new(none).gain(SNOW).1;
    assert!(
        held > bare * 1.25,
        "snow ×{held} by the default response, ×{bare} by a response without snow"
    );
    assert!(
        (bare - 1.0).abs() < 0.1,
        "a rock without snow changed ×{bare} under snow"
    );
}

/// Dry frames compile no weather pipeline, and a rig that went through snow draws the first dry
/// picture again.
#[test]
fn a_dry_frame_keeps_its_bytes_and_pipelines() {
    let _gpu = serial();
    let mut rig = Rig::new(device(), true, WeatherResponse::DEFAULT, false);
    let before = rig.settled(DRY, true);
    let built = regia_render::pipeline_cache::pipelines_created();
    rig.settled(DRY, true);
    assert_eq!(
        regia_render::pipeline_cache::pipelines_created(),
        built,
        "a dry frame compiled a pipeline"
    );
    let snowy = rig.settled(SNOW, true);
    assert!(snowy != before, "the snow changed nothing");
    assert!(rig.settled(DRY, true) == before, "dry again differs");
}

/// With the weather warm on, the first snowy frame compiles nothing.
#[test]
fn the_weather_warm_builds_the_cards_variant() {
    let _gpu = serial();
    let mut rig = Rig::new(device(), true, WeatherResponse::DEFAULT, true);
    rig.frame(DRY, true);
    rig.renderer.warm_shared_pipelines();
    let built = regia_render::pipeline_cache::pipelines_created();
    rig.settled(SNOW, true);
    assert_eq!(
        regia_render::pipeline_cache::pipelines_created(),
        built,
        "the first snowy frame compiled"
    );
}

/// The dry card draw holds none of the weather code; the weather draw holds it.
#[test]
fn the_dry_card_source_has_none_of_the_weather() {
    use regia_terrain::gpu::impostor::{draw_source, weather_draw_source};
    let terrain = include_str!("../src/gpu/terrain.wgsl");
    let dry = draw_source(&regia_terrain::gpu::without_surface_weather(terrain));
    let full = weather_draw_source(terrain);
    for name in ["imp_weather", "material.weather", "weather_apply"] {
        assert!(!dry.contains(name), "the dry draw holds `{name}`");
        assert!(full.contains(name), "the weather draw lacks `{name}`");
    }
}
