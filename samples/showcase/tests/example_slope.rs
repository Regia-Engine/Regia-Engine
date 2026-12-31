// SPDX-License-Identifier: MIT-0
//! The example scene's grass-to-rock hillside through the agent protocol: no hard line in the layer weights.
//!
//! The camera looks uphill (+Z) at the example hillside where grass meets rock, at x = 304, z = 240 (75 m up,
//! slope ≈ 0.34 rad), pitched 40° down, and dollies back along its view ray to 30, 55, 70, 200, 240 and 480 m:
//! either side of the terrain material's detail fade (60–220 m), across several CDLOD levels, and into the
//! virtual-texture distance. At every stop the lit (`off`), `lod`, `layer_weights`, `slope` and `albedo`
//! debug views are captured with `seeing.screenshot`.
//!
//! Checked: in the `layer_weights` view, the number of neighbouring pixel pairs whose grass channel steps by
//! more than half its frame range while neither pixel carries snow. A grass/rock line is such a step along
//! its whole length; a blend over the overlapping slope bands spreads the same change over many pixels.
//! Only terrain pixels count: the scatter meshes drawn lit over the view and the off-map background are
//! near-grey, while a terrain pixel without snow puts its grass and rock weights against a low blue.
//!
//! Recorded (stderr, and `example_slope/report.json` under `REGIA_DUMP_DIR` with every capture as a PNG):
//! the adapter, FNV-1a 64 hashes of the scene's `terrain.layers.ron` and `heightfield.png`, the
//! ground height at the target, `terrain.vt`, `render.lights`, and the step count of every stop. No golden image.
//! Without a GPU adapter the test prints a note and passes, like the other render tests.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia::prelude::*;
use regia_agent::{LocalReply, call_local};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};
use showcase::app::{Options, build_headless_app};

/// Capture size.
const SIZE: (u32, u32) = (480, 270);
/// The hillside point the camera looks at (x, z), metres: where the old example layers drew the line.
const TARGET_XZ: [f32; 2] = [304.0, 240.0];
/// Camera pitch below the horizon, degrees.
const PITCH_DEG: f32 = 40.0;
/// Camera distances from the target along the view ray, metres: either side of the detail fade's start
/// (60 m) and end (220 m), and one far stop.
const DISTANCES: [f32; 6] = [30.0, 55.0, 70.0, 200.0, 240.0, 480.0];
/// Debug views captured at every stop.
const VIEWS: [&str; 5] = ["off", "lod", "layer_weights", "slope", "albedo"];
/// Frames rendered after a camera move (streaming and the virtual texture settle) and after a view change.
const SETTLE_MOVE: u32 = 16;
const SETTLE_VIEW: u32 = 2;
/// Hard grass steps allowed in one `layer_weights` capture between terrain pixels. On a 5090 the blended
/// example layers measure 0–5 at every stop and the earlier hard-line layers (grass ending at 70 m) 368–672.
const MAX_HARD_STEPS: usize = 24;

fn call(app: &mut App, method: &str, params: Value) -> Value {
    match call_local(app.world_mut(), method, params, None) {
        LocalReply::Done(result) => result.unwrap_or_else(|e| panic!("{method}: {e:?}")),
        LocalReply::Pending(reply) => {
            for _ in 0..256 {
                app.update();
                if let Ok(response) = reply.try_recv() {
                    assert!(response.error.is_none(), "{method}: {:?}", response.error);
                    return response.result.expect("agent result");
                }
            }
            panic!("{method} did not answer within 256 frames");
        }
    }
}

