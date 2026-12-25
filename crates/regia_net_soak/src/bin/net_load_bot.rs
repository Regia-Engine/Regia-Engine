// SPDX-License-Identifier: MPL-2.0
//! `net_load_bot`: N headless `regia_net` clients for stress-test rehearsals (ADR-16178).
//!
//! Connects only to the address given on the command line (default `127.0.0.1:7777`), resolves no
//! host names, warns when the target is not loopback or private, and sends nothing anywhere else.
//! `--procs N` spreads the bots over N child processes of itself and merges their summaries.
//! See `book/user-guide/stress-test-rehearsal.md`.

use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use regia_net::prelude::*;
use regia_net_soak::load::addr::bind_for;
use regia_net_soak::load::config::USAGE;
use regia_net_soak::load::fleet::{FLEET_SUMMARY_KIND, FLEET_SUMMARY_VERSION};
use regia_net_soak::load::{
    BotSocket, Fleet, FleetSummary, LoadConfig, LoadGame, ProcessFlags, read_rss, shard_bots, target_warning,
};

/// How long the bot waits for `--code-file` to appear.
const CODE_FILE_WAIT_MS: u64 = 10_000;
/// How long after the run's end the bot keeps flushing goodbyes before it gives up.
const END_GRACE_MS: u64 = 2_000;

fn read_file(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

fn join_code(cfg: &LoadConfig) -> Result<Option<String>, String> {
    if cfg.relay.addr.is_empty() {
        return Ok(None);
    }
    if !cfg.relay.code.is_empty() {
        return Ok(Some(cfg.relay.code.clone()));
    }
    if cfg.relay.code_file.is_empty() {
        return Err("a relay run needs --code or --code-file".to_owned());
    }
    let start = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&cfg.relay.code_file) {
            let code = text.trim();
            if !code.is_empty() {
                return Ok(Some(code.to_owned()));
            }
        }
        if start.elapsed() >= Duration::from_millis(CODE_FILE_WAIT_MS) {
            return Err(format!("no join code in {} after 10 s", cfg.relay.code_file));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The flags a child process gets: the parent's, without `--procs`, `--summary`, `--code-file`
/// and `--quiet` (the parent resolves and passes the code itself).
fn child_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--procs" | "--summary" | "--code-file" | "--code" | "--shard" => i += 2,
            "--quiet" => i += 1,
            _ => {
                out.push(args[i].clone());
                i += 1;
            }
        }
    }
    out
}

/// Reads one child's summary, refusing a file that is not a `net_load_bot` summary of this version.
fn read_part(path: &std::path::Path) -> Result<FleetSummary, String> {
    let part: FleetSummary = serde_json::from_str(&read_file(&path.to_string_lossy())?)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if part.kind != FLEET_SUMMARY_KIND || part.version != FLEET_SUMMARY_VERSION {
        return Err(format!(
            "{}: summary kind {:?} version {}, expected {FLEET_SUMMARY_KIND:?} version \
             {FLEET_SUMMARY_VERSION}",
            path.display(),
            part.kind,
            part.version
        ));
    }
    Ok(part)
}

/// Runs the shards as child processes and merges their summaries. A shard that fails is reported
/// in the second value and counted in the summary's `processes_failed` and `bots_unreported`, so
/// the other shards' measurements are still written; `None` when no shard produced a summary.
fn run_parent(
    cfg: &LoadConfig,
    args: &[String],
    code: Option<&str>,
) -> Result<(Option<FleetSummary>, Vec<String>), String> {
    let exe = std::env::current_exe().map_err(|e| format!("own path: {e}"))?;
    let procs = cfg.procs.clamp(1, cfg.bots.max(1));
    let dir = std::env::temp_dir();
    let base = child_args(args);
    let mut children = Vec::new();
    for k in 0..procs {
        let path = dir.join(format!("net_load_bot-{}-{k}.json", std::process::id()));
        let mut cmd = Command::new(&exe);
        cmd.args(&base)
            .arg("--shard")
            .arg(format!("{k}/{procs}"))
            .arg("--summary")
            .arg(&path)
            .arg("--quiet");
        if let Some(code) = code {
            cmd.arg("--code").arg(code);
        }
        children.push((k, cmd.spawn(), path));
    }
    let mut parts = Vec::new();
    let mut failed = Vec::new();
    let mut failed_bots = 0;
    for (k, child, path) in children {
        let status = child.and_then(|mut c| c.wait());
        let outcome = match status {
            Err(e) => Err(format!("shard {k}: {e}")),
            Ok(s) if !s.success() => Err(format!("shard {k} exited with {s}")),
            Ok(_) => read_part(&path).map_err(|e| format!("shard {k}: {e}")),
        };
        match outcome {
            Ok(part) => parts.push(part),
            Err(e) => {
                failed.push(e);
                failed_bots += shard_bots(cfg.bots, (k, procs));
            }
        }
        let _ = std::fs::remove_file(&path);
    }
    if parts.is_empty() {
        return Ok((None, failed));
    }
    let mut summary = FleetSummary::merge(&parts);
    summary.add_failed_processes(failed.len() as u32, failed_bots);
    Ok((Some(summary), failed))
}

