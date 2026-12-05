// SPDX-License-Identifier: MPL-2.0
//! `ios-sim-pass`: a test-only Simulator bundle and agent-driven evidence (ADR-10921).
//! The hello_window bring-up checks originate in Regia's `ios_sim_rows` (ADR-10753).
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
    /// Test-only legacy UIKit SDK stamp (ADR-10753); never applied to a device binary.
    #[arg(long, default_value = "26.0")]
    pub legacy_sdk_stamp: String,
}

struct Session {
    udid: String,
    bundle: String,
    app: String,
    out: PathBuf,
    drill: u64,
    real: u64,
}

fn simctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("xcrun")
        .env("SIMCTL_CHILD_RUST_LOG", regia_core::log::DEFAULT_FILTER)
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
    let (endpoint, token) =
        regia_agent::endpoint::read(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut client = Client::connect(&endpoint.url, &token).map_err(|e| e.to_string())?;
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

fn quit(a: &Session, client: &mut Client, rows: &mut Rows) {
    let answer = client.call("quit.request", json!({})).map_err(|e| e.to_string());
    let gone = poll(300, || match app_running(a) {
        Ok(false) => Some(()),
        _ => None,
    });
    rows.check(
        "IOS-11",
        "quit.request ends the process",
        answer.as_ref().is_ok_and(|v| v["will_exit"] == true) && gone.is_some(),
        json!({ "answer": answer.unwrap_or_else(|e| json!(e)), "still_running": gone.is_none(), "process_query":app_running(a) }),
    );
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
    let audio = client.call("audio.session", json!({})).map_err(|e| e.to_string());
    rows.check(
        "IOS-14",
        "audio session and interruption hook available",
        false,
        json!({"session":audio,"reason":"interruption hook and output restart are not yet supplied by L2"}),
    );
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
    rows.check("IOS-13", "input_lab interactive touch and text fixture",
        false, json!({"reason":"input_lab is a console demonstration; L2 must supply an app-hosted VirtualStick and focused text field"}));
    quit(a, &mut client, &mut rows);
    Ok(rows)
}

fn test_plist(template: &str, bundle: &str) -> anyhow::Result<String> {
    let template = template.replace("dev.regia.hello", bundle);
    let key = template
        .find("<key>UIDeviceFamily</key>")
        .context("ios_bundle_template_invalid: UIDeviceFamily missing")?;
    let start = key
        + template[key..]
            .find("<array>")
            .context("ios_bundle_template_invalid: family array missing")?;
    let end = start
        + template[start..]
            .find("</array>")
            .context("ios_bundle_template_invalid: family array unterminated")?
        + "</array>".len();
    let mut plist = template;
    plist.replace_range(
        start..end,
        "<array><integer>1</integer><integer>2</integer></array>",
    );
    Ok(plist)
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

/// Build, bundle, ad-hoc sign, install, drive and uninstall the hello_window Simulator fixture.
/// Missing L2 input/audio surfaces are explicit red rows; they never become skipped passes.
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
                .args(["build", "--target", "aarch64-apple-ios-sim", "-p", "hello_window"]),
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
    let app = out.join("hello_window.app");
    // Refuse reuse of an old artifact directory instead of recursively deleting user data.
    std::fs::create_dir(&app).context("use a fresh --out directory (bundle already exists)")?;
    let executable = app.join("hello_window");
    std::fs::copy(
        target.join("aarch64-apple-ios-sim/debug/hello_window"),
        &executable,
    )?;
    let stamped = app.join("hello_window.stamped");
    checked(
        Command::new("xcrun")
            .args([
                "vtool",
                "-set-build-version",
                "iossim",
                "16.0",
                &args.legacy_sdk_stamp,
                "-replace",
                "-output",
            ])
            .arg(&stamped)
            .arg(&executable),
    )?;
    std::fs::rename(stamped, &executable)?;
    let bundle = "dev.regia.sim-harness";
    let plist = test_plist(
        &std::fs::read_to_string(root.join("samples/hello_window/ios/Info.plist"))?,
        bundle,
    )?;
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
    let session = Session {
        udid: args.udid.clone(),
        bundle: bundle.into(),
        app: "hello_window".into(),
        out: out.clone(),
        drill: 50,
        real: 5,
    };
    let install = simctl(&["install", &args.udid, &app.to_string_lossy()]);
    let result = install.and_then(|_| {
        simctl(&[
            "launch",
            "--terminate-running-process",
            &format!("--stdout={}", out.join("app-stdout.log").display()),
            &format!("--stderr={}", out.join("app-stderr.log").display()),
            &args.udid,
            bundle,
        ])?;
        run_rows(&session)
    });
    // Cleanup is attempted on every post-install path, including an agent failure.
    let _ = simctl(&["terminate", &args.udid, bundle]);
    let cleanup = simctl(&["uninstall", &args.udid, bundle]);
    let summary = match &result {
        Ok(rows) => {
            json!({"device":args.udid,"complete":true,"failed":rows.failed,"results":rows.results,"cleanup":cleanup,"legacy_sdk_stamp":args.legacy_sdk_stamp})
        }
        Err(error) => {
            json!({"device":args.udid,"complete":true,"error":error,"cleanup":cleanup,"legacy_sdk_stamp":args.legacy_sdk_stamp})
        }
    };
    super::ios_test_runner::write_json(&out.join("summary.json"), &summary)?;
    let rows = result.map_err(anyhow::Error::msg)?;
    if rows.failed > 0 || cleanup.is_err() {
        bail!("ios_sim_pass_failed: see summary.json");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn suspend_observation_counts_only_complete_lifecycle_records() {
        let text = "regia lifecycle: Resumed\ninfo: regia lifecycle: Suspended\nother line\ninfo: regia lifecycle: Suspended\n";
        assert_eq!(super::suspend_lines(text), 2);
        assert_eq!(super::suspend_lines("suspended\nSuspended\n"), 0);
    }
    #[test]
    fn simulator_bundle_advertises_both_phone_and_tablet_without_duplicate_families() {
        let template = "<key>CFBundleIdentifier</key><string>dev.regia.hello</string><key>UIDeviceFamily</key><array><integer>1</integer></array>";
        let plist = super::test_plist(template, "dev.regia.test").expect("valid phone template");
        assert!(plist.contains("<string>dev.regia.test</string>"));
        assert!(plist.contains("<array><integer>1</integer><integer>2</integer></array>"));
        assert_eq!(
            super::test_plist(&plist, "dev.regia.test").expect("valid existing family array"),
            plist
        );
        assert!(super::test_plist("<plist/>", "dev.regia.test").is_err());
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
