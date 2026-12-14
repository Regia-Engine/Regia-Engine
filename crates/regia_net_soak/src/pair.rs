// SPDX-License-Identifier: MPL-2.0
//! The real-process pair soak (plan § 2.4, spec 120 § 15.3, ADR-11221): one `lockstep_bot` host
//! process and N `lockstep_bot` seat processes over real UDP, the host on one operating system and
//! the seats on another (Linux-Linux, Linux-Windows, Linux-macOS).
//!
//! The run length is a fixed tick count: the host ends the match with
//! `LockstepHost::end_match` so that frame `ticks - 1` is the last one, every seat steps it, says
//! goodbye and exits 0, and the host drains for at most a fixed number of host ticks before it
//! closes. Nothing waits on a sleep to line the processes up; the host's tick clock decides.
//!
//! Each process prints one JSON line when it ends: the host a [`HostSoak`] after
//! [`HOST_LINE`], each seat a [`SeatSoak`] after [`SEAT_LINE`]. [`judge`] combines those lines
//! with the exit code of every process into a [`PairResult`] with two counters:
//!
//! - **crashes**: processes that did not finish cleanly. The host counts when it exited non-zero
//!   or printed no soak line. A seat counts once when any of these hold: it exited non-zero (or was
//!   killed), it printed no seat line, it stepped fewer frames than the tick count, or the host saw
//!   it leave before the match end, never join, or stay connected past the drain.
//! - **divergences**: the host's desync verdicts (state hashes that disagreed at a checkpoint).
//!
//! A pair passes when both are 0, the host built exactly the tick count, and the host agreed at
//! least [`min_checkpoints`] checkpoints (so a zero divergence count means the hashes were
//! compared, not that no vote arrived).

use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The prefix of the host's soak line; the JSON of a [`HostSoak`] follows.
pub const HOST_LINE: &str = "soak ";
/// The prefix of a seat's soak line; the JSON of a [`SeatSoak`] follows.
pub const SEAT_LINE: &str = "seat ";
/// `result.json`'s format name.
pub const FORMAT: &str = "regia-net-pair-soak";
/// `result.json`'s format version.
pub const VERSION: u32 = 1;
/// The exit code of a seat stopped by `--crash-at` (the harness's own fault, used to prove that the
/// crash counter counts).
pub const CRASH_EXIT: i32 = 101;
/// The host's default drain after the match end, in host ticks (5 s at 60 Hz): how long seats
/// have to step the last frame and say goodbye.
pub const DRAIN_TICKS: u64 = 300;
/// Host ticks before the first frame in which every seat must have joined (60 s at 60 Hz).
pub const JOIN_TICKS: u64 = 3_600;
/// Checkpoints at the end of a match that may still be in flight when the host closes.
pub const CHECKPOINT_SLACK: u64 = 2;

/// What the host process reports when it ends (one line, after [`HOST_LINE`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostSoak {
    /// The fixed tick count asked for.
    pub ticks_target: u64,
    /// Frames the host built (the next tick to build at the end).
    pub ticks: u64,
    /// The tick of the frame that ended the match; `None` when the match did not end.
    pub match_end_tick: Option<u64>,
    /// Seats in the match.
    pub seats: u16,
    /// Seats that joined.
    pub joined: u16,
    /// Seats that left after the match end, as a finished seat does.
    pub finished: Vec<u16>,
    /// Seats that left or were removed before the match end, or never joined.
    pub lost: Vec<u16>,
    /// Seats still connected when the drain ended.
    pub unfinished: Vec<u16>,
    /// Desync verdicts: checkpoints at which a state hash disagreed.
    pub divergences: u64,
    /// State transfers ordered (seats and host).
    pub resyncs: u64,
    /// Checkpoints every voter (or the majority) agreed on.
    pub checkpoints_agreed: u64,
    /// The checkpoint interval, ticks.
    pub hash_every: u32,
    /// Host ticks spent draining after the match end.
    pub drain_ticks: u64,
    /// The host stopped at its deadline instead of finishing.
    pub deadline: bool,
    /// Lockstep wire rate the host sent, bits per second (payload plus IP/UDP headers).
    pub wire_bps: u64,
    /// Wall time of the host process, milliseconds (a recorded measurement, never a bar).
    pub elapsed_ms: u64,
}

/// What a seat process reports when it ends (one line, after [`SEAT_LINE`]).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SeatSoak {
    /// The seat.
    pub seat: u16,
    /// Frames the seat stepped (the next tick to step at the end).
    pub ticks: u64,
    /// The tick of the frame that ended the match.
    pub match_end_tick: Option<u64>,
    /// Frame datagrams the seat's sequence shows lost on the real link.
    pub datagrams_lost: u64,
    /// Frames repaired by redundancy.
    pub frames_repaired: u64,
    /// Wall time of the seat process, milliseconds (a recorded measurement, never a bar).
    pub elapsed_ms: u64,
}

