// SPDX-License-Identifier: MIT-0
//! Desktop entry point of `fps_kit` (ADR-16614).
//!
//! Flags: `--headless` (run without opening a window), `--exit-after-frames N`.

use std::process::ExitCode;

#[cfg(not(target_os = "android"))]
use fps_kit::FpsKitSample;
#[cfg(not(target_os = "android"))]
use regia::prelude::*;

#[cfg(not(target_os = "android"))]
#[derive(Resource, Clone, Copy, Default)]
struct ExitPlan {
    exit_after_frames: u64,
}

#[cfg(not(target_os = "android"))]
fn check_exit(time: Res<Time>, plan: Res<ExitPlan>, mut exit: MessageWriter<AppExit>) {
    if plan.exit_after_frames > 0 && time.frame_count() + 1 >= plan.exit_after_frames {
        exit.write(AppExit::Success);
    }
}

#[cfg(not(target_os = "android"))]
fn parse_u64_flag(args: &[String], name: &str) -> Result<Option<u64>, String> {
    match args.iter().position(|a| a == name) {
        None => Ok(None),
        Some(i) => match args.get(i + 1).map(|v| v.parse::<u64>()) {
            Some(Ok(n)) => Ok(Some(n)),
            _ => Err(format!("{name} requires an integer")),
        },
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "android")]
    {
        ExitCode::SUCCESS
    }
    #[cfg(not(target_os = "android"))]
    {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let headless = args.iter().any(|a| a == "--headless");
        let exit_after_frames = match parse_u64_flag(&args, "--exit-after-frames") {
            Ok(Some(n)) => n,
            Ok(None) => 0,
            Err(err) => {
                eprintln!("fps_kit: {err}");
                return ExitCode::from(2);
            }
        };

        let mut app = App::new();
        if headless {
            app.add_plugins((
                MinimalPlugins,
                regia_render::RenderPlugin { headless: true },
                FpsKitSample,
            ))
            .insert_resource(TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_millis(16),
            ));
            app.world_mut().spawn(regia_platform::PrimaryWindow);
            let frames = if exit_after_frames > 0 {
                exit_after_frames
            } else {
                30
            };
            for _ in 0..frames {
                app.update();
            }
            return ExitCode::SUCCESS;
        }

        app.insert_resource(ExitPlan { exit_after_frames })
            .add_plugins((DefaultPlugins, FpsKitSample))
            .add_systems(Last, check_exit);
        app.run();
        ExitCode::SUCCESS
    }
}
