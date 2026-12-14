// SPDX-License-Identifier: MPL-2.0
//! `net_pair_soak`: runs or judges a real-process pair soak (ADR-11221, `regia_net_soak::pair`).
//!
//! ```text
//! net_pair_soak local --seats <n> --ticks <t> --out <dir> [--pair <name>] [--mix <mix>] [--crash-seat <i> --crash-at <tick>]
//! net_pair_soak judge --pair <name> --seats <n> --ticks <t> --out <dir> --host-log <file> --seat-log <i>:<host>:<file> ...
//! ```
//!
//! `local` starts one `lockstep_bot` host and `--seats` seat processes on loopback UDP (the bot is
//! the sibling of this executable), waits for every process to exit, judges and writes
//! `result.json` and `summary.md` into `--out`. `--pair` defaults to `local`.
//!
//! `judge` reads the output of a run across machines: each log is a process's standard output
//! with a last line `exit <code>` appended by the runner (missing: the code was not collected,
//! which counts as a crash). The runner script in `book/agents/net-soak.md` shows a run.
//!
//! Both print the summary and exit 0 when the pair passed, 1 when a bar failed (a crash, a
//! divergence, a short run, too few agreed checkpoints) and 2 when the harness itself failed.

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use regia_net_soak::pair::{self, PairResult, SeatRun};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn args_of(args: &[String], name: &str) -> Vec<String> {
    args.iter()
        .enumerate()
        .filter(|(_, a)| *a == name)
        .filter_map(|(i, _)| args.get(i + 1).cloned())
        .collect()
}

fn number(args: &[String], name: &str) -> Result<u64, String> {
    arg(args, name)
        .ok_or(format!("{name} is required"))?
        .parse()
        .map_err(|e| format!("{name}: {e}"))
}

/// The exit code from the runner's last `exit <code>` line.
fn exit_line(log: &str) -> Option<i32> {
    log.lines()
        .rev()
        .find_map(|l| l.trim_end().strip_prefix("exit "))
        .and_then(|code| code.trim().parse().ok())
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn finish(out: &Path, result: &PairResult) -> Result<bool, String> {
    pair::write_report(out, result).map_err(|e| format!("{}: {e}", out.display()))?;
    print!("{}", pair::summary(result));
    Ok(result.pass)
}

fn judge(args: &[String]) -> Result<bool, String> {
    let name = arg(args, "--pair").ok_or("--pair is required")?;
    let seats = u16::try_from(number(args, "--seats")?).map_err(|e| format!("--seats: {e}"))?;
    let ticks = number(args, "--ticks")?;
    let out = PathBuf::from(arg(args, "--out").ok_or("--out is required")?);
    let host_log = read(Path::new(
        &arg(args, "--host-log").ok_or("--host-log is required")?,
    ))?;
    let mut runs = Vec::new();
    for spec in args_of(args, "--seat-log") {
        let mut parts = spec.splitn(3, ':');
        let (Some(seat), Some(host), Some(file)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("--seat-log {spec}: expected <seat>:<host>:<file>"));
        };
        let seat: u16 = seat.parse().map_err(|e| format!("--seat-log {spec}: {e}"))?;
        let log = read(Path::new(file))?;
        runs.push(SeatRun {
            seat,
            host: host.to_string(),
            exit: exit_line(&log),
            report: pair::parse_seat(&log),
        });
    }
    let result = pair::judge(
        &name,
        ticks,
        seats,
        exit_line(&host_log),
        pair::parse_host(&host_log),
        runs,
    );
    finish(&out, &result)
}

fn bot_path() -> Result<PathBuf, String> {
    let me = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let bot = me.with_file_name(format!("lockstep_bot{}", std::env::consts::EXE_SUFFIX));
    if bot.is_file() {
        Ok(bot)
    } else {
        Err(format!(
            "{} not found (build the lockstep_bot binary)",
            bot.display()
        ))
    }
}

fn local(args: &[String]) -> Result<bool, String> {
    let name = arg(args, "--pair").unwrap_or_else(|| "local".to_string());
    let seats = u16::try_from(number(args, "--seats")?).map_err(|e| format!("--seats: {e}"))?;
    let ticks = number(args, "--ticks")?;
    let out = PathBuf::from(arg(args, "--out").ok_or("--out is required")?);
    let mix = arg(args, "--mix").unwrap_or_else(|| "bots".to_string());
    let crash_seat = arg(args, "--crash-seat");
    let crash_at = arg(args, "--crash-at");
    let bot = bot_path()?;
    let port = UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.local_addr())
        .map_err(|e| format!("a loopback port: {e}"))?
        .port()
        .to_string();
    let ticks_text = ticks.to_string();
    let host = Command::new(&bot)
        .args(["host", "--port", &port, "--seats", &seats.to_string()])
        .args(["--ticks", &ticks_text])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("start the host: {e}"))?;
    let server = format!("127.0.0.1:{port}");
    let mut children = Vec::new();
    for seat in 0..seats {
        let seat_text = seat.to_string();
        let mut cmd = Command::new(&bot);
        cmd.args(["seat", "--server", &server, "--seat", &seat_text])
            .args(["--ticks", &ticks_text, "--mix", &mix]);
        if crash_seat.as_deref() == Some(seat_text.as_str())
            && let Some(at) = &crash_at
        {
            cmd.args(["--crash-at", at]);
        }
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("start seat {seat}: {e}"))?;
        children.push((seat, child));
    }
    let host_out = host
        .wait_with_output()
        .map_err(|e| format!("wait for the host: {e}"))?;
    let mut runs = Vec::new();
    for (seat, child) in children {
        let o = child
            .wait_with_output()
            .map_err(|e| format!("wait for seat {seat}: {e}"))?;
        runs.push(SeatRun {
            seat,
            host: std::env::consts::OS.to_string(),
            exit: o.status.code(),
            report: pair::parse_seat(&String::from_utf8_lossy(&o.stdout)),
        });
    }
    let result = pair::judge(
        &name,
        ticks,
        seats,
        host_out.status.code(),
        pair::parse_host(&String::from_utf8_lossy(&host_out.stdout)),
        runs,
    );
    finish(&out, &result)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("local") => local(&args),
        Some("judge") => judge(&args),
        _ => Err("usage: net_pair_soak local|judge ... (see the file's header)".into()),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(why) => {
            eprintln!("net_pair_soak: {why}");
            ExitCode::from(2)
        }
    }
}