/// One seat process as the runner saw it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SeatRun {
    /// The seat index the process was started with.
    pub seat: u16,
    /// Where it ran (`linux`, `windows`, `macos`, a host name).
    pub host: String,
    /// Its exit code; `None` when it was killed by a signal or its code was not collected.
    pub exit: Option<i32>,
    /// Its soak line; `None` when it printed none.
    pub report: Option<SeatSoak>,
}

/// The verdict of one pair run (`result.json`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PairResult {
    /// Always [`FORMAT`].
    pub format: String,
    /// Always [`VERSION`].
    pub version: u32,
    /// The pair's name (`linux-linux`, `linux-windows`, `linux-macos`).
    pub pair: String,
    /// The fixed tick count.
    pub ticks_target: u64,
    /// Frames the host built; 0 without a host line.
    pub ticks: u64,
    /// Seats in the match.
    pub seats: u16,
    /// The crash counter.
    pub crashes: u64,
    /// One line per crashed process (`host: exit 2`, `seat 3 (windows): exit 101`).
    pub crashed: Vec<String>,
    /// The divergence counter.
    pub divergences: u64,
    /// Checkpoints agreed.
    pub checkpoints_agreed: u64,
    /// The fewest agreed checkpoints that pass.
    pub checkpoints_min: u64,
    /// The host's process exit code.
    pub host_exit: Option<i32>,
    /// The host's soak line.
    pub host: Option<HostSoak>,
    /// Every seat process.
    pub seat_runs: Vec<SeatRun>,
    /// Every failed bar, one line each; empty when the pair passed.
    pub failures: Vec<String>,
    /// `true` when `failures` is empty.
    pub pass: bool,
}

/// The JSON after the last line of `stdout` that starts with `prefix`, decoded.
fn last_line<T: for<'de> Deserialize<'de>>(stdout: &str, prefix: &str) -> Option<T> {
    stdout
        .lines()
        .rev()
        .find_map(|line| line.trim_end().strip_prefix(prefix))
        .and_then(|json| serde_json::from_str(json).ok())
}

/// The host's soak line in `stdout` (the last one), decoded; `None` when there is none or it does
/// not decode.
pub fn parse_host(stdout: &str) -> Option<HostSoak> {
    last_line(stdout, HOST_LINE)
}

/// A seat's soak line in `stdout` (the last one), decoded.
pub fn parse_seat(stdout: &str) -> Option<SeatSoak> {
    last_line(stdout, SEAT_LINE)
}

/// The fewest agreed checkpoints a run of `ticks` with a checkpoint every `hash_every` ticks must
/// show: every checkpoint but the last [`CHECKPOINT_SLACK`], whose votes may still be in flight
/// when the match ends.
pub fn min_checkpoints(ticks: u64, hash_every: u32) -> u64 {
    if hash_every == 0 {
        return 0;
    }
    (ticks / u64::from(hash_every)).saturating_sub(CHECKPOINT_SLACK)
}

fn exit_text(exit: Option<i32>) -> String {
    match exit {
        Some(code) => format!("exit {code}"),
        None => "killed (no exit code)".to_string(),
    }
}

