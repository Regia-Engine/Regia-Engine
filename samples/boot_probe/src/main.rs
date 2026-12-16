// SPDX-License-Identifier: MIT-0
//! Desktop entry point of `boot_probe`.
//!
//! `boot_probe --exit` prints `BOOT_PROBE {json}` (the boot timeline and the warm-up report) once
//! the splash is gone and the scene has drawn, and exits; `--no-splash` measures the path without a splash;
//! `--exit-on-first-present` prints the report at the first swapchain submission;
//! `--swapchain-splash` measures the same artwork presented only after device creation;
//! `--timeout-s N` gives up after N seconds (default 60); `--game` draws the partner-like frame
//! configuration (Desktop Ultra, sky, clouds, volumetric fog); `--profile high|low|deck` picks
//! another render profile for it; `--quality-probe` also runs the first-launch quality probe
//! behind the scene and reports it (ADR-173); `--fullscreen` opens the window borderless
//! fullscreen (the quit then leaves fullscreen first, ADR-188); `--late-scene-s S [--map-mb MB]` is
//! A partner game's order (splash finished with no scene, a UI-only window, a `MB`-sized map spawned at `S`
//! seconds; default 1024 MB) and reports the main-loop intervals after the spawn;
//! `--warm-threads N` runs the shader warm queue with N workers (default: the Boot budget) until
//! the first game frame, for A/B timing. With a late scene, `--scene-prepare` waits for its
//! first presented frame. Packaging builds can add `--record FILE` to save its pipelines.

use std::process::ExitCode;
use std::time::Duration;

use boot_probe::BootProbe;
use regia::prelude::*;

fn main() -> ExitCode {
    // The first boot mark: process age is read from the OS, so this only pins the clock early.
    regia_render::boot::mark_named("main");
    let args: Vec<String> = std::env::args().collect();
    let timeout = args
        .iter()
        .position(|a| a == "--timeout-s")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(60);
    let probe = BootProbe {
        exit: args.iter().any(|a| a == "--exit"),
        exit_on_first_present: args.iter().any(|a| a == "--exit-on-first-present"),
        splash: !args.iter().any(|a| a == "--no-splash"),
        native_present: !args.iter().any(|a| a == "--swapchain-splash"),
        timeout: Duration::from_secs(timeout),
        game: args.iter().any(|a| a == "--game"),
        quality_probe: args.iter().any(|a| a == "--quality-probe"),
        late_scene: args
            .iter()
            .position(|a| a == "--late-scene-s")
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse::<f32>().ok())
            .map(Duration::from_secs_f32),
        map_mb: args
            .iter()
            .position(|a| a == "--map-mb")
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(1024),
        profile: match args
            .iter()
            .position(|a| a == "--profile")
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
        {
            Some("high") => regia_render::RenderProfilePreset::DesktopHigh,
            Some("low") => regia_render::RenderProfilePreset::DesktopLow,
            Some("deck") => regia_render::RenderProfilePreset::Deck,
            _ => regia_render::RenderProfilePreset::DesktopUltra,
        },
    };
    let fullscreen = args.iter().any(|a| a == "--fullscreen");
    let warm_threads = args
        .iter()
        .position(|a| a == "--warm-threads")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<usize>().ok());
    let record_path = args.iter().position(|a| a == "--record");
    let prepare_scene = record_path.is_some() || args.iter().any(|a| a == "--scene-prepare");
    if prepare_scene && probe.late_scene.is_none() {
        eprintln!("--scene-prepare and --record require --late-scene-s");
        return ExitCode::FAILURE;
    }
    let recording = if let Some(index) = record_path {
        let Some(path) = args.get(index + 1) else {
            eprintln!("--record requires an output file");
            return ExitCode::FAILURE;
        };
        match regia_render::prepare::ScenePrepareRecording::new(
            "late_map",
            probe.profile,
            probe.profile.name(),
            path,
        ) {
            Ok(recording) => Some(recording),
            Err(error) => {
                eprintln!("{error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    let exit = regia::run_with(probe, |app| {
        if prepare_scene {
            app.insert_resource(boot_probe::PrepareLateScene);
        }
        if let Some(recording) = recording {
            app.insert_resource(recording);
        }
        if let Some(n) = warm_threads {
            app.insert_resource(regia_render::PipelineWarmQueue::new(n));
        }
        app.insert_resource(WindowSettings {
            window: Window {
                title: "Regia Engine - boot_probe".into(),
                mode: if fullscreen {
                    WindowMode::BorderlessFullscreen
                } else {
                    WindowMode::Windowed
                },
                ..Default::default()
            },
        });
    });
    match exit {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}
