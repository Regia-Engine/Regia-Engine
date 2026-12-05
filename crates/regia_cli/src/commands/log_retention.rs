// SPDX-License-Identifier: MPL-2.0
//! `regia log status|inspect|prune-preview|prune`: peer-log retention (ADR-8552).
//!
//! The commands read `log-retention.project.ron` and `log-retention.host.ron` in the log root.
//! Prune deletes only completed inactive sessions this logger owns. A live lease, a session
//! without `clean`, export evidence, `unclean-*` reports, `pending-*` staging, unknown files
//! and symlinks stay on disk.

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use clap::{Args, Subcommand};
use regia_core::log::session::{
    RetentionPolicy, effective_policy, inspect_sessions, prune, prune_preview, retention_status,
};

/// `regia log` subcommands.
#[derive(Debug, Subcommand)]
#[command(rename_all = "kebab-case")]
pub enum LogCommand {
    /// Caps, owned sessions and whether the root scan finished.
    Status(LogRootArgs),
    /// Classify owned session directories. `--session` filters by id or directory name.
    Inspect(LogInspectArgs),
    /// Sessions an explicit prune would remove. Deletes nothing.
    PrunePreview(LogRootArgs),
    /// Remove eligible sessions. Needs a person or a granted `edit_scene` agent call.
    Prune(LogRootArgs),
}

