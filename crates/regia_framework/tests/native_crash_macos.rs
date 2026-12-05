// SPDX-License-Identifier: MPL-2.0
//! Native crash records on macOS end to end (ADR-10151): a child process crashes for real
//! (`SIGSEGV`, `SIGABRT`, a stack overflow, a fault on a libdispatch worker thread, a `SIGSEGV`
//! sent with `kill`), a second child is the next launch (`PlatformPlugin`'s `start_records` and
//! the feedback plugin), and this test reads what it left: the collected record, the
//! `logs://crash-<time>-native.txt` report and the crash bundle. A deliberate exit (ADR-276)
//! disarms the handler. The process must still die of its signal (exit status).
//!
//! macOS only: the file is empty on every other target. The children are this test binary run
//! again with `MODE_ENV` set, entering through `child_entry`.

#![cfg(target_os = "macos")]

use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use regia_app::prelude::*;
use regia_framework::feedback::{
    FeedbackCategory, FeedbackConfig, FeedbackPlugin, list_bundles, read_bundle,
};
use regia_framework::settings::GameSettings;
use regia_platform::native_crash::{self, record};

/// Darwin's signal numbers (the exit status reports these, not the record's).
const SIGABRT: i32 = 6;
const SIGBUS: i32 = 10;
const SIGSEGV: i32 = 11;

const MODE_ENV: &str = "REGIA_NATIVE_CRASH_MACOS_MODE";
const DIR_ENV: &str = "REGIA_NATIVE_CRASH_MACOS_DIR";

/// The children's entry: does nothing in the parent test run.
#[test]
fn child_entry() {
    let Ok(mode) = std::env::var(MODE_ENV) else {
        return;
    };
    let root = PathBuf::from(std::env::var(DIR_ENV).unwrap_or_default());
    let records = root.join("crash");
    match mode.as_str() {
        // REGIA_CRASH_TEST is set by the parent: the crasher thread ends this process.
        "crash" => {
            native_crash::start_records(&records);
            assert!(native_crash::is_attached(), "the handler armed");
            wait_to_be_killed();
        }
        "await-kill" => {
            native_crash::start_records(&records);
            assert!(native_crash::is_attached(), "the handler armed");
            let _ = std::fs::write(root.join("ready"), std::process::id().to_string());
            wait_to_be_killed();
        }
        "deliberate" => {
            native_crash::start_records(&records);
            assert!(regia_platform::begin_deliberate_exit(42));
            let value = fault();
            eprintln!("the read returned {value}");
            std::process::exit(5);
        }
        "next-launch" => {
            // The log line goes through `tracing`; print it on stderr for the parent.
            let _ = tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .try_init();
            regia_platform::crash::configure(
                Some(root.join("logs")),
                regia_platform::crash::BuildInfo::detect(),
                regia_platform::OsInfo::detect(),
            );
            native_crash::start_records(&records);
            let mut app = App::new();
            app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
            app.add_plugins(FeedbackPlugin {
                config: FeedbackConfig {
                    dir: Some(root.join("bundles")),
                    ..FeedbackConfig::default()
                },
            });
            app.insert_resource(GameSettings::default());
            app.update();
        }
        other => panic!("unknown child mode {other}"),
    }
}

