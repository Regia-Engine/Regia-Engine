// SPDX-License-Identifier: MIT-0
//! Desktop entry point of `audio_lab`.
//!
//! `audio_lab` runs the guided tour in a window (default). `--headless` runs the same tour on the
//! offline audio backend with deterministic 60 Hz steps and no window; `--exit-after-frames N`
//! caps any run's length for automated smoke tests. `--project <dir>` adds the DSP page: the
//! bus tree from `<dir>/config/audio.ron` and the DSP graph from `<dir>/config/audio_graph.ron`.

use std::process::ExitCode;
use std::time::Duration;

use audio_lab::dsp_page::{DspPage, DspPagePlugin, project_bus_layout};
use audio_lab::{AudioLabPlugin, ExitAfterFrames, ExitAfterTour};
use regia::prelude::*;
use regia_audio::{Audio, AudioSettings, BusLayout};

/// Puts the project's bus tree on the mixer in a windowed run. `run_with` adds
/// `regia::DefaultPlugins` (which builds the mixer) before the lab's plugins, so the tree goes
/// onto the existing mixer; without a mixer yet it goes into `AudioSettings` for the build.
struct ProjectBuses(Option<BusLayout>);

impl Plugin for ProjectBuses {
    fn build(&self, app: &mut App) {
        let Some(buses) = &self.0 else {
            return;
        };
        if let Some(mut audio) = app.world_mut().get_resource_mut::<Audio>() {
            if let Err(error) = audio.set_bus_layout(buses.clone()) {
                warn!(target: "audio_lab", %error, "project bus tree refused; the default tree stays");
            }
        } else {
            app.insert_resource(AudioSettings {
                buses: buses.clone(),
                ..AudioSettings::default()
            });
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let headless = args.iter().any(|a| a == "--headless");
    let exit_after = args
        .iter()
        .position(|a| a == "--exit-after-frames")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<u64>().ok());
    let project = args
        .iter()
        .position(|a| a == "--project")
        .and_then(|i| args.get(i + 1))
        .map(std::path::PathBuf::from);
    let buses = match project.as_deref().map(project_bus_layout).transpose() {
        Ok(buses) => buses,
        Err(error) => {
            eprintln!("audio_lab: {error}");
            return ExitCode::FAILURE;
        }
    };

    if headless {
        // A minimal subscriber so the scenario log reaches the console (run_with normally does
        // this; the headless mode builds its own app). RUST_LOG overrides; default info.
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .try_init();

        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)))
            .insert_resource(AudioSettings {
                headless: true,
                buses: buses.unwrap_or_else(BusLayout::default_tree),
                ..AudioSettings::default()
            })
            .insert_resource(ExitAfterTour)
            .add_plugins(AudioLabPlugin { auto_advance: true });
        // `App::run` consumes the app: the page's counts are copied out each frame for the
        // exit log.
        let counts = std::sync::Arc::new(std::sync::Mutex::new(None::<(u64, u64)>));
        if let Some(root) = project {
            app.add_plugins(DspPagePlugin { root });
            let shared = std::sync::Arc::clone(&counts);
            app.add_systems(Last, move |page: Option<Res<DspPage>>| {
                if let (Some(page), Ok(mut slot)) = (page, shared.lock()) {
                    *slot = Some((page.bus_level_moves, page.steps));
                }
            });
        }
        if let Some(frames) = exit_after {
            app.insert_resource(ExitAfterFrames(frames));
        }
        let exit = app.run();
        if let Some((moves, steps)) = counts.lock().ok().and_then(|slot| *slot) {
            info!(target: "audio_lab", "dsp page: {moves} bus level moves in {steps} frames");
        }
        match exit {
            AppExit::Success => ExitCode::SUCCESS,
            AppExit::Error(code) => ExitCode::from(code.get()),
        }
    } else {
        let lab = (ProjectBuses(buses), AudioLabPlugin { auto_advance: true });
        let exit = regia::run_with(lab, move |app| {
            if let Some(root) = project {
                app.add_plugins(DspPagePlugin { root });
            }
            app.insert_resource(WindowSettings {
                window: Window {
                    title: "Regia Engine - audio_lab".into(),
                    ..Default::default()
                },
            });
            if let Some(frames) = exit_after {
                app.insert_resource(ExitAfterFrames(frames));
            }
        });
        match exit {
            AppExit::Success => ExitCode::SUCCESS,
            AppExit::Error(code) => ExitCode::from(code.get()),
        }
    }
}
