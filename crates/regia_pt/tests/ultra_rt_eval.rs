// SPDX-License-Identifier: MPL-2.0
//! Desktop Ultra ray-tracing evaluation (ADR-14165): ReSTIR GI on hardware ray queries
//! (ADR-3349) and the ray-query sun trace (`RenderProfile::sun_shadow_trace`, ADR-2035), each
//! off, on, and both, at Desktop Ultra's own frame quality.
//!
//! Every test is a hand-run measurement (`--ignored --nocapture --test-threads=1`). Each prints
//! its table and, with `$REGIA_ULTRA_RT_OUT` set, writes `<test>.md` and the plate sheets
//! (`plates/*.png`: off | sun trace | ReSTIR GI | both | path tracer) there. No quality target and
//! no wall-clock number is asserted: the tables are the evidence. A test asserts only what would
//! make its rows meaningless: that the variant a row names actually ran.
//!
//! - `ultra_rt_gi_rows`: the GI acceptance rooms (trench, color room, sealed box) against the
//!   tracer at [`REFERENCE_SPP`]: indirect-diffuse FLIP mean / p95 / p99, relative RMSE, energy,
//!   beauty FLIP mean / p99, and the sealed box's leak.
//! - `ultra_rt_sun_rows`: the § 2.2 sun-shadow rows (visibility FLIP, penumbra at 1, 5 and 20 m,
//!   contact gap at 1440p) with the trace off and on.
//! - `ultra_rt_temporal_rows`: Ultra with TAAU: held-view shimmer (frame-to-frame FLIP) and
//!   motion (a strafed frame against the converged frame at the same pose, and the frames the
//!   strafed renderer needs to settle once the camera stops).
//! - `ultra_rt_cost_rows`: 2560 × 1440 GPU timestamps per pass, p50 and p99 over
//!   [`MEASURED_SAMPLES`] samples after a [`WARM_UP`] warm-up, the four variants interleaved on
//!   one device, with the hitch counters of `specs/27` § 2.4.
//! - `ultra_rt_fallback_without_ray_queries`: an ordinary device (no ray queries): every
//!   variant renders, ReSTIR GI reports `no_ray_query` and allocates nothing, the sun trace
//!   takes a non-ray-query variant. Run on a card without ray queries for the hardware proof.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regia_core::glam::Vec3;
use regia_pt::extract::{ExtractOptions, from_frame};
use regia_pt::{PathTracer, PtImage, PtSettings, PtSky};
use regia_render::compare::{DEFAULT_PPD, compare_linear, display_encode, flip};
use regia_render::hwrt::{RtShadowRequest, SunShadowVariant};
use regia_render::restir_gi::RestirGiFallback;
use regia_render::{
    AtmosphereParameters, AtmospherePreset, DirectionalLightUniform, FramePathCounters, FrameQuality,
    FrameRenderer, GiMode, LabMaterial, LabMesh, LabScene, LabVertex, OutdoorParams, PostSettings,
    RenderDevice, RenderProfile, RenderProfilePreset, SsaoMode, frame_path_counters,
};
use regia_test_utils::gi_error::{
    GiErrorInput, luminance, measure, quantile, shadow_mask, sub_planes, surface_mask,
};
use regia_test_utils::gi_scenes::{GiScene, color_room, sealed_box, trench};
use regia_test_utils::spec27::edge_width;

/// Path-tracer samples per pixel of every reference.
const REFERENCE_SPP: u32 = 1024;
/// Size of the GI rows' frames.
const GI_W: u32 = 256;
const GI_H: u32 = 160;
/// Frames before a still capture: the probes and the reservoirs converge.
const CONVERGE_FRAMES: u32 = 64;
/// Frames of the held-view stability window.
const HELD_FRAMES: u32 = 32;
/// Frames of the strafe in the motion row, and the strafe per frame, meters.
const STRAFE_FRAMES: u32 = 24;
const STRAFE_STEP_M: f32 = 0.03;
/// Frame-to-frame FLIP under which a frame counts as settled.
const SETTLED_FLIP: f32 = 0.01;
/// The cost rows' GPU samples per variant, and the wall-clock warm-up before them.
const MEASURED_SAMPLES: usize = 600;
const WARM_UP: Duration = Duration::from_secs(2);
/// Cost rows' output size.
const COST_SIZE: (u32, u32) = (2560, 1440);
/// `specs/79` sealed-room leak bound: interior over exterior ground.
const LEAK_TARGET: f32 = 0.005;

/// Angular radius (tangent) of the sun, as the raster's PCSS and the calibration suite use it.
const SUN_RADIUS: f32 = 0.004_675;
const SUN_ELEVATION_DEG: f32 = 45.0;
const SUN_LUX: f32 = 100_000.0;
const SUN_EV: f32 = 14.4;

/// One column of the evaluation: what the profile asks for.
#[derive(Clone, Copy, Debug)]
struct Variant {
    name: &'static str,
    sun: RtShadowRequest,
    restir: bool,
}

const VARIANTS: [Variant; 4] = [
    Variant {
        name: "off",
        sun: RtShadowRequest::Off,
        restir: false,
    },
    Variant {
        name: "sun_trace",
        sun: RtShadowRequest::On,
        restir: false,
    },
    Variant {
        name: "restir_gi",
        sun: RtShadowRequest::Off,
        restir: true,
    },
    Variant {
        name: "both",
        sun: RtShadowRequest::On,
        restir: true,
    },
];

fn ray_device() -> &'static RenderDevice {
    static D: OnceLock<RenderDevice> = OnceLock::new();
    D.get_or_init(|| RenderDevice::headless_with_ray_queries().expect("a headless device"))
}

fn tracer() -> &'static PathTracer {
    static T: OnceLock<PathTracer> = OnceLock::new();
    T.get_or_init(|| PathTracer::new(ray_device()).expect("compile the path tracer"))
}

fn ray_queries(device: &RenderDevice) -> bool {
    let features = device.device.features();
    features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
        && features.contains(wgpu::Features::EXPERIMENTAL_RAY_HIT_VERTEX_RETURN)
}

fn describe(device: &RenderDevice) -> String {
    let info = device.adapter.get_info();
    format!(
        "{} ({:?}, {:?}, driver {} {}), ray queries + vertex return: {}",
        info.name,
        info.backend,
        info.device_type,
        info.driver,
        info.driver_info,
        ray_queries(device)
    )
}

