// SPDX-License-Identifier: MPL-2.0
//! Broken clouds in the path tracer (ADR-3252). Needs a GPU adapter (lavapipe is enough).
//!
//! - A horizontally varying field with a closed form (`PtCloudDensity::Waves`): the sun's beam
//!   (ratio tracking) and the view (delta tracking) through it match `exp(−τ)` of the analytic
//!   column integral, column by column.
//! - Deterministic per seed, on the waves and on the raster sky's own broken density.
//! - Cloud-reflected light: a deck sends the ground's light back down as the 1D transport says.
//! - Fog under broken clouds: single scattering in a band's shadow is the beam's closed form; the
//!   raster's fog coupling (the transmittance map) agrees with it.
//! - The broken-cloud plates of `cloud_compare` have numbers.

use std::sync::OnceLock;

use regia_pt::cloud::wave_optical_depth;
use regia_pt::cloud_compare::{
    BROKEN_COVERAGES, CloudTraceSize, LightSwitches, RasterGroundModel, broken_cases, broken_ground_plates,
    broken_view_plate, deck_bounce, fog_under_clouds, physical_field,
};
use regia_pt::{
    PathTracer, PtCamera, PtCloudDensity, PtCloudField, PtMaterial, PtScene, PtSettings, PtSky, PtSun, scenes,
};
use regia_render::{CloudSettings, RenderDevice};

fn tracer() -> &'static PathTracer {
    static T: OnceLock<PathTracer> = OnceLock::new();
    T.get_or_init(|| {
        let device = RenderDevice::headless().expect("headless device");
        PathTracer::new(&device).expect("compile the path tracer")
    })
}

fn lum(c: [f32; 3]) -> f64 {
    0.2126 * f64::from(c[0]) + 0.7152 * f64::from(c[1]) + 0.0722 * f64::from(c[2])
}

const FLAT_PLANET_M: f32 = 6.36e7;
const PERIOD_M: f32 = 4000.0;

/// Bands of peak vertical depth `tau_peak` between 1500 m and 4000 m.
fn waves(tau_peak: f32) -> PtCloudField {
    let settings = CloudSettings {
        altitude_bottom: 1500.0,
        altitude_top: 4000.0,
        density: tau_peak / 2500.0,
        ..CloudSettings::coverage_layer(1.0)
    };
    PtCloudField {
        density: PtCloudDensity::Waves {
            peak: 1.0,
            period_m: PERIOD_M,
        },
        ..PtCloudField::from_settings(settings, FLAT_PLANET_M)
    }
}

fn settings(spp: u32, max_bounces: u32, seed: u32) -> PtSettings {
    PtSettings {
        spp,
        max_bounces,
        seed,
        rr_start: max_bounces,
        jitter: true,
        samples_per_submit: 16,
        pick_light: Default::default(),
    }
}

const EDGE: u32 = 32;
const EYE_Y: f32 = 800.0;
const FOOTPRINT_M: f32 = 8000.0;

/// A camera straight down over a wide lambert ground, lit by `sun`, under `field`.
fn ground_scene(sun: PtSun, field: Option<PtCloudField>) -> PtScene {
    let fov = 2.0 * (0.5 * FOOTPRINT_M / EYE_Y).atan();
    let camera = PtCamera::pinhole([0.0, EYE_Y, 0.0], [0.0, 0.0, 0.0], fov, EDGE, EDGE);
    let mut scene = PtScene::new(camera);
    let h = 150_000.0;
    let mesh = scene.add_mesh(scenes::quad([
        [-h, 0.0, -h],
        [-h, 0.0, h],
        [h, 0.0, h],
        [h, 0.0, -h],
    ]));
    let material = scene.add_material(PtMaterial::lambert([0.5; 3]));
    scene.add_instance(mesh, material, regia_core::glam::Mat4::IDENTITY);
    scene.sun = Some(sun);
    scene.clouds = field;
    scene
}

/// World X of the ground under screen position `sx` (`-1..1`) of the [`ground_scene`] camera.
fn ground_x(scene: &PtScene, sx: f32) -> f64 {
    let (fwd, right, up) = scene.camera.basis();
    let th = (0.5 * scene.camera.fov_y).tan();
    let _ = up;
    let dir = fwd + right * (sx * th);
    let t = EYE_Y / -dir.y;
    f64::from(dir.x * t)
}

