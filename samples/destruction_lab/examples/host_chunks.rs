// SPDX-License-Identifier: MIT-0
//! A block opens on host ticks. View its cooling faces and tracking sparks with
//! `cargo run -p destruction_lab --example host_chunks`.

use std::process::ExitCode;

use regia::prelude::*;

fn main() -> ExitCode {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins)
        .insert_resource(regia::agent::AgentSettings {
            project_dir: regia::core::manifest_dir::sample_manifest_dir("destruction_lab"),
        });
    if let Err(error) = destruction_lab::host_chunks::install(&mut app) {
        eprintln!("host chunks: {error}");
        return ExitCode::FAILURE;
    }
    match app.run() {
        AppExit::Success => ExitCode::SUCCESS,
        AppExit::Error(code) => ExitCode::from(code.get()),
    }
}