/// The host's 1-minute load average, when the OS reports one.
fn host_load() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().next().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn out_dir() -> Option<std::path::PathBuf> {
    regia_core::brand::env_var_os("REGIA_ULTRA_RT_OUT").map(std::path::PathBuf::from)
}

fn write_report(name: &str, text: &str) {
    eprintln!("\n{text}");
    let Some(dir) = out_dir() else {
        return;
    };
    let path = dir.join(format!("{name}.md"));
    if let Err(error) =
        std::fs::create_dir_all(&dir).and_then(|()| regia_test_utils::write_atomic(&path, text.as_bytes()))
    {
        eprintln!("REGIA_ULTRA_RT_OUT: {error}");
    }
}

/// Writes `plates/<name>.png`: `panels` side by side, each `w × h` linear HDR through the
/// display transform at `ev`.
fn plate_sheet(name: &str, w: u32, h: u32, ev: f32, panels: &[&[[f32; 3]]]) {
    let Some(dir) = out_dir() else {
        return;
    };
    let dir = dir.join("plates");
    if let Err(error) = std::fs::create_dir_all(&dir) {
        eprintln!("plates: {error}");
        return;
    }
    let (w, h) = (w as usize, h as usize);
    let gap = 4usize;
    let total_w = panels.len() * w + (panels.len().saturating_sub(1)) * gap;
    let mut rgba = vec![0u8; total_w * h * 4];
    for (k, panel) in panels.iter().enumerate() {
        let encoded = display_encode(panel, ev);
        for y in 0..h {
            for x in 0..w {
                let c = encoded[y * w + x];
                let o = (y * total_w + k * (w + gap) + x) * 4;
                let e = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                rgba[o..o + 4].copy_from_slice(&[e(c[0]), e(c[1]), e(c[2]), 255]);
            }
        }
    }
    if let Err(error) =
        regia_pt::output::write_png(&dir.join(format!("{name}.png")), total_w as u32, h as u32, &rgba)
    {
        eprintln!("plate {name}: {error}");
    }
}

/// Gray visibility panels side by side (the sun rows' plates).
fn gray_sheet(name: &str, w: u32, h: u32, panels: &[&[f32]]) {
    let rgb: Vec<Vec<[f32; 3]>> = panels
        .iter()
        .map(|p| p.iter().map(|v| [v.clamp(0.0, 1.0); 3]).collect())
        .collect();
    // Write linear [0, 1] visibility directly as grayscale bytes without the HDR display transform.
    let Some(dir) = out_dir() else {
        return;
    };
    let dir = dir.join("plates");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let (w, h) = (w as usize, h as usize);
    let gap = 4usize;
    let total_w = rgb.len() * w + (rgb.len().saturating_sub(1)) * gap;
    let mut rgba = vec![0u8; total_w * h * 4];
    for (k, panel) in rgb.iter().enumerate() {
        for y in 0..h {
            for x in 0..w {
                let b = (panel[y * w + x][0] * 255.0 + 0.5) as u8;
                let o = (y * total_w + k * (w + gap) + x) * 4;
                rgba[o..o + 4].copy_from_slice(&[b, b, b, 255]);
            }
        }
    }
    if let Err(error) =
        regia_pt::output::write_png(&dir.join(format!("{name}.png")), total_w as u32, h as u32, &rgba)
    {
        eprintln!("plate {name}: {error}");
    }
}

// --- Frame quality --------------------------------------------------------------------------

/// Desktop Ultra's own frame quality with `v`'s switches.
fn ultra(v: Variant) -> FrameQuality {
    let mut profile = RenderProfile::from_preset(RenderProfilePreset::DesktopUltra);
    profile.sun_shadow_trace = v.sun;
    profile.restir_gi = v.restir;
    FrameQuality::from_profile(&profile)
}

/// Ultra for a still compared with the tracer: native scale without temporal upscaling, and none
/// of the terms the tracer's extraction does not carry (fog, clouds, reflections, baked GI). GI
/// stays Ultra's own (probes and screen-space GI).
fn still(v: Variant) -> FrameQuality {
    let mut q = ultra(v);
    q.taau = false;
    q.msaa_samples = 1;
    q.render_scale_permille = 1000;
    q.horizontal_plus = false;
    q.volumetric_fog = false;
    q.volumetric_clouds = false;
    q.ssr = false;
    q.reflection_probes = false;
    q.baked_gi = false;
    q
}

/// The same frame with every indirect term off: the direct light `sub_planes` removes.
fn direct_only(v: Variant) -> FrameQuality {
    FrameQuality {
        gi: GiMode::Ambient,
        gi_probes: false,
        screen_space_gi: false,
        restir_gi: false,
        ssao: SsaoMode::Off,
        ..still(v)
    }
}

fn gi_renderer(scene: &GiScene, probes: bool) -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_settings(scene.ddgi.clone());
    renderer.set_ddgi_enabled(Some(probes));
    renderer
}

/// The last of `frames` frames' linear HDR.
fn capture(
    renderer: &mut FrameRenderer,
    lab: &LabScene,
    quality: FrameQuality,
    frames: u32,
) -> Vec<[f32; 3]> {
    let device = ray_device();
    let frame = lab.as_frame_scene_with_quality(quality);
    for index in 0..frames {
        if index + 1 == frames {
            renderer.request_hdr_capture();
        }
        renderer.render_offscreen(device, &frame).expect("frame");
    }
    renderer
        .take_hdr_capture(device)
        .expect("read back")
        .expect("the frame recorded its HDR copy")
        .rgb
}

/// Checks that the variant a row names ran on this device.
fn assert_ran(renderer: &FrameRenderer, v: Variant, rq: bool, context: &str) {
    let restir = renderer.restir_gi_report();
    if v.restir && rq {
        assert!(restir.active, "{context}: ReSTIR GI did not run: {restir:?}");
    }
    if !v.restir {
        assert!(!restir.active, "{context}: ReSTIR GI ran while off");
    }
    let sun = renderer.sun_trace_report().selection.variant;
    if v.sun == RtShadowRequest::On && rq {
        assert_eq!(
            sun,
            SunShadowVariant::RayQuery,
            "{context}: {:?}",
            renderer.sun_trace_report()
        );
    }
    if v.sun == RtShadowRequest::Off {
        assert_eq!(sun, SunShadowVariant::ShadowMap, "{context}");
    }
}

