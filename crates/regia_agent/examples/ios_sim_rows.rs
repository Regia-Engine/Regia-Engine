// SPDX-License-Identifier: MPL-2.0
//! iOS Simulator rows (spec 140 § 12 IOS-11, IOS-12 and IOS-14, ADR-10753, ADR-10925): drives an app that is already
//! installed and running in a booted Simulator through the agent protocol, from the Mac.
//!
//! ```sh
//! cargo run -p regia_agent --example ios_sim_rows -- \
//!     --udid <udid> --bundle dev.regia.hello --app hello_window --out <dir> [--drill 50] [--real 5]
//! ```
//!
//! The Simulator shares the Mac's file system and loopback. The app's endpoint is therefore read
//! from its data container (`xcrun simctl get_app_container <udid> <bundle> data`, then
//! `Library/Application Support/RegiaEngine/<app>/agent`), and the client connects to
//! `ws://127.0.0.1:<port>` as on a desktop.
//!
//! Rows:
//! - **IOS-11:** `agent.hello`; at least 120 frames; with game time paused, an engine screenshot
//!   (`seeing.screenshot`) and a compositor screenshot (`xcrun simctl io <udid> screenshot`) agree
//!   on the center color within [`COLOR_TOLERANCE`] and neither is black; `quit.request` ends the
//!   process (checked last).
//! - **IOS-12:** `lifecycle.drill` × `--drill` with the surface audit clean and the resume count
//!   grown by the same number, then `--real` real background / foreground cycles (launch Settings,
//!   relaunch the bundle id) with the resume count growing by one per cycle and the audit clean;
//!   then `audit.submits_while_suspended` is 0 (ADR-10925).
//! - **IOS-14:** `audio.session` reports the configured category (`ambient`); a simulated
//!   interruption (`audio.simulate_interruption`) pauses the output, and its end restarts it.
//!
//! This is the seed of `cargo xtask ios-sim-pass` (spec 140 § 9 rung 3); the waits are bounded poll
//! counts, not wall-clock assertions.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use regia_agent::client::Client;
use serde_json::{Value, json};

/// Largest per-channel difference (0..=255) allowed between the engine and compositor colors.
const COLOR_TOLERANCE: i32 = 12;
/// Poll interval for every bounded wait below.
const POLL: Duration = Duration::from_millis(100);

struct Args {
    udid: String,
    bundle: String,
    app: String,
    out: PathBuf,
    drill: u64,
    real: u64,
}

fn parse_args() -> Result<Args, String> {
    let args: Vec<String> = std::env::args().collect();
    let get = |name: &str| -> Option<String> {
        let i = args.iter().position(|a| a == name)?;
        args.get(i + 1).cloned()
    };
    let num = |name: &str, default: u64| -> Result<u64, String> {
        get(name).map_or(Ok(default), |v| {
            v.parse().map_err(|_| format!("{name} needs a number"))
        })
    };
    Ok(Args {
        udid: get("--udid").ok_or("--udid is required")?,
        bundle: get("--bundle").unwrap_or_else(|| "dev.regia.hello".into()),
        app: get("--app").unwrap_or_else(|| "hello_window".into()),
        out: PathBuf::from(get("--out").unwrap_or_else(|| ".".into())),
        drill: num("--drill", 50)?,
        real: num("--real", 5)?,
    })
}

fn simctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("xcrun")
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

/// Whether the bundle has a running UIKit application job in the Simulator. An observation that
/// failed is an error, never "not running".
fn app_running(a: &Args) -> Result<bool, String> {
    simctl(&["spawn", &a.udid, "launchctl", "list"]).map(|list| {
        list.lines()
            .any(|l| l.contains(&format!("UIKitApplication:{}[", a.bundle)))
    })
}

