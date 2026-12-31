// SPDX-License-Identifier: MPL-2.0
//! The browser acceptance fixture for spec 141 § 4 (W07): one cdylib built as both artifacts by
//! `regia_web_jobs::recipe`. The page (`tests/browser/fixture.html`) probes capabilities, imports one
//! artifact, boots it, initializes the game once, runs the deterministic [`FixtureGame`] to completion and
//! posts the report. On native targets this example is an empty library.

#[cfg(target_arch = "wasm32")]
mod web {
    use std::cell::RefCell;

    use regia_web_jobs::fixture::FixtureGame;
    use regia_web_jobs::{
        Cancel, Capabilities, CooperativeExecutor, Executor, FallbackReason, JobError, JobKind, JobQueue,
        Limits, Phase, Startup, Variant,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::*;

    enum Exec {
        Coop(CooperativeExecutor),
        #[cfg(target_feature = "atomics")]
        Workers(regia_web_jobs::browser::WorkerExecutor),
    }

    impl Exec {
        fn as_dyn(&mut self) -> &mut dyn Executor {
            match self {
                Exec::Coop(e) => e,
                #[cfg(target_feature = "atomics")]
                Exec::Workers(e) => e,
            }
        }
    }

    /// Fault-recovery probe: a job that faults (a wasm trap on its worker) followed by plain jobs.
    struct FaultProbe {
        queue: JobQueue,
        /// `[seq, kind, "ok" or the error code]` in installation order.
        installed: Vec<(u64, &'static str, String)>,
        frames: u32,
    }

    fn fault_job(_: &[u8], _: &Cancel) -> Result<Vec<u8>, JobError> {
        // panic=abort: this traps the worker's wasm instance (`unreachable`), as a faulting decoder would.
        panic!("fixture fault job")
    }

    fn echo_job(input: &[u8], _: &Cancel) -> Result<Vec<u8>, JobError> {
        Ok(input.to_vec())
    }

    const FAULT: JobKind = JobKind {
        name: "fault",
        run: fault_job,
    };
    const ECHO: JobKind = JobKind {
        name: "echo",
        run: echo_job,
    };

    #[cfg(target_feature = "atomics")]
    fn spin_job(_: &[u8], _: &Cancel) -> Result<Vec<u8>, JobError> {
        loop {
            std::hint::spin_loop();
        }
    }

    #[cfg(target_feature = "atomics")]
    const SPIN: JobKind = JobKind {
        name: "spin",
        run: spin_job,
    };

    struct App {
        startup: Startup,
        exec: Exec,
        game: Option<FixtureGame>,
        fault: Option<FaultProbe>,
        #[cfg(target_feature = "atomics")]
        fill: Option<JobQueue>,
        #[cfg(target_feature = "atomics")]
        shutdown_started: bool,
        failure: Option<String>,
    }

    thread_local! {
        static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    }

    /// The artifact this module was built as.
    fn built_as() -> Variant {
        if cfg!(target_feature = "atomics") {
            Variant::Threaded
        } else {
            Variant::Single
        }
    }

    /// Increment a page-global counter shared by both instances (`globalThis[name]`).
    fn bump_global(name: &str) {
        let g = js_sys::global();
        let key = JsValue::from_str(name);
        let n = js_sys::Reflect::get(&g, &key)
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let _ = js_sys::Reflect::set(&g, &key, &JsValue::from_f64(n + 1.0));
    }

    fn phase_text(s: &Startup) -> &'static str {
        match s.phase() {
            Phase::StartingWorkers => "starting",
            Phase::TearingDownThreaded => "fallback",
            Phase::Committed(v) if v == built_as() => "ready",
            Phase::Committed(_) => "fallback",
        }
    }

    fn reason_from(code: &str) -> FallbackReason {
        match code {
            "web_threads_shared_memory_blocked" => FallbackReason::SharedMemoryBlocked,
            "web_threads_workers_unavailable" => FallbackReason::WorkersUnavailable,
            "web_threads_worker_bootstrap_failed" => FallbackReason::WorkerBootstrapFailed,
            _ => FallbackReason::NotIsolated,
        }
    }

    /// Boot this instance. `reason` is the loader's fallback code for the single artifact (empty → derive it
    /// from the capabilities). Returns `starting`, `ready` or `fallback`.
    #[wasm_bindgen]
    pub fn fixture_boot(caps_json: &str, worker_url: &str, reason: &str) -> String {
        let caps: Capabilities = serde_json::from_str(caps_json).unwrap_or_default();
        let (startup, exec, failure) = if built_as() == Variant::Single {
            let reason = if reason.is_empty() {
                regia_web_jobs::select_variant(&caps)
                    .err()
                    .unwrap_or(FallbackReason::NotIsolated)
            } else {
                reason_from(reason)
            };
            bump_global("__regiaSingleStarts");
            (
                Startup::single(reason),
                Exec::Coop(CooperativeExecutor::new(4)),
                None,
            )
        } else {
            boot_threaded(&caps, worker_url)
        };
        let text = phase_text(&startup).to_owned();
        APP.with_borrow_mut(|a| {
            *a = Some(App {
                startup,
                exec,
                game: None,
                fault: None,
                #[cfg(target_feature = "atomics")]
                fill: None,
                #[cfg(target_feature = "atomics")]
                shutdown_started: false,
                failure,
            })
        });
        text
    }

    #[cfg(target_feature = "atomics")]
    fn boot_threaded(caps: &Capabilities, worker_url: &str) -> (Startup, Exec, Option<String>) {
        let mut startup = Startup::new(caps);
        if startup.phase() != Phase::StartingWorkers {
            return (startup, Exec::Coop(CooperativeExecutor::new(4)), None);
        }
        match regia_web_jobs::browser::WorkerExecutor::spawn(worker_url, startup.workers()) {
            Ok(w) => (startup, Exec::Workers(w), None),
            Err(e) => {
                let _ = startup.worker_failed();
                (
                    startup,
                    Exec::Coop(CooperativeExecutor::new(4)),
                    Some(format!("{e:?}")),
                )
            }
        }
    }

    #[cfg(not(target_feature = "atomics"))]
    fn boot_threaded(_: &Capabilities, _: &str) -> (Startup, Exec, Option<String>) {
        (
            Startup::single(FallbackReason::NotIsolated),
            Exec::Coop(CooperativeExecutor::new(4)),
            None,
        )
    }

    /// Drive the worker bootstrap one step. Returns `starting`, `ready` or `fallback` (after the threaded
    /// instance terminated its workers).
    #[wasm_bindgen]
    pub fn fixture_poll() -> String {
        APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else {
                return "fallback".to_owned();
            };
            #[cfg(target_feature = "atomics")]
            if let Exec::Workers(w) = &mut app.exec {
                match w.bootstrap() {
                    regia_web_jobs::browser::Bootstrap::Ready => {
                        app.startup.workers_ready();
                    }
                    regia_web_jobs::browser::Bootstrap::Failed => {
                        app.failure = w.failure();
                        let _ = app.startup.worker_failed();
                    }
                    regia_web_jobs::browser::Bootstrap::Starting => {}
                }
            }
            if app.startup.phase() == Phase::TearingDownThreaded {
                #[cfg(target_feature = "atomics")]
                if let Exec::Workers(w) = &mut app.exec {
                    w.terminate();
                }
                let _ = app.startup.threaded_torn_down();
            }
            phase_text(&app.startup).to_owned()
        })
    }

    /// Initialize the game on the committed variant. False when refused (not committed, or a second time).
    #[wasm_bindgen]
    pub fn fixture_init_game(seed: f64) -> bool {
        APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else { return false };
            if app.startup.init_game().is_err() {
                return false;
            }
            bump_global("__regiaGameInits");
            app.game = Some(FixtureGame::new(seed as u64));
            true
        })
    }

    /// One frame. True once the game finished.
    #[wasm_bindgen]
    pub fn fixture_frame() -> bool {
        APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else { return true };
            let Some(game) = app.game.as_mut() else {
                return true;
            };
            game.frame(app.exec.as_dyn())
        })
    }

    /// Start the fault probe on the committed variant: one job that faults, then `echoes` plain jobs. False
    /// when not committed or already started. Threaded pages only (a fault on the single artifact is a trap of
    /// the page's own instance).
    #[wasm_bindgen]
    pub fn fixture_fault_start(echoes: u32) -> bool {
        APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else { return false };
            if app.fault.is_some() || !matches!(app.startup.phase(), Phase::Committed(_)) {
                return false;
            }
            let mut probe = FaultProbe {
                queue: JobQueue::new(Limits::default()),
                installed: Vec::new(),
                frames: 0,
            };
            let exec = app.exec.as_dyn();
            let mut ok = probe.queue.submit(exec, FAULT, vec![0]).is_ok();
            for i in 0..echoes {
                ok &= probe.queue.submit(exec, ECHO, i.to_le_bytes().to_vec()).is_ok();
            }
            app.fault = Some(probe);
            ok
        })
    }

    /// Start the same probe with `echoes` plain jobs and no faulting one.
    #[wasm_bindgen]
    pub fn fixture_echo_start(echoes: u32) -> bool {
        APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else { return false };
            if app.fault.is_some() || !matches!(app.startup.phase(), Phase::Committed(_)) {
                return false;
            }
            let mut probe = FaultProbe {
                queue: JobQueue::new(Limits::default()),
                installed: Vec::new(),
                frames: 0,
            };
            let exec = app.exec.as_dyn();
            let mut ok = true;
            for i in 0..echoes {
                ok &= probe.queue.submit(exec, ECHO, i.to_le_bytes().to_vec()).is_ok();
            }
            app.fault = Some(probe);
            ok
        })
    }

    /// Keep every worker busy and every job cell taken, with jobs that end only when their worker does. Call
    /// once per frame until it is true. Always false on the single artifact.
    #[wasm_bindgen]
    pub fn fixture_fill_cells() -> bool {
        #[cfg(target_feature = "atomics")]
        return APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else { return false };
            let Exec::Workers(pool) = &mut app.exec else {
                return false;
            };
            // One job runs on each worker, which gives its cell back; the rest stay parked.
            let jobs = regia_web_jobs::browser::CELLS + pool.counters().spawned as usize;
            if app.fill.is_none() {
                let queue = app.fill.insert(JobQueue::new(Limits {
                    max_in_flight: jobs,
                    ..Limits::default()
                }));
                for _ in 0..jobs {
                    let _ = queue.submit(&mut *pool, SPIN, Vec::new());
                }
            }
            pool.pump();
            pool.counters().posted == jobs as u64
        });
        #[cfg(not(target_feature = "atomics"))]
        false
    }

    /// Terminate the pool as it is and put a second pool of `workers` workers in its place. False when that
    /// pool did not start, and on the single artifact.
    #[wasm_bindgen]
    pub fn fixture_respawn(worker_url: &str, workers: u32) -> bool {
        #[cfg(target_feature = "atomics")]
        return APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else { return false };
            let Exec::Workers(pool) = &mut app.exec else {
                return false;
            };
            pool.terminate();
            match regia_web_jobs::browser::WorkerExecutor::spawn(worker_url, workers) {
                Ok(second) => {
                    *pool = second;
                    true
                }
                Err(_) => false,
            }
        });
        #[cfg(not(target_feature = "atomics"))]
        {
            let _ = (worker_url, workers);
            false
        }
    }

    /// One frame of the fault probe. True once every probe job installed.
    #[wasm_bindgen]
    pub fn fixture_fault_frame() -> bool {
        APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else { return true };
            let Some(probe) = app.fault.as_mut() else {
                return true;
            };
            probe.frames += 1;
            app.exec.as_dyn().pump();
            let mut done = Vec::new();
            probe.queue.install_ready(|c| done.push(c));
            for c in done {
                let outcome = match &c.result {
                    Ok(_) => "ok".to_owned(),
                    Err(e) => e.code().to_owned(),
                };
                probe.installed.push((c.handle.seq, c.kind, outcome));
            }
            probe.queue.in_flight() == 0
        })
    }

    /// Orderly shutdown step: cancels jobs, asks workers to close, terminates them once closed. True when done.
    #[wasm_bindgen]
    pub fn fixture_shutdown() -> bool {
        APP.with_borrow_mut(|a| {
            let Some(app) = a.as_mut() else { return true };
            if let Some(g) = app.game.as_mut() {
                g.shutdown();
            }
            match &mut app.exec {
                Exec::Coop(_) => true,
                #[cfg(target_feature = "atomics")]
                Exec::Workers(w) => {
                    if !app.shutdown_started {
                        app.shutdown_started = true;
                        w.begin_shutdown();
                    }
                    if w.closed() {
                        w.terminate();
                        true
                    } else {
                        false
                    }
                }
            }
        })
    }

    /// The instance's report as JSON.
    #[wasm_bindgen]
    pub fn fixture_report() -> String {
        APP.with_borrow(|a| {
            let Some(app) = a.as_ref() else {
                return "{}".to_owned();
            };
            let shared = wasm_bindgen::memory()
                .dyn_into::<js_sys::WebAssembly::Memory>()
                .map(|m| m.buffer().is_instance_of::<js_sys::SharedArrayBuffer>())
                .unwrap_or(false);
            #[cfg(target_feature = "atomics")]
            let pool = match &app.exec {
                Exec::Workers(w) => serde_json::to_value(w.counters()).unwrap_or_default(),
                Exec::Coop(_) => serde_json::Value::Null,
            };
            #[cfg(not(target_feature = "atomics"))]
            let pool = serde_json::Value::Null;
            serde_json::json!({
                "built_as": built_as(),
                "shared_memory": shared,
                "startup": app.startup,
                "failure": app.failure,
                "pool": pool,
                "report": app.game.as_ref().map(|g| g.report()),
                "run": app.game.as_ref().map(|g| g.run_facts()),
                "fault_probe": app.fault.as_ref().map(|p| serde_json::json!({
                    "installed": p.installed,
                    "frames": p.frames,
                    "in_flight": p.queue.in_flight(),
                })),
            })
            .to_string()
        })
    }
}
