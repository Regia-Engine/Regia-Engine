// SPDX-License-Identifier: MPL-2.0
//! A lost GPU device is recreated once when the game opts in (ADR-11031).
//!
//! The child runs `DefaultPlugins` on a headless device with `DeviceRecovery { max_attempts: 1 }`
//! and destroys the device under the running app (lavapipe's stand-in for a driver reset or TDR;
//! on a card run the same destroy goes through the card's driver):
//!
//! 1. the game sees `DeviceEvent::Lost` then `DeviceEvent::Recovered` with a new device identity,
//!    the loss flag clears, the pipeline warm restarts on the new device, every registered
//!    recovery hook ran, and frames keep running with no exit request;
//! 2. a second loss sends `DeviceEvent::Failed { reason: "attempts_exhausted" }` and ends the app
//!    with exit code 3 and a crash bundle naming `device_lost`, as without recovery.
//!
//! Its own binary without the test harness (the deliberate exit ends the child, like
//! `device_lost_exit`). Three children: `render` (`REGIA_TELEMETRY=off`), `telemetry` (the
//! telemetry plugin's own device hooks on the first device) and `ui` (ADR-11054: the `regia_ui`
//! overlay has drawn a panel and a picture before the loss, which used to block the recovery;
//! after it the overlay draws both again on the new device, read back). Every wait is a frame
//! count.
//!
//! `cargo test -p regia --test device_recovery`

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use regia::prelude::*;
use regia_framework::feedback::{FeedbackConfig, FeedbackPlugin, list_bundles};
use regia_platform::{LifecycleEvent, apply_transition};
use regia_render::{DeviceEvent, DeviceRecovery, PipelineWarmQueue, RenderDevice};

const CHILD_ENV: &str = "REGIA_DEVICE_RECOVERY_CHILD";
const VARIANT_ENV: &str = "REGIA_DEVICE_RECOVERY_VARIANT";
const SKIP_MARK: &str = "device_recovery: skipped";
/// Frames the recovery (or the exit) may take after a loss.
const FRAMES_AFTER_LOSS: usize = 120;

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
        println!("device_recovery: test");
        return ExitCode::SUCCESS;
    }
    if let Some(filter) = args.iter().find(|a| !a.starts_with('-'))
        && !"device_recovery".contains(filter.as_str())
    {
        return ExitCode::SUCCESS;
    }
    let mut failed = false;
    for variant in ["render", "telemetry", "ui"] {
        if !run_variant(variant) {
            failed = true;
        }
    }
    if failed {
        return ExitCode::FAILURE;
    }
    println!("test device_recovery ... ok");
    ExitCode::SUCCESS
}

