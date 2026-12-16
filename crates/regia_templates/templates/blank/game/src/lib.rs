// SPDX-License-Identifier: MIT-0
//! {{name}} gameplay.

use regia::prelude::*;

/// The blank template's game plugin.
///
/// It adds no systems; a release build quits fast (`ExitMode::Fast`). Play-in-editor still
/// simulates the open level with the engine's built-in systems. Scripts registered at
/// `REGIA:SCRIPTS` are project modules.
pub struct Game;

impl Plugin for Game {
    fn build(&self, app: &mut App) {
        // Release and shipping builds quit fast: the window hides at once, saves and the pipeline
        // cache flush inside a bounded budget, and the process ends without tearing the world down.
        // Debug builds keep the clean exit, whose ordered teardown tests and leak checks read.
        if cfg!(not(debug_assertions)) {
            app.insert_resource(regia::platform::ExitMode::Fast);
        }
    }
}

// REGIA:SCRIPTS