/// FNV-1a 64 of a file, hex; `missing` when it cannot be read.
fn file_hash(path: &Path) -> String {
    std::fs::read(path).map_or_else(
        |_| "missing".to_string(),
        |bytes| {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            format!("{h:016x}")
        },
    )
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

/// The capture as PNG bytes and RGBA8 pixels.
fn capture(app: &mut App) -> (Vec<u8>, u32, u32, Vec<u8>) {
    let shot = call(
        app,
        "seeing.screenshot",
        json!({"target":"offscreen","size":[SIZE.0, SIZE.1],"calibration":"neutral"}),
    );
    let bytes = base64_decode(shot["png_base64"].as_str().expect("encoded PNG"));
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes.clone()));
    let mut reader = decoder.read_info().expect("PNG header");
    let mut pixels = vec![0; reader.output_buffer_size().expect("PNG size")];
    let info = reader.next_frame(&mut pixels).expect("PNG frame");
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::Rgb => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        other => panic!("unexpected capture colour type {other:?}"),
    };
    (bytes, info.width, info.height, rgba)
}

/// Neighbouring pixel pairs (right and down) of grass/rock terrain whose red (grass) channel differs by more
/// than half the frame's 99th-percentile red. A grass/rock terrain pixel has blue (snow) at most a fifth of
/// that p99 and a channel spread (max − min) over a third of it: the lit scatter meshes and the off-map
/// background are near-grey and are left out, so their silhouettes are not counted. Grass/rock terrain
/// pixels spread far wider (a pure layer about 230 of 255).
/// Returns (steps, red p99, grass/rock pixels).
fn hard_grass_steps(w: u32, h: u32, rgba: &[u8]) -> (usize, u8, usize) {
    let (w, h) = (w as usize, h as usize);
    let mut reds: Vec<u8> = rgba.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
    reds.sort_unstable();
    let p99 = reds[(reds.len() * 99) / 100];
    let jump = i32::from(p99) / 2;
    let snow = i32::from(p99) / 5;
    let spread = i32::from(p99) / 3;
    // The pixel's red, or `None` when it is not grass/rock terrain.
    let grass = |x: usize, y: usize| {
        let p = &rgba[(y * w + x) * 4..][..3];
        let (lo, hi) = (p.iter().min()?, p.iter().max()?);
        let (r, b) = (i32::from(p[0]), i32::from(p[2]));
        (b <= snow && i32::from(*hi) - i32::from(*lo) > spread).then_some(r)
    };
    let mut steps = 0;
    let mut ground = 0;
    for y in 0..h {
        for x in 0..w {
            let Some(r) = grass(x, y) else {
                continue;
            };
            ground += 1;
            for (nx, ny) in [(x + 1, y), (x, y + 1)] {
                if nx >= w || ny >= h {
                    continue;
                }
                if grass(nx, ny).is_some_and(|r2| (r - r2).abs() > jump) {
                    steps += 1;
                }
            }
        }
    }
    (steps, p99, ground)
}

/// The showcase package directory: `REGIA_SHOWCASE_DIR` when set (a test binary run from another checkout of
/// the same commit), else the compile-time manifest directory.
fn showcase_dir() -> PathBuf {
    std::env::var_os("REGIA_SHOWCASE_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf(),
        PathBuf::from,
    )
}

