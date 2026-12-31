// SPDX-License-Identifier: MPL-2.0
use super::*;

fn seconds(n: u64) -> Duration {
    Duration::from_secs(n)
}

// Tests of flags/routing must not emit real reports if the test process is descheduled.
fn quiet_settings() -> Settings {
    Settings {
        stall_after: Duration::MAX,
        loading_after: Duration::MAX,
        deep_after: Duration::MAX,
        ..Default::default()
    }
}

#[test]
fn injected_stall_reports_once_deepens_and_rearms_on_progress() {
    let mut watch = Watch::default();
    let settings = Settings::default();
    assert_eq!(
        watch.poll(seconds(2), 0, false, false, false, &settings),
        Events::default()
    );
    assert!(watch.poll(seconds(3), 0, false, false, false, &settings).stalled);
    assert_eq!(
        watch.poll(seconds(29), 0, false, false, false, &settings),
        Events::default()
    );
    assert!(watch.poll(seconds(30), 0, false, false, false, &settings).deep);
    assert_eq!(
        watch.poll(seconds(31), 0, false, false, false, &settings),
        Events::default()
    );
    assert!(
        watch
            .poll(seconds(31), 1, false, false, false, &settings)
            .recovered
    );
    assert!(!watch.poll(seconds(33), 1, false, false, false, &settings).stalled);
    assert!(watch.poll(seconds(34), 1, false, false, false, &settings).stalled);
}

#[test]
fn loading_and_pause_do_not_create_false_stalls() {
    let settings = Settings::default();
    let mut watch = Watch::default();
    assert_eq!(
        watch.poll(seconds(44), 0, true, false, false, &settings),
        Events::default()
    );
    let events = watch.poll(seconds(45), 0, true, false, false, &settings);
    assert!(events.stalled && events.deep);
    assert!(
        watch
            .poll(seconds(50), 0, false, true, false, &settings)
            .recovered
    );
    assert_eq!(
        watch.poll(seconds(500), 0, false, true, false, &settings),
        Events::default()
    );
    assert_eq!(
        watch.poll(seconds(501), 0, false, false, false, &settings),
        Events::default()
    );
    assert!(
        watch
            .poll(seconds(504), 0, false, false, false, &settings)
            .stalled
    );
}

#[test]
fn quit_deadline_is_independent_of_progress_loading_and_pause() {
    let settings = Settings {
        quit_after: Some(seconds(3)),
        ..Settings::default()
    };
    let mut watch = Watch::default();
    assert!(!watch.poll(seconds(100), 0, true, true, true, &settings).exit);
    assert!(!watch.poll(seconds(102), 1, true, true, true, &settings).exit);
    assert!(watch.poll(seconds(103), 2, true, true, true, &settings).exit);
    assert!(!watch.poll(seconds(104), 2, true, true, true, &settings).exit);
}

#[test]
fn clean_exit_has_no_implicit_destructive_deadline() {
    let settings = Settings::default();
    let mut watch = Watch::default();
    watch.poll(Duration::ZERO, 0, false, false, true, &settings);
    assert!(!watch.poll(Duration::MAX, 0, false, false, true, &settings).exit);
}

