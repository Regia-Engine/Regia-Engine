// SPDX-License-Identifier: MPL-2.0
//! Maker controls for the project's assistant seat.
use clap::{Args, Subcommand};
use std::path::PathBuf;

/// Project configuration commands.
#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Set how much an assistant may do: drive, assist or off.
    Seat(SeatArgs),
}

/// Terminal seat selection.
#[derive(Debug, Args)]
pub struct SeatArgs {
    /// Seat: drive, assist or off.
    pub mode: String,
    /// Project folder.
    #[arg(long, default_value = ".")]
    pub project: PathBuf,
}

/// Applies the maker's terminal choice, including raising the seat.
pub fn run(command: &ProjectCommand) -> anyhow::Result<()> {
    let ProjectCommand::Seat(args) = command;
    let seat = regia_agent::seat::Seat::parse(&args.mode).map_err(|e| anyhow::anyhow!("{}", e.message))?;
    regia_agent::seat::write(&args.project, seat).map_err(|e| anyhow::anyhow!("{}", e.message))?;
    println!("Agent seat: {}", seat.as_str());
    Ok(())
}
