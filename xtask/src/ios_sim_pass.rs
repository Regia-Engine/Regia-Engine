// SPDX-License-Identifier: MPL-2.0
//! `ios-sim-pass`: test-only Simulator bundles and agent-driven evidence (ADR-10921).
//! The hello_window bring-up checks originate in Regia's `ios_sim_rows` (ADR-10753). The arena
//! sample is a second bundle: it has a renderer (the `SIM-PROFILE` row) and the touch stick and
//! focused text field the IOS-13 row drives (ADR-16336). The `ios_text_rows` example is a third
//! bundle that checks composed text by itself.
//! Missing spec-140 requirements remain explicit red checks in the result.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use std::time::Duration;

use regia_agent::client::Client;
use serde_json::{Value, json};

/// Largest per-channel difference (0..=255) allowed between the engine and compositor colors.
const COLOR_TOLERANCE: i32 = 12;
/// Poll interval for every bounded wait below.
const POLL: Duration = Duration::from_millis(100);

/// Simulator functional-pass options. All bundles are test-only and ad-hoc signed.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Explicit booted Simulator UDID.
    #[arg(long)]
    pub udid: String,
    /// Exact artifact directory; default is a timestamped child of target/ios-sim-pass.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Reuse the Simulator executable already built in the Cargo target directory.
    #[arg(long)]
    pub no_build: bool,
}

struct Session {
    udid: String,
    bundle: String,
    app: String,
    out: PathBuf,
    drill: u64,
    real: u64,
}

/// The grant every app this run launches accepts: the rows change the render profile and the UI
/// focus, which the ordinary project token may not do under the assist seat.
static GRANT: std::sync::LazyLock<String> = std::sync::LazyLock::new(regia_agent::endpoint::new_token);