fn path_name(renderer: &FrameRenderer) -> String {
    let restir = renderer.restir_gi_report();
    let gi = if restir.active {
        "restir".to_owned()
    } else {
        format!(
            "gi fallback {}",
            restir.fallback.map_or("off", RestirGiFallback::as_str)
        )
    };
    format!(
        "{} / {gi}",
        renderer.sun_trace_report().selection.variant.as_str()
    )
}

fn masked(values: &[f32], mask: &[bool]) -> Vec<f32> {
    values
        .iter()
        .zip(mask)
        .filter(|(_, m)| **m)
        .map(|(v, _)| *v)
        .collect()
}

fn mean(values: &[f32]) -> f32 {
    (values.iter().map(|v| f64::from(*v)).sum::<f64>() / values.len().max(1) as f64) as f32
}

/// Mean and p99 FLIP of `test` against `reference` over `mask` (outside it both read the
/// reference), through the display transform at `ev`.
fn flip_mean_p99(
    reference: &[[f32; 3]],
    test: &[[f32; 3]],
    mask: &[bool],
    w: u32,
    h: u32,
    ev: f32,
) -> (f32, f32) {
    let blended: Vec<[f32; 3]> = test
        .iter()
        .zip(reference)
        .zip(mask)
        .map(|((t, r), m)| if *m { *t } else { *r })
        .collect();
    let (_, f) = compare_linear(reference, &blended, w, h, ev, DEFAULT_PPD);
    let v = masked(&f.map, mask);
    (mean(&v), quantile(&v, 0.99))
}

// --- GI rows --------------------------------------------------------------------------------

fn sized(mut scene: GiScene) -> GiScene {
    scene.lab.width = GI_W;
    scene.lab.height = GI_H;
    scene.ddgi.screen_max = [GI_W / 2, GI_H / 2];
    scene
}

fn reference(scene: &GiScene) -> PtImage {
    let frame = scene.lab.as_frame_scene_with_quality(still(VARIANTS[0]));
    let pt = from_frame(&frame, &ExtractOptions::default());
    tracer()
        .render(
            &pt,
            &PtSettings {
                spp: REFERENCE_SPP,
                max_bounces: 6,
                seed: 23,
                jitter: false,
                samples_per_submit: 8,
                ..PtSettings::default()
            },
        )
        .expect("trace the reference")
}

#[test]
#[ignore = "measurement: run on a card with --ignored --nocapture --test-threads=1 (ADR-14165)"]
fn ultra_rt_gi_rows() {
    let device = ray_device();
    let rq = ray_queries(device);
    let mut text = String::new();
    let _ = writeln!(
        text,
        "## GI rows ({GI_W}x{GI_H}, Desktop Ultra still, PT {REFERENCE_SPP} spp, 6 bounces)\n\nAdapter: {}  \nHost load at start: {}\n",
        describe(device),
        host_load()
    );
    let _ = writeln!(
        text,
        "| scene | variant | path | indirect FLIP mean | p95 | p99 | rel RMSE | energy (test/ref) | beauty FLIP mean | beauty p99 | leak % |"
    );
    let _ = writeln!(text, "|---|---|---|---|---|---|---|---|---|---|---|");
    for scene in [trench(), color_room(), sealed_box()].map(sized) {
        let image = reference(&scene);
        let (w, h) = (image.width, image.height);
        let surface = surface_mask(&image.depth, w, h, 0.05);
        let shadow = shadow_mask(&surface, &image.shadow, &image.direct, 0.05);
        let ev = scene.lab.exposure_ev;
        let mut panels: Vec<Vec<[f32; 3]>> = Vec::new();
        for v in VARIANTS {
            let mut lab = scene.lab.clone();
            lab.ambient_lux = 0.0;
            let direct = capture(&mut gi_renderer(&scene, false), &lab, direct_only(v), 4);
            let mut renderer = gi_renderer(&scene, true);
            let full = capture(&mut renderer, &scene.lab, still(v), CONVERGE_FRAMES);
            assert_ran(&renderer, v, rq, scene.name);
            let indirect = sub_planes(&full, &direct);
            let error = measure(&GiErrorInput {
                reference: &image.indirect_diffuse,
                test: &indirect,
                surface: &surface,
                shadow: &shadow,
                width: w,
                height: h,
                ev100: ev,
                scale: scene.scale,
            });
            let (_, ind_p99) = flip_mean_p99(&image.indirect_diffuse, &indirect, &surface, w, h, ev);
            let (b_mean, b_p99) = flip_mean_p99(&image.beauty, &full, &surface, w, h, ev);
            let leak = scene
                .scale
                .map_or("-".to_owned(), |s| format!("{:.3}", 100.0 * error.mean_test / s));
            let energy = if error.mean_reference > 0.0 {
                error.mean_test / error.mean_reference
            } else {
                f32::NAN
            };
            let _ = writeln!(
                text,
                "| {} | {} | {} | {:.4} | {:.4} | {ind_p99:.4} | {:.4} | {energy:.3} | {b_mean:.4} | {b_p99:.4} | {leak} |",
                scene.name,
                v.name,
                path_name(&renderer),
                error.flip_mean,
                error.flip_p95,
                error.rel_rmse,
            );
            eprintln!("{}", text.lines().last().unwrap_or_default());
            panels.push(full);
        }
        let mut refs: Vec<&[[f32; 3]]> = panels.iter().map(Vec::as_slice).collect();
        refs.push(&image.beauty);
        plate_sheet(&format!("gi_{}", scene.name), w, h, ev, &refs);
    }
    let _ = writeln!(
        text,
        "\nLeak bound (specs/79, specs/27 § 2.2): {:.1} % of the exterior ground. Plates: plates/gi_<scene>.png = off | sun_trace | restir_gi | both | PT.",
        LEAK_TARGET * 100.0
    );
    write_report("gi_rows", &text);
}

// --- Sun rows -------------------------------------------------------------------------------