fn agent_dir(a: &Args) -> Result<PathBuf, String> {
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
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        let take = chunk.len().saturating_sub(1);
        out.extend_from_slice(&n.to_be_bytes()[1..=take]);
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
    for _ in 0..polls {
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

fn ios_11(a: &Args, client: &mut Client, rows: &mut Rows) -> Result<(), String> {
    let hello = client.call("agent.hello", json!({})).map_err(|e| e.to_string())?;
    rows.check(
        "IOS-11",
        "agent.hello",
        hello["protocol"] == regia_agent::protocol::PROTOCOL_VERSION,
        json!({ "protocol": hello["protocol"], "app": hello["app"], "frame": hello["frame"] }),
    );
    let frame = poll(600, || {
        let f = client.call("agent.hello", json!({})).ok()?["frame"].as_u64()?;
        (f >= 120).then_some(f)
    });
    rows.check("IOS-11", "120 frames", frame.is_some(), json!({ "frame": frame }));

    // Paused game time freezes the time-driven clear color, so both captures see the same frame.
    client.call("play.pause", json!({})).map_err(|e| e.to_string())?;
    std::thread::sleep(POLL * 3);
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
    Ok(())
}

fn ios_12(a: &Args, dir: &Path, client: &mut Client, rows: &mut Rows) -> Result<(), String> {
    let before = lifecycle(client)?;
    let resumes0 = before["audit"]["resumes"].as_u64().unwrap_or(0);
    let queued = client
        .call("lifecycle.drill", json!({ "cycles": a.drill }))
        .map_err(|e| e.to_string())?;
    let done = poll(1200, || {
        let l = lifecycle(client).ok()?;
        (l["drill"]["pending"].as_u64() == Some(0)).then_some(l)
    });
    let after = done.unwrap_or(Value::Null);
    let resumes1 = after["audit"]["resumes"].as_u64().unwrap_or(0);
    // The audit allows more live surfaces than windows when its totals balance, so the row also
    // holds the sample to one live surface per window and one surface created and dropped per
    // cycle.
    let count = |v: &Value, k: &str| v["surfaces"][k].as_u64();
    let one_per_window = after["surfaces"]["live"].as_u64().is_some()
        && after["surfaces"]["live"].as_u64() == after["audit"]["windows"].as_u64();
    let per_cycle = |k: &str| {
        count(&after, k)
            .zip(count(&before, k))
            .is_some_and(|(n, n0)| n.checked_sub(n0) == Some(a.drill))
    };
    rows.check(
        "IOS-12",
        "lifecycle.drill",
        queued["queued"].as_u64() == Some(a.drill)
            && after["audit"]["clean"] == true
            && resumes1 == resumes0 + a.drill
            && one_per_window
            && per_cycle("created_total")
            && per_cycle("dropped_total"),
        json!({ "queued": queued, "resumes": [resumes0, resumes1], "audit": after["audit"], "surfaces": after["surfaces"] }),
    );

    let mut resumes = resumes1;
    let mut real = Vec::new();
    for cycle in 0..a.real {
        simctl(&["launch", &a.udid, "com.apple.Preferences"])?;
        // Leave the app in the background long enough for UIKit to suspend it.
        std::thread::sleep(Duration::from_secs(3));
        simctl(&["launch", &a.udid, &a.bundle])?;
        let seen = poll(300, || {
            let mut c = connect(dir).ok()?;
            let l = lifecycle(&mut c).ok()?;
            (l["state"] == "running" && l["audit"]["resumes"].as_u64()? > resumes).then_some(l)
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
            now == resumes + 1 && l["audit"]["clean"] == true,
            json!({ "resumes": [resumes, now], "audit": l["audit"] }),
        );
        resumes = now;
    }
    *client = connect(dir)?;
    // Spec 140 § 4 rule 1 (ADR-10925): no GPU submit while suspended, over the drill and the real cycles.
    let end = lifecycle(client)?;
    rows.check(
        "IOS-12",
        "submits_while_suspended == 0",
        end["audit"]["submits_while_suspended"].as_u64() == Some(0),
        json!({ "submits_while_suspended": end["audit"]["submits_while_suspended"], "platform_caps": end["platform_caps"] }),
    );
    let memory = client.call("seeing.memory_report", json!({})).ok();
    rows.results
        .push(json!({ "row": "IOS-12", "real_cycles": real, "memory_report": memory }));
    Ok(())
}

/// IOS-14: `audio.session` reports the category; a simulated interruption pauses the output and its
/// end restarts it (ADR-10925).
fn ios_14(client: &mut Client, rows: &mut Rows) -> Result<(), String> {
    let session = |c: &mut Client| c.call("audio.session", json!({})).map_err(|e| e.to_string());
    let before = session(client)?;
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
        let s = session(client).ok()?;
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
        let s = session(client).ok()?;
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

fn quit(a: &Args, client: &mut Client, rows: &mut Rows) {
    let answer = client.call("quit.request", json!({})).map_err(|e| e.to_string());
    // Only a successful observation that the app is gone proves the quit; an observation that
    // fails ends the wait as a failure.
    let mut observed = Err(String::from("not observed"));
    let gone = poll(300, || {
        observed = app_running(a);
        match &observed {
            Ok(true) => None,
            Ok(false) => Some(true),
            Err(_) => Some(false),
        }
    }) == Some(true);
    rows.check(
        "IOS-11",
        "quit.request ends the process",
        answer.as_ref().is_ok_and(|v| v["will_exit"] == true) && gone,
        json!({
            "answer": answer.unwrap_or_else(|e| json!(e)),
            "still_running": !gone,
            "observation": observed.map_or_else(|e| json!({ "error": e }), |running| json!({ "running": running })),
        }),
    );
}

fn run(a: &Args) -> Result<Rows, String> {
    std::fs::create_dir_all(&a.out).map_err(|e| format!("{}: {e}", a.out.display()))?;
    let dir = agent_dir(a)?;
    println!("agent dir: {}", dir.display());
    let mut client = poll(300, || connect(&dir).ok()).ok_or("no agent endpoint answered")?;
    let mut rows = Rows {
        failed: 0,
        results: Vec::new(),
    };
    ios_11(a, &mut client, &mut rows)?;
    ios_12(a, &dir, &mut client, &mut rows)?;
    ios_14(&mut client, &mut rows)?;
    quit(a, &mut client, &mut rows);
    Ok(rows)
}

/// Writes the acceptance summary and chooses the exit status: a summary that could not be saved
/// fails the run, whatever the rows say.
fn finish(args: &Args, rows: Rows) -> ExitCode {
    let summary = json!({ "failed": rows.failed, "results": rows.results });
    let path = args.out.join("ios-sim-rows.json");
    if let Err(e) = std::fs::write(&path, format!("{summary:#}")) {
        println!(
            "ios sim rows: ERROR the summary was not saved: {}: {e}",
            path.display()
        );
        return ExitCode::FAILURE;
    }
    if rows.failed == 0 {
        println!("ios sim rows: PASS");
        ExitCode::SUCCESS
    } else {
        println!("ios sim rows: FAIL ({} check(s))", rows.failed);
        ExitCode::FAILURE
    }
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ios_sim_rows: {e}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(rows) => finish(&args, rows),
        Err(e) => {
            println!("ios sim rows: ERROR {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod review_tests {
    //! Regression tests for the IOS-12 flow's failure handling (ADR-11011 (8)).
    use super::*;
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    /// Scripted JSON-RPC peer: the real `Client` transport, fixed replies, no engine or GPU.
    fn peer(sessions: Vec<Vec<(&'static str, Value)>>) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test peer");
        let url = format!("ws://{}", listener.local_addr().expect("peer address"));
        let worker = std::thread::spawn(move || {
            for replies in sessions {
                let (stream, _) = listener.accept().expect("accept client");
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .expect("read timeout");
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .expect("write timeout");
                let mut socket = tungstenite::accept(stream).expect("WebSocket handshake");
                for (method, result) in replies {
                    let message = socket.read().expect("request");
                    let request: Value =
                        serde_json::from_str(message.to_text().expect("text")).expect("JSON");
                    assert_eq!(request["method"], method);
                    socket
                        .send(tungstenite::Message::Text(
                            json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })
                                .to_string()
                                .into(),
                        ))
                        .expect("reply");
                }
            }
        });
        (url, worker)
    }

    fn args(out: &Path) -> Args {
        Args {
            // Deliberately invalid: even on a Mac this fails before it reaches a Simulator.
            udid: "regia-review-invalid-simulator-udid".into(),
            bundle: "dev.regia.review.nonexistent".into(),
            app: "hello_window".into(),
            out: out.to_path_buf(),
            drill: 50,
            real: 0,
        }
    }

    fn rows() -> Rows {
        Rows {
            failed: 0,
            results: Vec::new(),
        }
    }

    /// A failed observation is not evidence that the process exited.
    #[test]
    fn quit_does_not_pass_when_simctl_cannot_observe_the_process() {
        let dir = regia_test_utils::temp::TempDir::new("ios-quit-review");
        let a = args(&dir);
        assert!(simctl(&["spawn", &a.udid, "launchctl", "list"]).is_err());
        let (url, worker) = peer(vec![vec![("quit.request", json!({ "will_exit": true }))]]);
        let mut client = Client::connect(&url, "test-token").expect("connect peer");
        let mut rows = rows();
        quit(&a, &mut client, &mut rows);
        worker.join().expect("peer completed");
        assert_eq!(
            rows.failed, 1,
            "an unobservable Simulator must not pass: {:?}",
            rows.results
        );
    }

    /// A surplus live surface with balanced totals passes the engine audit, so IOS-12 itself
    /// holds one live surface per window and one created and dropped surface per cycle.
    #[test]
    fn lifecycle_drill_rejects_an_extra_live_surface_even_with_a_clean_audit() {
        let dir = regia_test_utils::temp::TempDir::new("ios-surfaces-review");
        let a = args(&dir);
        // The clean bit comes from the engine's own audit over 50 fixed cycles, not from the peer.
        let mut audit = regia_platform::SurfaceAudit::default();
        let seen = |live, created_total, dropped_total| regia_platform::SurfaceObservation {
            live,
            windows: 1,
            created_total,
            dropped_total,
        };
        audit.observe(regia_platform::LifecycleEvent::Resumed, seen(1, 1, 0));
        for cycle in 1..=50u64 {
            audit.observe(regia_platform::LifecycleEvent::Suspended, seen(0, cycle, cycle));
            let live = if cycle == 50 { 2 } else { 1 };
            audit.observe(
                regia_platform::LifecycleEvent::Resumed,
                seen(live, cycle + live as u64, cycle),
            );
        }
        assert_eq!(audit.resumes(), 51);
        assert_eq!(audit.last().live, 2);
        let snapshot = |resumes, suspends, live, created, dropped, clean: bool| {
            json!({
                "state": "running", "resume_count": resumes,
                "drill": { "pending": 0, "completed": suspends },
                "audit": { "clean": clean, "resumes": resumes, "suspends": suspends, "windows": 1,
                    "live": live, "created_total": created, "dropped_total": dropped,
                    "violation_count": 0, "violations": [], "submits_while_suspended": 0 },
                "surfaces": { "live": live, "created_total": created, "dropped_total": dropped,
                    "lost_streak": 0 }
            })
        };
        let after = snapshot(51, 50, 2, 52, 50, audit.is_clean());
        let (url, worker) = peer(vec![
            vec![
                ("lifecycle.get", snapshot(1, 0, 1, 1, 0, true)),
                ("lifecycle.drill", json!({ "queued": 50 })),
                ("lifecycle.get", after.clone()),
            ],
            vec![("lifecycle.get", after), ("seeing.memory_report", json!({}))],
        ]);
        regia_agent::endpoint::write(
            &dir,
            &regia_agent::protocol::Endpoint {
                url: url.clone(),
                pid: std::process::id(),
                protocol: regia_agent::protocol::PROTOCOL_VERSION.into(),
                token_file: "token".into(),
                app: "hello_window".into(),
            },
            "test-token",
        )
        .expect("publish the peer endpoint");
        let mut client = Client::connect(&url, "test-token").expect("connect peer");
        let mut rows = rows();
        ios_12(&a, &dir, &mut client, &mut rows).expect("scripted IOS-12 run");
        worker.join().expect("peer completed");
        let drill = rows
            .results
            .iter()
            .find(|r| r["check"] == "lifecycle.drill")
            .cloned()
            .unwrap_or_default();
        assert!(
            rows.failed > 0 && drill["pass"] == false,
            "two live surfaces must fail IOS-12: {:?}",
            rows.results
        );
    }

    /// Rule 8: the Simulator agent guide is listed in COVERAGE.
    #[test]
    fn simulator_agent_guide_is_listed_in_book_coverage() {
        let coverage = include_str!("../../../book/COVERAGE.md");
        assert!(
            coverage.contains("(agents/ios-simulator.md)"),
            "book/COVERAGE.md needs a row linking agents/ios-simulator.md"
        );
    }

    /// Rows that passed are not a passing run when their summary cannot be saved.
    #[test]
    fn an_unwritable_summary_does_not_report_success() {
        let dir = regia_test_utils::temp::TempDir::new("ios-summary-review");
        let a = args(&dir);
        // A directory at the file path makes the write fail on every host.
        std::fs::create_dir(dir.join("ios-sim-rows.json")).expect("block the report path");
        let mut rows = rows();
        rows.check("IOS-11", "successful fixture observation", true, json!({}));
        assert_eq!(
            finish(&a, rows),
            ExitCode::FAILURE,
            "a failed summary write must fail the acceptance command"
        );
    }
}