#[test]
fn invalid_settings_start_no_threads() {
    for settings in [
        Settings {
            stall_after: Duration::ZERO,
            ..Default::default()
        },
        Settings {
            loading_after: Duration::ZERO,
            ..Default::default()
        },
        Settings {
            deep_after: Duration::ZERO,
            ..Default::default()
        },
        Settings {
            poll_every: Duration::ZERO,
            ..Default::default()
        },
        Settings {
            quit_exit_code: 0,
            ..Default::default()
        },
    ] {
        assert_eq!(
            Lifeline::start(settings).err().expect("invalid").kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
}

#[test]
fn heartbeat_and_quit_flag_are_shared_and_sticky() {
    let watch = Lifeline::start(quiet_settings()).expect("watchdog");
    let handle = watch.handle();
    let flag = handle.quit_flag();
    handle.heartbeat();
    handle.set_loading(true);
    flag.store(true, Ordering::Release);
    handle.request_quit();
    let status = watch.handle().status();
    assert_eq!(status.heartbeats, 1);
    assert!(status.loading && status.quit);
    // Detached handles do not own the watchdog's stop channel.
    drop(watch);
    handle.heartbeat();
    assert_eq!(handle.status().heartbeats, 2);
}

#[cfg(has_window)]
#[test]
fn exit_entry_points_preserve_the_selected_modes_budget() {
    let mut app = App::new();
    app.add_message::<AppExit>();
    let watch = Lifeline::start(quiet_settings()).expect("watchdog");
    let handle = watch.handle();
    app.insert_resource(watch);
    app.insert_resource(crate::FastExitSettings {
        hard_deadline: None,
        ..Default::default()
    });
    crate::request_fast_exit(app.world_mut(), 0, "test", 0);
    assert!(handle.status().quit);
    assert_eq!(
        from_budget_ms(handle.0.quit_budget_ms.load(Ordering::Acquire)),
        None
    );
    // No deadline is introduced by a clean request, even when a fast deadline was configured.
    handle.0.quit_budget_ms.store(u64::MAX - 1, Ordering::Release);
    crate::request_clean_exit(app.world_mut());
    assert_eq!(
        from_budget_ms(handle.0.quit_budget_ms.load(Ordering::Acquire)),
        None
    );
}

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
))]
#[test]
fn quit_signals_set_the_same_flag_and_refuse_another_owner() {
    const CHILD: &str = "REGIA_LIFELINE_SIGNAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "lifeline::tests::quit_signals_set_the_same_flag_and_refuse_another_owner",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .status()
            .expect("child process");
        assert!(status.success(), "{status}");
        return;
    }
    let watch = Lifeline::start(quiet_settings()).expect("watchdog");
    let handle = watch.handle();
    // The rig's background launcher can inherit ignored signals. Prove occupied dispositions
    // are refused, then establish this isolated child's own default dispositions as a fixture.
    // No signal disposition in the parent test process is changed.
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: this child owns its signal fixture; SIG_IGN is a valid disposition.
        assert_ne!(unsafe { libc::signal(signal, libc::SIG_IGN) }, libc::SIG_ERR);
    }
    assert_eq!(
        handle
            .install_quit_signals()
            .expect_err("occupied disposition")
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: reset only this isolated child's known fixture before installing its handler.
        assert_ne!(unsafe { libc::signal(signal, libc::SIG_DFL) }, libc::SIG_ERR);
    }
    handle.install_quit_signals().expect("install");
    handle.install_quit_signals().expect("idempotent");
    // SAFETY: this subprocess installed the handler above; raise delivers on this thread.
    assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
    assert!(handle.status().quit);
    handle.0.quit.store(false, Ordering::Release);
    // SAFETY: same installed handler, another supported signal.
    assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
    assert!(handle.status().quit);
    let other = Lifeline::start(quiet_settings()).expect("other watchdog");
    assert_eq!(
        other
            .handle()
            .install_quit_signals()
            .expect_err("occupied")
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
}

#[test]
fn hard_quit_ends_the_process_with_failure_without_a_frame() {
    const CHILD: &str = "REGIA_LIFELINE_HARD_QUIT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "lifeline::tests::hard_quit_ends_the_process_with_failure_without_a_frame",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .status()
            .expect("child process");
        assert_eq!(status.code(), Some(5));
        return;
    }
    let (started, ready) = mpsc::channel();
    let (_release, blocked) = mpsc::channel::<()>();
    let watch = Lifeline::start_with_reporter(
        Settings {
            stall_after: Duration::from_nanos(1),
            deep_after: Duration::MAX,
            quit_after: Some(Duration::ZERO),
            ..Default::default()
        },
        move |_| {
            started.send(()).expect("diagnostic worker reached");
            let _ = blocked.recv();
            false
        },
    )
    .expect("watchdog");
    // The report worker is deliberately stuck before quit. The polling thread must still
    // end the process. Synchronization uses channels; scheduling delays cannot fail it.
    ready.recv().expect("diagnostic worker blocked");
    watch.handle().request_quit();
    // No ECS frame or heartbeat ever runs. Channel blocks until the production watchdog's
    // immediate exit kills this process; no sleep, wall-clock assertion, or busy poll.
    let (_sender, receiver) = mpsc::channel::<()>();
    let _ = receiver.recv();
    panic!("quit watchdog did not end the process");
}

