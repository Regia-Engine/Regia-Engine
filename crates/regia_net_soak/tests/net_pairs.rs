// SPDX-License-Identifier: MPL-2.0
//! The real-process pair soak (plan § 2.4, ADR-11221): a `lockstep_bot` host process and seat
//! processes over real UDP run a fixed tick count, and the judge's crash and divergence counters
//! stay 0. Here both ends are on this machine (loopback, the Linux-Linux row's shape); the runs
//! across machines use the same binaries with `--bind 0.0.0.0` and `net_pair_soak judge`
//! (`book/agents/net-soak.md` § Pair soak).
//!
//! The processes run in real time. The test only waits for them to exit and reads their soak
//! lines: the run length is the tick count, the host's tick clock bounds its drain, and every
//! process gives up on its own at its deadline tick, so nothing here sleeps or times.

use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_net_soak::pair::{self, CRASH_EXIT, PairResult, SeatRun};

const BOT: &str = env!("CARGO_BIN_EXE_lockstep_bot");
const RUNNER: &str = env!("CARGO_BIN_EXE_net_pair_soak");

/// A temporary directory unique to this process and call (pid plus a counter), never the source
/// tree.
fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "regia-net-pairs-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a temp dir");
    dir
}

/// A UDP port the OS just had free.
fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.local_addr())
        .expect("a loopback port")
        .port()
}

