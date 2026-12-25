// SPDX-License-Identifier: MIT-0
//! Fixed-step dusk sweep through the agent dispatcher: the showcase at a fixed day, latitude and
//! camera from late afternoon past nightfall, on the plain-sun tier (Low) and the physical sky
//! tier (High), with the auto exposure running.
//!
//! Every row records the sun's elevation, the exposure the eye applied and chased, the sun the
//! frame drew, the physical sky's ambient terms and the mean luma of the ground and sky bands of
//! the capture. `REGIA_DUMP_DIR` publishes each capture and a `sweep.json` of the rows.

use regia::prelude::*;
use regia_agent::{LocalReply, call_local};
use regia_render::{QualityTier, RuntimeRenderer, TimeOfDay, sun_position};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};
use showcase::app::Options;
use showcase::demo::{DemoOptions, build_headless_demo};
use std::path::Path;
use std::sync::Arc;

/// Day of the sweep: the spring equinox the scene's clock is authored at.
const DAY: u16 = 80;
/// Latitude of the sweep (the scene's own).
const LATITUDE: f32 = 46.0;
/// Capture size.
const SIZE: (u32, u32) = (320, 180);
/// Rendered frames after each clock change before the row is read: the eye adapts over rendered
/// frames, and the physical sky's ambient bake follows the sun inside this window.
const SETTLE_FRAMES: u32 = 120;

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, None) {
        LocalReply::Done(result) => result.unwrap_or_else(|e| panic!("{method}: {e:?}")),
        LocalReply::Pending(reply) => {
            for _ in 0..128 {
                app.update();
                if let Ok(response) = reply.try_recv() {
                    assert!(response.error.is_none(), "{method}: {:?}", response.error);
                    return response.result.expect("agent result");
                }
            }
            panic!("{method} did not answer within 128 fixed frames");
        }
    }
}