/// Runs test `name` in a child process with `child` set, so the crash store configuration and
/// any installed signal handler stay out of the shared test process. Returns `true` in the parent.
fn in_child_process(name: &str, child: &str) -> bool {
    if std::env::var_os(child).is_some() {
        return false;
    }
    let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", name, "--test-threads=1"])
        .env(child, "1")
        .status()
        .expect("child process");
    assert!(status.success(), "{status}");
    true
}

/// Injects one stall with the production report path and returns the single saved report.
fn injected_stall_report(dir: &regia_test_utils::TempDir) -> String {
    crate::crash::configure(
        Some(dir.path().to_path_buf()),
        crate::crash::BuildInfo::detect(),
        crate::OsInfo::detect(),
    );
    let (done, saved) = mpsc::channel();
    let watch = Lifeline::start_with_reporter(
        Settings {
            stall_after: Duration::from_nanos(1),
            deep_after: Duration::MAX,
            ..Default::default()
        },
        move |deep| {
            let written = capture_report(deep);
            done.send(written).expect("report completion");
            written
        },
    )
    .expect("watchdog");
    assert!(saved.recv().expect("report saved"));
    assert!(watch.handle().status().stalled);
    let pending = crate::crash::pending();
    assert_eq!(pending.len(), 1);
    let content = crate::crash::read(&pending[0].name).expect("read the hang report");
    assert!(content.contains("hang: lifeline stall"), "{content}");
    content
}

/// Without an installed sampler the hang report is still published, with the reason in place
/// of the stacks.
#[test]
fn injected_stall_publishes_a_standard_crash_report() {
    if in_child_process(
        "lifeline::tests::injected_stall_publishes_a_standard_crash_report",
        "REGIA_LIFELINE_REPORT_CHILD",
    ) {
        return;
    }
    let dir = regia_test_utils::TempDir::new("lifeline-report");
    let content = injected_stall_report(&dir);
    assert!(content.contains("stack sampling unavailable"), "{content}");
}

/// With the sampler installed the hang report carries the sampled stacks: the diagnostic worker
/// samples itself, so at least its own thread is captured.
#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
#[test]
fn injected_stall_report_carries_sampled_stacks_when_the_sampler_is_installed() {
    if in_child_process(
        "lifeline::tests::injected_stall_report_carries_sampled_stacks_when_the_sampler_is_installed",
        "REGIA_LIFELINE_STACKS_CHILD",
    ) {
        return;
    }
    crate::stack_sampling::install().expect("sampler");
    let dir = regia_test_utils::TempDir::new("lifeline-stacks");
    let content = injected_stall_report(&dir);
    assert!(!content.contains("stack sampling unavailable"), "{content}");
    assert!(content.contains("thread stacks: "), "{content}");
    assert!(
        content
            .lines()
            .any(|line| line.starts_with("thread ") && line.contains("[caller]: Captured(")),
        "{content}"
    );
}

#[test]
fn quit_budgets_round_up_and_saturate_without_becoming_disabled() {
    assert_eq!(from_budget_ms(budget_ms(None)), None);
    assert_eq!(
        from_budget_ms(budget_ms(Some(Duration::ZERO))),
        Some(Duration::ZERO)
    );
    assert_eq!(
        from_budget_ms(budget_ms(Some(Duration::from_nanos(1)))),
        Some(Duration::from_millis(1))
    );
    assert!(from_budget_ms(budget_ms(Some(Duration::MAX))).is_some());
}

