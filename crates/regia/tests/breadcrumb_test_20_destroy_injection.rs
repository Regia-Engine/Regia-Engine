// SPDX-License-Identifier: MPL-2.0
//! Spec 54 test 20 (GPU, lavapipe counts; `test-hooks`, ADR-11077): destroy injection end to end.
//!
//! A running app renders a fixed number of frames through the frame renderer (every submit goes
//! through the tracked queue, so the breadcrumb ring holds real frames). The test then arms the
//! destroy fault for a frame a few frames ahead. It makes the same call `render.fault_inject
//! { kind: "device_lost", mode: "destroy", at_frame }` makes: `breadcrumbs::fault::arm` with
//! `FaultKind::Destroy` on the app's render device. When that frame's first submit runs,
//! `Device::destroy()` raises wgpu's real loss callback. The rest is the shipped path. The render
//! plugin's device-lost system runs the hooks, and the feedback plugin writes the crash bundle with
//! `gpu_breadcrumbs.json`. The app asks to exit with code 3, and the process ends through the
//! deliberate exit.
//!
//! The parent asserts the following. The child exits with
//! [`regia_render::DEVICE_LOST_EXIT_CODE`]. Exactly one bundle is written, and its `crash.txt`
//! names `device_lost`. Its `gpu_breadcrumbs.json` parses as `gpu-breadcrumbs` v1 with evidence
//! level `recorded` or better and a `lost` section. That section's frame, and the newest frame of
//! the report, is the armed frame.
//!
//! Frames use `begin_offscreen` without a pixel readback, then wait for the submitted frame to
//! settle via `wait_idle` before the app update (ADR-11159, ADR-11564). Reading pixels from the
//! destroyed device would produce a validation error before callback delivery, and a non-blocking
//! poll can return before software lavapipe finishes the armed frame's submission and delivers the
//! loss callback.
//!
//! Fixed steps only: a fixed warm-up and a cap on the updates after the arm. No wall-clock bar.
//! Its own binary without the test harness, like `device_lost_exit`: the device-lost flag is
//! process-wide and one-way, and the child must leave `main` the way a game does.
//!
//! `cargo test -p regia --test breadcrumb_test_20_destroy_injection`

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use regia::prelude::*;
use regia_framework::feedback::{FeedbackConfig, FeedbackPlugin, list_bundles};
use regia_platform::{LifecycleEvent, apply_transition};
use regia_render::breadcrumbs::fault::{self, Fault, FaultKind};
use regia_render::breadcrumbs::{self, BreadcrumbReport, EvidenceLevel};
use regia_render::{FrameRenderer, PipelineWarmQueue, RenderDevice, gpu_health};

const NAME: &str = "breadcrumb_test_20_destroy_injection";
const CHILD_ENV: &str = "REGIA_BREADCRUMB_TEST_20_CHILD";
const SKIP_MARK: &str = "breadcrumb_test_20_destroy_injection: skipped";
const ARMED_MARK: &str = "breadcrumb_test_20_destroy_injection: armed frame ";
/// Frames rendered before the arm.
const WARM_FRAMES: u32 = 4;
/// How far past the newest recorded frame the fault is armed.
const ARM_AHEAD: u64 = 3;
/// Most updates after the arm: the loss fires within `ARM_AHEAD` rendered frames, and the exit
/// request follows on the next update.
const MAX_STEPS: u32 = 64;

fn main() -> ExitCode {
    regia_framework::feedback::run_crash_monitor_if_requested();
    match regia_core::brand::env_var_os(CHILD_ENV) {
        Some(dir) => child(Path::new(&dir)),
        None => parent(),
    }
}

fn parent() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--list") {
        println!("{NAME}: test");
        return ExitCode::SUCCESS;
    }
    if let Some(filter) = args.iter().find(|a| !a.starts_with('-'))
        && !NAME.contains(filter.as_str())
    {
        return ExitCode::SUCCESS;
    }
    let root = regia_test_utils::unique_temp_dir("breadcrumb-test-20");
    let ok = run_child(&root);
    let _ = std::fs::remove_dir_all(&root);
    if !ok {
        return ExitCode::FAILURE;
    }
    println!("test {NAME} ... ok");
    ExitCode::SUCCESS
}