/// Standard base64 (RFC 4648 § 4) to bytes; the agent's PNGs carry no line breaks.
fn base64_decode(text: &str) -> Vec<u8> {
    fn value(c: u8) -> u32 {
        match c {
            b'A'..=b'Z' => u32::from(c - b'A'),
            b'a'..=b'z' => u32::from(c - b'a') + 26,
            b'0'..=b'9' => u32::from(c - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            other => panic!("not base64: {other}"),
        }
    }
    let body = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &c in body {
        acc = (acc << 6) | value(c);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

/// Mean Rec. 709 luma (0..1 of the encoded 8-bit values) of the capture's rows `from..to`
/// (fractions of the height).
fn band_luma(shot: &Value, from: f32, to: f32) -> f64 {
    let bytes = base64_decode(shot["png_base64"].as_str().expect("encoded PNG"));
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("PNG header");
    let mut pixels = vec![0; reader.output_buffer_size().expect("PNG size")];
    let info = reader.next_frame(&mut pixels).expect("PNG frame");
    let channels = info.color_type.samples();
    assert!(channels >= 3, "capture must be RGB(A)");
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    let (w, h) = (info.width as usize, info.height as usize);
    let (r0, r1) = ((h as f32 * from) as usize, (h as f32 * to) as usize);
    let mut sum = 0.0f64;
    for y in r0..r1 {
        let row = &pixels[y * info.line_size..y * info.line_size + w * channels];
        for px in row.chunks_exact(channels) {
            sum += 0.2126 * f64::from(px[0]) + 0.7152 * f64::from(px[1]) + 0.0722 * f64::from(px[2]);
        }
    }
    sum / ((r1 - r0) * w) as f64 / 255.0
}

fn elevation_deg(hour: f32) -> f32 {
    sun_position(&TimeOfDay {
        hour,
        day_of_year: DAY,
        latitude_deg: LATITUDE,
    })
    .elevation_rad
    .to_degrees()
}

/// One clock setting's measurements.
struct Row {
    tier: &'static str,
    hour: f32,
    elevation_deg: f32,
    /// EV100 the eye applied on the first rendered frame after the clock change.
    first_ev: Option<f64>,
    ev: Option<f64>,
    goal: Option<f64>,
    settled: Option<bool>,
    sun_lux: f64,
    ground_luma: f64,
    sky_luma: f64,
    report: Value,
}

/// The showcase package directory: `REGIA_SHOWCASE_DIR` when set (a test binary run from
/// another checkout of the same commit), else the compile-time manifest directory.
fn showcase_dir() -> std::path::PathBuf {
    std::env::var_os("REGIA_SHOWCASE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf())
}

fn build(project: &Path) -> App {
    // The settle loop sends two calls per rendered frame with no wall-clock pause: lift the
    // protocol's per-second budgets for this fixture project.
    std::fs::create_dir_all(project.join(".regia")).expect("project config dir");
    regia_test_utils::write_atomic(
        &project.join(".regia/agent.toml"),
        b"rate_limit_per_second = 100000\nheavy_rate_limit_per_second = 100000\n",
    )
    .expect("agent.toml");
    let scene = showcase::scene::load_scene(&showcase_dir().join("example_scene")).expect("example scene");
    let mut app = build_headless_demo(
        Arc::new(scene),
        Options {
            size: SIZE,
            plain: false,
            scatter_lod: 2,
            ..Options::default()
        },
        Some(project.to_path_buf()),
        DemoOptions {
            tier: Some(QualityTier::Low),
            ui: false,
            out_dir: project.join("out"),
            ..DemoOptions::default()
        },
    )
    .expect("required headless adapter");
    let adapter = app
        .world()
        .resource::<regia_render::RenderDevice>()
        .adapter
        .get_info();
    eprintln!(
        "dusk agent adapter={} backend={:?} capture={}x{} auto_exposure settle_frames={SETTLE_FRAMES}",
        adapter.name, adapter.backend, SIZE.0, SIZE.1
    );
    app.world_mut()
        .resource_mut::<RuntimeRenderer>()
        .0
        .set_async_sky(false);
    app.finish_plugins();
    app.update();
    call(&mut app, "play.pause", json!({}));
    app
}

fn shoot(app: &mut App) -> Value {
    call(
        app,
        "seeing.screenshot",
        json!({"target":"offscreen","size":[SIZE.0, SIZE.1],"calibration":"neutral"}),
    )
}

/// Sets the clock, renders [`SETTLE_FRAMES`] frames and reads the row.
fn measure(app: &mut App, tier: &'static str, hour: f32, dump: Option<&Path>) -> Row {
    call(
        app,
        "demo.set_time_of_day",
        json!({"hour":hour,"day_of_year":DAY,"latitude_deg":LATITUDE}),
    );
    call(app, "play.step", json!({"frames":1}));
    shoot(app);
    let first_ev = call(app, "render.get_exposure", json!({}))["ev"].as_f64();
    for _ in 1..SETTLE_FRAMES {
        call(app, "play.step", json!({"frames":1}));
        shoot(app);
    }
    let shot = shoot(app);
    let exposure = call(app, "render.get_exposure", json!({}));
    let lights = call(app, "render.lights", json!({}));
    let weather = call(app, "render.get_weather", json!({}));
    let state = call(app, "demo.state", json!({}));
    let gi = call(app, "render.get_gi_mode", json!({}));
    let sun_lux = lights["sun"]["illuminance"].as_f64().unwrap_or(0.0);
    let ground_luma = band_luma(&shot, 0.67, 1.0);
    let sky_luma = band_luma(&shot, 0.0, 0.15);
    if let Some(dir) = dump {
        regia_test_utils::write_atomic(
            &dir.join(format!("{tier}-{hour:05.2}.json")),
            &serde_json::to_vec(&shot).expect("capture response"),
        )
        .expect("publish encoded capture");
    }
    Row {
        tier,
        hour,
        elevation_deg: elevation_deg(hour),
        first_ev,
        ev: exposure["ev"].as_f64(),
        goal: exposure["goal"].as_f64(),
        settled: exposure["settled"].as_bool(),
        sun_lux,
        ground_luma,
        sky_luma,
        report: json!({"exposure":exposure,"lights":lights,"weather":weather,"gi":gi,"quality":state["quality"],"camera":state["camera"]}),
    }
}

fn row_json(row: &Row) -> Value {
    json!({
        "tier":row.tier,"hour":row.hour,"elevation_deg":row.elevation_deg,"first_ev":row.first_ev,
        "ev":row.ev,"goal":row.goal,"settled":row.settled,"sun_lux":row.sun_lux,
        "ground_luma":row.ground_luma,"sky_luma":row.sky_luma,"report":row.report,
    })
}

fn sweep(hours: &[f32]) -> Vec<Row> {
    let project = unique_temp_dir("showcase-dusk-agent");
    let dump = std::env::var("REGIA_DUMP_DIR").ok().map(std::path::PathBuf::from);
    if let Some(dir) = &dump {
        std::fs::create_dir_all(dir).expect("capture directory");
    }
    let mut app = build(&project);
    let mut rows = Vec::new();
    for tier in ["Low", "High"] {
        call(&mut app, "demo.set_quality", json!({"tier":tier}));
        for &hour in hours {
            let row = measure(&mut app, tier, hour, dump.as_deref());
            eprintln!(
                "dusk {tier} hour={:.2} elev={:+.2}deg first_ev={:?} ev={:?} goal={:?} settled={:?} sun_lux={:.4} ground={:.4} sky={:.4}",
                row.hour,
                row.elevation_deg,
                row.first_ev,
                row.ev,
                row.goal,
                row.settled,
                row.sun_lux,
                row.ground_luma,
                row.sky_luma
            );
            rows.push(row);
        }
    }
    if let Some(dir) = &dump {
        let table: Vec<Value> = rows.iter().map(row_json).collect();
        regia_test_utils::write_atomic(
            &dir.join("sweep.json"),
            &serde_json::to_vec_pretty(&table).expect("sweep table"),
        )
        .expect("publish sweep table");
    }
    drop(app);
    std::fs::remove_dir_all(project).expect("remove fixture");
    rows
}

/// The four clock settings of the dusk acceptance at day 80, latitude 46: about sunset, civil
/// twilight half an hour later, nautical twilight and full night.
const ACCEPTANCE_HOURS: [f32; 4] = [18.0, 18.5, 19.0, 21.5];

#[test]
fn dusk_sweep_keeps_finite_lit_ground_while_the_sky_still_lights_it() {
    let rows = sweep(&ACCEPTANCE_HOURS);
    for row in &rows {
        for (name, value) in [("ev", row.ev), ("goal", row.goal), ("first_ev", row.first_ev)] {
            let value = value.unwrap_or_else(|| panic!("{} {:.2}: no {name}", row.tier, row.hour));
            assert!(value.is_finite(), "{} {:.2}: {name} {value}", row.tier, row.hour);
        }
        assert!(row.sun_lux.is_finite() && row.sun_lux >= 0.0);
        assert!(row.ground_luma.is_finite() && row.sky_luma.is_finite());
    }
    for tier in ["Low", "High"] {
        let by_hour: Vec<&Row> = rows.iter().filter(|r| r.tier == tier).collect();
        let at = |hour: f32| -> &Row {
            by_hour
                .iter()
                .find(|r| r.hour == hour)
                .copied()
                .expect("acceptance hour")
        };
        // 18:00: the sun is at the horizon; the ground is plainly visible.
        let sunset = at(18.0);
        assert!(
            sunset.ground_luma > 0.05,
            "{tier} 18:00: ground luma {:.4} with the sun at {:+.2} deg",
            sunset.ground_luma,
            sunset.elevation_deg
        );
        // 18:30 is civil twilight (the sun a few degrees below the horizon): the sky still
        // lights the ground with lux, not millilux, so the adapted frame must show it.
        let twilight = at(18.5);
        assert!(
            twilight.elevation_deg < 0.0 && twilight.elevation_deg > -6.0,
            "fixture: 18:30 must be civil twilight, got {:+.2} deg",
            twilight.elevation_deg
        );
        assert!(
            twilight.ground_luma > 0.02,
            "{tier} 18:30 civil twilight: ground luma {:.4} (ev {:?}, goal {:?})",
            twilight.ground_luma,
            twilight.ev,
            twilight.goal
        );
        // Past the crossing no later clock setting renders brighter ground than an earlier one.
        let order = [at(18.5), at(19.0), at(21.5)];
        for pair in order.windows(2) {
            assert!(
                pair[0].ground_luma + 1e-3 >= pair[1].ground_luma,
                "{tier}: ground at {:.2} ({:.4}) darker than later at {:.2} ({:.4})",
                pair[0].hour,
                pair[0].ground_luma,
                pair[1].hour,
                pair[1].ground_luma
            );
        }
    }
}

#[test]
#[ignore = "owner-review evidence: a continuous 17:00-22:00 sweep, without acceptance assertions"]
fn dusk_continuous_sweep_captures() {
    let hours: Vec<f32> = (0..=20).map(|i| 17.0 + 0.25 * i as f32).collect();
    sweep(&hours);
}

/// The physical sky's light on flat ground at twilight elevations, from the CPU tables the
/// renderer bakes its image light from: the clear sky dome's illuminance and the transmitted
/// sun's, in lux. Civil twilight (to -6°) leaves the ground lux-lit; the sky must not drop to zero
/// at the crossing.
#[test]
fn the_physical_sky_still_lights_the_ground_through_civil_twilight() {
    let mut previous = f32::INFINITY;
    for elevation_deg in [
        2.0_f32, 0.0, -1.0, -2.0, -3.0, -4.6, -6.0, -8.0, -10.4, -12.0, -18.0,
    ] {
        let e = elevation_deg.to_radians();
        let luts = regia_render::build_atmosphere_luts([e.cos(), e.sin(), 0.0], 2.0);
        let (sun, sky) = regia_render::ground_light(&luts);
        let sky_lux = std::f32::consts::PI * (sky[0] + sky[1] + sky[2]) / 3.0;
        let sun_lux = std::f32::consts::PI * (sun[0] + sun[1] + sun[2]) / 3.0;
        let zenith = regia_render::sample_sky_table(&luts, [0.0, 1.0, 0.0]);
        eprintln!(
            "physical ground light elev={elevation_deg:+.1}deg sky_lux={sky_lux:.5} sun_lux={sun_lux:.5} zenith_cd={:.5}",
            (zenith[0] + zenith[1] + zenith[2]) / 3.0
        );
        assert!(sky_lux.is_finite() && sun_lux.is_finite());
        assert!(
            sky_lux <= previous * 1.05,
            "sky light rises as the sun sinks: {sky_lux} at {elevation_deg} deg after {previous}"
        );
        previous = sky_lux;
        if elevation_deg >= -6.0 {
            assert!(
                sky_lux > 1.0,
                "civil twilight at {elevation_deg} deg: the sky lights the ground with {sky_lux} lux"
            );
        }
    }
}