/// The crash kills this process; exit 4 if it never comes.
fn wait_to_be_killed() -> ! {
    for _ in 0..600 {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::process::exit(4);
}

#[allow(unsafe_code)]
#[inline(never)]
fn fault() -> u64 {
    // SAFETY: not safe, on purpose: the crash under test, a read of unmapped address 0x10.
    unsafe { std::ptr::read_volatile(std::ptr::without_provenance::<u64>(0x10)) }
}

fn child(mode: &str, root: &Path, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(std::env::current_exe().expect("test exe"));
    cmd.args(["child_entry", "--exact", "--nocapture", "--test-threads=1"])
        .env(MODE_ENV, mode)
        .env(DIR_ENV, root)
        .env_remove("REGIA_CRASH_TEST")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

/// Waits for `child` at most 60 s (the handler's own watchdog is 5 s); kills it after that.
fn wait(mut child: std::process::Child) -> (ExitStatus, String) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            let out = child.wait_with_output().expect("output");
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return (status, text);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let out = child.wait_with_output().expect("output");
            panic!(
                "the child did not end within 60 s: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the next launch left behind.
struct NextLaunch {
    record: record::CrashRecord,
    maps: String,
    report: String,
    bundle: serde_json::Value,
    crash_txt: String,
}

/// Runs the next launch and reads the collected record, the report and the bundle.
fn next_launch(root: &Path) -> NextLaunch {
    let (status, out) = wait(child("next-launch", root, &[]).spawn().expect("spawn"));
    assert!(status.success(), "next launch failed: {status:?}\n{out}");
    let collected = record::collected_records(&root.join("crash"));
    assert_eq!(collected.len(), 1, "one collected record: {collected:?}\n{out}");
    let bytes = std::fs::read(&collected[0]).expect("record");
    let (record, maps) = record::decode_file(&bytes).expect("a valid record");
    let reports: Vec<PathBuf> = std::fs::read_dir(root.join("logs"))
        .expect("logs")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.to_string_lossy().ends_with(record::REPORT_SUFFIX))
        .collect();
    assert_eq!(reports.len(), 1, "one native report: {reports:?}\n{out}");
    let report = std::fs::read_to_string(&reports[0]).expect("report");
    assert!(
        out.contains("native crash record from the last run:"),
        "the log line: {out}"
    );
    let bundles: Vec<_> = list_bundles(&root.join("bundles"))
        .into_iter()
        .filter(|b| b.category == Some(FeedbackCategory::Crash))
        .collect();
    assert_eq!(bundles.len(), 1, "one crash bundle\n{out}");
    let entries = read_bundle(&bundles[0].path).expect("bundle");
    let get = |n: &str| {
        String::from_utf8(entries.iter().find(|e| e.name == n).expect(n).data.clone()).expect("utf8")
    };
    let meta: serde_json::Value = serde_json::from_str(&get("feedback.json")).expect("json");
    NextLaunch {
        record,
        maps,
        report,
        bundle: meta["crash"].clone(),
        crash_txt: get("crash.txt"),
    }
}

/// A crash test kind through the whole path; returns what the next launch read.
fn crash_and_read(tag: &str, kind: &str) -> (ExitStatus, NextLaunch) {
    let root = regia_test_utils::unique_temp_dir(tag);
    let test = format!("{kind}:0");
    let (status, out) = wait(
        child("crash", &root, &[("REGIA_CRASH_TEST", test.as_str())])
            .spawn()
            .expect("spawn"),
    );
    assert_ne!(status.code(), Some(4), "the crash never came: {out}");
    let next = next_launch(&root);
    let _ = std::fs::remove_dir_all(&root);
    (status, next)
}

fn assert_common(next: &NextLaunch, signal: &str) {
    let r = &next.record;
    assert_eq!(record::signal_name(r.signal), signal);
    assert!(r.pc != 0 && r.sp != 0, "registers: {r:?}");
    assert!(!r.frames().is_empty(), "frames: {r:?}");
    assert!(next.report.contains("platform: macos"), "{}", next.report);
    assert!(
        next.report.contains(&format!("native crash: {signal}")),
        "{}",
        next.report
    );
    assert_eq!(next.bundle["native"], true);
    assert_eq!(next.bundle["platform"], "macos");
    assert_eq!(next.bundle["signal"], signal);
    assert_eq!(next.bundle["minidump"], serde_json::Value::Null);
    assert!(
        next.crash_txt.contains("no minidump on macos"),
        "{}",
        next.crash_txt
    );
}

#[test]
fn a_segfault_is_recorded_and_bundled_on_the_next_launch() {
    let (status, next) = crash_and_read("macos-crash-segv", "segv");
    assert_eq!(status.signal(), Some(SIGSEGV), "dies of the fault: {status:?}");
    assert_common(&next, "SIGSEGV");
    assert_eq!(next.record.address, 0x10);
    assert_eq!(next.record.code, 1, "KERN_INVALID_ADDRESS");
    assert_eq!(next.record.thread_name(), "regia-crasher");
    assert!(next.report.contains("regia-crasher"), "{}", next.report);
    // The walk names the frames in this executable.
    let exe = std::env::current_exe().expect("exe");
    let exe = exe.file_name().expect("name").to_string_lossy().into_owned();
    assert!(
        next.maps.contains(&exe),
        "the executable's image line: {}",
        next.maps
    );
    let named = next
        .report
        .lines()
        .filter(|l| l.contains(&format!("{exe}+0x")))
        .count();
    assert!(named >= 2, "frames named in the executable: {}", next.report);
}

#[test]
fn an_abort_is_recorded_and_still_dies_of_sigabrt() {
    let (status, next) = crash_and_read("macos-crash-abort", "abort");
    assert_eq!(status.signal(), Some(SIGABRT), "{status:?}");
    assert_common(&next, "SIGABRT");
    assert_eq!(next.record.code, 0, "sent, as SI_USER");
    assert_eq!(next.record.thread_name(), "regia-crasher");
}

#[test]
fn a_stack_overflow_is_recorded_from_the_handler_thread() {
    let (status, next) = crash_and_read("macos-crash-stack", "stack");
    // Rust's overflow handler runs after the record and aborts; the guard page itself is a
    // SIGBUS (or SIGSEGV) without it.
    assert!(
        matches!(status.signal(), Some(SIGABRT | SIGBUS | SIGSEGV)),
        "{status:?}"
    );
    let signal = record::signal_name(next.record.signal);
    assert!(signal == "SIGBUS" || signal == "SIGSEGV", "{signal}");
    assert_common(&next, &signal);
    assert_eq!(next.record.thread_name(), "regia-crasher");
    assert_eq!(
        next.record.frames().len(),
        record::MAX_FRAMES,
        "a deep stack fills the walk"
    );
}

#[test]
fn a_fault_on_a_libdispatch_thread_is_recorded() {
    // The kind of thread Metal's driver callbacks run on: no Rust name, no signal stack.
    let (status, next) = crash_and_read("macos-crash-dispatch", "dispatch");
    assert_eq!(status.signal(), Some(SIGSEGV), "{status:?}");
    assert_common(&next, "SIGSEGV");
    assert_ne!(next.record.thread_name(), "regia-crasher");
    assert!(next.maps.contains("libdispatch.dylib"), "{}", next.maps);
}

#[test]
fn a_sent_segv_is_recorded_and_kills_at_once() {
    let root = regia_test_utils::unique_temp_dir("macos-crash-sent");
    let mut proc = child("await-kill", &root, &[]).spawn().expect("spawn");
    let ready = root.join("ready");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "the child never armed");
        if let Some(status) = proc.try_wait().expect("try_wait") {
            panic!("the child ended before it armed: {status:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let sent = Command::new("kill")
        .args(["-SEGV", &proc.id().to_string()])
        .status()
        .expect("kill");
    assert!(sent.success());
    let (status, out) = wait(proc);
    assert_eq!(status.signal(), Some(SIGSEGV), "{status:?}\n{out}");
    let next = next_launch(&root);
    assert_eq!(record::signal_name(next.record.signal), "SIGSEGV");
    assert_eq!(next.record.code, 0, "sent, as SI_USER");
    assert_eq!(next.bundle["signal"], "SIGSEGV");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_fault_after_a_deliberate_exit_ends_with_its_code_and_records_nothing() {
    let root = regia_test_utils::unique_temp_dir("macos-crash-deliberate");
    let (status, out) = wait(child("deliberate", &root, &[]).spawn().expect("spawn"));
    assert_eq!(status.code(), Some(42), "{status:?}\n{out}");
    assert!(out.contains("native fault during a deliberate exit"), "{out}");
    assert!(
        matches!(
            record::collect_pending(&root.join("crash")),
            Ok(record::Collected::Nothing)
        ),
        "no record"
    );
    let _ = std::fs::remove_dir_all(&root);
}