fn quad(c: Vec3, u: Vec3, v: Vec3, material: usize) -> LabMesh {
    let n = u.cross(v).normalize_or(Vec3::Y).to_array();
    let corners = [c - u - v, c + u - v, c + u + v, c - u + v];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    LabMesh {
        vertices: corners
            .iter()
            .zip(uvs)
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(p.to_array(), n, uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material,
        ..LabMesh::unskinned()
    }
}

/// An axis-aligned box from `lo` to `hi` as one mesh, faces outward.
fn cuboid(lo: Vec3, hi: Vec3, material: usize) -> LabMesh {
    let c = 0.5 * (lo + hi);
    let h = 0.5 * (hi - lo);
    let (x, y, z) = (Vec3::X * h.x, Vec3::Y * h.y, Vec3::Z * h.z);
    let faces = [
        quad(c + x, -z, y, material),
        quad(c - x, z, y, material),
        quad(c + y, x, -z, material),
        quad(c - y, x, z, material),
        quad(c + z, x, y, material),
        quad(c - z, -x, y, material),
    ];
    let mut mesh = LabMesh {
        vertices: Vec::new(),
        indices: Vec::new(),
        material,
        ..LabMesh::unskinned()
    };
    for face in faces {
        let base = mesh.vertices.len() as u32;
        mesh.vertices.extend(face.vertices);
        mesh.indices.extend(face.indices.iter().map(|i| i + base));
    }
    mesh
}

fn gray(albedo: f32) -> LabMaterial {
    LabMaterial {
        base_color: [albedo, albedo, albedo, 1.0],
        roughness: 1.0,
        metallic: 0.0,
        ..LabMaterial::default()
    }
}

fn sun_dir(elevation_deg: f32) -> [f32; 3] {
    let e = elevation_deg.to_radians();
    [e.cos(), -e.sin(), 0.0]
}

/// The calibration suite's sun scene: a 30 m wall whose vertical edge at z = 0 casts a shadow
/// line along +X, and a 1 m cube on open ground, under a 45° sun toward +X.
fn sun_scene((width, height): (u32, u32), eye: [f32; 3], target: [f32; 3], fov_y: f32) -> LabScene {
    let mut materials = vec![gray(0.5), gray(0.5)];
    materials[1].double_sided = true;
    let meshes = vec![
        quad(Vec3::ZERO, Vec3::X * 60.0, -Vec3::Z * 60.0, 0),
        quad(Vec3::new(0.0, 15.0, -6.0), Vec3::Z * 6.0, Vec3::Y * 15.0, 1),
        cuboid(Vec3::new(2.0, 0.0, 4.0), Vec3::new(3.0, 1.0, 5.0), 0),
    ];
    LabScene {
        width,
        height,
        eye,
        target,
        fov_y,
        near: 0.05,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: SUN_EV,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: SUN_EV,
            use_physical_camera: false,
            exposure_compensation: 0.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new(sun_dir(SUN_ELEVATION_DEG), [1.0; 3], SUN_LUX),
        local_lights: Vec::new(),
        materials,
        meshes,
    }
}

/// Ultra's sun for the visibility rows: the still quality with the flat sky term (each row
/// isolates the sun's visibility; GI would only add light both frames share).
fn sun_quality(v: Variant) -> FrameQuality {
    FrameQuality {
        gi: GiMode::Ambient,
        gi_probes: false,
        screen_space_gi: false,
        restir_gi: false,
        physical_atmosphere: false,
        ..still(v)
    }
}

fn airless() -> OutdoorParams {
    OutdoorParams {
        planet: AtmosphereParameters::from_preset(AtmospherePreset::Airless),
        ..OutdoorParams::default()
    }
}

fn sun_frame(scene: &LabScene, quality: FrameQuality, v: Variant, rq: bool) -> Vec<[f32; 3]> {
    let mut renderer = FrameRenderer::new();
    renderer.set_ddgi_enabled(Some(false));
    renderer.set_outdoor(airless());
    let rgb = capture(&mut renderer, scene, quality, 3);
    if scene.directional_shadows {
        assert_ran(&renderer, Variant { restir: false, ..v }, rq, "sun scene");
    }
    rgb
}

/// The frame over the same frame without sun shadows, on luminance.
fn sun_visibility(scene: &LabScene, v: Variant, rq: bool) -> Vec<f32> {
    let q = sun_quality(v);
    let lit = sun_frame(scene, q, v, rq);
    let mut open = scene.clone();
    open.directional_shadows = false;
    let unshadowed = sun_frame(&open, q, v, rq);
    lit.iter()
        .zip(&unshadowed)
        .map(|(n, d)| {
            let d = luminance(*d);
            if d > 1e-4 {
                (luminance(*n) / d).clamp(0.0, 1.5)
            } else {
                1.0
            }
        })
        .collect()
}

fn sun_trace(scene: &LabScene, spp: u32) -> PtImage {
    let frame = scene.as_frame_scene_with_quality(sun_quality(VARIANTS[0]));
    let pt = from_frame(
        &frame,
        &ExtractOptions {
            sky: Some(PtSky::None),
            sun_angular_radius: SUN_RADIUS,
            ..ExtractOptions::default()
        },
    );
    tracer()
        .render(
            &pt,
            &PtSettings {
                spp,
                max_bounces: 1,
                seed: 27,
                jitter: false,
                samples_per_submit: 8,
                ..PtSettings::default()
            },
        )
        .expect("trace the reference")
}

fn interior(pt: &PtImage, keep: impl Fn(usize) -> bool) -> Vec<bool> {
    let (w, h) = (pt.width as usize, pt.height as usize);
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            x > 0
                && y > 0
                && x + 1 < w
                && y + 1 < h
                && [i, i - 1, i + 1, i - w, i + w].iter().all(|&j| pt.depth[j] > 0.0)
                && keep(i)
        })
        .collect()
}