/// Runs the child; true when it passed (or skipped without a GPU).
fn run_child(root: &Path) -> bool {
    let bundles = root.join("feedback");
    let project = root.join("project");
    for dir in [&bundles, &project] {
        if let Err(err) = std::fs::create_dir_all(dir) {
            eprintln!("{NAME}: cannot create {}: {err}", dir.display());
            return false;
        }
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("{NAME}: no test executable: {err}");
            return false;
        }
    };
    let out = match Command::new(exe)
        .env(CHILD_ENV, &bundles)
        .env("REGIA_PROJECT_DIR", &project)
        .env("XDG_DATA_HOME", root.join("xdg"))
        .env("REGIA_AUDIO", "off")
        // The render plugin's own device hooks, as the windowed device gets them.
        .env("REGIA_TELEMETRY", "off")
        .env_remove("REGIA_NO_NATIVE_CRASH")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            eprintln!("{NAME}: cannot run the child: {err}");
            return false;
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stdout.contains(SKIP_MARK) {
        println!("{}", stdout.trim());
        return true;
    }
    let problems = check_child(&out.status, &stdout, &bundles);
    if problems.is_empty() {
        println!("{}", stdout.trim());
        true
    } else {
        eprintln!("{NAME}: FAILED: {}", problems.join("; "));
        eprintln!("--- child stdout\n{stdout}\n--- child stderr\n{stderr}");
        false
    }
}

/// Everything test 20 asserts about the finished child.
fn check_child(status: &std::process::ExitStatus, stdout: &str, bundles: &Path) -> Vec<String> {
    let mut problems = Vec::new();
    let want = regia_render::DEVICE_LOST_EXIT_CODE;
    if status.code() != Some(i32::from(want)) {
        problems.push(format!("exit {:?}, wanted code {want}", status.code()));
    }
    let armed = stdout
        .lines()
        .find_map(|l| l.strip_prefix(ARMED_MARK))
        .and_then(|n| n.trim().parse::<u64>().ok());
    let Some(armed) = armed else {
        problems.push("the child never armed the fault".to_owned());
        return problems;
    };
    let written = list_bundles(bundles);
    if written.len() != 1 {
        problems.push(format!("{} bundles written, wanted one", written.len()));
    }
    let Some(bundle) = written.first() else {
        return problems;
    };
    let entries = match regia_framework::feedback::bundle::read_bundle(&bundle.path) {
        Ok(entries) => entries,
        Err(err) => {
            problems.push(format!("bundle {} does not read: {err}", bundle.name));
            return problems;
        }
    };
    let text = |name: &str| {
        entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| String::from_utf8_lossy(&e.data).into_owned())
    };
    match text("crash.txt") {
        Some(crash) if crash.lines().next().is_some_and(|l| l.contains("device_lost")) => {
            if !crash.contains("gpu breadcrumbs: level") {
                problems.push("crash.txt has no `gpu breadcrumbs:` block".to_owned());
            }
        }
        Some(crash) => problems.push(format!(
            "crash.txt's first line does not name device_lost:\n{crash}"
        )),
        None => problems.push("the bundle has no crash.txt".to_owned()),
    }
    let Some(json) = text("gpu_breadcrumbs.json") else {
        problems.push("the bundle has no gpu_breadcrumbs.json".to_owned());
        return problems;
    };
    let report = match BreadcrumbReport::from_json(&json) {
        Ok(report) => report,
        Err(err) => {
            problems.push(format!("gpu_breadcrumbs.json does not parse: {err}"));
            return problems;
        }
    };
    if report.format_version != breadcrumbs::REPORT_FORMAT_VERSION {
        problems.push(format!("format_version {}", report.format_version));
    }
    if report.level.number() < EvidenceLevel::Recorded.number() {
        problems.push(format!(
            "evidence level {} is below recorded",
            report.level.name()
        ));
    }
    match &report.lost {
        Some(lost) if lost.frame == armed => {}
        Some(lost) => problems.push(format!(
            "lost.frame {} is not the armed frame {armed}",
            lost.frame
        )),
        None => problems.push("the report has no `lost` section".to_owned()),
    }
    if report.frames.first().map(|f| f.frame) != Some(armed) {
        problems.push(format!(
            "the newest report frame {:?} is not the armed frame {armed}",
            report.frames.first().map(|f| f.frame)
        ));
    }
    if !report
        .frames
        .iter()
        .any(|f| f.frame == armed && !f.passes.is_empty())
    {
        problems.push(format!("the armed frame {armed} has no recorded passes"));
    }
    problems
}

