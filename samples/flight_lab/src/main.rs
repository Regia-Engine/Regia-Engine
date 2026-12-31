// SPDX-License-Identifier: MIT-0
//! Desktop entry point of `flight_lab`: a window on the lab with the agent protocol on.
//!
//! Flags: `--no-script` leaves the plane parked (brakes set) for an agent to fly; without it
//! [`FlightScript`] takes off, climbs and levels off. `--glider` also releases a glider of plain boxes at
//! 1500 m, and the camera follows it. `--water-strip` opens the lake demonstration.

use flight_lab::{FlightLabPlugin, FlightScript, LabGlider};
use regia::prelude::*;

fn main() -> std::process::ExitCode {
    let scripted = !std::env::args().any(|arg| arg == "--no-script");
    let glider = std::env::args().any(|arg| arg == "--glider");
    let water = std::env::args().any(|arg| arg == "--water-strip");
    let configure = move |app: &mut App| {
        app.insert_resource(WindowSettings {
            window: Window {
                title: "Regia Engine - flight_lab".into(),
                ..Default::default()
            },
        });
        app.insert_resource(regia::agent::AgentSettings {
            project_dir: regia_core::manifest_dir::sample_manifest_dir("flight_lab"),
        });
        if !water && scripted {
            app.insert_resource(FlightScript);
        }
        if !water && glider {
            app.insert_resource(LabGlider);
        }
    };
    let exit = if water {
        regia::run_with(flight_lab::water_strip::WaterStripPlugin, configure)
    } else {
        regia::run_with(FlightLabPlugin, configure)
    };
    match exit {
        AppExit::Success => std::process::ExitCode::SUCCESS,
        AppExit::Error(code) => std::process::ExitCode::from(code.get()),
    }
}