/// 10–90 % width (pixels) of the shadow edge, the strip-averaged visibility read across it on
/// the axis where the tracer's profile has the larger range.
fn penumbra_px(pt_vis: &[f32], rt_vis: &[f32], w: usize, h: usize) -> (Option<f32>, Option<f32>) {
    let strip = (h / 20).max(2);
    let profile = |vis: &[f32], along_x: bool| -> Vec<f32> {
        if along_x {
            (0..w)
                .map(|x| {
                    (h / 2 - strip..h / 2 + strip)
                        .map(|y| vis[y * w + x])
                        .sum::<f32>()
                        / (2 * strip) as f32
                })
                .collect()
        } else {
            (0..h)
                .map(|y| {
                    (w / 2 - strip..w / 2 + strip)
                        .map(|x| vis[y * w + x])
                        .sum::<f32>()
                        / (2 * strip) as f32
                })
                .collect()
        }
    };
    let range =
        |p: &[f32]| p.iter().copied().fold(f32::MIN, f32::max) - p.iter().copied().fold(f32::MAX, f32::min);
    let along_x = range(&profile(pt_vis, true)) > range(&profile(pt_vis, false));
    (
        edge_width(&profile(pt_vis, along_x), 0.1, 0.9),
        edge_width(&profile(rt_vis, along_x), 0.1, 0.9),
    )
}

#[test]
#[ignore = "measurement: run on a card with --ignored --nocapture --test-threads=1 (ADR-14165)"]
fn ultra_rt_sun_rows() {
    let device = ray_device();
    let rq = ray_queries(device);
    let sun_variants = [VARIANTS[0], VARIANTS[1]];
    let mut text = String::new();
    let _ = writeln!(
        text,
        "## Sun rows (specs/27 § 2.2, Desktop Ultra still, airless, disc sun r = {SUN_RADIUS})\n\nAdapter: {}  \nHost load at start: {}\n",
        describe(device),
        host_load()
    );
    let _ = writeln!(text, "| row | target | off | sun_trace |");
    let _ = writeln!(text, "|---|---|---|---|");

    // Visibility FLIP over the lit surfaces of an overview.
    let overview = sun_scene(
        (384, 216),
        [16.0, 10.0, 14.0],
        [3.0, 0.0, -1.0],
        50f32.to_radians(),
    );
    let pt = sun_trace(&overview, 256);
    let to_sun = -Vec3::from_array(sun_dir(SUN_ELEVATION_DEG));
    let lit = interior(&pt, |i| Vec3::from_array(pt.normal[i]).dot(to_sun) > 0.05);
    let mut cells = Vec::new();
    let mut vis_panels = Vec::new();
    for v in sun_variants {
        let rt = sun_visibility(&overview, v, rq);
        let r: Vec<[f32; 3]> = pt.shadow.iter().map(|s| [s.clamp(0.0, 1.0); 3]).collect();
        let t: Vec<[f32; 3]> = rt
            .iter()
            .zip(&pt.shadow)
            .zip(&lit)
            .map(|((t, r), m)| [if *m { *t } else { *r }.clamp(0.0, 1.0); 3])
            .collect();
        let f = flip(&r, &t, pt.width, pt.height, DEFAULT_PPD);
        let values = masked(&f.map, &lit);
        cells.push(format!(
            "mean {:.4}, p99 {:.3}",
            mean(&values),
            quantile(&values, 0.99)
        ));
        vis_panels.push(rt);
    }
    let _ = writeln!(
        text,
        "| sun visibility FLIP (overview, 384x216, PT 256 spp) | ≤ 0.05 | {} | {} |",
        cells[0], cells[1]
    );
    gray_sheet(
        "sun_overview",
        pt.width,
        pt.height,
        &[&vis_panels[0], &vis_panels[1], &pt.shadow],
    );

    // Penumbra at 1, 5 and 20 m from contact, top-down from 4 m with a 20° lens.
    let e = SUN_ELEVATION_DEG.to_radians();
    let (n, height, fov) = (512u32, 4.0f32, 20f32.to_radians());
    let pitch_mm = 2.0 * height * (0.5 * fov).tan() / n as f32 * 1000.0;
    for d in [1.0f32, 5.0, 20.0] {
        let p = [d * e.cos(), 0.0, 0.0];
        let scene = sun_scene((n, n), [p[0], height, 0.08], p, fov);
        let pt = sun_trace(&scene, 128);
        let mut cells = Vec::new();
        let mut panels = Vec::new();
        for v in sun_variants {
            let rt = sun_visibility(&scene, v, rq);
            let (pt_w, rt_w) = penumbra_px(&pt.shadow, &rt, n as usize, n as usize);
            cells.push(match (pt_w, rt_w) {
                (Some(p), Some(r)) => format!(
                    "{:.1} mm / PT {:.1} mm = {:.2}×",
                    r * pitch_mm,
                    p * pitch_mm,
                    r / p
                ),
                (p, r) => format!("edge not resolved (PT {p:?} px, raster {r:?} px)"),
            });
            panels.push(rt);
        }
        let _ = writeln!(
            text,
            "| penumbra at {d} m (disc {:.1} mm) | within 20 % of PT | {} | {} |",
            2.0 * SUN_RADIUS * d * 1000.0,
            cells[0],
            cells[1]
        );
        gray_sheet(
            &format!("sun_penumbra_{d}m"),
            n,
            n,
            &[&panels[0], &panels[1], &pt.shadow],
        );
    }

    // Contact gap at 1440p: the frame's centered 512x288 window against the tracer's.
    let (fw, fh) = (2560u32, 1440u32);
    let (cw, ch) = (512u32, 288u32);
    let (eye, target, fov) = ([6.0, 1.6, 4.5], [3.0, 0.05, 4.5], 60f32.to_radians());
    let scene = sun_scene((fw, fh), eye, target, fov);
    let crop_fov = 2.0 * ((0.5 * fov).tan() * ch as f32 / fh as f32).atan();
    let window = sun_scene((cw, ch), eye, target, crop_fov);
    let pt = sun_trace(&window, 16);
    let (w, h) = (cw as usize, ch as usize);
    let (ox, oy) = (((fw - cw) / 2) as usize, ((fh - ch) / 2) as usize);
    let mut cells = Vec::new();
    for v in sun_variants {
        let full = sun_visibility(&scene, v, rq);
        let rt: Vec<f32> = (0..w * h)
            .map(|i| full[(oy + i / w) * fw as usize + ox + i % w])
            .collect();
        let face = |i: usize| pt.depth[i] > 0.0 && pt.normal[i][0] > 0.9;
        let floor = |i: usize| pt.depth[i] > 0.0 && pt.normal[i][1] > 0.9;
        let mut gaps = Vec::new();
        for x in 0..w {
            let Some(yf) = (1..h - 4).rev().find(|&y| face(y * w + x)) else {
                continue;
            };
            let below = (yf + 1) * w + x;
            if !floor(below) || pt.shadow[below + 2 * w] >= 0.5 {
                continue;
            }
            let mut k = 0;
            while yf + 1 + k < h
                && floor((yf + 1 + k) * w + x)
                && pt.shadow[(yf + 1 + k) * w + x] < 0.5
                && rt[(yf + 1 + k) * w + x] > 0.5
            {
                k += 1;
            }
            gaps.push(k as f32);
        }
        cells.push(format!(
            "p50 {:.0}, p95 {:.0}, max {:.0} px ({} columns)",
            quantile(&gaps, 0.5),
            quantile(&gaps, 0.95),
            quantile(&gaps, 1.0),
            gaps.len()
        ));
    }
    let _ = writeln!(
        text,
        "| contact gap at 1440p | ≤ 1 px (p95) | {} | {} |",
        cells[0], cells[1]
    );
    let _ = writeln!(
        text,
        "\nPlates: plates/sun_overview.png, plates/sun_penumbra_<d>m.png = off | sun_trace | PT (visibility as gray)."
    );
    write_report("sun_rows", &text);
}