fn run_fleet(cfg: &LoadConfig, shard: (u32, u32), code: Option<&str>) -> Result<FleetSummary, String> {
    let fleet_cfg = cfg.fleet(shard, code)?;
    let input = cfg.inputs()?;
    let target = fleet_cfg.route.target();
    let bind = bind_for(target);
    let factory = Box::new(move |_bot: u32| -> std::io::Result<BotSocket> {
        Ok(Box::new(UdpTransport::bind(bind)?) as BotSocket)
    });
    let duration_ms = fleet_cfg.duration_ms;
    let mut fleet: Fleet<LoadGame, _> = Fleet::new(fleet_cfg, input, factory);
    let start = Instant::now();
    let mut ended = false;
    let mut last_progress = 0;
    let end_ms = loop {
        let now = start.elapsed().as_millis() as u64;
        if !ended && now >= duration_ms {
            fleet.end(now);
            ended = true;
        }
        fleet.step(now);
        if ended && (fleet.is_finished() || now >= duration_ms + END_GRACE_MS) {
            break now;
        }
        if shard.1 <= 1 && now >= last_progress + 5_000 {
            last_progress = now;
            println!("t={:.0}s connected={}", now as f64 / 1000.0, fleet.connected());
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let mut summary = fleet.summary(end_ms.min(duration_ms));
    summary.rss = read_rss().into_iter().collect();
    Ok(summary)
}

fn run(args: &[String]) -> Result<(), String> {
    let (cfg, flags): (LoadConfig, ProcessFlags) = LoadConfig::default().apply_args(args, &read_file)?;
    // Check everything (target, crypto, key, input) before a socket is opened or a child spawned.
    let probe = cfg.fleet((0, 1), Some("AAAAAA"))?;
    cfg.inputs()?;
    let mut warnings = Vec::new();
    if let Some(w) = target_warning(probe.route.target()) {
        eprintln!("net_load_bot: warning: {w}");
        warnings.push(w);
    }
    let code = join_code(&cfg)?;
    let (summary, failed) = match flags.shard {
        Some(shard) => (Some(run_fleet(&cfg, shard, code.as_deref())?), Vec::new()),
        None if cfg.procs > 1 => run_parent(&cfg, args, code.as_deref())?,
        None => (Some(run_fleet(&cfg, (0, 1), code.as_deref())?), Vec::new()),
    };
    let Some(mut summary) = summary else {
        return Err(format!("every bot process failed: {}", failed.join("; ")));
    };
    summary.warnings = warnings;
    if !flags.quiet {
        println!("{}", summary.table());
    }
    if let Some(path) = &flags.summary {
        let json = serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?;
        std::fs::write(path, json).map_err(|e| format!("write {path}: {e}"))?;
        if !flags.quiet {
            println!("summary: {path}");
        }
    }
    if !failed.is_empty() {
        // The partial summary is written above; the run still fails.
        return Err(format!(
            "{} of {} bot processes failed ({} bots unreported): {}",
            failed.len(),
            summary.processes + summary.processes_failed,
            summary.bots_unreported,
            failed.join("; ")
        ));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("net_load_bot: {e}");
            ExitCode::from(2)
        }
    }
}
