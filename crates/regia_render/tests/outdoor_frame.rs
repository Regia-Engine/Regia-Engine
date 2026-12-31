// SPDX-License-Identifier: MPL-2.0
//! Desktop High frame hook: an empty view becomes the physical sky, and IBL follows the time of day.

use regia_render::{
    FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene, LabVertex, OutdoorParams, PostSettings,
    RenderDevice, RenderProfile, RenderProfilePreset, SkyBody, SsaoMode, TimeOfDay,
};

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip outdoor frame: {err}");
            None
        }
    }
}

fn high_quality() -> FrameQuality {
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    quality.gpu_driven = false;
    quality.ssao = SsaoMode::Off;
    quality
}

fn mean(pixels: &[u8]) -> f32 {
    let mut sum = 0.0f32;
    let mut n = 0.0f32;
    for px in pixels.as_chunks::<4>().0 {
        sum += 0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32;
        n += 1.0;
    }
    sum / n.max(1.0)
}

/// Serialises device creation and teardown across this binary's test threads: concurrent
/// Vulkan device churn can live-lock the NVIDIA driver (615.71; ADR-1438). Each test holds it
/// for its whole body (declared first, so the device drops while it is held).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn empty_desktop_high_frame_is_the_physical_sky() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let scene = LabScene {
        width: 64,
        height: 48,
        eye: [0.0, 2.0, 0.0],
        target: [0.0, 2.4, -8.0],
        fov_y: 0.8,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 14.0,
            fxaa: false,
            taa: false,
            film_grain: 0.0,
            vignette: 0.0,
            ..PostSettings::default()
        }),
        directional: regia_render::DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        time: Some(TimeOfDay::noon()),
        ..OutdoorParams::default()
    });
    let frame = scene.as_frame_scene_with_quality(high_quality());
    let image = renderer.render_offscreen(&device, &frame).expect("sky frame");
    assert!(
        mean(&image.pixels) > 12.0,
        "empty frame stayed on the dark clear: {}",
        mean(&image.pixels)
    );
}