fn child(bundles: &Path) -> ExitCode {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            println!("{SKIP_MARK}: no GPU device ({err})");
            return ExitCode::SUCCESS;
        }
    };
    // What the render plugin does for the device it creates for a window.
    gpu_health::install_device_hooks(&device.device);
    let mut app = App::new();
    app.insert_resource(device.clone());
    app.add_plugins(DefaultPlugins).add_plugins(FeedbackPlugin {
        config: FeedbackConfig {
            dir: Some(PathBuf::from(bundles)),
            ..FeedbackConfig::default()
        },
    });
    app.finish_plugins();
    {
        let queue = app.world().resource::<PipelineWarmQueue>().clone();
        queue.set_engine_jobs(false);
        queue.start(&device);
    }
    if !breadcrumbs::enabled() {
        println!("{NAME}: FAILED: breadcrumbs are off in DefaultPlugins");
        return ExitCode::FAILURE;
    }
    let scene = regia_test_utils::scenes::light_shadows_scene();
    let mut renderer = FrameRenderer::new();
    let frame_scene = scene.as_frame_scene();
    let format = renderer
        .offscreen_target(&device, frame_scene.width, frame_scene.height, false)
        .texture
        .format();
    for _ in 0..WARM_FRAMES {
        if let Err(err) = renderer.begin_offscreen(&device, &frame_scene, format) {
            println!("{NAME}: FAILED: a warm-up frame did not render: {err}");
            return ExitCode::FAILURE;
        }
        // Let the submitted frame settle and drive native callbacks before the app update.
        let _ = device.wait_idle();
        app.update();
    }
    let Some(newest) = breadcrumbs::snapshot().frames.first().map(|f| f.frame) else {
        println!("{NAME}: FAILED: the warm-up recorded no breadcrumb frame");
        return ExitCode::FAILURE;
    };
    if app.should_exit().is_some() || gpu_health::device_lost() {
        println!("{NAME}: FAILED: exit requested or device lost before the arm");
        return ExitCode::FAILURE;
    }
    // What `render.fault_inject { kind: "device_lost", mode: "destroy", at_frame }` does.
    let armed = newest + ARM_AHEAD;
    fault::arm(Fault {
        kind: FaultKind::Destroy(device.device.clone()),
        at_frame: armed,
    });
    println!("{ARMED_MARK}{armed}");
    let mut exit = None;
    for _ in 0..MAX_STEPS {
        // The engine's frame systems stop on a loss (they run only while the device is fine).
        if !gpu_health::device_lost() {
            // A frame that dies under the destroy may return an error; the loss path decides.
            let _ = renderer.begin_offscreen(&device, &frame_scene, format);
        }
        // Wait for the submitted frame to settle so wgpu delivers the real Device::destroy()
        // callback on the armed frame before app.update() and before any later frame begins
        // (ADR-11564, matching device_lost_exit).
        let _ = device.wait_idle();
        app.update();
        exit = app.should_exit();
        if exit.is_some() {
            break;
        }
    }
    let Some(exit) = exit else {
        println!(
            "{NAME}: FAILED: no exit request within {MAX_STEPS} updates of the arm (device lost: {})",
            gpu_health::device_lost()
        );
        return ExitCode::FAILURE;
    };
    println!("{NAME}: exit requested: {exit:?}");
    drop(renderer);
    drop(device);
    // What the desktop runner does on exit, then the app drops as `regia::run_with` returns.
    apply_transition(&mut app, LifecycleEvent::Suspended);
    apply_transition(&mut app, LifecycleEvent::WillTerminate);
    drop(app);
    // And what `regia::run_with` does next (ADR-276): the deliberate exit with the code.
    if regia_platform::deliberate_exit_code().is_none() {
        println!("{NAME}: FAILED: the loss did not begin a deliberate exit");
        return ExitCode::FAILURE;
    }
    regia_platform::finish_deliberate_exit(|| {});
    match exit {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}