/// Judges one pair run: counts crashes and divergences and lists the failed bars.
///
/// `seats` is the number of seats the match was started with; a seat index without a
/// [`SeatRun`] counts as crashed (its process was never collected).
pub fn judge(
    pair: &str,
    ticks_target: u64,
    seats: u16,
    host_exit: Option<i32>,
    host: Option<HostSoak>,
    seat_runs: Vec<SeatRun>,
) -> PairResult {
    let mut crashed = Vec::new();
    match (&host, host_exit) {
        (Some(h), Some(0)) if !h.deadline => {}
        (Some(h), exit) if h.deadline => crashed.push(format!(
            "host: deadline before the match end ({})",
            exit_text(exit)
        )),
        (Some(_), exit) => crashed.push(format!("host: {}", exit_text(exit))),
        (None, exit) => crashed.push(format!("host: no soak line ({})", exit_text(exit))),
    }
    for seat in 0..seats {
        let mut why: Vec<String> = Vec::new();
        let runs: Vec<&SeatRun> = seat_runs.iter().filter(|r| r.seat == seat).collect();
        let place = runs.first().map(|r| format!(" ({})", r.host)).unwrap_or_default();
        match runs.as_slice() {
            [] => why.push("no process".to_string()),
            [run] => {
                if run.exit != Some(0) {
                    why.push(exit_text(run.exit));
                }
                match &run.report {
                    None => why.push("no seat line".to_string()),
                    Some(r) if r.ticks < ticks_target => {
                        why.push(format!("stepped {} of {ticks_target} frames", r.ticks))
                    }
                    Some(_) => {}
                }
            }
            _ => why.push(format!("{} processes for one seat", runs.len())),
        }
        if let Some(h) = &host {
            if h.lost.contains(&seat) {
                why.push("lost before the match end".to_string());
            }
            if h.unfinished.contains(&seat) {
                why.push("still connected after the drain".to_string());
            }
        }
        if !why.is_empty() {
            crashed.push(format!("seat {seat}{place}: {}", why.join(", ")));
        }
    }
    let crashes = crashed.len() as u64;
    let divergences = host.as_ref().map_or(0, |h| h.divergences);
    let ticks = host.as_ref().map_or(0, |h| h.ticks);
    let checkpoints_agreed = host.as_ref().map_or(0, |h| h.checkpoints_agreed);
    let checkpoints_min = host
        .as_ref()
        .map_or(0, |h| min_checkpoints(ticks_target, h.hash_every));
    let mut failures = Vec::new();
    if crashes > 0 {
        failures.push(format!("crashes {crashes} (bar 0)"));
    }
    if divergences > 0 {
        failures.push(format!("divergences {divergences} (bar 0)"));
    }
    if host.is_some() && ticks != ticks_target {
        failures.push(format!("ticks {ticks} (bar {ticks_target})"));
    }
    if host.is_some() && checkpoints_agreed < checkpoints_min {
        failures.push(format!(
            "checkpoints agreed {checkpoints_agreed} (bar at least {checkpoints_min})"
        ));
    }
    PairResult {
        format: FORMAT.to_string(),
        version: VERSION,
        pair: pair.to_string(),
        ticks_target,
        ticks,
        seats,
        crashes,
        crashed,
        divergences,
        checkpoints_agreed,
        checkpoints_min,
        host_exit,
        host,
        seat_runs,
        pass: failures.is_empty(),
        failures,
    }
}