#[test]
fn atmosphere_ibl_noon_is_brighter_than_night() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let mut material = LabMaterial::EMPTY;
    material.roughness = 1.0;
    material.metallic = 0.0;
    let mesh = LabMesh {
        vertices: vec![
            LabVertex::from_pos_normal_uv([-4.0, 0.0, -4.0], [0.0, 1.0, 0.0], [0.0, 0.0]),
            LabVertex::from_pos_normal_uv([4.0, 0.0, -4.0], [0.0, 1.0, 0.0], [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([4.0, 0.0, 4.0], [0.0, 1.0, 0.0], [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([-4.0, 0.0, 4.0], [0.0, 1.0, 0.0], [0.0, 1.0]),
        ],
        indices: vec![0, 2, 1, 0, 3, 2],
        ..LabMesh::unskinned()
    };
    let scene = LabScene {
        width: 64,
        height: 48,
        eye: [0.0, 6.0, 8.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.7,
        near: 0.1,
        far: 40.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev: 12.0,
            fxaa: false,
            taa: false,
            film_grain: 0.0,
            vignette: 0.0,
            ..PostSettings::default()
        }),
        directional: regia_render::DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![material],
        meshes: vec![mesh],
    };
    let mut renderer = FrameRenderer::new();
    let quality = high_quality();
    renderer.set_outdoor(OutdoorParams {
        time: Some(TimeOfDay::noon()),
        ..OutdoorParams::default()
    });
    let noon = renderer
        .render_offscreen(&device, &scene.as_frame_scene_with_quality(quality))
        .expect("noon ibl");
    renderer.set_outdoor(OutdoorParams {
        time: Some(TimeOfDay::night()),
        ..OutdoorParams::default()
    });
    let night = renderer
        .render_offscreen(&device, &scene.as_frame_scene_with_quality(quality))
        .expect("night ibl");
    let noon_l = mean(&noon.pixels);
    let night_l = mean(&night.pixels);
    assert!(
        noon_l > night_l * 2.0 + 4.0,
        "ibl noon {noon_l} vs night {night_l}"
    );
}

/// The hour on day 80 at latitude 46° when the setting sun is `elevation_deg` up.
fn evening_at(elevation_deg: f32) -> TimeOfDay {
    let at = |hour: f32| TimeOfDay {
        hour,
        day_of_year: 80,
        latitude_deg: 46.0,
    };
    let (mut lo, mut hi) = (12.0_f32, 23.9_f32);
    for _ in 0..40 {
        let mid = 0.5 * (lo + hi);
        if regia_render::sun_position(&at(mid)).elevation_rad.to_degrees() > elevation_deg {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    at(0.5 * (lo + hi))
}

/// An empty Desktop High view east along the horizon at a fixed exposure, with no sky body:
/// `(mean luma of the frame, median luma of the frame)`. Point stars move the mean, not the
/// median; a glow over the air lifts both.
fn moonless_sky_luma(device: &RenderDevice, time: TimeOfDay, exposure_ev: f32) -> (f32, f32) {
    let pixels = sky_frame(device, time, exposure_ev, None);
    let mut luma: Vec<f32> = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| 0.2126 * px[0] as f32 + 0.7152 * px[1] as f32 + 0.0722 * px[2] as f32)
        .collect();
    luma.sort_by(f32::total_cmp);
    (mean(&pixels), luma.get(luma.len() / 2).copied().unwrap_or(0.0))
}

/// The RGBA8 pixels of an empty Desktop High view east along the horizon (64 × 48, the
/// horizon near row 30) at a fixed exposure.
fn sky_frame(device: &RenderDevice, time: TimeOfDay, exposure_ev: f32, sky_body: Option<SkyBody>) -> Vec<u8> {
    let scene = horizon_scene(exposure_ev);
    let mut renderer = FrameRenderer::new();
    renderer.set_outdoor(OutdoorParams {
        time: Some(time),
        sky_body,
        ..OutdoorParams::default()
    });
    let frame = scene.as_frame_scene_with_quality(high_quality());
    renderer
        .render_offscreen(device, &frame)
        .expect("sky frame")
        .pixels
}

/// The empty view of [`sky_frame`].
fn horizon_scene(exposure_ev: f32) -> LabScene {
    LabScene {
        width: 64,
        height: 48,
        eye: [0.0, 2.0, 0.0],
        target: [10.0, 3.0, 0.0],
        fov_y: 0.8,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            enabled: true,
            bloom: false,
            auto_exposure: false,
            exposure_ev,
            fxaa: false,
            taa: false,
            film_grain: 0.0,
            vignette: 0.0,
            ..PostSettings::default()
        }),
        directional: regia_render::DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: Vec::new(),
        meshes: Vec::new(),
    }
}

/// Mean luma of rows `rows` of a 64-wide RGBA8 frame.
fn band(pixels: &[u8], rows: std::ops::Range<usize>) -> f32 {
    mean(&pixels[rows.start * 64 * 4..rows.end * 64 * 4])
}

/// The sky darkens through the sunset crossing and stays dark on a moonless night: the
/// twilight tables carry the light, nothing switches on when the sun passes the star cutoff,
/// and with no light-giving body the night sky adds no glow of its own.
#[test]
fn moonless_sky_darkens_through_the_sunset_crossing() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let ev = 8.0;
    let (sunset, _) = moonless_sky_luma(&device, evening_at(0.0), ev);
    let (before, _) = moonless_sky_luma(&device, evening_at(-1.0), ev);
    let (after, _) = moonless_sky_luma(&device, evening_at(-1.3), ev);
    let (civil, civil_median) = moonless_sky_luma(&device, evening_at(-6.0), ev);
    let (night, night_median) = moonless_sky_luma(&device, evening_at(-33.5), ev);
    eprintln!(
        "moonless sky at EV {ev}: 0° {sunset}, -1° {before}, -1.3° {after}, -6° {civil} (median {civil_median}), -33.5° {night} (median {night_median})"
    );
    for luma in [sunset, before, after, civil, night] {
        assert!(luma.is_finite(), "sky luma {luma}");
    }
    assert!(sunset > 20.0, "the sunset sky is lit: {sunset}");
    assert!(
        after <= before + 1.0,
        "the sky brightens across the star cutoff: {before} at -1° then {after} at -1.3°"
    );
    assert!(civil <= before + 1.0, "civil dusk {civil} vs -1° {before}");
    assert!(
        night <= civil + 0.5,
        "the night sky {night} outshines civil dusk {civil}"
    );
    // The stars stay: they are points, so the median of the frame reads the air between them.
    assert!(
        night_median <= civil_median + 0.5 && night_median < 4.0,
        "a moonless night sky glows: median {night_median} (civil dusk median {civil_median})"
    );
}

