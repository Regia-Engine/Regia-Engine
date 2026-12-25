// SPDX-License-Identifier: MPL-2.0
//! `REGIA_SESSION_RENDER=0` on `regia::run_with` (ADR-16423).
//!
//! The parent re-runs this binary as a game. The child inserts `WindowSettings` the way
//! `samples/third_person` does, then runs. The value `0` must leave no OS window, no surface
//! and no GPU device, and `agent.hello` must still succeed. The parent passes the variable in
//! the child environment, so this process never mutates its own environment.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use regia::platform::{WindowHandles, WindowSettings};
use regia::prelude::*;
use regia::render::{RenderDevice, WindowSurfaces};

const CHILD_ENV: &str = "REGIA_SESSION_RENDER_OFF_CHILD";
const VERDICT_OK: &str = "ok";
/// Update frames with an empty window set before the child publishes `ok`.
const READY_FRAME: u32 = 2;
/// Updates after which a missing stop file is a failed run. A counter, not a clock.
const FRAME_CAP: u32 = 100_000;
/// Yields while waiting for `endpoint.json` or the verdict file. A counter, not a clock.
const POLL_ATTEMPTS: u32 = 2_000_000;
/// `agent.hello` tries. Each try returns when the socket read deadline fires.
const HELLO_ATTEMPTS: u32 = 200;
/// Socket read deadline so a missed answer returns and the next attempt can run.
const HELLO_WAIT: Duration = Duration::from_millis(100);

fn main() -> ExitCode {
    if regia_core::brand::env_var_os(CHILD_ENV).is_some() {
        child()
    } else {
        parent()
    }
}

fn parent() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--list") {
        println!("session_render_off: test");
        return ExitCode::SUCCESS;
    }
    // `--test-threads 1` is a libtest flag plus its value. The value is not a name filter.
    if let Some(filter) = name_filter(&args)
        && !"session_render_off".contains(filter)
    {
        return ExitCode::SUCCESS;
    }
    let root = regia_test_utils::temp::TempDir::new("session-render-off");
    let agent = root.join("agent");
    let project = root.join("project");
    if let Err(err) = fs::create_dir_all(&agent).and_then(|_| fs::create_dir_all(&project)) {
        eprintln!("session_render_off: cannot create the temp dirs: {err}");
        return ExitCode::FAILURE;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("session_render_off: no test executable: {err}");
            return ExitCode::FAILURE;
        }
    };
    let stderr_path = root.join("stderr.txt");
    let stderr_file = match fs::File::create(&stderr_path) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("session_render_off: cannot open the stderr log: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut child = match Command::new(&exe)
        .env(CHILD_ENV, "1")
        .env("REGIA_SESSION_RENDER", "0")
        .env("REGIA_AGENT_DIR", &agent)
        .env("REGIA_AUDIO", "off")
        .env("REGIA_PROJECT_DIR", &project)
        .env("REGIA_ALLOW_MULTI_INSTANCE", "1")
        .env("XDG_DATA_HOME", root.join("xdg"))
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!("session_render_off: cannot run the child: {err}");
            return ExitCode::FAILURE;
        }
    };

    let fail = |child: &mut std::process::Child, why: &str| -> ExitCode {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("session_render_off: FAILED: {why}");
        match fs::read_to_string(&stderr_path) {
            Ok(text) if !text.is_empty() => eprintln!("--- child stderr\n{text}"),
            _ => {}
        }
        ExitCode::FAILURE
    };

    let mut endpoint = None;
    for _ in 0..POLL_ATTEMPTS {
        if child_exited(&mut child) {
            return fail(&mut child, "the child exited before endpoint.json");
        }
        if let Ok(pair) = regia::agent::endpoint::read(&agent) {
            endpoint = Some(pair);
            break;
        }
        std::thread::yield_now();
    }
    let Some((endpoint, token)) = endpoint else {
        return fail(&mut child, "endpoint.json was not written");
    };

    let mut hello = None;
    let mut last_hello = String::from("agent.hello was not answered");
    for _ in 0..HELLO_ATTEMPTS {
        if child_exited(&mut child) {
            return fail(&mut child, "the child exited before agent.hello");
        }
        match regia::agent::client::Client::connect(&endpoint.url, &token) {
            Ok(mut client) => {
                if client.set_read_timeout(Some(HELLO_WAIT)).is_err() {
                    last_hello = "the hello read deadline could not be set".to_owned();
                } else {
                    match client.call("agent.hello", serde_json::json!({})) {
                        Ok(value) => {
                            hello = Some(value);
                            break;
                        }
                        Err(err) => last_hello = err.to_string(),
                    }
                }
            }
            Err(err) => last_hello = err.to_string(),
        }
        std::thread::yield_now();
    }
    let Some(hello) = hello else {
        return fail(&mut child, &last_hello);
    };
    if hello.get("frame").and_then(serde_json::Value::as_u64).is_none() {
        return fail(&mut child, "agent.hello has no frame");
    }
    if hello.get("engine").and_then(serde_json::Value::as_str).is_none() {
        return fail(&mut child, "agent.hello has no engine");
    }

    let mut verdict = None;
    for _ in 0..POLL_ATTEMPTS {
        if child_exited(&mut child) {
            return fail(&mut child, "the child exited before its window verdict");
        }
        if let Some(text) = read_text(&agent.join("verdict")) {
            verdict = Some(text);
            break;
        }
        std::thread::yield_now();
    }
    let Some(verdict) = verdict else {
        return fail(&mut child, "the child never wrote a window verdict");
    };
    if verdict.trim() != VERDICT_OK {
        return fail(&mut child, &format!("window verdict: {verdict}"));
    }
    if !write_atomically(&agent.join("stop"), b"1") {
        return fail(&mut child, "the stop file could not be written");
    }

    let status = match child.wait() {
        Ok(status) => status,
        Err(err) => return fail(&mut child, &format!("waiting for the child: {err}")),
    };
    if !status.success() {
        return fail(&mut child, &format!("the child exited with {status}"));
    }
    match read_text(&agent.join("verdict")).as_deref() {
        Some(text) if text.trim() == VERDICT_OK => {}
        Some(text) => return fail(&mut child, &format!("verdict changed after hello: {text}")),
        None => return fail(&mut child, "the verdict file disappeared"),
    }
    println!("session_render_off: no window, agent.hello answered");
    println!("test session_render_off ... ok");
    ExitCode::SUCCESS
}