/// Shared `regia log` arguments.
#[derive(Debug, Args)]
pub struct LogRootArgs {
    /// Peer-log root directory.
    #[arg(long)]
    pub root: PathBuf,
    /// Print the report as JSON.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// `regia log inspect` arguments.
#[derive(Debug, Args)]
pub struct LogInspectArgs {
    /// Peer-log root directory.
    #[arg(long)]
    pub root: PathBuf,
    /// Session id or `<session>-peer<id>` directory name.
    #[arg(long)]
    pub session: Option<String>,
    /// Print the report as JSON.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

fn policy(root: &std::path::Path) -> Result<(RetentionPolicy, String)> {
    effective_policy(root, RetentionPolicy::default()).map_err(|error| {
        anyhow!(
            "{}: {error}",
            if error.kind() == std::io::ErrorKind::InvalidData {
                "retention_io"
            } else if error.kind() == std::io::ErrorKind::NotFound {
                "retention_root"
            } else {
                "retention_io"
            }
        )
    })
}

fn require_dir(root: &std::path::Path) -> Result<()> {
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(anyhow!(
            "retention_root: {root} is not a directory",
            root = root.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(anyhow!("retention_root: {} does not exist", root.display()))
        }
        Err(error) => Err(anyhow!("retention_io: {error}")),
    }
}

/// The text a `regia log` command prints, plus a refusal that still has a report.
///
/// # Errors
///
/// `retention_root` when `--root` is missing or not a directory. `retention_io` on a
/// read or overlay error. `retention_not_owned` when `--session` matches nothing this
/// logger owns. `scan_incomplete` when the scan budget stops the listing. `retention_refused`
/// when an explicit prune still leaves preserved evidence over the cap.
pub fn output(command: &LogCommand) -> Result<String> {
    match command {
        LogCommand::Status(args) => {
            require_dir(&args.root)?;
            let status = retention_status(&args.root, RetentionPolicy::default())
                .map_err(|error| anyhow!("retention_io: {error}"))?;
            let text = if args.json {
                serde_json::to_string_pretty(&status)?
            } else {
                format!(
                    "layer={}\nowned_sessions={}\ntotal_bytes={}\nscan_complete={}\nentries_visited={}\nnames_retained={}\nmax_sessions={}\nmax_total_bytes={}\nmax_file_bytes={}\nmax_line_bytes={}\nmax_scan_entries={}",
                    status.layer,
                    status.owned_sessions,
                    status.total_bytes,
                    status.scan_complete,
                    status.entries_visited,
                    status.names_retained,
                    status.policy.max_sessions,
                    status.policy.max_total_bytes,
                    status.policy.max_file_bytes,
                    status.policy.max_line_bytes,
                    status.policy.max_scan_entries,
                )
            };
            if !status.scan_complete {
                return Err(anyhow!(
                    "scan_incomplete: classified {n} entries",
                    n = status.entries_visited
                ));
            }
            Ok(text)
        }
        LogCommand::Inspect(args) => {
            require_dir(&args.root)?;
            let (pol, _) = policy(&args.root)?;
            let status = retention_status(&args.root, RetentionPolicy::default())
                .map_err(|error| anyhow!("retention_io: {error}"))?;
            if !status.scan_complete {
                return Err(anyhow!(
                    "scan_incomplete: classified {n} entries",
                    n = status.entries_visited
                ));
            }
            let rows = inspect_sessions(&args.root, args.session.as_deref(), &pol)
                .map_err(|error| anyhow!("retention_io: {error}"))?;
            if args.session.is_some() && rows.is_empty() {
                return Err(anyhow!(
                    "retention_not_owned: session is not an owned peer-log directory"
                ));
            }
            if args.json {
                return Ok(serde_json::to_string_pretty(&rows)?);
            }
            if rows.is_empty() {
                return Ok("no owned sessions".to_owned());
            }
            let mut lines = Vec::new();
            for row in rows {
                lines.push(format!(
                    "{} peer={} clean={} live={} export={} eligible={} bytes={}",
                    row.name, row.peer, row.clean, row.live, row.export, row.eligible, row.bytes
                ));
            }
            Ok(lines.join("\n"))
        }
        LogCommand::PrunePreview(args) => print_prune(args, false),
        LogCommand::Prune(args) => print_prune(args, true),
    }
}

fn print_prune(args: &LogRootArgs, apply: bool) -> Result<String> {
    require_dir(&args.root)?;
    let (pol, _) = policy(&args.root)?;
    let report = if apply {
        prune(&args.root, pol)
    } else {
        prune_preview(&args.root, pol)
    }
    .map_err(|error| anyhow!("retention_io: {error}"))?;
    let text = if args.json {
        serde_json::to_string_pretty(&report)?
    } else {
        format!(
            "deleted={}\ndeleted_bytes={}\ndeleted_names={}\nskipped_live={}\nskipped_unclean={}\nskipped_export={}\nskipped_unknown={}\nentries_visited={}\nnames_retained={}\nscan_complete={}\nrefused={}\neligible_order={}",
            report.deleted,
            report.deleted_bytes,
            report.deleted_names.join(","),
            report.skipped_live,
            report.skipped_unclean,
            report.skipped_export,
            report.skipped_unknown,
            report.entries_visited,
            report.names_retained,
            report.scan_complete,
            report.refused,
            report.eligible_order.join(","),
        )
    };
    if !report.scan_complete {
        return Err(anyhow!(
            "scan_incomplete: classified {n} entries and deleted nothing",
            n = report.entries_visited
        ));
    }
    if apply && report.refused {
        return Err(anyhow!(
            "retention_refused: preserved evidence still exceeds the cap after {} eligible deletes",
            report.deleted
        ));
    }
    Ok(text)
}

/// Runs a `regia log` command.
///
/// # Errors
///
/// As [`output`]. A `scan_incomplete` or `retention_refused` result prints nothing: the
/// error names the code. Pass `--json` on a complete scan to print the report.
pub fn run(command: &LogCommand) -> Result<()> {
    println!("{}", output(command)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::log::session::{PeerLog, SessionOptions};
    use regia_test_utils::unique_temp_dir;

    #[test]
    fn status_of_an_empty_root_is_the_default_layer() {
        let root = unique_temp_dir("cli-log-status");
        let text = output(&LogCommand::Status(LogRootArgs {
            root: root.clone(),
            json: true,
        }))
        .expect("status");
        assert!(text.contains("\"layer\": \"default\""), "{text}");
        assert!(text.contains("\"max_sessions\": 128"), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn preview_does_not_delete_a_finished_session() {
        let root = unique_temp_dir("cli-log-preview");
        let log = PeerLog::create(&root, "001", 0, SessionOptions::default()).expect("create");
        log.finish().expect("finish");
        let dir = log.directory().to_owned();
        drop(log);
        let text = output(&LogCommand::PrunePreview(LogRootArgs {
            root: root.clone(),
            json: false,
        }))
        .expect("preview");
        assert!(text.contains("deleted=0"), "{text}");
        assert!(dir.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_root_is_retention_root() {
        let missing = unique_temp_dir("cli-log-missing");
        let _ = std::fs::remove_dir_all(&missing);
        let error = output(&LogCommand::Status(LogRootArgs {
            root: missing,
            json: false,
        }))
        .expect_err("missing root");
        assert!(error.to_string().contains("retention_root"), "{error}");
    }
}