/// Ratio tracking: the sun's direct beam on the ground through the bands is `exp(−τ)` of the
/// closed-form column integral, column by column (each column of pixels is one strip of ground
/// along the bands). Fails without the wave density in the tracer.
#[test]
fn the_traced_beam_through_broken_bands_is_the_closed_form() {
    let el = 60f32.to_radians();
    let sun = PtSun {
        toward: [el.cos(), el.sin(), 0.0],
        color: [1.0; 3],
        illuminance: 100_000.0,
        angular_radius: 0.0,
    };
    let field = waves(2.0);
    let clear = tracer()
        .render(&ground_scene(sun, None), &settings(16, 1, 5))
        .expect("trace");
    let scene = ground_scene(sun, Some(field));
    let traced = tracer().render(&scene, &settings(64, 1, 5)).expect("trace");
    let d = [f64::from(el.cos()), f64::from(el.sin()), 0.0];
    let (mut worst, mut lo, mut hi) = (0.0_f64, 1.0_f64, 0.0_f64);
    for px in 0..EDGE {
        let mut sum = 0.0;
        for py in 0..EDGE {
            let i = (py * EDGE + px) as usize;
            sum += lum(traced.beauty[i]) / lum(clear.beauty[i]).max(1.0e-9);
        }
        let t_traced = sum / f64::from(EDGE);
        // The pixel's jitter spans its strip: average the closed form across it.
        let subs = 16;
        let mut t_closed = 0.0;
        for k in 0..subs {
            let sx = ((px as f32 + (k as f32 + 0.5) / subs as f32) / EDGE as f32) * 2.0 - 1.0;
            let x = ground_x(&scene, sx);
            t_closed += (-wave_optical_depth(&field, [x, 0.0, 0.0], d).expect("waves")).exp();
        }
        t_closed /= f64::from(subs);
        worst = worst.max((t_traced - t_closed).abs());
        lo = lo.min(t_closed);
        hi = hi.max(t_closed);
    }
    println!("beam: worst column |traced − closed form| {worst}, closed form {lo}..{hi}");
    assert!(hi - lo > 0.5, "the bands are broken clouds: {lo}..{hi}");
    assert!(worst < 0.03, "worst column differs by {worst}");
}

/// Delta tracking: the sky seen up through the bands keeps `exp(−τ)` of each ray's closed form
/// (the `sky` AOV of one path vertex over a uniform sky).
#[test]
fn the_traced_view_through_broken_bands_is_the_closed_form() {
    let field = waves(1.5);
    let size = 24;
    let eye = [0.0_f32, 2.0, 0.0];
    let el = 55f32.to_radians();
    let camera = PtCamera::pinhole(
        eye,
        [el.cos() * 1000.0, 2.0 + el.sin() * 1000.0, 0.0],
        30f32.to_radians(),
        size,
        size,
    );
    let mut scene = PtScene::new(camera);
    scene.sky = PtSky::Uniform([1000.0; 3]);
    scene.clouds = Some(field);
    let img = tracer().render(&scene, &settings(256, 1, 9)).expect("trace");
    let (fwd, right, up) = camera.basis();
    let th = (0.5 * camera.fov_y).tan();
    let (mut traced_sum, mut closed_sum, mut worst) = (0.0, 0.0, 0.0_f64);
    for py in 0..size {
        for px in 0..size {
            let mut closed = 0.0;
            let subs = 4;
            for j in 0..subs {
                for i in 0..subs {
                    let sx = ((px as f32 + (i as f32 + 0.5) / subs as f32) / size as f32) * 2.0 - 1.0;
                    let sy = 1.0 - ((py as f32 + (j as f32 + 0.5) / subs as f32) / size as f32) * 2.0;
                    let dir = (fwd + right * (sx * th) + up * (sy * th)).normalize();
                    let d = [f64::from(dir.x), f64::from(dir.y), f64::from(dir.z)];
                    let o = eye.map(f64::from);
                    closed += (-wave_optical_depth(&field, o, d).expect("waves")).exp();
                }
            }
            closed /= f64::from(subs * subs);
            let traced = lum(img.sky[(py * size + px) as usize]) / 1000.0;
            traced_sum += traced;
            closed_sum += closed;
            worst = worst.max((traced - closed).abs());
        }
    }
    let n = f64::from(size * size);
    println!(
        "view: mean traced {}, closed form {}, worst pixel {worst}",
        traced_sum / n,
        closed_sum / n
    );
    assert!(((traced_sum - closed_sum) / n).abs() < 0.01);
    // 256 binary samples a pixel: σ ≤ 0.031.
    assert!(worst < 0.15, "worst pixel {worst}");
}

/// The same scene and seed trace the same broken clouds bit for bit; another seed does not.
#[test]
fn a_broken_cloud_trace_repeats_per_seed() {
    let case = broken_cases()[2];
    assert_eq!(case.settings.coverage, BROKEN_COVERAGES[1]);
    let light = case.light();
    let camera = PtCamera::pinhole([0.0, 3.0, 0.0], [0.0, 1000.0, 1000.0], 55f32.to_radians(), 16, 16);
    for field in [physical_field(&case, &light), waves(2.0)] {
        let run = |seed: u32| {
            let scene = regia_pt::cloud_compare::compare_scene(camera, &light, Some(field), true);
            tracer().render(&scene, &settings(8, 32, seed)).expect("trace")
        };
        let a = run(3);
        assert!(
            a.beauty == run(3).beauty,
            "{:?}: same seed, other image",
            field.density
        );
        assert!(
            a.beauty != run(4).beauty,
            "{:?}: the seed is not used",
            field.density
        );
    }
}

