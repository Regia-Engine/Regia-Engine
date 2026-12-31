// SPDX-License-Identifier: MIT-0
//! Desktop and iOS entry point of Regia Companion (`org.regiaengine.companion`).
//!
//! Optional CLI flags for development and automated verification:
//! - `--data-dir DIR`: override the local catalog and staging directory.
//! - `--sink-dir DIR`: override the desktop test-sink directory.
//! - `--receive-uri URI`: start receiving a pairing URI immediately on launch.
//! - `--exit-after-frames N`: exit cleanly after `N` frames (automated smoke runs).

#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::process::ExitCode;

#[cfg(not(target_arch = "wasm32"))]
use companion_app::{APP_NAME, CompanionConfig, CompanionPlugin};
#[cfg(not(target_arch = "wasm32"))]
use regia::prelude::*;

#[cfg(not(target_arch = "wasm32"))]
fn parse_args(args: &[String]) -> Result<CompanionConfig, String> {
    let mut cfg = CompanionConfig::default();
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => {
                i += 1;
                let val = args.get(i).ok_or("--data-dir requires a path")?;
                cfg.data_dir = Some(PathBuf::from(val));
            }
            "--sink-dir" => {
                i += 1;
                let val = args.get(i).ok_or("--sink-dir requires a path")?;
                cfg.desktop_sink_dir = Some(PathBuf::from(val));
            }
            "--receive-uri" => {
                i += 1;
                let val = args.get(i).ok_or("--receive-uri requires a URI")?;
                cfg.initial_uri = Some(val.clone());
            }
            "--exit-after-frames" => {
                i += 1;
                let val = args.get(i).ok_or("--exit-after-frames requires a number")?;
                let frames = val
                    .parse::<u64>()
                    .map_err(|_| "--exit-after-frames must be a positive integer")?;
                cfg.exit_after_frames = Some(frames);
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }
    Ok(cfg)
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let config = match parse_args(&args) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("companion_app: {msg}");
            return ExitCode::from(2);
        }
    };
    let plugin = CompanionPlugin::with_config(config);
    let exit = regia::run_with(plugin, |app| {
        app.insert_resource(WindowSettings {
            window: Window {
                title: APP_NAME.into(),
                logical_size: (430.0, 932.0),
                ..Default::default()
            },
        });
        #[cfg(feature = "agent")]
        app.insert_resource(regia::agent::AgentSettings {
            project_dir: regia::core::manifest_dir::sample_manifest_dir("companion_app"),
        });
    });
    match exit {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {}