// --- Temporal rows --------------------------------------------------------------------------

/// Ultra with TAAU and its own scale, the terms the tracer lacks off (the rows compare frames
/// with frames, so fog and reflections would only add their own noise).
fn temporal(v: Variant) -> FrameQuality {
    let mut q = ultra(v);
    q.volumetric_fog = false;
    q.volumetric_clouds = false;
    q
}

fn frame_flip(a: &[[f32; 3]], b: &[[f32; 3]], w: u32, h: u32, ev: f32) -> f32 {
    let (_, f) = compare_linear(a, b, w, h, ev, DEFAULT_PPD);
    mean(&f.map)
}

#[test]
#[ignore = "measurement: run on a card with --ignored --nocapture --test-threads=1 (ADR-14165)"]
fn ultra_rt_temporal_rows() {
    let device = ray_device();
    let rq = ray_queries(device);
    let mut text = String::new();
    let _ = writeln!(
        text,
        "## Temporal rows ({GI_W}x{GI_H}, Desktop Ultra with TAAU)\n\nAdapter: {}  \nHost load at start: {}\n",
        describe(device),
        host_load()
    );
    let _ = writeln!(
        text,
        "| scene | variant | held shimmer FLIP mean / worst ({HELD_FRAMES} frames) | strafed vs converged FLIP | frames to settle (≤ {SETTLED_FLIP}) |"
    );
    let _ = writeln!(text, "|---|---|---|---|---|");
    for scene in [trench(), color_room()].map(sized) {
        let ev = scene.lab.exposure_ev;
        let (w, h) = (GI_W, GI_H);
        for v in VARIANTS {
            let q = temporal(v);
            // Held view: frame-to-frame FLIP after convergence.
            let mut held = gi_renderer(&scene, true);
            let mut previous = capture(&mut held, &scene.lab, q, CONVERGE_FRAMES);
            assert_ran(&held, v, rq, scene.name);
            let (mut sum, mut worst) = (0.0f32, 0.0f32);
            for _ in 0..HELD_FRAMES {
                let current = capture(&mut held, &scene.lab, q, 1);
                let f = frame_flip(&previous, &current, w, h, ev);
                sum += f;
                worst = worst.max(f);
                previous = current;
            }
            // Strafe: converge at the start pose, move sideways, compare the frame at the end pose
            // with a renderer converged there.
            let mut end = scene.lab.clone();
            end.eye[0] += STRAFE_STEP_M * STRAFE_FRAMES as f32;
            end.target[0] += STRAFE_STEP_M * STRAFE_FRAMES as f32;
            let converged = capture(&mut gi_renderer(&scene, true), &end, q, CONVERGE_FRAMES);
            let mut moving = gi_renderer(&scene, true);
            let _ = capture(&mut moving, &scene.lab, q, CONVERGE_FRAMES);
            let mut strafed = Vec::new();
            for step in 1..=STRAFE_FRAMES {
                let mut lab = scene.lab.clone();
                lab.eye[0] += STRAFE_STEP_M * step as f32;
                lab.target[0] += STRAFE_STEP_M * step as f32;
                strafed = capture(&mut moving, &lab, q, 1);
            }
            let lag = frame_flip(&converged, &strafed, w, h, ev);
            let mut settle = None;
            for extra in 1..=CONVERGE_FRAMES {
                let current = capture(&mut moving, &end, q, 1);
                if frame_flip(&converged, &current, w, h, ev) <= SETTLED_FLIP {
                    settle = Some(extra);
                    break;
                }
            }
            let _ = writeln!(
                text,
                "| {} | {} | {:.4} / {worst:.4} | {lag:.4} | {} |",
                scene.name,
                v.name,
                sum / HELD_FRAMES as f32,
                settle.map_or(format!("> {CONVERGE_FRAMES}"), |n| n.to_string())
            );
            eprintln!("{}", text.lines().last().unwrap_or_default());
        }
    }
    let _ = writeln!(
        text,
        "\nStrafe: {STRAFE_FRAMES} frames at {STRAFE_STEP_M} m per frame; 'settle' counts held frames at the end pose until the FLIP against a renderer converged there is ≤ {SETTLED_FLIP}."
    );
    write_report("temporal_rows", &text);
}

// --- Cost and hitch rows --------------------------------------------------------------------

/// The cost rows' third scene: 1600 boxes over a ground plane under the sun (the trace's cost
/// grows with casters and with lit pixels).
fn box_field(size: (u32, u32)) -> LabScene {
    let mut scene = sun_scene(size, [0.0, 30.0, 40.0], [0.0, 0.0, 0.0], 50f32.to_radians());
    scene.meshes.truncate(1);
    for i in 0..40 {
        for j in 0..40 {
            let lo = Vec3::new(i as f32 * 2.0 - 40.0, 0.0, j as f32 * 2.0 - 40.0);
            scene.meshes.push(cuboid(lo, lo + Vec3::splat(0.8), 0));
        }
    }
    scene.ambient_lux = 2000.0;
    scene
}

#[derive(Default)]
struct Series {
    last_id: u64,
    frame: Vec<f32>,
    passes: BTreeMap<String, Vec<f32>>,
}