fn simctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("xcrun")
        .env("SIMCTL_CHILD_RUST_LOG", regia_core::log::DEFAULT_FILTER)
        .env("SIMCTL_CHILD_REGIA_AUTOMATION_TOKEN", GRANT.as_str())
        .env("SIMCTL_CHILD_REGIA_AUTOMATION_METHODS", "*")
        .arg("simctl")
        .args(args)
        .output()
        .map_err(|e| format!("xcrun simctl {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "xcrun simctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether the bundle has a running UIKit application job in the Simulator.
fn app_running(a: &Session) -> Result<bool, String> {
    let list = simctl(&["spawn", &a.udid, "launchctl", "list"])?;
    Ok(list
        .lines()
        .any(|line| line.contains(&format!("UIKitApplication:{}[", a.bundle))))
}

fn agent_dir(a: &Session) -> Result<PathBuf, String> {
    let data = simctl(&["get_app_container", &a.udid, &a.bundle, "data"])?;
    Ok(Path::new(&data)
        .join("Library/Application Support/RegiaEngine")
        .join(&a.app)
        .join("agent"))
}

fn connect(dir: &Path) -> Result<Client, String> {
    let (endpoint, _) = regia_agent::endpoint::read(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut client = Client::connect(&endpoint.url, &GRANT).map_err(|e| e.to_string())?;
    client
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    Ok(client)
}

/// Decodes a PNG to 8-bit RGBA and returns `(width, height, center pixel)`.
fn png_center(bytes: &[u8]) -> Option<(u32, u32, [u8; 4])> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let channels = info.color_type.samples();
    let (w, h) = (info.width as usize, info.height as usize);
    let i = ((h / 2) * w + w / 2) * channels;
    let px = buf.get(i..i + channels)?;
    let rgba = match channels {
        4 => [px[0], px[1], px[2], px[3]],
        3 => [px[0], px[1], px[2], 255],
        2 => [px[0], px[0], px[0], px[1]],
        _ => [px[0], px[0], px[0], 255],
    };
    Some((info.width, info.height, rgba))
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u8> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let (chunks, remainder) = s.as_bytes().as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(chunks.len() * 3);
    for (index, chunk) in chunks.iter().enumerate() {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push(a << 2 | b >> 4);
        if chunk[2] == b'=' {
            if chunk[3] != b'=' || index + 1 != chunks.len() || b & 15 != 0 {
                return None;
            }
        } else {
            let c = val(chunk[2])?;
            out.push(b << 4 | c >> 2);
            if chunk[3] == b'=' {
                if index + 1 != chunks.len() || c & 3 != 0 {
                    return None;
                }
            } else {
                out.push(c << 6 | val(chunk[3])?);
            }
        }
    }
    Some(out)
}

struct Rows {
    failed: usize,
    results: Vec<Value>,
}

impl Rows {
    fn check(&mut self, row: &str, name: &str, ok: bool, detail: Value) {
        println!("{}  {row} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            self.failed += 1;
        }
        self.results
            .push(json!({ "row": row, "check": name, "pass": ok, "detail": detail }));
    }
}

/// Polls `f` up to `polls` times, `POLL` apart, until it returns `Some`.
fn poll<T>(polls: u32, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let start = std::time::Instant::now();
    let budget = POLL * polls;
    for _ in 0..polls {
        // A timed-out RPC must not multiply its transport timeout by the full poll count.
        if start.elapsed() >= budget {
            break;
        }
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(POLL);
    }
    None
}

fn lifecycle(client: &mut Client) -> Result<Value, String> {
    client.call("lifecycle.get", json!({})).map_err(|e| e.to_string())
}

fn ios_11(a: &Session, client: &mut Client, rows: &mut Rows) -> Result<(), String> {
    let hello = client.call("agent.hello", json!({})).map_err(|e| e.to_string())?;
    rows.check(
        "IOS-11",
        "agent.hello",
        hello["protocol"] == regia_agent::protocol::PROTOCOL_VERSION,
        json!({ "protocol": hello["protocol"], "app": hello["app"], "frame": hello["frame"] }),
    );
    let condition = json!({"resource":"Time","path":"frame","op":"gte","value":120});
    let waited = client
        .call(
            "play.wait_until",
            json!({"condition":condition,"timeout_ms":20000}),
        )
        .map_err(|e| e.to_string())?;
    rows.check(
        "IOS-11",
        "wait_until 120 frames",
        waited["satisfied"] == true,
        json!({"answer":waited}),
    );
    let expected = client
        .call(
            "play.expect",
            json!({"assertions":[{"name":"120 frames","condition":condition}]}),
        )
        .map_err(|e| e.to_string())?;
    rows.check(
        "IOS-11",
        "expect 120 frames",
        expected["pass"] == true,
        json!({"answer":expected}),
    );

    // A real UI-layer cursor makes this clear-only sample non-flat without changing the game.
    // Place it away from the center so that the clear-color comparison remains meaningful.
    let cursor = client
        .call("ui.soft_cursor", json!({"enabled":true,"position":[96,96]}))
        .map_err(|e| e.to_string());
    rows.check(
        "IOS-11",
        "non-flat UI probe enabled",
        cursor
            .as_ref()
            .is_ok_and(|value| value["enabled"] == true && value["active"] == true),
        json!({"cursor":cursor}),
    );
    // Paused game time freezes the time-driven clear color, so both captures see the same frame.
    let paused = client.call("play.pause", json!({})).map_err(|e| e.to_string())?;
    let frame = paused["frame"].as_u64().ok_or("pause response has no frame")?;
    let settled=client.call("play.wait_until",json!({"condition":{"resource":"Time","path":"frame","op":"gte","value":frame+3},"timeout_ms":20000})).map_err(|e|e.to_string())?;
    rows.check(
        "IOS-11",
        "paused captures settled by frame count",
        settled["satisfied"] == true,
        json!({"answer":settled}),
    );
    let shot = client
        .call("seeing.screenshot", json!({ "target": "window" }))
        .map_err(|e| e.to_string())?;
    let engine_png = shot["png_base64"]
        .as_str()
        .and_then(base64_decode)
        .unwrap_or_default();
    let engine_path = a.out.join("ios-sim-agent-screenshot.png");
    std::fs::write(&engine_path, &engine_png).map_err(|e| format!("{}: {e}", engine_path.display()))?;
    let compositor_path = a.out.join("ios-sim-simctl-screenshot.png");
    simctl(&["io", &a.udid, "screenshot", &compositor_path.to_string_lossy()])?;
    let compositor_png =
        std::fs::read(&compositor_path).map_err(|e| format!("{}: {e}", compositor_path.display()))?;
    client.call("play.resume", json!({})).map_err(|e| e.to_string())?;

    let engine = png_center(&engine_png);
    let compositor = png_center(&compositor_png);
    let lit = |p: &Option<(u32, u32, [u8; 4])>| p.is_some_and(|(_, _, c)| c[..3].iter().any(|v| *v > 8));
    rows.check(
        "IOS-11",
        "engine and compositor screenshots are not black",
        lit(&engine) && lit(&compositor),
        json!({ "engine": engine, "compositor": compositor }),
    );
    rows.check(
        "IOS-11",
        "engine and compositor dimensions match",
        matches!((engine,compositor),(Some((ew,eh,_)),Some((cw,ch,_))) if ew==cw && eh==ch),
        json!({"engine":engine,"compositor":compositor}),
    );
    let agree = match (engine, compositor) {
        (Some((_, _, e)), Some((_, _, c))) => {
            (0..3).all(|i| (i32::from(e[i]) - i32::from(c[i])).abs() <= COLOR_TOLERANCE)
        }
        _ => false,
    };
    rows.check(
        "IOS-11",
        "engine and compositor agree on the clear color",
        agree,
        json!({ "tolerance": COLOR_TOLERANCE }),
    );
    rows.check("IOS-11", "non-flat scene fixture", png_nonflat(&engine_png) && png_nonflat(&compositor_png),
        json!({"reason":"a real UI software cursor supplies non-flat pixels; both captures must contain actual pixel variation"}));
    Ok(())
}

fn png_nonflat(bytes: &[u8]) -> bool {
    let Ok(image) = image::load_from_memory_with_format(bytes, image::ImageFormat::Png) else {
        return false;
    };
    let image = image.to_rgb8();
    let mut pixels = image.pixels();
    let Some(first) = pixels.next() else {
        return false;
    };
    pixels.any(|pixel| pixel != first)
}

fn footprint_stable(before: Option<u64>, after: Option<u64>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) if before > 0 => u128::from(after) * 100 < u128::from(before) * 105,
        _ => false,
    }
}

fn suspend_lines(log: &str) -> u64 {
    log.lines()
        .filter(|line| line.contains("regia lifecycle: Suspended"))
        .count() as u64
}

fn observed_suspends(path: &Path) -> Option<u64> {
    Some(suspend_lines(&std::fs::read_to_string(path).ok()?))
}