/// One match: the host and `seats` seat processes; `extra` adds flags to one seat. Returns the
/// judged result and everything the processes wrote to stderr.
fn run_pair(seats: u16, ticks: u64, extra: Option<(u16, &[&str])>) -> (PairResult, String) {
    let port = free_port().to_string();
    let ticks_text = ticks.to_string();
    let host = Command::new(BOT)
        .args(["host", "--port", &port, "--seats", &seats.to_string()])
        .args(["--ticks", &ticks_text])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the host starts");
    let server = format!("127.0.0.1:{port}");
    let mut bots = Vec::new();
    for seat in 0..seats {
        let mut cmd = Command::new(BOT);
        cmd.args(["seat", "--server", &server, "--seat", &seat.to_string()])
            .args(["--ticks", &ticks_text, "--mix", "bots"]);
        if let Some((which, flags)) = extra
            && which == seat
        {
            cmd.args(flags);
        }
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("a seat starts");
        bots.push((seat, child));
    }
    let out = host.wait_with_output().expect("the host exits");
    let mut stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let mut runs = Vec::new();
    for (seat, bot) in bots {
        let o = bot.wait_with_output().expect("a seat exits");
        stderr.push_str(&String::from_utf8_lossy(&o.stderr));
        runs.push(SeatRun {
            seat,
            host: "linux".into(),
            exit: o.status.code(),
            report: pair::parse_seat(&String::from_utf8_lossy(&o.stdout)),
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let result = pair::judge(
        "loopback",
        ticks,
        seats,
        out.status.code(),
        pair::parse_host(&stdout),
        runs,
    );
    (result, format!("{stderr}\n--- host stdout ---\n{stdout}"))
}

/// The acceptance row: a fixed tick count, crash counter 0, divergence counter 0, and the hashes
/// were really compared (agreed checkpoints, not an empty vote).
#[test]
fn a_real_host_and_real_seats_finish_a_fixed_tick_count_with_no_crash_and_no_divergence() {
    let (r, log) = run_pair(3, 600, None);
    assert_eq!(r.crashes, 0, "crashed: {:?}\n{log}", r.crashed);
    assert_eq!(r.divergences, 0, "{log}");
    assert_eq!(r.ticks, 600, "the host built exactly the tick count\n{log}");
    let host = r.host.as_ref().expect("the host's soak line");
    assert_eq!(host.match_end_tick, Some(599), "frame ticks - 1 ends the match");
    assert_eq!(host.finished, vec![0, 1, 2], "every seat left after the end");
    assert!(host.lost.is_empty() && host.unfinished.is_empty(), "{host:?}");
    for run in &r.seat_runs {
        let seat = run.report.as_ref().expect("a seat line");
        assert_eq!(
            (run.exit, seat.ticks, seat.match_end_tick),
            (Some(0), 600, Some(599)),
            "seat {} stepped every frame and exited 0",
            run.seat
        );
    }
    assert!(
        r.checkpoints_agreed >= pair::min_checkpoints(600, host.hash_every),
        "agreed {} checkpoints\n{log}",
        r.checkpoints_agreed
    );
    assert!(r.pass, "{:?}\n{log}", r.failures);
}

/// The crash counter counts: a seat process that dies mid-match without a goodbye is one crash,
/// the match still reaches its tick count, and the other seats are untouched.
#[test]
fn a_seat_process_that_dies_mid_match_is_one_crash_and_the_match_still_ends() {
    let flags: &[&str] = &["--crash-at", "120"];
    let (r, log) = run_pair(3, 600, Some((1, flags)));
    assert_eq!(r.crashes, 1, "crashed: {:?}\n{log}", r.crashed);
    assert!(
        r.crashed[0].starts_with(&format!("seat 1 (linux): exit {CRASH_EXIT}")),
        "{:?}",
        r.crashed
    );
    assert_eq!(r.divergences, 0, "{log}");
    assert_eq!(
        r.ticks, 600,
        "the host built the tick count without the seat\n{log}"
    );
    let host = r.host.as_ref().expect("the host's soak line");
    assert!(
        host.lost.contains(&1) || host.unfinished.contains(&1),
        "the host saw seat 1 go: {host:?}"
    );
    for run in r.seat_runs.iter().filter(|run| run.seat != 1) {
        assert_eq!(run.exit, Some(0), "seat {} exited 0\n{log}", run.seat);
    }
    assert!(!r.pass);
}

/// `net_pair_soak local` runs the same pair and writes `result.json` and `summary.md`.
#[test]
fn the_local_runner_writes_a_passing_report() {
    let out = temp_dir("local");
    let status = Command::new(RUNNER)
        .args(["local", "--seats", "2", "--ticks", "300", "--pair", "linux-linux"])
        .arg("--out")
        .arg(&out)
        .output()
        .expect("the runner runs");
    let text = String::from_utf8_lossy(&status.stdout);
    assert_eq!(
        status.status.code(),
        Some(0),
        "{text}\n{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let json = std::fs::read_to_string(out.join("result.json")).expect("result.json");
    let result: PairResult = serde_json::from_str(&json).expect("a pair result");
    assert_eq!(
        (result.format.as_str(), result.version, result.pair.as_str()),
        (pair::FORMAT, pair::VERSION, "linux-linux")
    );
    assert_eq!((result.crashes, result.divergences, result.ticks), (0, 0, 300));
    assert!(result.pass);
    let summary = std::fs::read_to_string(out.join("summary.md")).expect("summary.md");
    assert!(summary.contains("linux-linux (PASS)"), "{summary}");
    let _ = std::fs::remove_dir_all(&out);
}

/// `net_pair_soak judge` reads the logs a run across machines leaves (standard output plus the
/// runner's `exit <code>` line) and fails on a missing exit code.
#[test]
fn the_judge_reads_runner_logs_and_counts_a_lost_exit_code_as_a_crash() {
    let dir = temp_dir("judge");
    let host = pair::HostSoak {
        ticks_target: 600,
        ticks: 600,
        match_end_tick: Some(599),
        seats: 2,
        joined: 2,
        finished: vec![0, 1],
        checkpoints_agreed: 19,
        hash_every: 30,
        ..pair::HostSoak::default()
    };
    let seat = |i: u16| pair::SeatSoak {
        seat: i,
        ticks: 600,
        match_end_tick: Some(599),
        ..pair::SeatSoak::default()
    };
    let line = |prefix: &str, json: String| format!("{prefix}{json}\n");
    let write = |name: &str, text: String| {
        let path = dir.join(name);
        std::fs::write(&path, text).expect("a log");
        path
    };
    let host_log = write(
        "host.log",
        line(pair::HOST_LINE, serde_json::to_string(&host).expect("json")) + "exit 0\n",
    );
    let seat0 = write(
        "seat0.log",
        line(pair::SEAT_LINE, serde_json::to_string(&seat(0)).expect("json")) + "exit 0\n",
    );
    // Seat 1's runner lost its exit code: no `exit` line.
    let seat1 = write(
        "seat1.log",
        line(pair::SEAT_LINE, serde_json::to_string(&seat(1)).expect("json")),
    );
    let judge = |seat1_log: &PathBuf, out: &str| {
        Command::new(RUNNER)
            .args([
                "judge",
                "--pair",
                "linux-windows",
                "--seats",
                "2",
                "--ticks",
                "600",
            ])
            .arg("--out")
            .arg(dir.join(out))
            .arg("--host-log")
            .arg(&host_log)
            .arg("--seat-log")
            .arg(format!("0:windows:{}", seat0.display()))
            .arg("--seat-log")
            .arg(format!("1:windows:{}", seat1_log.display()))
            .output()
            .expect("the judge runs")
    };
    let failed = judge(&seat1, "a");
    assert_eq!(
        failed.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&failed.stdout)
    );
    let result: PairResult = serde_json::from_str(
        &std::fs::read_to_string(dir.join("a").join("result.json")).expect("result.json"),
    )
    .expect("a pair result");
    assert_eq!(result.crashes, 1, "{:?}", result.crashed);
    assert!(
        result.crashed[0].contains("seat 1 (windows): killed"),
        "{:?}",
        result.crashed
    );
    let seat1_ok = write(
        "seat1-ok.log",
        line(pair::SEAT_LINE, serde_json::to_string(&seat(1)).expect("json")) + "exit 0\n",
    );
    let passed = judge(&seat1_ok, "b");
    assert_eq!(
        passed.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&passed.stdout)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The divergence counter counts: a seat whose simulation is perturbed makes the host's desync
/// detector fire, and the pair fails on it.
#[cfg(feature = "desync-inject")]
#[test]
fn a_perturbed_seat_is_counted_as_a_divergence() {
    let flags: &[&str] = &["--inject-desync-at", "137"];
    let (r, log) = run_pair(3, 600, Some((2, flags)));
    assert!(r.divergences >= 1, "{log}");
    assert!(
        r.failures.iter().any(|f| f.starts_with("divergences")),
        "{:?}",
        r.failures
    );
    assert!(!r.pass);
}