impl Series {
    fn take(&mut self, renderer: &FrameRenderer) -> bool {
        let gpu = renderer.gpu_timings();
        if gpu.sample_id == 0 || gpu.sample_id == self.last_id {
            return false;
        }
        self.last_id = gpu.sample_id;
        self.frame.push(gpu.frame_ms);
        for pass in gpu.node_passes() {
            self.passes
                .entry(format!("{} / {}", pass.node, pass.pass))
                .or_default()
                .push(pass.ms);
        }
        true
    }
}

fn pct(values: &[f32], q: f32) -> f32 {
    let mut v = values.to_vec();
    v.sort_by(f32::total_cmp);
    if v.is_empty() {
        return f32::NAN;
    }
    v[((v.len() - 1) as f32 * q).round() as usize]
}

const COST_TABLE_HEADER: &str = "| scene | variant | path | frame p50 ms | p99 ms | p99/p50 | longest/p50 | frames > 2×p50 | GPU frames > 50 ms | blocking polls | creations (pipelines, bind groups, buffers, textures) | traced-scene builds |";
const COST_TABLE_RULE: &str = "|---|---|---|---|---|---|---|---|---|---|---|---|";
const COST_HITCH_BARS: &str = "Hitch bars (specs/27 § 2.4): 0 creations, 0 blocking polls, 0 GPU frames > 50 ms (GPU timestamps only; CPU stalls are not measured here), frames > 2×p50 ≤ 0.1 %, p99/p50 ≤ 1.3, longest ≤ 2.5×p50.";

fn format_cost_row(
    scene: &str,
    variant: &str,
    path: &str,
    samples: &[f32],
    required_samples: usize,
    created: FramePathCounters,
    scene_builds: u64,
) -> Result<String, String> {
    if samples.len() < required_samples {
        return Err(format!(
            "{scene} / {variant}: collected {} GPU timing samples, expected {required_samples} \
             (GPU timestamps may be unsupported or disabled on this backend)",
            samples.len()
        ));
    }
    let p50 = pct(samples, 0.5);
    let p99 = pct(samples, 0.99);
    let longest = pct(samples, 1.0);
    if !p50.is_finite() || !p99.is_finite() || !longest.is_finite() {
        return Err(format!(
            "{scene} / {variant}: non-finite GPU timing percentiles (p50={p50}, p99={p99}, longest={longest})"
        ));
    }
    let over = samples.iter().filter(|f| **f > 2.0 * p50).count();
    let over50 = samples.iter().filter(|f| **f > 50.0).count();
    Ok(format!(
        "| {scene} | {variant} | {path} | {p50:.3} | {p99:.3} | {:.3} | {:.2} | {over} / {} | {over50} | {} (all variants) | {}, {}, {}, {} (all variants) | {scene_builds} |",
        p99 / p50,
        longest / p50,
        samples.len(),
        created.blocking_polls,
        created.pipelines,
        created.bind_groups,
        created.buffers,
        created.textures,
    ))
}

#[test]
#[ignore = "measurement: run on a card with --ignored --nocapture --test-threads=1 (ADR-14165)"]
fn ultra_rt_cost_rows() {
    let device = ray_device();
    let rq = ray_queries(device);
    let info = device.adapter.get_info();
    let software =
        info.device_type == wgpu::DeviceType::Cpu || info.name.to_ascii_lowercase().contains("llvmpipe");
    let mut text = String::new();
    let _ = writeln!(
        text,
        "## Cost and hitch rows ({}x{}, Desktop Ultra as shipped plus the switches, GPU timestamps)\n\nAdapter: {}  \nHost load at start: {}  \nSamples: {MEASURED_SAMPLES} per variant after a {} s warm-up, the four variants interleaved frame by frame on one device; the camera sways ±0.5 m sideways.\n",
        COST_SIZE.0,
        COST_SIZE.1,
        describe(device),
        host_load(),
        WARM_UP.as_secs()
    );
    if software {
        let _ = writeln!(text, "Skipped: a software adapter's timestamps are CPU time.");
        write_report("cost_rows", &text);
        return;
    }
    let mut detail = String::new();
    let _ = writeln!(text, "{COST_TABLE_HEADER}");
    let _ = writeln!(text, "{COST_TABLE_RULE}");
    let mut gi_color = color_room();
    gi_color.lab.width = COST_SIZE.0;
    gi_color.lab.height = COST_SIZE.1;
    let mut gi_trench = trench();
    gi_trench.lab.width = COST_SIZE.0;
    gi_trench.lab.height = COST_SIZE.1;
    let field = GiScene {
        name: "box_field",
        lab: box_field(COST_SIZE),
        ..color_room()
    };
    for scene in [gi_color, gi_trench, field] {
        let mut renderers: Vec<FrameRenderer> = VARIANTS
            .iter()
            .map(|_| {
                let mut r = gi_renderer(&scene, true);
                r.set_gpu_timing(device, true);
                r
            })
            .collect();
        let mut series: Vec<Series> = VARIANTS.iter().map(|_| Series::default()).collect();
        let eye = scene.lab.eye;
        let frame_at = |index: u64| {
            let mut lab = scene.lab.clone();
            lab.eye[0] = eye[0] + 0.5 * (index as f32 * 0.01).sin();
            lab
        };
        let start = Instant::now();
        let mut index = 0u64;
        while start.elapsed() < WARM_UP || index < 32 {
            let lab = frame_at(index);
            for (r, v) in renderers.iter_mut().zip(VARIANTS) {
                r.render_offscreen(device, &lab.as_frame_scene_with_quality(ultra(v)))
                    .expect("warm frame");
            }
            index += 1;
        }
        for (r, v) in renderers.iter().zip(VARIANTS) {
            assert_ran(r, v, rq, scene.name);
        }
        let counters = frame_path_counters();
        let builds: Vec<u64> = renderers
            .iter()
            .map(|r| r.sun_trace_report().scene_builds)
            .collect();
        let mut guard = 0;
        while series.iter().any(|s| s.frame.len() < MEASURED_SAMPLES) && guard < 8 * MEASURED_SAMPLES {
            let lab = frame_at(index);
            for ((r, s), v) in renderers.iter_mut().zip(&mut series).zip(VARIANTS) {
                r.render_offscreen(device, &lab.as_frame_scene_with_quality(ultra(v)))
                    .expect("measured frame");
                if s.frame.len() < MEASURED_SAMPLES {
                    s.take(r);
                }
            }
            index += 1;
            guard += 1;
        }
        let created = frame_path_counters().since(counters);
        for (((r, s), v), b) in renderers.iter().zip(&series).zip(VARIANTS).zip(&builds) {
            let row = format_cost_row(
                scene.name,
                v.name,
                &path_name(r),
                &s.frame,
                MEASURED_SAMPLES,
                created,
                r.sun_trace_report().scene_builds - b,
            )
            .unwrap_or_else(|err| panic!("{err}"));
            let _ = writeln!(text, "{row}");
            eprintln!("{}", text.lines().last().unwrap_or_default());
            let _ = writeln!(
                detail,
                "\n### {} / {} per pass (ms)\n\n| pass | p50 | p99 |\n|---|---|---|",
                scene.name, v.name
            );
            for (name, values) in &s.passes {
                let _ = writeln!(
                    detail,
                    "| {name} | {:.3} | {:.3} |",
                    pct(values, 0.5),
                    pct(values, 0.99)
                );
            }
        }
    }
    let _ = writeln!(
        text,
        "\n{COST_HITCH_BARS} Host load at end: {}.\n{detail}",
        host_load()
    );
    write_report("cost_rows", &text);
}