fn ios_12(a: &Session, dir: &Path, client: &mut Client, rows: &mut Rows) -> Result<(), String> {
    let before = lifecycle(client)?;
    let resumes0 = before["audit"]["resumes"].as_u64().unwrap_or(0);
    // Measure at exactly cycles 5 and 50, rather than comparing a boot-time allocation spike.
    let mut checkpoints = Vec::new();
    let mut after = Value::Null;
    for cycles in [5, a.drill - 5] {
        let queued = client
            .call("lifecycle.drill", json!({"cycles":cycles}))
            .map_err(|e| e.to_string())?;
        after = poll(1200, || {
            let l = lifecycle(client).ok()?;
            (l["drill"]["pending"].as_u64() == Some(0)
                && l["state"] == "running"
                && l["surfaces"]["live"].as_u64() == Some(1))
            .then_some(l)
        })
        .unwrap_or(Value::Null);
        rows.check(
            "IOS-12",
            "drill batch completed",
            queued["queued"].as_u64() == Some(cycles)
                && after["audit"]["clean"] == true
                && after["surfaces"]["live"].as_u64() == Some(1),
            json!({"queued":queued,"after":after}),
        );
        // Each suspend closes the audio output and each resume opens one; closed outputs that
        // outlive the suspend keep their OS audio unit and mixer buffers (ADR-16176).
        rows.check(
            "IOS-12",
            "audio output streams back to at most one after the drill batch",
            after["audio"]["live_output_streams"]
                .as_u64()
                .is_some_and(|n| n <= 1),
            json!({"cycles":cycles,"audio":after["audio"],"reason":"missing counter is not a pass"}),
        );
        checkpoints.push(
            client
                .call("memory.report", json!({}))
                .map_err(|e| e.to_string())?,
        );
    }
    let resumes1 = after["audit"]["resumes"].as_u64().unwrap_or(0);
    let footprints = checkpoints
        .iter()
        .map(|v| v["process"]["footprint_bytes"].as_u64())
        .collect::<Vec<_>>();
    rows.check(
        "IOS-12",
        "footprint growth from cycle 5 to 50 under five percent",
        footprint_stable(footprints[0], footprints[1]),
        json!({"checkpoints":checkpoints}),
    );
    rows.check(
        "IOS-12",
        "lifecycle.drill resume count",
        resumes1 == resumes0 + a.drill && after["audit"]["clean"] == true,
        json!({"resumes":[resumes0,resumes1],"audit":after["audit"]}),
    );
    rows.check(
        "IOS-12",
        "zero submits while suspended",
        after["audit"]["submits_while_suspended"].as_u64() == Some(0),
        json!({"audit":after["audit"],"reason":"missing counter is not zero"}),
    );

    let mut resumes = resumes1;
    let mut suspends = after["audit"]["suspends"].as_u64();
    let stderr = a.out.join("app-stderr.log");
    let mut real = Vec::new();
    for cycle in 0..a.real {
        // Drain previous drill/event messages before observing this particular OS edge.
        let baseline = poll(300, || {
            let count = observed_suspends(&stderr)?;
            (count >= suspends?).then_some(count)
        });
        simctl(&["launch", &a.udid, "com.apple.Preferences"])?;
        let suspended = poll(300, || {
            let count = observed_suspends(&stderr)?;
            (count > baseline?).then_some(count)
        });
        rows.check(
            "IOS-12",
            "real suspend observed before relaunch",
            suspended.is_some(),
            json!({"cycle":cycle,"baseline":baseline,"observed":suspended}),
        );
        simctl(&["launch", &a.udid, &a.bundle])?;
        let seen = poll(300, || {
            let mut c = connect(dir).ok()?;
            let l = lifecycle(&mut c).ok()?;
            (l["state"] == "running"
                && l["audit"]["resumes"].as_u64()? > resumes
                && l["surfaces"]["live"].as_u64() == Some(1))
            .then_some(l)
        });
        let l = seen.unwrap_or(Value::Null);
        let now = l["audit"]["resumes"].as_u64().unwrap_or(resumes);
        real.push(json!({
            "cycle": cycle,
            "resumes": now,
            "suspends": l["audit"]["suspends"],
            "clean": l["audit"]["clean"],
            "surfaces_live": l["surfaces"]["live"],
        }));
        rows.check(
            "IOS-12",
            &format!("real background/foreground {}", cycle + 1),
            now == resumes + 1 && l["audit"]["clean"] == true && l["surfaces"]["live"].as_u64() == Some(1),
            json!({ "resumes": [resumes, now], "audit": l["audit"] }),
        );
        resumes = now;
        suspends = l["audit"]["suspends"].as_u64();
    }
    *client = connect(dir)?;
    let memory = client.call("memory.report", json!({})).ok();
    rows.results
        .push(json!({ "row": "IOS-12", "real_cycles": real, "memory_report": memory }));
    Ok(())
}

/// `MobileScreen` changed while the window is open: the window rotates as a resize and keeps its
/// surface.
fn live_screen(client: &mut Client, rows: &mut Rows) -> Result<(), String> {
    let before = lifecycle(client)?["surfaces"]["created_total"].as_u64();
    for (orientation, portrait) in [("portrait", true), ("landscape", false)] {
        client
            .call(
                "window.set",
                json!({"mobile_screen":{"orientation":orientation,"hide_home_indicator":!portrait}}),
            )
            .map_err(|e| e.to_string())?;
        let seen = poll(100, || {
            let w = client.call("window.get", json!({})).ok()?;
            let (width, height) = (w["physical_width"].as_u64()?, w["physical_height"].as_u64()?);
            (w["mobile_screen_applied"] == w["mobile_screen"]
                && w["mobile_screen_applied"]["orientation"] == orientation
                && (height > width) == portrait)
                .then_some(())
        });
        let last = client.call("window.get", json!({})).map_err(|e| e.to_string())?;
        rows.check(
            "IOS-SCREEN",
            &format!("a live change to {orientation} rotates the open window"),
            seen.is_some(),
            json!({"window":last}),
        );
    }
    let after = lifecycle(client)?["surfaces"]["created_total"].as_u64();
    rows.check(
        "IOS-SCREEN",
        "a rotation keeps the surface",
        before.is_some() && before == after,
        json!({"created_total":[before,after]}),
    );
    Ok(())
}

fn quit(a: &Session, client: &mut Client, rows: &mut Rows, row: &str) {
    let answer = client.call("quit.request", json!({})).map_err(|e| e.to_string());
    let gone = poll(300, || match app_running(a) {
        Ok(false) => Some(()),
        _ => None,
    });
    rows.check(
        row,
        "quit.request ends the process",
        answer.as_ref().is_ok_and(|v| v["will_exit"] == true) && gone.is_some(),
        json!({ "answer": answer.unwrap_or_else(|e| json!(e)), "still_running": gone.is_none(), "process_query":app_running(a) }),
    );
}

fn audio_session(client: &mut Client) -> Result<Value, String> {
    client.call("audio.session", json!({})).map_err(|e| e.to_string())
}

