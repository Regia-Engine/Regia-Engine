// SPDX-License-Identifier: MPL-2.0
//! A second `Window` spawned during play gets a render surface, and despawning it after a resume
//! drops that surface (ADR-14074).
//!
//! The parent re-runs this binary as a child that opens real OS windows through the desktop
//! runner and renders on a device of the machine (lavapipe in CI). The child spawns a second
//! `Window` after the first resume and requires a surface for it a few frames later; then it runs
//! one suspend → resume drill (both windows get surfaces again), despawns the second window and
//! requires its OS handle and its surface to be gone. Each check prints one marker line, which
//! the parent requires.
//!
//! Needs a display: on Linux without `DISPLAY` or `WAYLAND_DISPLAY` the child prints a skip
//! mark. A display-less host runs it under `xvfb-run -a`:
//!
//! `xvfb-run -a cargo test -p regia --test extra_window_surface`

use std::process::{Command, ExitCode};

use regia::platform::{LifecycleDrill, Window, WindowHandles, WindowReveal};
use regia::prelude::*;
use regia::render::WindowSurfaces;

const CHILD_ENV: &str = "REGIA_EXTRA_WINDOW_SURFACE_CHILD";
const SKIP_MARK: &str = "extra_window_surface: skipped";
const OPENED_MARK: &str = "extra_window_surface: a window opened during play has a surface";
const CLOSED_MARK: &str = "extra_window_surface: a window closed after a resume has no surface";
const FAILED_MARK: &str = "extra_window_surface: FAILED";

/// Update frames before the second `Window` is spawned (the first resume has made the primary's
/// surface by then).
const SPAWN_FRAME: u32 = 10;
/// The frame that checks the second window's surface and queues the drill.
const OPENED_FRAME: u32 = 20;
/// The frame that despawns the second window (the drill ran at the start of frame 21).
const DESPAWN_FRAME: u32 = 30;
/// The frame that checks the closed window's handle and surface, then exits.
const CLOSED_FRAME: u32 = 40;

fn main() -> ExitCode {
    if regia_core::brand::env_var_os(CHILD_ENV).is_some() {
        child()
    } else {
        parent()
    }
}

fn parent() -> ExitCode {
    // libtest-style arguments (`--list`, filters) from `cargo test`: list ourselves, run otherwise.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--list") {
        println!("extra_window_surface: test");
        return ExitCode::SUCCESS;
    }
    if let Some(filter) = args.iter().find(|a| !a.starts_with('-'))
        && !"extra_window_surface".contains(filter.as_str())
    {
        return ExitCode::SUCCESS;
    }
    let root = regia_test_utils::temp::TempDir::new("extra-window-surface");
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("extra_window_surface: no test executable: {err}");
            return ExitCode::FAILURE;
        }
    };
    let out = Command::new(exe)
        .env(CHILD_ENV, "1")
        .env("REGIA_PROJECT_DIR", root.join("project"))
        .env("XDG_DATA_HOME", root.join("xdg"))
        .env("REGIA_AUDIO", "off")
        .env("REGIA_NO_HIDDEN_THROTTLE", "1")
        .env_remove("REGIA_TELEMETRY")
        .output();
    let out = match out {
        Ok(out) => out,
        Err(err) => {
            eprintln!("extra_window_surface: cannot run the child: {err}");
            return ExitCode::FAILURE;
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stdout.contains(SKIP_MARK) {
        println!("{}", stdout.trim());
        return ExitCode::SUCCESS;
    }
    let passed = out.status.success()
        && !stdout.contains(FAILED_MARK)
        && stdout.contains(OPENED_MARK)
        && stdout.contains(CLOSED_MARK);
    if !passed {
        eprintln!(
            "extra_window_surface: FAILED: the child exited with {:?}",
            out.status.code()
        );
        eprintln!("--- child stdout\n{stdout}\n--- child stderr\n{stderr}");
        return ExitCode::FAILURE;
    }
    println!("{}", stdout.trim());
    println!("test extra_window_surface ... ok");
    ExitCode::SUCCESS
}

fn child() -> ExitCode {
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        println!("{SKIP_MARK}: no display (run under xvfb-run -a)");
        return ExitCode::SUCCESS;
    }
    let exit = regia::run_with(Probe, |app| {
        app.insert_resource(WindowReveal::AtCreation);
    });
    match exit {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}

/// Drives the window steps from `Update`.
struct Probe;

impl Plugin for Probe {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, probe);
    }
}

/// The surface and handle facts one step reads.
type Facts<'w> = (
    Res<'w, WindowSurfaces>,
    Option<Res<'w, WindowHandles>>,
    ResMut<'w, LifecycleDrill>,
);

fn probe(
    mut frame: Local<u32>,
    mut second: Local<Option<Entity>>,
    mut commands: Commands,
    (surfaces, handles, mut drill): Facts<'_>,
    mut exit: MessageWriter<AppExit>,
) {
    *frame += 1;
    let has_handle = |entity: Entity| handles.as_ref().is_some_and(|h| h.get(entity).is_some());
    match *frame {
        SPAWN_FRAME => {
            if surfaces.len() != 1 {
                println!(
                    "{FAILED_MARK}: {} surface(s) before the second window",
                    surfaces.len()
                );
                exit.write(AppExit::Error(std::num::NonZeroU8::MIN));
                return;
            }
            *second = Some(
                commands
                    .spawn(Window {
                        title: "extra_window_surface".into(),
                        logical_size: (320.0, 240.0),
                        ..Window::default()
                    })
                    .id(),
            );
        }
        OPENED_FRAME => {
            let Some(entity) = *second else {
                return;
            };
            if !has_handle(entity) {
                println!("{FAILED_MARK}: the second Window has no OS window");
                exit.write(AppExit::Error(std::num::NonZeroU8::MIN));
                return;
            }
            if surfaces.len() != 2 {
                println!(
                    "{FAILED_MARK}: {} surface(s) with two OS windows opened (a window opened during play has none)",
                    surfaces.len()
                );
                exit.write(AppExit::Error(std::num::NonZeroU8::MIN));
                return;
            }
            println!("{OPENED_MARK}");
            drill.request(1);
        }
        DESPAWN_FRAME => {
            let Some(entity) = *second else {
                return;
            };
            if drill.completed() != 1 || surfaces.len() != 2 {
                println!(
                    "{FAILED_MARK}: after the drill: {} cycle(s) run, {} surface(s)",
                    drill.completed(),
                    surfaces.len()
                );
                exit.write(AppExit::Error(std::num::NonZeroU8::MIN));
                return;
            }
            commands.entity(entity).despawn();
        }
        CLOSED_FRAME => {
            let Some(entity) = *second else {
                return;
            };
            if has_handle(entity) || surfaces.len() != 1 {
                println!(
                    "{FAILED_MARK}: after the despawn: OS handle kept {}, {} surface(s) (the surface keeps the closed window alive)",
                    has_handle(entity),
                    surfaces.len()
                );
                exit.write(AppExit::Error(std::num::NonZeroU8::MIN));
                return;
            }
            println!("{CLOSED_MARK}");
            exit.write(AppExit::Success);
        }
        _ => {}
    }
}