/// A sky body that gives light (the Earth's moon, lit by the sun and behind the camera) lights
/// the night air: at a night exposure the horizon rises above the upper sky, finite and short
/// of white. The same night without it has no such glow.
#[test]
fn moonlit_air_follows_the_sky_body() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let moon = SkyBody {
        direction: [-0.82, 0.57, 0.0],
        angular_diameter_deg: 0.52,
        tint: [0.12, 0.12, 0.12],
        bands: 0.0,
        fill_lux: None,
    };
    let ev = -4.0;
    let night = evening_at(-33.5);
    let lit = sky_frame(&device, night, ev, Some(moon));
    let dark = sky_frame(&device, night, ev, None);
    let (lit_upper, lit_horizon) = (band(&lit, 0..12), band(&lit, 26..30));
    let (dark_upper, dark_horizon) = (band(&dark, 0..12), band(&dark, 26..30));
    eprintln!(
        "night at EV {ev}: moonlit upper {lit_upper} horizon {lit_horizon}; moonless upper {dark_upper} horizon {dark_horizon}"
    );
    assert!(lit_horizon.is_finite() && lit_upper.is_finite());
    assert!(
        lit_horizon > lit_upper + 5.0 && lit_horizon < 250.0,
        "moonlit horizon {lit_horizon} vs upper sky {lit_upper}"
    );
    assert!(
        dark_horizon <= dark_upper + 3.0,
        "a moonless horizon glows: {dark_horizon} over {dark_upper}"
    );
}

/// The sky tables updated in strips (`RenderProfile::sky_update_hz`): no frame does more than
/// its share of a whole rebuild's work, and once the update is blended in the image is the one
/// a whole rebuild draws. The tables are integrated on the CPU, so the work is counted in march
/// steps, which no other load on the machine changes; the frame times are printed. Temporal
/// anti-aliasing is off: its history mixes earlier skies into a frame, so with it on neither
/// image would be the sky of its own tables.
#[test]
fn an_amortised_sky_update_shares_its_work_and_ends_at_the_rebuilt_sky() {
    const FRAMES: u32 = 15;
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else { return };
    let scene = horizon_scene(12.0);
    let mut quality = high_quality();
    quality.taau = false;
    quality.sky_update_hz = 8;
    let frame = scene.as_frame_scene_with_quality(quality);
    let (from, to) = (evening_at(12.0), evening_at(10.0));
    let render = |renderer: &mut FrameRenderer, time: TimeOfDay, dt: Option<f32>| {
        renderer.set_outdoor(OutdoorParams {
            time: Some(time),
            ..OutdoorParams::default()
        });
        renderer.set_sky_dt(dt);
        let start = std::time::Instant::now();
        let pixels = renderer
            .render_offscreen(&device, &frame)
            .expect("sky frame")
            .pixels;
        (pixels, start.elapsed().as_secs_f64() * 1e3)
    };

    // Without a host step the same quality rebuilds the tables whole.
    let mut whole = FrameRenderer::new();
    for _ in 0..3 {
        render(&mut whole, from, None);
    }
    let (want, whole_ms) = render(&mut whole, to, None);
    assert_eq!(whole.sky_update_state().rate_hz, 0);

    let dt = Some(1.0 / (8.0 * FRAMES as f32));
    let mut strips = FrameRenderer::new();
    let mut before = Vec::new();
    for _ in 0..3 {
        before = render(&mut strips, from, dt).0;
    }
    assert!(
        max_difference(&before, &want) > 4,
        "the sun step shows in the image"
    );
    let mut slowest_ms = 0.0_f64;
    let mut got = Vec::new();
    for index in 0..=2 * FRAMES {
        let (pixels, ms) = render(&mut strips, to, dt);
        let state = strips.sky_update_state();
        assert!(
            state.frame_steps <= state.full_steps / u64::from(FRAMES) + state.full_steps / 16,
            "frame {index}: {state:?}"
        );
        assert_eq!(state.jumps, 0);
        slowest_ms = slowest_ms.max(ms);
        got = pixels;
    }
    assert!(!strips.sky_rebuilding());
    let difference = max_difference(&got, &want);
    println!(
        "whole rebuild frame {whole_ms:.2} ms, slowest amortised frame {slowest_ms:.2} ms, \
         largest difference {difference}/255"
    );
    assert!(difference <= 1, "off by {difference}/255 after the update");
}

fn max_difference(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0)
}