/// IOS-14: the audio session reports its category, a simulated interruption suspends the output
/// and its end restarts it (`audio.simulate_interruption`, ADR-10925).
fn ios_14(client: &mut Client, rows: &mut Rows) -> Result<(), String> {
    let before = audio_session(client)?;
    rows.check(
        "IOS-14",
        "audio.session reports the configured category",
        before["available"] == true && before["category"] == "ambient" && before["interrupted"] == false,
        before.clone(),
    );
    let count0 = before["interruption_count"].as_u64().unwrap_or(0);
    client
        .call("audio.simulate_interruption", json!({ "phase": "began" }))
        .map_err(|e| e.to_string())?;
    let began = poll(100, || {
        let s = audio_session(client).ok()?;
        (s["interrupted"] == true).then_some(s)
    })
    .unwrap_or(Value::Null);
    rows.check(
        "IOS-14",
        "an interruption pauses the output",
        began["output_suspended"] == true && began["interruption_count"].as_u64() == Some(count0 + 1),
        began,
    );
    client
        .call(
            "audio.simulate_interruption",
            json!({ "phase": "ended", "should_resume": true }),
        )
        .map_err(|e| e.to_string())?;
    let ended = poll(100, || {
        let s = audio_session(client).ok()?;
        (s["interrupted"] == false && s["restarts"].as_u64()? > before["restarts"].as_u64()?).then_some(s)
    })
    .unwrap_or(Value::Null);
    rows.check(
        "IOS-14",
        "its end restarts the output",
        ended["output_suspended"] == false && ended["active"] == true,
        ended,
    );
    Ok(())
}

/// Arena's HUD node names (`samples/arena/src/hud.rs`).
const ARENA_STICK: &str = "move_stick";
const ARENA_CHAT: &str = "chat";
/// Text typed into the chat field through injected key events.
const ARENA_TYPED: &str = "hi";

/// The point a finger presses on the stick: right of its center by 35 % of its width, which is
/// inside the rect and far enough out that the deflection is clearly non-zero.
fn stick_touch_point(rect: &Value) -> Option<(f64, f64)> {
    let r = rect.as_array()?;
    let [x, y, w, h] = [r.first()?, r.get(1)?, r.get(2)?, r.get(3)?].map(|v| v.as_f64());
    let (x, y, w, h) = (x?, y?, w?, h?);
    (w > 1.0 && h > 1.0).then_some((x + w * 0.85, y + h * 0.5))
}

/// A press right of center must read as a rightward deflection with little vertical part.
fn stick_deflected_right(value: &Value) -> bool {
    let (Some(x), Some(y)) = (value[0].as_f64(), value[1].as_f64()) else {
        return false;
    };
    x > 0.2 && y.abs() < 0.2
}

fn ui_node(client: &mut Client, name: &str) -> Result<Value, String> {
    let answer = client
        .call("ui.query", json!({ "name": name }))
        .map_err(|e| e.to_string())?;
    Ok(answer["nodes"][0].clone())
}

fn touch(id: u64, phase: &str, (x, y): (f64, f64)) -> Value {
    json!({"type":"touch","id":id,"phase":phase,"x":x,"y":y})
}

/// IOS-13 on arena: a touch on the VirtualStick moves its value, typed keys land in the focused
/// chat field (which asks for the on-screen keyboard), and the window renders while it happens.
fn ios_13(a: &Session, client: &mut Client, rows: &mut Rows) -> Result<(), String> {
    let stick = ui_node(client, ARENA_STICK)?;
    let at = stick_touch_point(&stick["rect"]);
    rows.check(
        "IOS-13",
        "arena VirtualStick is laid out",
        stick["type"] == "VirtualStick" && stick["visible"] == true && at.is_some(),
        json!({ "node": stick }),
    );
    let at = at.ok_or("the stick has no usable rect")?;
    let rest = stick["value"].clone();
    client
        .call(
            "play.inject_input",
            json!({ "events": [touch(7, "started", at)] }),
        )
        .map_err(|e| e.to_string())?;
    // The widget latches the touch on one frame and samples it on the next; read while held.
    let held = poll(100, || {
        let node = ui_node(client, ARENA_STICK).ok()?;
        stick_deflected_right(&node["value"]).then_some(node)
    });
    client
        .call("play.inject_input", json!({ "events": [touch(7, "ended", at)] }))
        .map_err(|e| e.to_string())?;
    let released = poll(100, || {
        let node = ui_node(client, ARENA_STICK).ok()?;
        (node["value"] == json!([0.0, 0.0])).then_some(node)
    });
    rows.check(
        "IOS-13",
        "touch on the stick deflects it and lifting releases it",
        stick_deflected_right(&held.as_ref().map_or(Value::Null, |n| n["value"].clone()))
            && released.is_some(),
        json!({ "touch": at, "rest": rest, "held": held, "released": released }),
    );

    let focus = client
        .call("ui.focus", json!({ "name": ARENA_CHAT }))
        .map_err(|e| e.to_string());
    let focused = poll(100, || {
        let s = client.call("ui.text_state", json!({ "name": ARENA_CHAT })).ok()?;
        (s["focused"] == true).then_some(s)
    });
    let mut keys = Vec::new();
    for ch in ARENA_TYPED.chars() {
        let key = format!("Key{}", ch.to_ascii_uppercase());
        keys.push(json!({"type":"key","key":key,"text":ch.to_string(),"state":"pressed"}));
        keys.push(json!({"type":"key","key":key,"state":"released"}));
    }
    let typed = client
        .call("play.inject_input", json!({ "events": keys }))
        .map_err(|e| e.to_string());
    let text = poll(100, || {
        let s = client.call("ui.text_state", json!({ "name": ARENA_CHAT })).ok()?;
        (s["text"] == ARENA_TYPED).then_some(s)
    });
    rows.check(
        "IOS-13",
        "typed keys land in the focused chat field",
        focused.is_some() && text.as_ref().is_some_and(|s| s["focused"] == true),
        json!({ "focus": focus, "focused": focused, "typed": typed, "text_state": text }),
    );
    let keyboard = poll(100, || {
        let k = client.call("ui.keyboard", json!({})).ok()?;
        (k["wanted"] == true && k["window_ime"] == true).then_some(k)
    });
    rows.check(
        "IOS-13",
        "the focused field asks for the on-screen keyboard",
        keyboard.is_some(),
        json!({ "keyboard": keyboard }),
    );

    let shot = client
        .call("seeing.screenshot", json!({ "target": "window" }))
        .map_err(|e| e.to_string())?;
    let png = shot["png_base64"]
        .as_str()
        .and_then(base64_decode)
        .unwrap_or_default();
    let path = a.out.join("arena-ios13-screenshot.png");
    std::fs::write(&path, &png).map_err(|e| format!("{}: {e}", path.display()))?;
    let size = png_center(&png).map(|(w, h, _)| (w, h));
    rows.check(
        "IOS-13",
        "arena window screenshot is non-flat",
        size.is_some_and(|(w, h)| w > 0 && h > 0) && png_nonflat(&png),
        json!({ "size": size, "path": path }),
    );
    Ok(())
}

