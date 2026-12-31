// SPDX-License-Identifier: MPL-2.0
//! The grass field past its blades on the runtime frame path (ADR-16655): with the far tint on,
//! the ground takes over the field's colour and cover where the density law thins the blades out.
//!
//! - No seam: across the fade ring the frame keeps the look of a field whose blades are drawn all
//!   the way (a tier with a longer full-density radius). With the tint off the ground past the
//!   ring is bare.
//! - The mask decides: two classes on two halves of the map stay apart past the range, and a
//!   burnt patch out there is bare.
//! - Off is free: the bytes of a frame that never asked for the tint, also after a switch on and
//!   back, and shader text without a line of it.
//!
//! `REGIA_WRITE_EVIDENCE=<dir>` writes the frames as PNGs under `<dir>/grass_far_tint/`.

use std::collections::BTreeMap;

use regia_render::{
    DirectionalLightUniform, FrameQuality, FrameRenderer, LabScene, PostSettings, RenderDevice,
    RenderProfile, RenderProfilePreset, SharedPassDraw,
};
use regia_terrain::grass::{GrassMultipliers, MultiplierImage};
use regia_terrain::{
    CdlodConfig, GrassClass, GrassLayer, GrassMask, GrassMaskInputs, GrassQuality, GrassReport, GrassRequest,
    GrassSet, GrassSetLoad, TerrainGrassHandle, TerrainLayers, TerrainMap, TerrainSharedDraw,
};

const W: u32 = 480;
const H: u32 = 270;
const FOV: f32 = 0.9;
/// Eye height over the flat ground, and the distance it looks at, metres.
const EYE_M: f32 = 5.0;
const LOOK_M: f32 = 26.0;
/// The far-tinted field's range: the Low tier's 70 m scaled down, so that the ring and the ground
/// behind it lie inside the 40 m the Ultra tier draws at full density.
const RANGE_SCALE: f32 = 0.45;
const RANGE_M: f32 = 70.0 * RANGE_SCALE;
/// The Low tier's density, asked of the reference tier too.
const DENSITY: f32 = 0.45;

/// Serialises device use across this binary's test threads (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Blue ground: no grass colour is near it.
fn layers() -> TerrainLayers {
    TerrainLayers::from_ron(
        r#"TerrainLayers(version: 1, wetness_default: 0.0, layers: [
            LayerDesc(name: "ground", albedo: (0.05, 0.08, 0.32), roughness: 0.92, tiling: 2.0,
                slope_min: 0.0, slope_max: 1.6, altitude_min: -1000.0, altitude_max: 5000.0,
                blend_sharpness: 0.15, triplanar: false),
        ])"#,
    )
    .expect("layers")
}

fn class(name: &str, base: [f32; 3], tip: [f32; 3]) -> GrassClass {
    GrassClass {
        name: name.into(),
        density: 24.0,
        noise_amount: 0.0,
        // The Low tier's blade cap, so both tiers grow the same field.
        blades: 5,
        blade_width: 0.014,
        base_color: base,
        tip_color: tip,
        green_fraction: 0.0,
        ..GrassClass::winter_dead()
    }
}

/// Straw on the west half of the map and a red flower field on the east half.
fn two_halves() -> (GrassSet, GrassMultipliers) {
    let half = |west: u8, east: u8| MultiplierImage {
        side: 64,
        texels: (0..64 * 64)
            .map(|i| if i % 64 < 32 { west } else { east })
            .collect(),
    };
    let set = GrassSet {
        classes: vec![
            class("straw", [0.24, 0.18, 0.10], [0.58, 0.47, 0.30]),
            class("flowers", [0.30, 0.03, 0.03], [0.60, 0.05, 0.06]),
        ],
        ..GrassSet::default()
    };
    let by_class = BTreeMap::from([
        ("straw".to_owned(), half(255, 0)),
        ("flowers".to_owned(), half(0, 255)),
    ]);
    (set, GrassMultipliers { by_class })
}

struct Rig {
    device: RenderDevice,
    renderer: FrameRenderer,
    handle: Option<TerrainGrassHandle>,
    post: PostSettings,
}

impl Rig {
    fn new(request: Option<GrassRequest>) -> Self {
        let (set, multipliers) = two_halves();
        Self::with_set(request, set, Some(&multipliers))
    }