/// The libtest name filter, skipping flags and the values of flags that take one.
fn name_filter(args: &[String]) -> Option<&str> {
    let mut skip_value = false;
    for arg in args {
        if skip_value {
            skip_value = false;
            continue;
        }
        if arg == "--test-threads" || arg == "--skip" || arg == "--format" || arg == "--logfile" {
            skip_value = true;
            continue;
        }
        if arg.starts_with("--test-threads=")
            || arg.starts_with("--skip=")
            || arg.starts_with("--format=")
            || arg.starts_with("--logfile=")
        {
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(arg.as_str());
    }
    None
}

fn child_exited(child: &mut std::process::Child) -> bool {
    matches!(child.try_wait(), Ok(Some(_)))
}

fn read_text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// Writes `path` by creating a sibling temp file and renaming it into place.
fn write_atomically(path: &Path, bytes: &[u8]) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let mut tmp_name = name.to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    let mut file = match fs::File::create(&tmp) {
        Ok(file) => file,
        Err(_) => return false,
    };
    if file.write_all(bytes).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if file.sync_all().is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

fn child() -> ExitCode {
    let exit = regia::run_with(Probe, |app| {
        app.insert_resource(WindowSettings {
            window: Window {
                title: "session_render_off".into(),
                ..Default::default()
            },
        });
    });
    match exit {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}

/// Counts OS windows, surfaces and the GPU device, then stops when the parent writes `stop`.
struct Probe;

impl Plugin for Probe {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, probe);
    }
}

fn probe(
    mut frame: Local<u32>,
    mut reported: Local<bool>,
    handles: Option<Res<WindowHandles>>,
    surfaces: Option<Res<WindowSurfaces>>,
    device: Option<Res<RenderDevice>>,
    primary: Query<&PrimaryWindow>,
    mut exit: MessageWriter<AppExit>,
) {
    *frame += 1;
    let windows = handles
        .as_ref()
        .map(|handles| handles.iter().count())
        .unwrap_or(0);
    let surface_count = surfaces.as_ref().map(|surfaces| surfaces.len()).unwrap_or(0);
    let primary_count = primary.iter().count();
    if windows > 0 || surface_count > 0 || device.is_some() || primary_count > 0 {
        let _ = write_verdict(&format!(
            "fail windows={windows} surfaces={surface_count} device={} primary={primary_count}",
            device.is_some()
        ));
        exit.write(AppExit::Error(std::num::NonZeroU8::MIN));
        return;
    }
    if *frame >= READY_FRAME && !*reported {
        *reported = write_verdict(VERDICT_OK);
    }
    if *reported && stop_requested() {
        exit.write(AppExit::Success);
        return;
    }
    if *frame >= FRAME_CAP {
        let _ = write_verdict("fail stop file never appeared");
        exit.write(AppExit::Error(std::num::NonZeroU8::MIN));
    }
}

fn stop_requested() -> bool {
    regia_core::brand::env_var("REGIA_AGENT_DIR")
        .map(|dir| Path::new(&dir).join("stop").is_file())
        .unwrap_or(false)
}

fn write_verdict(text: &str) -> bool {
    let Ok(dir) = regia_core::brand::env_var("REGIA_AGENT_DIR") else {
        return false;
    };
    write_atomically(&Path::new(&dir).join("verdict"), text.as_bytes())
}