/// Rows driven against the arena bundle: the render profile and the IOS-13 input fixture.
fn arena_rows(a: &Session) -> Result<Rows, String> {
    std::fs::create_dir_all(&a.out).map_err(|e| format!("{}: {e}", a.out.display()))?;
    let dir = agent_dir(a)?;
    println!("arena agent dir: {}", dir.display());
    let mut client = poll(600, || connect(&dir).ok()).ok_or("no arena agent endpoint answered")?;
    let mut rows = Rows {
        failed: 0,
        results: Vec::new(),
    };
    let hello = client.call("agent.hello", json!({})).map_err(|e| e.to_string());
    rows.check(
        "IOS-13",
        "arena agent.hello",
        hello
            .as_ref()
            .is_ok_and(|h| h["protocol"] == regia_agent::protocol::PROTOCOL_VERSION),
        json!({ "answer": hello }),
    );
    let profile = client
        .call("render.set_profile", json!({"preset":"MobileLow"}))
        .map_err(|e| e.to_string());
    rows.check(
        "SIM-PROFILE",
        "Simulator uses MobileLow",
        profile
            .as_ref()
            .is_ok_and(|value| value["after"]["preset"] == "MobileLow"),
        json!({"answer":profile}),
    );
    // The HUD is laid out once the first frames have run.
    let condition = json!({"resource":"Time","path":"frame","op":"gte","value":60});
    let waited = client
        .call(
            "play.wait_until",
            json!({"condition":condition,"timeout_ms":60000}),
        )
        .map_err(|e| e.to_string());
    rows.check(
        "IOS-13",
        "arena runs 60 frames",
        waited.as_ref().is_ok_and(|w| w["satisfied"] == true),
        json!({ "answer": waited }),
    );
    if let Err(error) = ios_13(a, &mut client, &mut rows) {
        rows.check("IOS-13", "input check error", false, json!({"error":error}));
    }
    quit(a, &mut client, &mut rows, "IOS-13");
    Ok(rows)
}

fn run_rows(a: &Session) -> Result<Rows, String> {
    std::fs::create_dir_all(&a.out).map_err(|e| format!("{}: {e}", a.out.display()))?;
    let dir = agent_dir(a)?;
    println!("agent dir: {}", dir.display());
    let mut client = poll(300, || connect(&dir).ok()).ok_or("no agent endpoint answered")?;
    let mut rows = Rows {
        failed: 0,
        results: Vec::new(),
    };
    if let Err(error) = ios_11(a, &mut client, &mut rows) {
        rows.check("IOS-11", "functional check error", false, json!({"error":error}));
    }
    if let Err(error) = ios_12(a, &dir, &mut client, &mut rows) {
        rows.check("IOS-12", "lifecycle check error", false, json!({"error":error}));
    }
    if let Err(error) = live_screen(&mut client, &mut rows) {
        rows.check("IOS-SCREEN", "live screen error", false, json!({"error":error}));
    }
    let mounts = client.call("vfs.mounts", json!({})).map_err(|e| e.to_string());
    rows.check("IOS-11", "VFS mounted", mounts.is_ok(), json!({"mounts":mounts}));
    let appearance = simctl(&["ui", &a.udid, "appearance"]);
    match appearance {
        Ok(previous) if previous == "light" || previous == "dark" => {
            let changed = simctl(&["ui", &a.udid, "appearance", "dark"])
                .and_then(|_| simctl(&["ui", &a.udid, "appearance"]));
            let restored = simctl(&["ui", &a.udid, "appearance", &previous]);
            rows.check(
                "IOS-11",
                "appearance switch and restore",
                changed.as_deref() == Ok("dark") && restored.is_ok(),
                json!({"changed":changed,"restored":restored}),
            );
        }
        other => rows.check("IOS-11", "appearance query", false, json!({"answer":other})),
    }
    if let Err(error) = ios_14(&mut client, &mut rows) {
        rows.check("IOS-14", "audio check error", false, json!({"error":error}));
    }
    let injected = client
        .call(
            "play.inject_input",
            json!({"events":[
                {"type":"touch","id":0,"phase":"started","x":100,"y":100},
                {"type":"touch","id":0,"phase":"moved","x":110,"y":110},
                {"type":"touch","id":0,"phase":"ended","x":110,"y":110},
                {"type":"key","key":"KeyA","text":"a","state":"pressed"},
                {"type":"key","key":"KeyA","state":"released"}
            ]}),
        )
        .map_err(|e| e.to_string());
    rows.check(
        "IOS-13",
        "raw touch and keyboard event injection accepted",
        injected.as_ref().is_ok_and(|value| value["injected"] == 5),
        json!({"answer":injected}),
    );
    quit(a, &mut client, &mut rows, "IOS-11");
    Ok(rows)
}

/// `plist` with the array of `key` replaced; `None` when the key or its array is missing.
fn with_array(plist: &str, key: &str, array: &str) -> Option<String> {
    let key = plist.find(&format!("<key>{key}</key>"))?;
    let start = key + plist[key..].find("<array>")?;
    let end = start + plist[start..].find("</array>")? + "</array>".len();
    Some(format!("{}{array}{}", &plist[..start], &plist[end..]))
}

