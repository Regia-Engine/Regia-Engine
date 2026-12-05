// SPDX-License-Identifier: MPL-2.0
//! A game whose quit runs into a slow drop (ADR-10973): the clean exit's windows-first teardown.
//! `cargo run -p regia --example slow_drop_exit -- --hold-ms 15000 --exit-after-frames 120`
//!
//! One resource's `Drop` blocks for `--hold-ms` (the way a game that waits for a child process
//! or a network flush in a destructor does). After `--exit-after-frames` frames the game asks
//! for the clean exit. Watch the log: the window is hidden as the exit starts (`regia exit: 1
//! window(s) hidden`, ADR-11044), the slow drop is named while it runs (`regia exit: still
//! dropping ...`), and the teardown runs to its end, as the engine's default does (a drop may be a
//! save). `--deadline-ms 2000` opts in to `CleanExitSettings::world_drop_deadline`: the end of the
//! process then stops the teardown after 2 s with a failure code (5). `--no-hide` keeps the window
//! on screen for the whole teardown, as before ADR-10973.

use std::process::ExitCode;
use std::time::Duration;

use regia::prelude::*;

/// Blocks in its drop, like a destructor that waits for a child process.
#[derive(Resource)]
struct SlowDrop(Duration);

impl Drop for SlowDrop {
    fn drop(&mut self) {
        eprintln!(
            "slow_drop_exit: SlowDrop::drop holds for {} ms",
            self.0.as_millis()
        );
        std::thread::sleep(self.0);
        eprintln!("slow_drop_exit: SlowDrop::drop done");
    }
}

#[derive(Resource)]
struct ExitAfter(u64);

fn exit_after(limit: Res<ExitAfter>, time: Res<Time>, mut exit: MessageWriter<AppExit>) {
    if time.frame_count() == limit.0 {
        eprintln!("slow_drop_exit: {} frames done, exiting", limit.0);
        exit.write(AppExit::Success);
    }
}

struct SlowDropGame {
    hold: Duration,
    frames: u64,
}

impl Plugin for SlowDropGame {
    fn build(&self, app: &mut App) {
        app.insert_resource(SlowDrop(self.hold))
            .insert_resource(ExitAfter(self.frames))
            .add_systems(Update, exit_after);
    }
}

fn number(args: &[String], name: &str, default: u64) -> Result<u64, String> {
    match args.iter().position(|a| a == name) {
        None => Ok(default),
        Some(i) => args
            .get(i + 1)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("{name} needs a number")),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let parsed = (
        number(&args, "--hold-ms", 15_000),
        number(&args, "--exit-after-frames", 120),
        number(&args, "--deadline-ms", 0),
    );
    let (hold, frames, deadline) = match parsed {
        (Ok(h), Ok(f), Ok(d)) => (h, f, d),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            eprintln!("slow_drop_exit: {e}");
            return ExitCode::from(2);
        }
    };
    let game = SlowDropGame {
        hold: Duration::from_millis(hold),
        frames,
    };
    let hide = !args.iter().any(|a| a == "--no-hide");
    let exit = regia::run_with(game, move |app| {
        app.insert_resource(regia::platform::CleanExitSettings {
            hide_windows: hide,
            world_drop_deadline: (deadline > 0).then(|| Duration::from_millis(deadline)),
            ..Default::default()
        });
    });
    match exit {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}
