// SPDX-License-Identifier: MPL-2.0
//! Process exit stops a warm queue that was never shut down without dropping anything on the
//! exiting thread (ADR-12668). That thread's thread-locals are already destroyed when exit
//! handlers run, so a pending job's capture dropped there could not even ask for its thread's
//! name without panicking (and aborting, since exit handlers cannot unwind).
//!
//! The parent test re-runs this binary as a child that runs only
//! `child_returns_with_a_pending_warm_job` and exits. The child's pending job holds a guard that
//! writes the name of the thread that drops it to a marker file: the exit helper's
//! `regia-warm-exit`.

#![cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use regia_render::{PipelineWarmQueue, RenderDevice, WarmTier};

const CHILD_ENV: &str = "REGIA_WARM_EXIT_HELPER_CHILD";
const CHILD_TEST: &str = "child_returns_with_a_pending_warm_job";

/// Writes the name of the thread that drops it to its file.
struct DropThread(PathBuf);

impl Drop for DropThread {
    fn drop(&mut self) {
        let name = std::thread::current().name().unwrap_or("unnamed").to_owned();
        let _ = std::fs::write(&self.0, format!("dropped on {name}"));
    }
}

/// The child (a no-op unless the parent started it): one worker busy in a job, a second job
/// pending behind it, and a return without `shutdown`.
#[test]
fn child_returns_with_a_pending_warm_job() {
    let Some(marker) = regia_core::brand::env_var_os(CHILD_ENV).map(PathBuf::from) else {
        return;
    };
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            let _ = std::fs::write(&marker, format!("skip: {err}"));
            return;
        }
    };
    let queue = PipelineWarmQueue::new(1);
    let (started_tx, started) = std::sync::mpsc::channel::<()>();
    queue.push(WarmTier::Boot, "busy until cancelled", move |device| {
        let _ = started_tx.send(());
        for _ in 0..4000 {
            let _ = regia_render::pipeline_cache::cache_for(device);
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    });
    let guard = DropThread(marker);
    queue.push(WarmTier::Optional, "pending capture", move |_| {
        drop(guard);
        Ok(())
    });
    queue.start(&device);
    started
        .recv_timeout(Duration::from_secs(60))
        .expect("the busy job started");
}

#[test]
fn process_exit_drops_pending_captures_on_the_exit_helper() {
    if regia_core::brand::env_var_os(CHILD_ENV).is_some() {
        return;
    }
    let marker = std::env::temp_dir().join(format!("regia-warm-exit-helper-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let exe = std::env::current_exe().expect("test executable");
    let t0 = Instant::now();
    let mut child = Command::new(exe)
        .args(["--exact", CHILD_TEST, "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, &marker)
        .spawn()
        .expect("spawn the child");
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for the child") {
            break status;
        }
        if t0.elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            panic!("the child did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let what = std::fs::read_to_string(&marker).unwrap_or_default();
    let _ = std::fs::remove_file(&marker);
    if let Some(reason) = what.strip_prefix("skip: ") {
        eprintln!("skip warm_exit_helper: {reason}");
        return;
    }
    assert!(status.success(), "the child exited with {status}: {what:?}");
    assert_eq!(
        what, "dropped on regia-warm-exit",
        "process exit dropped the pending job's capture on the exit helper thread"
    );
}
