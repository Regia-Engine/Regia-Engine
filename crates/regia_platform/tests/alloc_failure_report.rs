// SPDX-License-Identifier: MPL-2.0
//! End-to-end (ADR-11031): with `ReportingAllocator` as the global allocator, an
//! allocation the system refuses writes one `out_of_memory` crash report before Rust's
//! `handle_alloc_error` aborts the process, and a refused `try_reserve` inside
//! `regia_core::memory::fallible` writes none.
//!
//! The abort is real, so it runs in a child: the test binary re-runs itself with
//! `REGIA_ALLOC_CHILD` set, the child points the crash reporter at a fresh directory, installs the
//! engine's hook and asks for 2^62 bytes (no 64-bit platform maps that much address space).

use std::path::Path;
use std::process::Command;

#[global_allocator]
static ALLOC: regia_platform::crash::ReportingAllocator = regia_platform::crash::ReportingAllocator::system();

const CHILD: &str = "REGIA_ALLOC_CHILD";
const DIR: &str = "REGIA_ALLOC_DIR";
/// 2^62 bytes: a valid layout that no allocator can satisfy.
const HUGE: usize = 1 << 62;
/// Distinct impossible layout for the later abort after an earlier handled refusal.
const HUGE_ABORT: usize = (1 << 62) + 4096;

fn configure(dir: &Path) {
    regia_platform::crash::configure(
        Some(dir.to_path_buf()),
        regia_platform::crash::BuildInfo::detect(),
        regia_platform::OsInfo::detect(),
    );
    assert!(regia_platform::crash::install_alloc_failure_report());
}

/// The child: runs only when the parent test started this binary with `CHILD` set.
#[test]
fn child_entry() {
    let Ok(mode) = std::env::var(CHILD) else { return };
    let dir = std::path::PathBuf::from(std::env::var(DIR).expect("the parent sets the directory"));
    configure(&dir);
    match mode.as_str() {
        "handled" => {
            let mut v: Vec<u8> = Vec::new();
            let refused = regia_core::memory::fallible(|| v.try_reserve_exact(HUGE));
            assert!(refused.is_err());
            let stats = regia_core::memory::alloc_failures();
            assert_eq!((stats.failures, stats.handled, stats.hook_calls), (1, 1, 0));
            println!("handled-ok");
        }
        "handled_then_abort" => {
            // 1. Handled try_reserve inside memory::fallible: writes no report.
            let mut v: Vec<u8> = Vec::new();
            assert!(regia_core::memory::fallible(|| v.try_reserve_exact(HUGE)).is_err());
            assert!(
                regia_platform::crash::alloc_failure_report_path().is_none(),
                "fallible try_reserve must not write a report"
            );
            assert!(
                reports(&dir).is_empty(),
                "fallible try_reserve must leave logs_dir empty"
            );
            // 2. Even an unwrapped try_reserve (outside memory::fallible, e.g. third-party or
            // Foundation crate) that the caller handles must not permanently lock out a later
            // aborting OOM report.
            let mut v2: Vec<u8> = Vec::new();
            assert!(v2.try_reserve_exact(HUGE).is_err());
            // 3. Later infallible OOM aborts and must leave its own report naming HUGE_ABORT.
            let v3: Vec<u8> = Vec::with_capacity(HUGE_ABORT);
            println!("unreachable: {}", v3.capacity());
        }
        "inside_capture" => {
            // A refusal while this thread is inside a backtrace capture (std's backtrace lock
            // may be held): the hook writes its report without capturing again.
            regia_core::memory::capturing_backtrace(|| {
                let v: Vec<u8> = Vec::with_capacity(HUGE);
                println!("unreachable: {}", v.capacity());
            });
        }
        _ => {
            // Infallible: handle_alloc_error aborts after the hook ran.
            let v: Vec<u8> = Vec::with_capacity(HUGE);
            println!("unreachable: {}", v.capacity());
        }
    }
}

fn run_child(mode: &str, dir: &Path) -> std::process::Output {
    let exe = std::env::current_exe().expect("the test binary path");
    Command::new(exe)
        .args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env(CHILD, mode)
        .env(DIR, dir)
        .output()
        .expect("the child test binary runs")
}

fn reports(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if regia_platform::crash::is_crash_file_name(&name) {
                out.push(std::fs::read_to_string(entry.path()).expect("a readable report"));
            }
        }
    }
    out
}

#[test]
fn an_out_of_memory_abort_leaves_one_report() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let dir = regia_test_utils::unique_temp_dir("alloc-oom");
    let out = run_child("abort", &dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the child aborted: {out:?}");
    assert!(
        stderr.contains(&format!("memory allocation of {HUGE} bytes failed")),
        "Rust's own message still prints: {stderr}"
    );
    let found = reports(&dir);
    assert_eq!(found.len(), 1, "exactly one report: {found:?}");
    let text = &found[0];
    assert!(text.contains("out_of_memory"), "headline: {text}");
    assert!(
        text.contains(&format!("memory allocation of {HUGE} bytes (align 1) failed")),
        "the failed size: {text}"
    );
    assert!(text.contains("allocation-failure hook"), "location: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_refusal_inside_a_backtrace_capture_reports_without_capturing_again() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let dir = regia_test_utils::unique_temp_dir("alloc-inside-capture");
    let out = run_child("inside_capture", &dir);
    assert!(!out.status.success(), "the child aborted: {out:?}");
    let found = reports(&dir);
    assert_eq!(found.len(), 1, "exactly one report: {found:?}");
    assert!(found[0].contains("out_of_memory"), "headline: {}", found[0]);
    assert!(
        found[0].contains("not captured: the allocation failed while this thread was capturing"),
        "{}",
        found[0]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_handled_failure_leaves_no_report() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let dir = regia_test_utils::unique_temp_dir("alloc-handled");
    let out = run_child("handled", &dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "the child exited normally: {out:?}");
    assert!(stdout.contains("handled-ok"), "{stdout}");
    assert!(reports(&dir).is_empty(), "no report for a handled failure");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_handled_try_reserve_does_not_consume_a_later_abort_report() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let dir = regia_test_utils::unique_temp_dir("alloc-handled-then-abort");
    let out = run_child("handled_then_abort", &dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the child aborted: {out:?}");
    assert!(
        stderr.contains(&format!("memory allocation of {HUGE_ABORT} bytes failed")),
        "Rust's own message for the aborting allocation: {stderr}"
    );
    let found = reports(&dir);
    assert_eq!(found.len(), 1, "exactly one report on disk: {found:?}");
    let text = &found[0];
    assert!(text.contains("out_of_memory"), "headline: {text}");
    assert!(
        text.contains(&format!(
            "memory allocation of {HUGE_ABORT} bytes (align 1) failed"
        )),
        "report must belong to the aborting allocation ({HUGE_ABORT}), not the earlier handled \
         try_reserve ({HUGE}): {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_host_hook_set_first_stays() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    fn host(_: std::alloc::Layout) {}
    // Runs in this (parent) process: no other test here sets a hook.
    let previous = regia_core::memory::take_alloc_failure_hook();
    regia_core::memory::set_alloc_failure_hook(host);
    assert!(!regia_platform::crash::install_alloc_failure_report());
    regia_core::memory::take_alloc_failure_hook();
    if let Some(p) = previous {
        regia_core::memory::set_alloc_failure_hook(p);
    }
}