/// Cloud-reflected light: under a deck, a bright ground gets more light than a dark one (its own
/// reflection comes back off the cloud base), as much more as the 1D transport reference says.
#[test]
fn a_cloud_deck_sends_the_grounds_light_back() {
    let m = deck_bounce(tracer(), 4.0, 50.0, 96, 256).expect("deck");
    println!("{m:?}");
    assert!(m.reference_sun_gain > 1.2, "{m:?}");
    assert!(
        (m.pt_sun_gain / m.reference_sun_gain - 1.0).abs() < 0.06,
        "sun: traced {} vs reference {}",
        m.pt_sun_gain,
        m.reference_sun_gain
    );
    assert!(
        (m.pt_sky_gain / m.reference_sky_gain - 1.0).abs() < 0.06,
        "sky: traced {} vs reference {}",
        m.pt_sky_gain,
        m.reference_sky_gain
    );
    // The two-stream switch carries the bounce into the sky light.
    assert!(m.raster_two_stream_sky_gain > 1.1, "{m:?}");
}

/// Fog under broken clouds: single scattering in a band's shadow over that in a gap is the beam's
/// closed-form ratio; the raster's fog coupling (the map's march) is the same ratio; with every
/// order the shadowed fog is lighter (the cloud's scattered light reaches it).
#[test]
fn fog_under_broken_clouds_is_lit_by_the_beam() {
    let m = fog_under_clouds(tracer(), 3.0, 8000.0, 60.0, 128, 64).expect("fog");
    println!("{m:?}");
    let analytic = m.analytic_shadow_t / m.analytic_lit_t;
    assert!(analytic < 0.3, "the band shades the fog: {analytic}");
    assert!(
        (m.pt_single_ratio / analytic - 1.0).abs() < 0.1,
        "single scattering {} vs closed form {analytic}",
        m.pt_single_ratio
    );
    assert!(
        (m.raster_ratio / analytic - 1.0).abs() < 0.1,
        "raster {} vs closed form {analytic}",
        m.raster_ratio
    );
    assert!(m.pt_all_ratio > m.pt_single_ratio, "{m:?}");
    assert!(m.raster_delta_ratio > m.raster_ratio, "{m:?}");
}

/// A broken-cloud plate has its numbers: every raster model and switch set, finite FLIP and
/// luminance, and the switches move only the plates they belong to.
#[test]
fn the_broken_cloud_plates_have_numbers() {
    let case = broken_cases()[2];
    let light = case.light();
    let size = CloudTraceSize {
        width: 32,
        height: 32,
        spp: 16,
        max_bounces: 64,
        ..CloudTraceSize::TEST
    };
    let ground = broken_ground_plates(tracer(), &case, physical_field(&case, &light), &size).expect("ground");
    assert_eq!(ground.plates.len(), 8);
    assert!(
        ground.pt_total > 0.05 && ground.pt_total <= 1.05,
        "{}",
        ground.pt_total
    );
    assert!(ground.uniform_mix_total > 0.0 && ground.uniform_mix_total <= 1.0);
    for p in &ground.plates {
        assert!(
            p.raster_total.is_finite() && p.luminance_log2.is_finite(),
            "{p:?}"
        );
        assert!((0.0..=1.0).contains(&p.flip_mean), "{}", p.flip_mean);
        assert_eq!(p.raster.len(), (ground.edge * ground.edge) as usize);
    }
    let get = |m, s| ground.plate(m, s).expect("plate").raster_total;
    let off = LightSwitches::OFF;
    let delta = LightSwitches::ALL[1];
    let sky = LightSwitches::ALL[2];
    // The sky switch never touches the screen-space shadow; the delta switch lightens both models.
    assert_eq!(
        get(RasterGroundModel::Screen, sky),
        get(RasterGroundModel::Screen, off)
    );
    assert!(get(RasterGroundModel::Screen, delta) > get(RasterGroundModel::Screen, off));
    assert!(get(RasterGroundModel::MapAndSky, delta) > get(RasterGroundModel::MapAndSky, off));
    assert!(get(RasterGroundModel::MapAndSky, sky) > get(RasterGroundModel::MapAndSky, off));
    let view = broken_view_plate(tracer(), &case, physical_field(&case, &light), &size).expect("view");
    assert!(view.luminance_ratio.is_finite() && view.luminance_ratio > 0.0);
    assert!((0.0..=1.0).contains(&view.flip_mean));
}
