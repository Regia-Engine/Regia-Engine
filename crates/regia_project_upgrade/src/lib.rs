// SPDX-License-Identifier: MPL-2.0
//! Shared project upgrades (ADR-11497). The editor and CLI compile the same migrators.
//!
//! The migrator, engine-pin, session and key-track modules live in this crate's own folder
//! (ADR-1485: `cargo package` copies only a crate's directory). `regia_cli` re-exports them at
//! their established paths. This workspace-only library has no dependency on that crate.

extern crate self as regia_project_upgrade;

// First: the modules below print through its macros.
#[macro_use]
pub mod console;
pub mod cli_reference;
pub mod distribution;
/// Engine compatibility report helpers shared by the CLI and upgrade service.
pub mod engine;
pub mod key_track;
pub mod session;
#[path = "commands/upgrade_components.rs"]
mod upgrade_components;
#[path = "commands/upgrade_project.rs"]
pub mod upgrade_project;