    fn with_set(
        request: Option<GrassRequest>,
        set: GrassSet,
        multipliers: Option<&GrassMultipliers>,
    ) -> Self {
        let device = RenderDevice::headless().unwrap_or_else(|err| panic!("no GPU: {err}"));
        let map = TerrainMap::from_heights(129, 129, vec![0.0; 129 * 129], 256.0, 1.0, 0.0).expect("map");
        let layers = layers();
        let mut draw = TerrainSharedDraw::new(&device, map.clone(), &layers, CdlodConfig::default(), 4)
            .expect("terrain");
        let handle = request.map(|request| {
            let inputs = GrassMaskInputs {
                layers: Some(&layers),
                multipliers,
                ..GrassMaskInputs::new(&map)
            };
            let mask = GrassMask::build(&set, &inputs).expect("mask");
            let layer = GrassLayer::new(&device.device, &device.queue, set, mask).expect("grass layer");
            let handle = layer.handle();
            handle.set_request(request);
            draw.set_grass(Some(layer));
            handle
        });
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(draw) as Box<dyn SharedPassDraw + Send + Sync>));
        Self {
            device,
            renderer,
            handle,
            post: PostSettings {
                auto_exposure: false,
                exposure_ev: 14.0,
                bloom: false,
                taa: false,
                ..PostSettings::default()
            },
        }
    }

    fn handle(&self) -> &TerrainGrassHandle {
        self.handle.as_ref().expect("a grass layer")
    }

    fn report(&self) -> GrassReport {
        self.handle().report()
    }

    fn frame(&mut self, name: &str) -> Vec<u8> {
        let lab = LabScene {
            width: W,
            height: H,
            eye: [0.0, EYE_M, 0.0],
            target: [0.0, 0.0, -LOOK_M],
            fov_y: FOV,
            near: 0.05,
            far: 2000.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 9_000.0,
            double_sided: false,
            post: Some(self.post.clone()),
            directional: DirectionalLightUniform::new([0.45, -0.75, -0.30], [1.0, 0.95, 0.88], 60_000.0),
            local_lights: Vec::new(),
            materials: Vec::new(),
            meshes: Vec::new(),
        };
        let mut quality =
            FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
        quality.taau = false;
        // The probes gather light over many frames, so a rig's second frame would differ from its first.
        quality.gi_probes = false;
        quality.render_scale_permille = 1000;
        let mut scene = lab.as_frame_scene_with_quality(quality);
        scene.post = Some(&self.post);
        let pixels = self
            .renderer
            .render_offscreen(&self.device, &scene)
            .unwrap_or_else(|err| panic!("frame: {err}"))
            .pixels;
        write_evidence(name, &pixels);
        pixels
    }
}