/// The hello_window plist template with the fixture's bundle id, executable and display names,
/// advertising both iPhone and iPad and every orientation, so that a live change can rotate it.
fn test_plist(template: &str, bundle: &str, exe: &str, display: &str) -> anyhow::Result<String> {
    let template = template
        .replace(
            "<string>dev.regia.hello</string>",
            &format!("<string>{bundle}</string>"),
        )
        .replace(
            "<string>hello_window</string>",
            &format!("<string>{exe}</string>"),
        )
        .replace(
            "<string>Hello Window</string>",
            &format!("<string>{display}</string>"),
        );
    let plist = with_array(
        &template,
        "UIDeviceFamily",
        "<array><integer>1</integer><integer>2</integer></array>",
    )
    .context("ios_bundle_template_invalid: UIDeviceFamily array missing")?;
    let turned = with_array(
        &plist,
        "UISupportedInterfaceOrientations",
        "<array><string>UIInterfaceOrientationPortrait</string>\
         <string>UIInterfaceOrientationPortraitUpsideDown</string>\
         <string>UIInterfaceOrientationLandscapeLeft</string>\
         <string>UIInterfaceOrientationLandscapeRight</string></array>",
    );
    Ok(turned.unwrap_or(plist))
}

/// The result line of the `ios_text_rows` example, once it is in the log.
fn text_rows_line(log: &str) -> Option<Value> {
    let line = log
        .lines()
        .find_map(|line| line.strip_prefix("ios text rows: "))?;
    serde_json::from_str(line).ok()
}

/// Composed text through UIKit's `UITextInput` into a text field: the `ios_text_rows` example
/// checks itself and prints one result line.
fn text_rows(a: &Session) -> Result<Rows, String> {
    let log = a.out.join("app-stderr.log");
    let answer = poll(600, || text_rows_line(&std::fs::read_to_string(&log).ok()?))
        .ok_or("no result line in app-stderr.log")?;
    let mut rows = Rows {
        failed: 0,
        results: Vec::new(),
    };
    rows.check(
        "IOS-TEXT",
        "composed text reaches a focused field",
        text_rows_passed(&answer),
        json!({"answer":answer}),
    );
    Ok(rows)
}

/// Whether the example's result line reports checks and none of them failed.
fn text_rows_passed(answer: &Value) -> bool {
    answer["failed"] == 0 && answer["passed"].as_u64().is_some_and(|passed| passed > 0)
}

/// The `sdk` of `vtool -show-build` output.
fn linked_sdk(show_build: &str) -> Option<String> {
    show_build
        .lines()
        .find_map(|line| line.trim().strip_prefix("sdk "))
        .map(|sdk| sdk.trim().to_owned())
}