#[test]
fn the_example_hillside_blends_grass_into_rock_without_a_line() {
    let scene_dir = showcase_dir().join("example_scene");
    let project = unique_temp_dir("showcase-example-slope");
    std::fs::create_dir_all(project.join(".regia")).expect("project config dir");
    regia_test_utils::write_atomic(
        &project.join(".regia/agent.toml"),
        b"rate_limit_per_second = 100000\nheavy_rate_limit_per_second = 100000\n",
    )
    .expect("agent.toml");
    let scene = Arc::new(showcase::scene::load_scene(&scene_dir).expect("example scene"));
    let mut app = match build_headless_app(
        Arc::clone(&scene),
        Options {
            size: SIZE,
            plain: true,
            scatter_lod: 2,
            ..Options::default()
        },
        Some(project.clone()),
    ) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("example_slope: skipped ({e})");
            return;
        }
    };
    let adapter = app
        .world()
        .resource::<regia_render::RenderDevice>()
        .adapter
        .get_info();
    app.finish_plugins();
    app.update();
    // The renderer's boot warm and deferred pipeline builds finish first, as a filming session waits for.
    let mut warm_frames = 0;
    while !call(&mut app, "render.pipeline_warm", json!({}))["boot_background"]["idle"]
        .as_bool()
        .unwrap_or(false)
    {
        assert!(warm_frames < 20_000, "the pipeline warm did not finish");
        app.update();
        warm_frames += 1;
    }

    let dump = std::env::var_os("REGIA_DUMP_DIR").map(|d| PathBuf::from(d).join("example_slope"));
    if let Some(dir) = &dump {
        std::fs::create_dir_all(dir).expect("dump dir");
    }
    // The showcase draws its terrain without a `Terrain` entity, so `terrain.get` has nothing to probe;
    // the ground height comes from the scene's own heightfield.
    let ground = scene.map.sample_bilinear(TARGET_XZ[0], TARGET_XZ[1]);
    let target = [TARGET_XZ[0], ground, TARGET_XZ[1]];
    let (sin, cos) = PITCH_DEG.to_radians().sin_cos();

    let mut stops = Vec::new();
    let mut failures = Vec::new();
    for distance in DISTANCES {
        let eye = [target[0], target[1] + distance * sin, target[2] - distance * cos];
        let path = json!({"interp": "Linear",
            "keys": [{"time": 0, "position": eye}, {"time": 1, "position": eye}],
            "look_at": {"Point": target}});
        let placed = call(
            &mut app,
            "camera.set_path",
            json!({"path": path, "duration": 1.0, "play": false}),
        );
        assert!(placed["applied"].as_bool().unwrap_or(false), "{placed}");
        let mut settle = SETTLE_MOVE;
        let mut row = json!({"distance_m": distance, "eye": eye});
        for view in VIEWS {
            call(&mut app, "terrain.set_debug_view", json!({"view": view}));
            for _ in 0..settle {
                app.update();
            }
            settle = SETTLE_VIEW;
            let (bytes, w, h, rgba) = capture(&mut app);
            if let Some(dir) = &dump {
                regia_test_utils::write_atomic(&dir.join(format!("{distance:03.0}m-{view}.png")), &bytes)
                    .expect("publish capture");
            }
            if view == "layer_weights" {
                let (steps, p99, grass_rock) = hard_grass_steps(w, h, &rgba);
                row["hard_grass_steps"] = json!(steps);
                row["grass_p99"] = json!(p99);
                row["grass_rock_pixels"] = json!(grass_rock);
                // A saturated or empty capture has no grass/rock pixels and would count no steps.
                if grass_rock < (w * h / 10) as usize {
                    failures.push(format!(
                        "{distance} m: only {grass_rock} grass/rock pixels (grass p99 {p99}): flat capture"
                    ));
                } else if steps > MAX_HARD_STEPS {
                    failures.push(format!(
                        "{distance} m: {steps} hard grass steps (grass p99 {p99})"
                    ));
                }
            }
        }
        eprintln!("example_slope: {row}");
        stops.push(row);
    }
    call(&mut app, "terrain.set_debug_view", json!({"view": "off"}));

    let report = json!({
        "adapter": {"name": adapter.name, "backend": format!("{:?}", adapter.backend), "driver": adapter.driver},
        "sources": {
            "terrain.layers.ron": file_hash(&scene_dir.join("terrain.layers.ron")),
            "heightfield.png": file_hash(&scene_dir.join("heightfield.png")),
        },
        "camera": {"target": target, "pitch_deg": PITCH_DEG, "look": "+Z (uphill)"},
        "ground_at_target_m": ground,
        "vt": call(&mut app, "terrain.vt", json!({})),
        "lights": call(&mut app, "render.lights", json!({})),
        "stops": stops,
    });
    eprintln!(
        "example_slope: adapter={} sources={}",
        adapter.name, report["sources"]
    );
    if let Some(dir) = &dump {
        regia_test_utils::write_atomic(
            &dir.join("report.json"),
            &serde_json::to_vec_pretty(&report).expect("report json"),
        )
        .expect("publish report");
    }
    assert!(
        failures.is_empty(),
        "hard grass/rock lines in the example hillside: {failures:?}"
    );
}