fn run_variant(variant: &str) -> bool {
    let root = regia_test_utils::unique_temp_dir(&format!("device-recovery-{variant}"));
    let bundles = root.join("feedback");
    let project = root.join("project");
    for dir in [&bundles, &project] {
        if let Err(err) = std::fs::create_dir_all(dir) {
            eprintln!(
                "device_recovery[{variant}]: cannot create {}: {err}",
                dir.display()
            );
            return false;
        }
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("device_recovery[{variant}]: no test executable: {err}");
            return false;
        }
    };
    let mut command = Command::new(exe);
    command
        .env(CHILD_ENV, &bundles)
        .env(VARIANT_ENV, variant)
        .env("REGIA_PROJECT_DIR", &project)
        .env("XDG_DATA_HOME", root.join("xdg"))
        .env("REGIA_AUDIO", "off")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if variant == "telemetry" {
        command.env_remove("REGIA_TELEMETRY");
    } else {
        command.env("REGIA_TELEMETRY", "off");
    }
    let out = match command.output() {
        Ok(out) => out,
        Err(err) => {
            eprintln!("device_recovery[{variant}]: cannot run the child: {err}");
            return false;
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stdout.contains(SKIP_MARK) {
        println!("{}", stdout.trim());
        let _ = std::fs::remove_dir_all(&root);
        return true;
    }
    let mut problems = Vec::new();
    let want = i32::from(regia_render::DEVICE_LOST_EXIT_CODE);
    if out.status.code() != Some(want) {
        problems.push(format!(
            "exit {:?}, wanted code {want} after the second loss",
            out.status.code()
        ));
    }
    let mut lines = vec![
        "device_recovery: recovered",
        "device_recovery: frames after recovery ok",
        "device_recovery: failed attempts_exhausted",
        "device_recovery: exit requested",
    ];
    if variant == "ui" {
        lines.extend([
            "device_recovery: ui drew before the loss",
            "device_recovery: ui drew after recovery",
        ]);
    }
    for line in lines {
        if !stdout.contains(line) {
            problems.push(format!("missing `{line}`"));
        }
    }
    let written = list_bundles(&bundles);
    if written.len() != 1 {
        problems.push(format!(
            "{} crash bundles, wanted one (the second loss only)",
            written.len()
        ));
    }
    if problems.is_empty() {
        println!("{}", stdout.trim());
        println!("device_recovery[{variant}]: ok");
        let _ = std::fs::remove_dir_all(&root);
        true
    } else {
        eprintln!("device_recovery[{variant}]: FAILED: {}", problems.join("; "));
        eprintln!("--- child stdout\n{stdout}\n--- child stderr\n{stderr}");
        false
    }
}

/// Every `DeviceEvent` the game saw, in order.
#[derive(Resource, Default)]
struct Seen(Vec<DeviceEvent>);

fn record(mut events: MessageReader<DeviceEvent>, mut seen: ResMut<Seen>) {
    seen.0.extend(events.read().cloned());
}

/// The `ui` child's picture: a 4x4 opaque red image under this id.
const UI_IMAGE: u64 = 0x5245_1105_4000_0001;
const UI_SIZE: u32 = 64;

/// A green panel (left) and the red picture (right) under a full-window root.
fn spawn_ui(app: &mut App) {
    use regia::ui::{
        Background, BackgroundKind, Dimension, Edges, NodeStyle, PositionType, ScaleMode, Style, UiColor,
        UiImage, UiNode, UiRoot,
    };
    app.world()
        .resource::<regia::ui::render::SharedUiRenderer>()
        .lock()
        .queue_image_rgba(UI_IMAGE, 4, 4, [255u8, 0, 0, 255].repeat(16));
    let root = app
        .world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let placed = |x: f32| {
        NodeStyle::new(Style {
            position: PositionType::Absolute,
            inset: Edges {
                left: Dimension::Points(x),
                top: Dimension::Points(16.0),
                right: Dimension::Auto,
                bottom: Dimension::Auto,
            },
            size: [Dimension::Points(24.0), Dimension::Points(24.0)],
            ..Default::default()
        })
    };
    let panel = app
        .world_mut()
        .spawn((
            UiNode,
            placed(4.0),
            Background {
                kind: BackgroundKind::Color(UiColor([0.0, 1.0, 0.0, 1.0])),
            },
        ))
        .id();
    let picture = app
        .world_mut()
        .spawn((
            UiNode,
            placed(36.0),
            UiImage {
                id: UI_IMAGE,
                ..Default::default()
            },
        ))
        .id();
    app.world_mut().entity_mut(root).add_children(&[panel, picture]);
}

/// `Last` in the `ui` child: draws the overlay every frame as a window's overlay pass would (a
/// headless app has no window), on the world's current device.
fn draw_ui(device: Option<Res<RenderDevice>>, ui: Option<Res<regia::ui::render::SharedUiRenderer>>) {
    let (Some(device), Some(ui)) = (device, ui) else {
        return;
    };
    if regia_render::device_lost() {
        return;
    }
    let target = regia::ui::OffscreenTarget::new(&device, UI_SIZE, UI_SIZE);
    target.clear(&device, [0.0, 0.0, 0.0, 1.0]);
    target.draw_ui(&device, &mut ui.lock());
}

/// Draws once more and checks the panel and the picture by their pixels.
fn ui_shows_both(app: &App) -> Result<(), String> {
    let device = app.world().resource::<RenderDevice>().clone();
    let target = regia::ui::OffscreenTarget::new(&device, UI_SIZE, UI_SIZE);
    target.clear(&device, [0.0, 0.0, 0.0, 1.0]);
    target.draw_ui(
        &device,
        &mut app
            .world()
            .resource::<regia::ui::render::SharedUiRenderer>()
            .lock(),
    );
    let pixels = target.read(&device)?;
    // Counted over the whole target, so a project scale rule that moves the nodes does not matter.
    let count = |want: fn(&[u8]) -> bool| pixels.as_chunks::<4>().0.iter().filter(|p| want(&p[..])).count();
    let green = count(|p| p[1] > 200 && p[0] < 40 && p[2] < 40);
    let red = count(|p| p[0] > 200 && p[1] < 40 && p[2] < 40);
    if green < 64 || red < 64 {
        return Err(format!(
            "{green} panel (green) and {red} picture (red) pixels, wanted at least 64 of each"
        ));
    }
    Ok(())
}

fn fail(msg: &str) -> ExitCode {
    println!("device_recovery: FAILED: {msg}");
    ExitCode::FAILURE
}

fn child(bundles: &Path) -> ExitCode {
    let variant = regia_core::brand::env_var(VARIANT_ENV).unwrap_or_default();
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            println!("{SKIP_MARK}: no GPU device ({err})");
            return ExitCode::SUCCESS;
        }
    };
    // A headless app has no surface path to install the loss hooks; the telemetry child gets them
    // from the telemetry plugin, the others install them as the start-up path would.
    if variant == "render" || variant == "ui" {
        regia_render::gpu_health::install_device_hooks(&device.device);
    }
    let first_id = device.device_id();
    let mut app = App::new();
    app.insert_resource(device.clone());
    app.insert_resource(DeviceRecovery { max_attempts: 1 });
    app.init_resource::<Seen>();
    app.add_plugins(DefaultPlugins).add_plugins(FeedbackPlugin {
        config: FeedbackConfig {
            dir: Some(PathBuf::from(bundles)),
            ..FeedbackConfig::default()
        },
    });
    app.add_systems(Last, record);
    if variant == "ui" {
        app.add_systems(Last, draw_ui.after(record));
    }
    app.finish_plugins();
    {
        let queue = app.world().resource::<PipelineWarmQueue>().clone();
        queue.set_engine_jobs(false);
        queue.start(&device);
    }
    let frames = if variant == "telemetry" { 320 } else { 5 };
    if variant == "ui" {
        app.update();
        app.insert_resource(regia::ui::UiScales {
            window_size: [UI_SIZE as f32, UI_SIZE as f32],
            scale_factor: 1.0,
        });
        spawn_ui(&mut app);
    }
    for _ in 0..frames {
        app.update();
    }
    if app.should_exit().is_some() {
        return fail("exit requested before the loss");
    }
    if variant == "ui" {
        if let Err(err) = ui_shows_both(&app) {
            return fail(&format!("before the loss: {err}"));
        }
        let shared = app
            .world()
            .resource::<regia::ui::render::SharedUiRenderer>()
            .clone();
        let ui = shared.lock();
        if !ui.is_warm(regia::ui::OffscreenTarget::FORMAT) || !ui.keeps_images_for_recovery() {
            return fail("the overlay did not draw, or keeps no image copies, before the loss");
        }
        if ui.unrestorable_images() != 0 {
            return fail("an uploaded picture has no kept copy");
        }
        println!("device_recovery: ui drew before the loss");
    }

    // First loss: recreated.
    device.device.destroy();
    let _ = device.wait_idle();
    drop(device);
    if !regia_render::device_lost() {
        return fail("the device-lost callback did not mark the loss");
    }
    let mut recovered = None;
    for _ in 0..FRAMES_AFTER_LOSS {
        app.update();
        recovered = app.world().resource::<Seen>().0.iter().find_map(|e| match e {
            DeviceEvent::Recovered { device_id, reset, .. } => Some((*device_id, reset.clone())),
            _ => None,
        });
        if recovered.is_some() || app.should_exit().is_some() {
            break;
        }
    }
    let Some((new_id, reset)) = recovered else {
        let exit = app.should_exit();
        let events = app.world().resource::<Seen>().0.clone();
        return fail(&format!("no Recovered event; events {events:?}, exit {exit:?}"));
    };
    let seen = app.world().resource::<Seen>().0.clone();
    if !matches!(seen.first(), Some(DeviceEvent::Lost { attempt: 1, .. })) {
        return fail(&format!("Lost did not come first: {seen:?}"));
    }
    if new_id == first_id {
        return fail("the device identity did not change");
    }
    if app.world().resource::<RenderDevice>().device_id() != new_id {
        return fail("the world's device is not the recreated one");
    }
    if regia_render::device_lost() || app.should_exit().is_some() {
        return fail("still lost, or an exit was requested, after the recovery");
    }
    let registered = app
        .world()
        .resource::<regia_render::DeviceRecoveryHooks>()
        .names();
    if reset != registered {
        return fail(&format!("hooks run {reset:?}, registered {registered:?}"));
    }
    if !app.world().resource::<PipelineWarmQueue>().is_started() {
        return fail("the pipeline warm did not restart on the new device");
    }
    println!("device_recovery: recovered {first_id} -> {new_id}; hooks {reset:?}");
    for _ in 0..30 {
        app.update();
    }
    if regia_render::device_lost() || app.should_exit().is_some() {
        return fail("the app stopped after the recovery");
    }
    let new_device = app.world().resource::<RenderDevice>().clone();
    if new_device.wait_idle().is_err() {
        return fail("the new device is not usable");
    }
    println!("device_recovery: frames after recovery ok");
    if variant == "ui" {
        if !reset.contains(&"regia_ui.overlay") {
            return fail(&format!("the UI hook did not run: {reset:?}"));
        }
        if app
            .world()
            .resource::<regia::ui::render::SharedUiRenderer>()
            .lock()
            .device_resets()
            != 1
        {
            return fail("the overlay was not reset once");
        }
        if let Err(err) = ui_shows_both(&app) {
            return fail(&format!("after the recovery: {err}"));
        }
        println!("device_recovery: ui drew after recovery");
    }

    // Second loss: no attempt left, the old exit.
    new_device.device.destroy();
    let _ = new_device.wait_idle();
    drop(new_device);
    let mut exit = None;
    for _ in 0..FRAMES_AFTER_LOSS {
        app.update();
        exit = app.should_exit();
        if exit.is_some() {
            break;
        }
    }
    let failed = app
        .world()
        .resource::<Seen>()
        .0
        .iter()
        .any(|e| matches!(e, DeviceEvent::Failed { reason } if reason == "attempts_exhausted"));
    if failed {
        println!("device_recovery: failed attempts_exhausted");
    }
    let Some(exit) = exit else {
        return fail("no exit request after the second loss");
    };
    println!("device_recovery: exit requested: {exit:?}");
    apply_transition(&mut app, LifecycleEvent::Suspended);
    apply_transition(&mut app, LifecycleEvent::WillTerminate);
    drop(app);
    if regia_platform::deliberate_exit_code().is_none() {
        return fail("the second loss did not begin a deliberate exit");
    }
    regia_platform::finish_deliberate_exit(|| {});
    match exit {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}