/// `summary.md` for one pair result.
pub fn summary(result: &PairResult) -> String {
    let mut s = String::new();
    let verdict = if result.pass { "PASS" } else { "FAIL" };
    let _ = writeln!(s, "# Net pair soak: {} ({verdict})\n", result.pair);
    let _ = writeln!(
        s,
        "| Ticks | Seats | Crashes | Divergences | Checkpoints agreed (min) | Resyncs | Wire kbit/s | Host wall s |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|---|---|");
    let (resyncs, kbps, wall) = result.host.as_ref().map_or((0, 0, 0.0), |h| {
        (h.resyncs, h.wire_bps / 1_000, h.elapsed_ms as f64 / 1_000.0)
    });
    let _ = writeln!(
        s,
        "| {} / {} | {} | {} | {} | {} ({}) | {resyncs} | {kbps} | {wall:.1} |",
        result.ticks,
        result.ticks_target,
        result.seats,
        result.crashes,
        result.divergences,
        result.checkpoints_agreed,
        result.checkpoints_min,
    );
    let _ = writeln!(
        s,
        "\n| Seat | Host | Exit | Frames | Datagrams lost | Frames repaired |"
    );
    let _ = writeln!(s, "|---|---|---|---|---|---|");
    for run in &result.seat_runs {
        let (frames, lost, repaired) = run.report.as_ref().map_or(("-".to_string(), 0, 0), |r| {
            (r.ticks.to_string(), r.datagrams_lost, r.frames_repaired)
        });
        let exit = run.exit.map_or("-".to_string(), |c| c.to_string());
        let _ = writeln!(
            s,
            "| {} | {} | {exit} | {frames} | {lost} | {repaired} |",
            run.seat, run.host
        );
    }
    if !result.crashed.is_empty() {
        let _ = writeln!(s, "\nCrashed:\n");
        for line in &result.crashed {
            let _ = writeln!(s, "- {line}");
        }
    }
    if !result.failures.is_empty() {
        let _ = writeln!(s, "\nFailed bars:\n");
        for line in &result.failures {
            let _ = writeln!(s, "- {line}");
        }
    }
    s
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Writes `result.json` and `summary.md` for `result` into `dir` (created when missing), each
/// through a temporary file and a rename.
pub fn write_report(dir: &Path, result: &PairResult) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec_pretty(result).map_err(std::io::Error::other)?;
    write_atomic(&dir.join("result.json"), &json)?;
    write_atomic(&dir.join("summary.md"), summary(result).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_ok() -> HostSoak {
        HostSoak {
            ticks_target: 600,
            ticks: 600,
            match_end_tick: Some(599),
            seats: 2,
            joined: 2,
            finished: vec![0, 1],
            checkpoints_agreed: 19,
            hash_every: 30,
            ..HostSoak::default()
        }
    }

    fn seat_ok(seat: u16) -> SeatRun {
        SeatRun {
            seat,
            host: "linux".into(),
            exit: Some(0),
            report: Some(SeatSoak {
                seat,
                ticks: 600,
                match_end_tick: Some(599),
                ..SeatSoak::default()
            }),
        }
    }

    #[test]
    fn a_clean_run_passes_with_both_counters_at_zero() {
        let r = judge(
            "linux-linux",
            600,
            2,
            Some(0),
            Some(host_ok()),
            vec![seat_ok(0), seat_ok(1)],
        );
        assert!(r.pass, "{:?}", r.failures);
        assert_eq!((r.crashes, r.divergences), (0, 0));
        assert_eq!(r.checkpoints_min, 18);
    }

    #[test]
    fn a_seat_counts_once_however_many_signs_it_shows() {
        let mut host = host_ok();
        host.finished = vec![0];
        host.lost = vec![1];
        let mut dead = seat_ok(1);
        dead.exit = Some(CRASH_EXIT);
        dead.report = None;
        let r = judge(
            "linux-windows",
            600,
            2,
            Some(0),
            Some(host),
            vec![seat_ok(0), dead],
        );
        assert_eq!(r.crashes, 1, "{:?}", r.crashed);
        assert!(
            r.crashed[0].starts_with("seat 1 (linux): exit 101"),
            "{:?}",
            r.crashed
        );
        assert!(!r.pass);
    }

    #[test]
    fn every_kind_of_unclean_end_is_a_crash() {
        // A seat that never ran, one killed by a signal, one short of the tick count.
        let mut killed = seat_ok(1);
        killed.exit = None;
        let mut short = seat_ok(2);
        if let Some(r) = short.report.as_mut() {
            r.ticks = 420;
        }
        let mut host = host_ok();
        host.seats = 4;
        let r = judge(
            "linux-macos",
            600,
            4,
            Some(0),
            Some(host),
            vec![seat_ok(0), killed, short],
        );
        assert_eq!(r.crashes, 3, "{:?}", r.crashed);
        // A host without a soak line, or one that hit its deadline, is a crash too.
        let r = judge("x", 600, 0, Some(2), None, vec![]);
        assert_eq!(r.crashes, 1);
        let mut late = host_ok();
        late.deadline = true;
        late.seats = 0;
        let r = judge("x", 600, 0, Some(2), Some(late), vec![]);
        assert_eq!(r.crashes, 1);
        assert!(r.crashed[0].contains("deadline"));
    }

    #[test]
    fn divergences_short_runs_and_silent_votes_fail() {
        let mut host = host_ok();
        host.divergences = 1;
        let r = judge("p", 600, 2, Some(0), Some(host), vec![seat_ok(0), seat_ok(1)]);
        assert_eq!((r.crashes, r.divergences), (0, 1));
        assert!(!r.pass);
        let mut host = host_ok();
        host.checkpoints_agreed = 0;
        let r = judge("p", 600, 2, Some(0), Some(host), vec![seat_ok(0), seat_ok(1)]);
        assert!(r.failures.iter().any(|f| f.starts_with("checkpoints agreed 0")));
        let mut host = host_ok();
        host.ticks = 599;
        let r = judge("p", 600, 2, Some(0), Some(host), vec![seat_ok(0), seat_ok(1)]);
        assert!(r.failures.iter().any(|f| f.starts_with("ticks 599")));
    }

    #[test]
    fn the_soak_lines_parse_back_from_process_output() {
        let host = host_ok();
        let out = format!(
            "verdict PASS\n{HOST_LINE}{}\ndone 600\n",
            serde_json::to_string(&host).unwrap_or_default()
        );
        assert_eq!(parse_host(&out), Some(host));
        assert_eq!(parse_host("verdict PASS\ndone 600\n"), None);
        let seat = seat_ok(3).report;
        let out = format!(
            "{SEAT_LINE}{}\r\n",
            serde_json::to_string(&seat).unwrap_or_default()
        );
        assert_eq!(parse_seat(&out), seat);
    }

    #[test]
    fn min_checkpoints_leaves_the_last_two_in_flight() {
        assert_eq!(min_checkpoints(600, 30), 18);
        assert_eq!(min_checkpoints(30, 30), 0);
        assert_eq!(min_checkpoints(600, 0), 0);
    }
}
