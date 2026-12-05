// SPDX-License-Identifier: MPL-2.0
//! R88: app teardown preserves the panic status, including after main-thread TLS destruction.
#![cfg(feature = "client")]

use regia::prelude::*;
use regia::render::{PipelineWarmQueue, RenderDevice};

#[test]
fn panic_shutdown_child() {
    let Ok(mode) = std::env::var("REGIA_SHUTDOWN_CHILD") else {
        return;
    };
    let blocked = mode == "blocked_panic";
    if blocked {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, started) = std::sync::mpsc::channel();
        let _worker = regia_platform::GpuWorkerBuilder::new("r88-blocked-worker")
            .spawn(move |worker| {
                let _call = worker.driver_call();
                entered.send(()).expect("worker entered");
                let _ = wait.recv();
            })
            .expect("worker spawn");
        // Only this child owns the intentionally blocked worker. Process shutdown must end it
        // through the registered-worker deadline, not a sleep or a wall-time assertion.
        std::mem::forget(release);
        started.recv().expect("worker ready");
        eprintln!("R88 blocked worker armed");
    }
    let device = RenderDevice::headless().expect("R88 requires a GPU adapter");
    let queue = PipelineWarmQueue::default();
    queue.set_engine_jobs(false);
    queue.start(&device);
    static CLEANUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let mut app = App::new();
    if mode != "explicit_panic" {
        app.add_plugins(regia::render::RenderPlugin { headless: true });
        app.on_run_cleanup(|| {
            CLEANUPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
    }
    app.insert_resource(device);
    app.insert_resource(queue.clone());
    let running_queue = queue.clone();
    let explicit = mode == "explicit_panic";
    app.set_runner(move |_| {
        assert!(running_queue.live_workers() > 0);
        if blocked {
            eprintln!("R88 blocked worker runner entered");
        }
        assert!(mode == "normal", "R88 panic out of App::run");
        AppExit::Success
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| app.run()));
    if blocked {
        eprintln!("R88 budget did not end process");
    }
    if !explicit {
        assert_eq!(
            CLEANUPS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "App run cleanup callback missing"
        );
    }
    if explicit {
        assert!(queue.live_workers() > 0, "custom host still owns cleanup");
        regia::shutdown_all();
    }
    assert_eq!(queue.live_workers(), 0, "cleanup joined the workers");
    assert!(!queue.progress().started, "cleanup released the queue device");
    assert!(regia::render::pipeline_cache::installed().is_none());
    regia::shutdown_all();
    regia::shutdown_all();
    eprintln!("R88 cleanup verified");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn panic_and_normal_exit_preserve_their_status() {
    for (mode, code) in [
        ("panic", 101),
        ("explicit_panic", 101),
        ("normal", 0),
        ("blocked_panic", 101),
    ] {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", "panic_shutdown_child", "--nocapture"])
            .env("REGIA_SHUTDOWN_CHILD", mode)
            .env(
                "REGIA_EXIT_WORKER_WAIT_MS",
                if mode == "blocked_panic" { "0" } else { "30000" },
            )
            .output()
            .expect("child");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if mode == "blocked_panic" {
            assert!(stderr.contains("R88 blocked worker armed"), "{stderr}");
            assert!(stderr.contains("R88 blocked worker runner entered"), "{stderr}");
            assert!(!stderr.contains("R88 budget did not end process"), "{stderr}");
        } else {
            assert!(
                stderr.contains("R88 cleanup verified"),
                "{mode}: cleanup assertions did not finish: {stderr}"
            );
        }
        assert_eq!(
            output.status.code(),
            Some(code),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