fn write_evidence(name: &str, pixels: &[u8]) {
    let Some(dir) = regia_core::brand::env_var_os("REGIA_WRITE_EVIDENCE") else {
        return;
    };
    let dir = std::path::Path::new(&dir).join("grass_far_tint");
    let _ = std::fs::create_dir_all(&dir);
    let Ok(file) = std::fs::File::create(dir.join(format!("{name}.png"))) else {
        return;
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

/// The Low tier's short field.
fn short(far_tint: Option<bool>) -> GrassRequest {
    GrassRequest {
        quality: Some(GrassQuality::Low),
        range_scale: RANGE_SCALE,
        shadows: false,
        far_tint,
        ..GrassRequest::default()
    }
}

/// The same field with every blade drawn out to 40 m.
fn full() -> GrassRequest {
    GrassRequest {
        quality: Some(GrassQuality::Ultra),
        density_scale: DENSITY,
        shadows: false,
        ..GrassRequest::default()
    }
}

/// Where the ray of pixel `(x, y)` meets the ground: its distance from the eye and world x, z.
fn ground_hit(x: u32, y: u32) -> Option<(f32, f32, f32)> {
    let length = (EYE_M * EYE_M + LOOK_M * LOOK_M).sqrt();
    let (down, ahead) = (EYE_M / length, LOOK_M / length);
    let tan = (FOV * 0.5).tan();
    let v = (1.0 - 2.0 * (y as f32 + 0.5) / H as f32) * tan;
    let u = (2.0 * (x as f32 + 0.5) / W as f32 - 1.0) * tan * W as f32 / H as f32;
    // Forward (0, -down, -ahead), up (0, ahead, -down), right (1, 0, 0).
    let dir = [u, v * ahead - down, -ahead - v * down];
    if dir[1] >= -1.0e-4 {
        return None;
    }
    let t = EYE_M / -dir[1];
    let reach = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt() * t;
    Some((reach, dir[0] * t, dir[2] * t))
}

/// Linear light of a display byte (the sRGB curve), 0..1.
fn to_linear(byte: u8) -> f32 {
    let v = f32::from(byte) / 255.0;
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// The display value 0..255 of a linear light 0..1.
fn to_display(light: f32) -> f32 {
    255.0
        * if light <= 0.003_130_8 {
            light * 12.92
        } else {
            1.055 * light.powf(1.0 / 2.4) - 0.055
        }
}

/// The mean display colour of the ground `near..far` metres from the eye where `keep(x, z)`. The mean
/// is of the light, not of the display bytes: a sparse field of bright blades and an even tint of the
/// same cover send the eye the same light, and the bytes' mean would call the blades darker.
fn band(pixels: &[u8], near: f32, far: f32, keep: impl Fn(f32, f32) -> bool) -> [f32; 3] {
    let (mut sum, mut count) = ([0.0f32; 3], 0.0f32);
    for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let hit = ground_hit(i as u32 % W, i as u32 / W);
        if hit.is_some_and(|(d, x, z)| (near..far).contains(&d) && keep(x, z)) {
            for (s, c) in sum.iter_mut().zip(p) {
                *s += to_linear(*c);
            }
            count += 1.0;
        }
    }
    assert!(count > 200.0, "{count} pixels {near}..{far} m away");
    sum.map(|s| to_display(s / count))
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    a.iter()
        .zip(b)
        .map(|(a, b)| (a - b) * (a - b))
        .sum::<f32>()
        .sqrt()
}

/// Whether the rig's device has room for the far mask; a desktop device must.
fn supported(rig: &Rig) -> bool {
    let room = rig.device.device.limits().max_sampled_textures_per_shader_stage >= 48;
    assert_eq!(rig.report().far_tint_supported, room);
    if !room {
        eprintln!("the device has no room for the far mask: nothing to test");
    }
    room
}

#[test]
fn no_seam_where_the_blades_fade_out() {
    let _gpu = serial();
    let bare = Rig::new(None).frame("bare");
    let field = Rig::new(Some(full())).frame("full_field");
    let off = Rig::new(Some(short(Some(false)))).frame("short_off");
    let mut rig = Rig::new(Some(short(Some(true))));
    let on = rig.frame("short_on");
    if !supported(&rig) {
        return;
    }
    assert!(rig.report().far_tint, "{:?}", rig.report());
    // How far a band is from the field drawn with all its blades, in units of the bare ground's
    // distance: 0 is the field, 1 is no field.
    let miss = |frame: &[u8], near: f32, far: f32, west: bool| {
        let mean = |pixels: &[u8]| band(pixels, near * RANGE_M, far * RANGE_M, |x, _| (x < 0.0) == west);
        let field = mean(&field);
        let contrast = distance(mean(&bare), field);
        assert!(contrast > 12.0, "the field does not stand out: {contrast}");
        distance(mean(frame), field) / contrast
    };
    for west in [true, false] {
        for (name, frame) in [("off", &off), ("on", &on)] {
            let rings: Vec<f32> = [(0.4, 0.6), (0.6, 0.75), (0.75, 0.9), (0.9, 1.0), (1.02, 1.2)]
                .iter()
                .map(|&(near, far)| miss(frame, near, far, west))
                .collect();
            eprintln!("west {west} {name}: {rings:.3?}");
        }
        let (inside, outside) = ((0.6, 0.75), (1.02, 1.2));
        let bare_outside = miss(&off, outside.0, outside.1, west);
        assert!(
            bare_outside > 0.9,
            "without the tint the ground is bare: {bare_outside}"
        );
        let (a, b) = (
            miss(&on, inside.0, inside.1, west),
            miss(&on, outside.0, outside.1, west),
        );
        assert!(b < 0.35, "past the ring the field is {b} away");
        assert!((a - b).abs() < 0.2, "a seam at the ring: {a} inside, {b} outside");
    }
}

#[test]
fn the_mask_colours_the_ground_past_the_range() {
    let _gpu = serial();
    let mut rig = Rig::new(Some(short(Some(true))));
    let on = rig.frame("halves");
    if !supported(&rig) {
        return;
    }
    let (near, far) = (1.05 * RANGE_M, 2.0 * RANGE_M);
    let straw = band(&on, near, far, |x, _| x < -2.0);
    let flowers = band(&on, near, far, |x, _| x > 2.0);
    eprintln!("straw {straw:?} flowers {flowers:?}");
    assert!(straw[1] > flowers[1] + 10.0, "{straw:?} {flowers:?}");
    // A burnt patch past the range is bare ground again, and nothing else moves.
    let (x, z, radius) = (-8.0f32, -1.3 * RANGE_M, 6.0f32);
    rig.handle().scale_density(x, z, radius, 0.0);
    let burnt = rig.frame("burnt");
    let bare = Rig::new(None).frame("bare");
    let from = |px: f32, pz: f32| ((px - x).powi(2) + (pz - z).powi(2)).sqrt();
    let patch = |pixels: &[u8]| band(pixels, near, far, |px, pz| from(px, pz) < radius - 2.0);
    let (burnt_miss, field_miss) = (
        distance(patch(&burnt), patch(&bare)),
        distance(patch(&on), patch(&bare)),
    );
    eprintln!("patch: burnt {burnt_miss}, field {field_miss}");
    assert!(burnt_miss < 0.15 * field_miss, "{burnt_miss} of {field_miss}");
    let rest = |pixels: &[u8]| band(pixels, near, far, |px, pz| from(px, pz) > radius + 6.0);
    assert!(distance(rest(&burnt), rest(&on)) < 0.05);
}

#[test]
fn off_keeps_the_bytes_and_the_shader() {
    let _gpu = serial();
    let mut plain = Rig::new(Some(short(None)));
    let before = plain.frame("default");
    assert!(!plain.report().far_tint);
    let mut rig = Rig::new(Some(short(Some(false))));
    assert!(rig.frame("off") == before, "switched off, the frame differs");
    if !supported(&rig) {
        return;
    }
    rig.handle().set_request(short(Some(true)));
    let on = rig.frame("switched_on");
    assert!(rig.report().far_tint);
    assert!(on != before, "the tint changed nothing");
    let fresh = Rig::new(Some(short(Some(true)))).frame("fresh_on");
    assert!(on == fresh, "a switch on differs from a start with it");
    rig.handle().set_request(short(Some(false)));
    assert!(rig.frame("switched_off") == before, "a switch back differs");
    assert!(!rig.report().far_tint);
}

/// A set loaded at runtime with another class count gives the ground a mask of its own classes: the
/// frame is the one a layer made with that set draws.
#[test]
fn a_loaded_set_with_more_classes_colours_the_ground() {
    let _gpu = serial();
    let set = GrassSet {
        classes: vec![
            class("straw", [0.24, 0.18, 0.10], [0.58, 0.47, 0.30]),
            class("flowers", [0.30, 0.03, 0.03], [0.60, 0.05, 0.06]),
            class("bluebells", [0.03, 0.04, 0.40], [0.05, 0.08, 0.80]),
        ],
        ..GrassSet::default()
    };
    let mut rig = Rig::new(Some(short(Some(true))));
    let before = rig.frame("before_load");
    if !supported(&rig) {
        return;
    }
    rig.handle().load_set(GrassSetLoad {
        set: set.clone(),
        ..GrassSetLoad::default()
    });
    let loaded = rig.frame("loaded");
    assert_eq!(rig.handle().set_error(), None);
    assert_eq!(rig.handle().sets_loaded(), 1);
    assert!(rig.report().far_tint, "{:?}", rig.report());
    let fresh = Rig::with_set(Some(short(Some(true))), set, None).frame("fresh_set");
    let past = |pixels: &[u8]| band(pixels, 1.05 * RANGE_M, 2.0 * RANGE_M, |_, _| true);
    assert!(
        distance(past(&loaded), past(&before)) > 5.0,
        "the ground kept the old set"
    );
    let miss = distance(past(&loaded), past(&fresh));
    assert!(miss < 0.05, "the loaded field is {miss} from a fresh one");
}

/// The stripper leaves no line of the tint, and commutes with the terrain's others.
#[test]
fn the_stripped_shader_never_heard_of_it() {
    use regia_terrain::gpu::{
        shared_source, without_aniso_footprint, without_cloud_map, without_cost_views, without_debug_views,
        without_grass_far, without_ground_look, without_surface_weather,
    };
    type Stripper = fn(&str) -> String;
    let others: [Stripper; 6] = [
        without_surface_weather,
        without_ground_look,
        without_cost_views,
        without_debug_views,
        without_cloud_map,
        without_aniso_footprint,
    ];
    for (hw_height, lights) in [(false, false), (false, true), (true, false), (true, true)] {
        let full = shared_source(hw_height, lights);
        assert!(full.contains("grass_far_field("));
        let off = without_grass_far(&full);
        assert!(!off.contains("grass_far") && !off.contains("GrassFar"));
        for other in others {
            assert_eq!(without_grass_far(&other(&full)), other(&off));
            for source in [other(&full), other(&off)] {
                if let Err(err) = naga::front::wgsl::parse_str(&source) {
                    panic!("{}", err.emit_to_string(&source));
                }
            }
        }
    }
}