#[cfg(has_window)]
#[test]
fn plugin_pulses_and_routes_the_shared_flag_to_fast_exit() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_message::<AppExit>();
    app.insert_resource(crate::ExitMode::Fast);
    app.insert_resource(crate::FastExitSettings {
        hard_deadline: None,
        ..Default::default()
    });
    app.add_plugins(LifelinePlugin {
        settings: quiet_settings(),
    });
    let handle = app.world().resource::<Lifeline>().handle();
    assert_eq!(
        from_budget_ms(handle.0.quit_budget_ms.load(Ordering::Acquire)),
        None
    );
    handle.quit_flag().store(true, Ordering::Release);
    app.update();
    assert_eq!(handle.status().heartbeats, 1);
    let request = app.world().resource::<crate::FastExitRequest>();
    assert_eq!(request.reason, "lifeline quit flag");
    assert_eq!(request.code, 0);
}

#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
#[test]
fn sampling_cannot_interrupt_the_deadline_thread() {
    const CHILD: &str = "REGIA_LIFELINE_MASK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "lifeline::tests::sampling_cannot_interrupt_the_deadline_thread",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .status()
            .expect("child process");
        assert!(status.success(), "{status}");
        return;
    }
    crate::stack_sampling::install().expect("sampler");
    let watch = Lifeline::start(quiet_settings()).expect("watchdog ready and protected");
    // Read the kernel's actual mask rather than relying on the best-effort unwinder's timing
    // or buffer availability while it samples unrelated test-harness threads.
    let task = std::fs::read_dir("/proc/self/task")
        .expect("own tasks")
        .filter_map(Result::ok)
        .find(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .is_ok_and(|name| name.trim() == "regia-lifeline")
        })
        .expect("watchdog identity");
    let status = std::fs::read_to_string(task.path().join("status")).expect("own thread status");
    let mask = status
        .lines()
        .find(|line| line.starts_with("SigBlk:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .expect("blocked mask");
    let mask = u64::from_str_radix(mask, 16).expect("hex mask");
    assert_ne!(
        mask & (1u64 << (libc::SIGRTMIN() + 5)),
        0,
        "sampling signal must be blocked"
    );
    watch.handle().heartbeat();
    assert_eq!(watch.handle().status().heartbeats, 1);
}

#[test]
fn ordinary_close_and_quit_requests_share_the_flag_and_honor_close_policy() {
    for allowed in [false, true] {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_message::<crate::BackPressed>();
        app.add_message::<crate::WindowCloseRequested>();
        app.add_message::<AppExit>();
        app.insert_resource(crate::ClosePolicy {
            exit_on_primary_close: allowed,
            ..Default::default()
        });
        app.add_systems(Last, crate::events::handle_close_requests);
        let watch = Lifeline::start(quiet_settings()).expect("watchdog");
        let handle = watch.handle();
        app.insert_resource(watch);
        let primary = app.world_mut().spawn(crate::PrimaryWindow).id();
        app.world_mut()
            .write_message(crate::WindowCloseRequested { window: primary });
        app.update();
        assert_eq!(
            handle.status().quit,
            allowed,
            "close policy must still own the decision"
        );
    }
    for allowed in [false, true] {
        let mut app = App::new();
        app.add_message::<AppExit>();
        app.add_message::<crate::WindowCloseRequested>();
        app.insert_resource(crate::ClosePolicy {
            exit_on_primary_close: allowed,
            ..Default::default()
        });
        let watch = Lifeline::start(quiet_settings()).expect("watchdog");
        let handle = watch.handle();
        app.insert_resource(watch);
        let request = crate::request_quit(app.world_mut());
        assert_eq!(request.will_exit, allowed);
        assert_eq!(handle.status().quit, allowed);
    }
}

#[test]
fn console_control_events_use_the_same_quit_flag() {
    let watch = Lifeline::start(quiet_settings()).expect("watchdog");
    let handle = watch.handle();
    let flags = crate::console_ctrl::ConsoleFlags {
        shutdown: handle.quit_flag(),
        ..Default::default()
    };
    assert_eq!(
        flags.on_event(crate::console_ctrl::ConsoleEvent::CtrlC),
        crate::console_ctrl::ConsoleAction::Return
    );
    assert!(handle.status().quit);
    assert!(Arc::ptr_eq(&flags.shutdown, &handle.quit_flag()));
}
