// SPDX-License-Identifier: MPL-2.0
//! `regia voxel hash|replay`: the `.voxfield` file and the `VXOL` op log (spec 122 § 15, ADR-16833).
//!
//! Both commands print fixed text without paths, times or host names, so two machines that agree print the same
//! bytes and the output can be compared with `diff`.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use clap::{Args, Subcommand};
use regia_voxel_core::{OpLog, VoxelField, replay};

/// `regia voxel` subcommands.
#[derive(Debug, Subcommand)]
pub enum VoxelCommand {
    /// Print a field's hash, its brick counts and the memory it takes.
    Hash(HashArgs),
    /// Apply an op log to a field and print the result's hash and state term.
    Replay(ReplayArgs),
}

/// The file `hash` reads.
#[derive(Debug, Args)]
pub struct HashArgs {
    /// The `.voxfield` file.
    pub file: PathBuf,
}

/// The files `replay` reads.
#[derive(Debug, Args)]
pub struct ReplayArgs {
    /// The `.voxfield` file the log starts from.
    pub base: PathBuf,
    /// The `VXOL` op log.
    pub log: PathBuf,
    /// Worker threads per op. The result is the same for every value.
    // An op starts one scoped thread per run, so the bound keeps a typing error from asking the OS for thousands.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=64))]
    pub threads: u8,
}

/// Run one `regia voxel` subcommand.
pub fn run(command: &VoxelCommand) -> Result<()> {
    match command {
        VoxelCommand::Hash(args) => print!("{}", hash_text(&load(&args.file)?)),
        VoxelCommand::Replay(args) => {
            let base = load(&args.base)?;
            let log = OpLog::decode(&read(&args.log)?)
                .map_err(|error| anyhow!("{}: {}: {error}", error.code(), args.log.display()))?;
            let threads = NonZeroUsize::new(usize::from(args.threads)).unwrap_or(NonZeroUsize::MIN);
            let field = replay(&base, &log, threads).map_err(|error| anyhow!("{}: {error}", error.code()))?;
            print!("{}", replay_text(&field));
        }
    }
    Ok(())
}

fn read(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("read {}", path.display()))
}

fn load(path: &Path) -> Result<VoxelField> {
    VoxelField::decode(&read(path)?).map_err(|error| anyhow!("{}: {}: {error}", error.code(), path.display()))
}

fn hash_line(field: &VoxelField) -> String {
    format!(
        "field_hash {}\n",
        blake3::Hash::from_bytes(field.field_hash()).to_hex()
    )
}

/// The hash, one line per volume, then the resident bytes.
fn hash_text(field: &VoxelField) -> String {
    let mut out = hash_line(field);
    for (volume, counts) in field.brick_counts() {
        out.push_str(&format!(
            "volume {} air {} solid {} dense {}\n",
            volume.0, counts.air, counts.solid, counts.dense
        ));
    }
    out.push_str(&format!("resident_bytes {}\n", field.resident_bytes()));
    out
}

fn replay_text(field: &VoxelField) -> String {
    format!("{}state_term {:016x}\n", hash_line(field), field.state_term())
}
