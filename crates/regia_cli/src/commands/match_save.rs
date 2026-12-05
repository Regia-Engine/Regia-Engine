// SPDX-License-Identifier: MPL-2.0
//! `regia match info|verify|upgrade <file>`: the match-save container (spec 123, ADR-10372).
//!
//! `info` prints the header and the seat table. `verify` checks the container. The world load
//! and the version policy need a game hook, so both are reported as not checked. `upgrade`
//! rewrites one file in place. None of these commands loads a world.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use clap::{Args, Subcommand};
use regia_net::match_save::{MatchSaveError, MatchSaveReader, Occupant, SaveKind, SavedPauseKind};

/// The line `verify` prints where a game hook would load the world.
pub const NOT_CHECKED: &str = "not checked: no game hook";

/// `regia match` subcommands.
#[derive(Debug, Subcommand)]
pub enum MatchCommand {
    /// Print the header and the seat table.
    Info(FileArgs),
    /// Check the container. The world load is not checked.
    Verify(FileArgs),
    /// Rewrite one save in place (canonical bytes of this build).
    Upgrade(FileArgs),
}

/// The `.matchsave` file.
#[derive(Debug, Args)]
pub struct FileArgs {
    /// Path of the `.matchsave` file.
    pub file: PathBuf,
}

/// Run one `regia match` subcommand.
pub fn run(command: &MatchCommand) -> Result<()> {
    match command {
        MatchCommand::Info(args) => {
            let reader = load(&args.file)?;
            println!("{}", info_text(&reader)?);
        }
        MatchCommand::Verify(args) => {
            let reader = load(&args.file)?;
            println!("{}", verify_text(&reader));
        }
        MatchCommand::Upgrade(args) => {
            let changed = upgrade_file(&args.file)?;
            if changed {
                println!("upgraded {}", args.file.display());
            } else {
                println!("unchanged {}", args.file.display());
            }
        }
    }
    Ok(())
}

/// Read `path`. An empty path is refused before the file is opened.
pub fn load(path: &Path) -> Result<MatchSaveReader> {
    MatchSaveReader::read(path).map_err(fail)
}

/// Header and seat table, plain text.
pub fn info_text(reader: &MatchSaveReader) -> Result<String> {
    let header = reader.header();
    let mut out = String::new();
    out.push_str(&format!("game {} {}\n", header.game_id, header.game_version));
    out.push_str(&format!(
        "sim {} {}\n",
        sim_tag(&header.sim_tag),
        header.sim_version
    ));
    out.push_str(&format!("engine {}\n", header.engine_version));
    out.push_str(&format!("tick {} hz {}\n", header.tick, header.tick_hz));
    out.push_str(&format!("kind {}\n", kind_name(&header.kind)));
    out.push_str(&format!("label {}\n", header.meta.label));
    out.push_str(&format!("save {}\n", reader.save_id()));
    match &header.paused {
        Some(paused) => out.push_str(&format!(
            "paused {} by {} seat {} at tick {} for {} ticks\n",
            pause_kind(paused.kind),
            paused.by_name,
            seat_of(paused.by_seat),
            paused.at_world_tick,
            paused.paused_ticks
        )),
        None => out.push_str("paused no\n"),
    }
    out.push_str("sections:\n");
    for section in reader.sections() {
        out.push_str(&format!(
            "  {} v{} {}\n",
            section.name,
            section.version,
            section.body.len()
        ));
    }
    out.push_str("seats:\n");
    for seat in reader.seat_records().map_err(fail)? {
        let (occupant, name) = occupant_of(&seat.occupant);
        out.push_str(&format!(
            "  {} team {} {} {}\n",
            seat.seat.0, seat.team, occupant, name
        ));
    }
    Ok(out)
}

/// Container verdict. The world is not loaded.
pub fn verify_text(reader: &MatchSaveReader) -> String {
    format!(
        "container: ok\nsave {}\nworld load: {NOT_CHECKED}\nversion policy: {NOT_CHECKED}\n",
        reader.save_id()
    )
}