fn checked(command: &mut Command) -> anyhow::Result<String> {
    let output = command.output().with_context(|| format!("run {command:?}"))?;
    if !output.status.success() {
        bail!(
            "ios_tool_failed: {command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}

/// Build, bundle, ad-hoc sign, install, drive and uninstall the hello_window, arena and text
/// Simulator fixtures in turn. A failed row, session or cleanup is red; nothing becomes a skipped pass.
pub fn run(args: &Args, root: &Path) -> anyhow::Result<()> {
    super::ios_check::require_macos()?;
    super::ios_test_runner::validate_udid(&args.udid)?;
    let relative = match &args.out {
        Some(out) => out.clone(),
        None => {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .context("ios_artifact_clock: system clock predates Unix epoch")?
                .as_nanos();
            PathBuf::from("target/ios-sim-pass").join(format!("{timestamp}-{}", std::process::id()))
        }
    };
    let out = root.join(relative);
    std::fs::create_dir_all(&out)?;
    let out = out.canonicalize()?;
    super::ios_test_runner::write_json(
        &out.join("summary.json"),
        &json!({"device":args.udid,"complete":false,"phase":"setup"}),
    )?;
    let metadata = checked(Command::new("cargo").current_dir(root).args([
        "metadata",
        "--no-deps",
        "--format-version",
        "1",
    ]))?;
    let metadata: Value = serde_json::from_str(&metadata)?;
    let target = PathBuf::from(
        metadata["target_directory"]
            .as_str()
            .context("Cargo target_directory missing")?,
    );
    if !args.no_build {
        let built = super::ios_test_runner::execute(
            Command::new("cargo")
                .current_dir(root)
                .env("IPHONEOS_DEPLOYMENT_TARGET", "16.0")
                .args([
                    "build",
                    "--target",
                    "aarch64-apple-ios-sim",
                    "-p",
                    "hello_window",
                    "-p",
                    "arena",
                    "-p",
                    "regia_ui",
                    "--bin",
                    "hello_window",
                    "--bin",
                    "arena",
                    "--example",
                    "ios_text_rows",
                ]),
            &out.join("build.log"),
            7200,
        )?;
        if !built.success {
            super::ios_test_runner::write_json(
                &out.join("summary.json"),
                &json!({"device":args.udid,"complete":true,"phase":"build","passed":false,"outcome":built}),
            )?;
            bail!("ios_build_failed: see build.log");
        }
    }
    let template = std::fs::read_to_string(root.join("samples/hello_window/ios/Info.plist"))?;
    let mut sessions = Vec::new();
    for fixture in &FIXTURES {
        let out = match fixture.subdir {
            Some(dir) => out.join(dir),
            None => out.clone(),
        };
        std::fs::create_dir_all(&out)?;
        let (app, linked_sdk) = bundle(&target, &out, &template, fixture)?;
        sessions.push((
            fixture,
            app,
            linked_sdk,
            Session {
                udid: args.udid.clone(),
                bundle: fixture.bundle.into(),
                app: fixture.exe.into(),
                out,
                drill: 50,
                real: 5,
            },
        ));
    }
    let mut failed = 0;
    let mut results = Vec::new();
    let mut apps = Vec::new();
    let mut error = None;
    for (fixture, app, linked_sdk, session) in &sessions {
        let (result, cleanup) = drive(session, app, fixture.rows);
        match result {
            Ok(rows) => {
                failed += rows.failed;
                results.extend(rows.results);
            }
            Err(e) => {
                failed += 1;
                error.get_or_insert_with(|| format!("{}: {e}", fixture.exe));
                results.push(json!({"row":"setup","check":format!("{} agent session", fixture.exe),"pass":false,"detail":{"error":e}}));
            }
        }
        if cleanup.is_err() {
            failed += 1;
        }
        apps.push(json!({"app":fixture.exe,"bundle":fixture.bundle,"out":session.out,"linked_sdk":linked_sdk,"cleanup":cleanup}));
    }
    let summary = json!({"device":args.udid,"complete":true,"failed":failed,"results":results,"apps":apps,"error":error});
    super::ios_test_runner::write_json(&out.join("summary.json"), &summary)?;
    if failed > 0 {
        bail!("ios_sim_pass_failed: see summary.json");
    }
    Ok(())
}

/// One test-only Simulator bundle and the rows driven against it.
struct Fixture {
    /// Executable name in the bundle; also the agent directory name.
    exe: &'static str,
    /// Executable path under the target's `debug` directory.
    built: &'static str,
    /// Test bundle identifier.
    bundle: &'static str,
    /// Home-screen name.
    display: &'static str,
    /// Output subdirectory, or the run's own directory.
    subdir: Option<&'static str>,
    /// Row driver.
    rows: fn(&Session) -> Result<Rows, String>,
}

/// hello_window carries the bring-up, lifecycle and audio rows; arena carries the renderer
/// profile and the input fixture; ios_text_rows checks composed text by itself.
const FIXTURES: [Fixture; 3] = [
    Fixture {
        exe: "hello_window",
        built: "hello_window",
        bundle: "dev.regia.sim-harness",
        display: "Hello Window",
        subdir: None,
        rows: run_rows,
    },
    Fixture {
        exe: "arena",
        built: "arena",
        bundle: "dev.regia.sim-harness-arena",
        display: "Arena",
        subdir: Some("arena"),
        rows: arena_rows,
    },
    Fixture {
        exe: "ios_text_rows",
        built: "examples/ios_text_rows",
        bundle: "dev.regia.sim-harness-text",
        display: "Text Rows",
        subdir: Some("text"),
        rows: text_rows,
    },
];

/// Copies, describes and ad-hoc signs one fixture's Simulator bundle under `out`; returns the app
/// and the SDK its executable links. UIKit takes that SDK as the app's contract, so the pass
/// records it and never rewrites it.
fn bundle(target: &Path, out: &Path, template: &str, fixture: &Fixture) -> anyhow::Result<(PathBuf, String)> {
    let app = out.join(format!("{}.app", fixture.exe));
    // Refuse reuse of an old artifact directory instead of recursively deleting user data.
    std::fs::create_dir(&app).context("use a fresh --out directory (bundle already exists)")?;
    let executable = app.join(fixture.exe);
    let built = target.join("aarch64-apple-ios-sim/debug").join(fixture.built);
    std::fs::copy(&built, &executable).with_context(|| format!("copy {}", built.display()))?;
    let linked_sdk = linked_sdk(&checked(
        Command::new("xcrun")
            .args(["vtool", "-show-build"])
            .arg(&executable),
    )?)
    .context("ios_linked_sdk_unknown: vtool showed no sdk")?;
    let plist = test_plist(template, fixture.bundle, fixture.exe, fixture.display)?;
    std::fs::write(app.join("Info.plist"), plist)?;
    std::fs::write(app.join("PkgInfo"), "APPL????")?;
    checked(Command::new("plutil").arg("-lint").arg(app.join("Info.plist")))?;
    checked(
        Command::new("codesign")
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(&app),
    )?;
    checked(
        Command::new("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&app),
    )?;
    Ok((app, linked_sdk))
}

/// Installs and launches one bundle, drives its rows, then terminates and uninstalls it.
fn drive(
    session: &Session,
    app: &Path,
    rows: fn(&Session) -> Result<Rows, String>,
) -> (Result<Rows, String>, Result<String, String>) {
    let install = simctl(&["install", &session.udid, &app.to_string_lossy()]);
    let result = install.and_then(|_| {
        simctl(&[
            "launch",
            "--terminate-running-process",
            &format!("--stdout={}", session.out.join("app-stdout.log").display()),
            &format!("--stderr={}", session.out.join("app-stderr.log").display()),
            &session.udid,
            &session.bundle,
        ])?;
        rows(session)
    });
    // Cleanup is attempted on every post-install path, including an agent failure.
    let _ = simctl(&["terminate", &session.udid, &session.bundle]);
    let cleanup = simctl(&["uninstall", &session.udid, &session.bundle]);
    (result, cleanup)
}

#[cfg(test)]
mod tests {
    #[test]
    fn linked_sdk_reads_vtool_output() {
        let text = "a.app/a:\nLoad command 10\n      cmd LC_BUILD_VERSION\n  cmdsize 32\n platform IOSSIMULATOR\n    minos 16.0\n      sdk 27.2\n   ntools 1\n";
        assert_eq!(super::linked_sdk(text).as_deref(), Some("27.2"));
        assert_eq!(super::linked_sdk("a: not a Mach-O"), None);
    }
    #[test]
    fn suspend_observation_counts_only_complete_lifecycle_records() {
        let text = "regia lifecycle: Resumed\ninfo: regia lifecycle: Suspended\nother line\ninfo: regia lifecycle: Suspended\n";
        assert_eq!(super::suspend_lines(text), 2);
        assert_eq!(super::suspend_lines("suspended\nSuspended\n"), 0);
    }
    #[test]
    fn simulator_bundle_advertises_both_phone_and_tablet_without_duplicate_families() {
        let template = "<key>CFBundleIdentifier</key><string>dev.regia.hello</string><key>UIDeviceFamily</key><array><integer>1</integer></array>";
        let plist = super::test_plist(template, "dev.regia.test", "hello_window", "Hello Window")
            .expect("valid phone template");
        assert!(plist.contains("<string>dev.regia.test</string>"));
        assert!(plist.contains("<array><integer>1</integer><integer>2</integer></array>"));
        assert_eq!(
            super::test_plist(&plist, "dev.regia.test", "hello_window", "Hello Window")
                .expect("valid existing family array"),
            plist
        );
        assert!(super::test_plist("<plist/>", "dev.regia.test", "hello_window", "Hello Window").is_err());
    }
    #[test]
    fn simulator_bundle_names_the_fixture_executable() {
        let template = "<key>CFBundleIdentifier</key><string>dev.regia.hello</string>\
            <key>CFBundleName</key><string>hello_window</string>\
            <key>CFBundleDisplayName</key><string>Hello Window</string>\
            <key>CFBundleExecutable</key><string>hello_window</string>\
            <key>UIDeviceFamily</key><array><integer>1</integer></array>";
        let plist = super::test_plist(template, "dev.regia.arena", "arena", "Arena").expect("valid template");
        assert!(plist.contains("<key>CFBundleExecutable</key><string>arena</string>"));
        assert!(plist.contains("<key>CFBundleName</key><string>arena</string>"));
        assert!(plist.contains("<key>CFBundleDisplayName</key><string>Arena</string>"));
        assert!(plist.contains("<string>dev.regia.arena</string>"));
        assert!(!plist.contains("hello"), "{plist}");
    }
    #[test]
    fn every_fixture_has_its_own_bundle_id_and_output() {
        let fixtures = &super::FIXTURES;
        assert_eq!(fixtures[0].exe, "hello_window");
        assert_eq!(fixtures[1].exe, "arena");
        assert_eq!(fixtures[2].exe, "ios_text_rows");
        for (i, a) in fixtures.iter().enumerate() {
            for b in &fixtures[i + 1..] {
                assert_ne!(a.bundle, b.bundle);
                assert_ne!(a.subdir, b.subdir);
            }
        }
    }
    #[test]
    fn stick_press_lands_inside_and_right_of_center() {
        use serde_json::json;
        let (x, y) = super::stick_touch_point(&json!([100.0, 200.0, 384.0, 384.0])).expect("rect");
        assert!(x > 100.0 + 192.0 && x < 100.0 + 384.0, "{x}");
        assert!((y - 392.0).abs() < 1e-9, "{y}");
        assert!(super::stick_touch_point(&json!([0.0, 0.0, 0.0, 0.0])).is_none());
        assert!(super::stick_touch_point(&json!(null)).is_none());
        assert!(super::stick_touch_point(&json!([1.0, 2.0])).is_none());
    }
    #[test]
    fn stick_deflection_needs_a_rightward_value() {
        use serde_json::json;
        assert!(super::stick_deflected_right(&json!([0.8, 0.0])));
        assert!(super::stick_deflected_right(&json!([0.5, -0.1])));
        assert!(!super::stick_deflected_right(&json!([0.0, 0.0])));
        assert!(!super::stick_deflected_right(&json!([-0.8, 0.0])));
        assert!(!super::stick_deflected_right(&json!([0.8, 0.6])));
        assert!(!super::stick_deflected_right(&json!(null)));
    }
    #[test]
    fn simulator_bundle_can_turn_to_every_orientation() {
        let template = include_str!("../../samples/hello_window/ios/Info.plist");
        let plist = super::test_plist(template, "dev.regia.test", "hello_window", "Hello Window")
            .expect("the sample's plist");
        for side in [
            "Portrait",
            "PortraitUpsideDown",
            "LandscapeLeft",
            "LandscapeRight",
        ] {
            let entry = format!("<string>UIInterfaceOrientation{side}</string>");
            assert_eq!(plist.matches(&entry).count(), 1, "{side}");
        }
    }
    #[test]
    fn text_rows_need_a_result_line_with_passes_and_no_failure() {
        let read = |log: &str| super::text_rows_line(log).is_some_and(|v| super::text_rows_passed(&v));
        assert!(read(
            "start\nios text rows: {\"passed\":10,\"failed\":0,\"rows\":[]}\n"
        ));
        assert!(!read("ios text rows: {\"passed\":9,\"failed\":1,\"rows\":[]}"));
        assert!(!read("ios text rows: {\"passed\":0,\"failed\":0,\"rows\":[]}"));
        assert!(!read("ios text rows: {\"passed\":10"));
        assert!(!read("no line"));
    }
    #[test]
    fn footprint_budget_requires_real_samples_and_strictly_under_five_percent() {
        assert!(super::footprint_stable(Some(100), Some(104)));
        assert!(super::footprint_stable(Some(u64::MAX), Some(u64::MAX)));
        assert!(!super::footprint_stable(Some(100), Some(105)));
        assert!(!super::footprint_stable(None, Some(1)));
        assert!(!super::footprint_stable(Some(0), Some(0)));
    }
    #[test]
    fn nonflat_check_measures_pixels_and_center_decode_round_trips() {
        use image::ImageEncoder;
        for (pixels, expected) in [
            ([10, 20, 30, 10, 20, 30], false),
            ([10, 20, 30, 40, 50, 60], true),
        ] {
            let mut bytes = Vec::new();
            image::codecs::png::PngEncoder::new(&mut bytes)
                .write_image(&pixels, 2, 1, image::ExtendedColorType::Rgb8)
                .expect("encode RGB fixture");
            assert_eq!(super::png_nonflat(&bytes), expected);
            assert_eq!(
                super::png_center(&bytes),
                Some((2, 1, [pixels[3], pixels[4], pixels[5], 255]))
            );
        }
    }
    #[test]
    fn screenshot_decode_rejects_missing_and_truncated_png() {
        assert!(super::png_center(&[]).is_none());
        assert!(super::png_center(b"\x89PNG\r\n\x1a\n").is_none());
        assert_eq!(super::base64_decode("YWJj"), Some(b"abc".to_vec()));
        assert_eq!(super::base64_decode("YQ=="), Some(b"a".to_vec()));
        assert_eq!(super::base64_decode("YWI="), Some(b"ab".to_vec()));
        for invalid in ["A", "YWJ", "YQ=", "=YQ=", "YQ==YWJj", "YR==", "YWJ=", "YWJ?"] {
            assert!(super::base64_decode(invalid).is_none(), "{invalid}");
        }
    }
}