// --- Fallback -------------------------------------------------------------------------------

#[test]
#[ignore = "run alone (it sets the process-wide device request) on a device without ray queries (ADR-14165)"]
fn ultra_rt_fallback_without_ray_queries() {
    regia_render::hwrt::set_device_request(regia_render::hwrt::HwrtRequest::Off);
    let device = RenderDevice::headless().expect("an ordinary headless device");
    let mut text = String::new();
    let _ = writeln!(
        text,
        "## Fallback rows (Desktop Ultra with the switches on, a device without ray queries)\n\nAdapter: {}\n",
        describe(&device)
    );
    assert!(
        !device
            .device
            .features()
            .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY),
        "this device has ray queries: the fallback is not exercised"
    );
    let _ = writeln!(text, "| scene | variant | path | ReSTIR GI bytes | FLIP vs off |");
    let _ = writeln!(text, "|---|---|---|---|---|");
    for scene in [trench(), color_room()].map(sized) {
        let mut off_frame = Vec::new();
        for v in VARIANTS {
            let mut renderer = gi_renderer(&scene, true);
            let frame = scene.lab.as_frame_scene_with_quality(still(v));
            for index in 0..8 {
                if index == 7 {
                    renderer.request_hdr_capture();
                }
                renderer
                    .render_offscreen(&device, &frame)
                    .expect("fallback frame");
            }
            let rgb = renderer
                .take_hdr_capture(&device)
                .expect("read back")
                .expect("HDR capture")
                .rgb;
            let report = renderer.restir_gi_report();
            assert!(!report.active, "{report:?}");
            if v.restir {
                assert_eq!(report.fallback, Some(RestirGiFallback::NoRayQuery), "{report:?}");
            }
            assert_eq!(renderer.restir_gi_memory().total_bytes(), 0);
            let sun = renderer.sun_trace_report().selection.variant;
            assert_ne!(sun, SunShadowVariant::RayQuery);
            if v.name == "off" {
                off_frame = rgb.clone();
            }
            let d = frame_flip(&off_frame, &rgb, GI_W, GI_H, scene.lab.exposure_ev);
            let _ = writeln!(
                text,
                "| {} | {} | {} | 0 | {d:.4} |",
                scene.name,
                v.name,
                path_name(&renderer)
            );
        }
    }
    write_report("fallback_rows", &text);
}

#[test]
fn cost_row_rejects_short_or_empty_gpu_timing_series() {
    let counters = FramePathCounters::default();
    let empty = format_cost_row(
        "color_room",
        "off",
        "shadow_map / gi fallback off",
        &[],
        MEASURED_SAMPLES,
        counters,
        0,
    );
    assert!(
        empty.is_err(),
        "empty timing series must be rejected instead of printing NaN"
    );
    let short = vec![2.5f32; MEASURED_SAMPLES - 1];
    let short_res = format_cost_row(
        "color_room",
        "off",
        "shadow_map / gi fallback off",
        &short,
        MEASURED_SAMPLES,
        counters,
        0,
    );
    assert!(
        short_res.is_err(),
        "short timing series (< {MEASURED_SAMPLES}) must be rejected"
    );
    let full = vec![2.5f32; MEASURED_SAMPLES];
    let ok = format_cost_row(
        "color_room",
        "off",
        "shadow_map / gi fallback off",
        &full,
        MEASURED_SAMPLES,
        counters,
        0,
    )
    .expect("complete timing series must format");
    assert!(!ok.contains("NaN"), "complete row must not contain NaN: {ok}");
}

#[test]
fn cost_row_reports_blocking_polls_and_gpu_only_over_50ms() {
    let counters = FramePathCounters {
        blocking_polls: 3,
        pipelines: 1,
        bind_groups: 2,
        buffers: 4,
        textures: 5,
        ..FramePathCounters::default()
    };
    let full = vec![2.5f32; MEASURED_SAMPLES];
    let row = format_cost_row(
        "color_room",
        "off",
        "shadow_map / gi fallback off",
        &full,
        MEASURED_SAMPLES,
        counters,
        0,
    )
    .expect("complete timing series must format");
    assert!(
        COST_TABLE_HEADER.contains("blocking polls"),
        "header must include blocking polls: {COST_TABLE_HEADER}"
    );
    assert!(
        COST_TABLE_HEADER.contains("GPU frames > 50 ms"),
        "header must label > 50 ms as GPU frames: {COST_TABLE_HEADER}"
    );
    assert!(
        COST_HITCH_BARS.contains("0 blocking polls") && COST_HITCH_BARS.contains("GPU timestamps only"),
        "footer must list blocking polls and GPU-timestamp-only scope: {COST_HITCH_BARS}"
    );
    assert!(
        row.contains("| 3 (all variants) | 1, 2, 4, 5 (all variants) |"),
        "row must print blocking_polls before creations: {row}"
    );
}