/// Rewrite `path` in place. `Ok(true)` when the bytes changed.
pub fn upgrade_file(path: &Path) -> Result<bool> {
    let reader = load(path)?;
    let bytes = reader.to_writer().to_bytes().map_err(fail)?;
    let previous = std::fs::read(path).map_err(|source| {
        fail(MatchSaveError::Io {
            path: path.to_path_buf(),
            source,
        })
    })?;
    if previous == bytes {
        return Ok(false);
    }
    regia_net::match_save::write_atomic(path, &bytes).map_err(fail)?;
    Ok(true)
}

fn fail(error: MatchSaveError) -> anyhow::Error {
    anyhow!("{}: {error}", error.code())
}

fn sim_tag(tag: &[u8; 8]) -> String {
    let end = tag.iter().position(|byte| *byte == 0).unwrap_or(tag.len());
    String::from_utf8_lossy(&tag[..end]).into_owned()
}

fn kind_name(kind: &SaveKind) -> &'static str {
    match kind {
        SaveKind::ServerWorld => "server-world",
        SaveKind::Lockstep { .. } => "lockstep",
    }
}

fn pause_kind(kind: SavedPauseKind) -> &'static str {
    match kind {
        SavedPauseKind::Direct => "direct",
        SavedPauseKind::Granted => "granted",
        SavedPauseKind::Voted => "voted",
        SavedPauseKind::Admin => "admin",
        SavedPauseKind::Loaded => "loaded",
        SavedPauseKind::Engine => "engine",
    }
}

fn seat_of(seat: Option<regia_net::match_save::MatchSeat>) -> String {
    match seat {
        Some(seat) => seat.0.to_string(),
        None => "none".to_owned(),
    }
}

fn occupant_of(occupant: &Occupant) -> (&'static str, String) {
    match occupant {
        Occupant::Human { name, .. } => ("human", name.clone()),
        Occupant::Ai { profile } => ("ai", profile.clone()),
        Occupant::Vacant => ("vacant", String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_agent/tests/fixtures/format-corpus/match-save/v1.matchsave")
    }

    #[test]
    fn info_on_the_fixture_prints_the_header_and_the_seat_table() {
        let reader = load(&fixture()).expect("fixture");
        let text = info_text(&reader).expect("info");
        assert!(text.contains("game g 1"), "{text}");
        assert!(text.contains("sim SIMTEST 1"), "{text}");
        assert!(text.contains("label checkpoint"), "{text}");
        assert!(text.contains("paused direct by Ada seat 1"), "{text}");
        assert!(text.contains("sections:\n"), "{text}");
        assert!(text.contains("  world v1 "), "{text}");
        assert!(text.contains("  pause v1 "), "{text}");
        assert!(text.contains("seats:\n"), "{text}");
        assert!(text.contains("  0 team 0 vacant"), "{text}");
    }

    #[test]
    fn verify_reports_the_container_and_skips_the_world() {
        let reader = load(&fixture()).expect("fixture");
        let text = verify_text(&reader);
        assert!(text.contains("container: ok"), "{text}");
        assert!(text.contains(NOT_CHECKED), "{text}");
        assert!(text.contains("world load: not checked: no game hook"), "{text}");
    }

    #[test]
    fn upgrade_of_the_fixture_is_a_no_op() {
        let dir = regia_test_utils::unique_temp_dir("match-save-upgrade");
        let path = dir.join("v1.matchsave");
        let bytes = std::fs::read(fixture()).expect("read fixture");
        std::fs::write(&path, &bytes).expect("copy");
        assert!(!upgrade_file(&path).expect("upgrade"));
        assert_eq!(std::fs::read(&path).expect("reread"), bytes);
    }

    #[test]
    fn an_empty_path_is_match_save_io() {
        let error = load(Path::new("")).expect_err("empty");
        let text = error.to_string();
        assert!(text.starts_with("match_save_io"), "{text}");
        assert!(text.contains("path is empty"), "{text}");
    }
}
