// SPDX-License-Identifier: MPL-2.0
//! ADR-10990 (a partner game: closing the window during a DX12 cold load took about 80 s): a quit while a
//! warm worker is inside a pipeline compile does not wait for the compile. A slow fake compiler
//! (a warm job that ignores the cancel and returns only when the test releases it, after the exit)
//! stands in for DXC: the clean exit returns with the job still running and reports it abandoned,
//! and the end of the process would not wait for it either (it ends as a deliberate exit, no exit
//! handlers beside a thread in the driver).
//!
//! `cargo test -p regia_render --test clean_exit_abandons_compiles`

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use regia_app::prelude::*;
use regia_asset::{AssetPlugin, AssetServerSettings};
use regia_platform::{AppLifecycle, ExitStep, LifecycleEvent, run_clean_exit};
use regia_render::{PipelineWarmQueue, RenderDevice, RenderPlugin, WarmTier};

#[test]
fn a_quit_during_a_pipeline_compile_does_not_wait_for_it() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip clean_exit_abandons_compiles: no GPU device ({err})");
            return;
        }
    };
    let dir = regia_test_utils::unique_temp_dir("regia-clean-exit-abandon");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(AssetPlugin {
            settings: AssetServerSettings {
                project_root: dir.clone(),
                platform: "linux".into(),
                content_dir: None,
            },
        })
        .add_plugins(RenderPlugin { headless: true })
        .init_resource::<AppLifecycle>()
        .add_message::<LifecycleEvent>()
        .insert_resource(device.clone());
    app.finish_plugins();
    app.update();

    let queue = app.world().resource::<PipelineWarmQueue>().clone();
    queue.set_engine_jobs(false);
    queue.set_threads(1);
    let (started_tx, started) = std::sync::mpsc::channel::<()>();
    // The test keeps the sender: nothing the exit does releases the compile.
    let (release, resume) = std::sync::mpsc::channel::<()>();
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    queue.push(
        WarmTier::Map,
        "slow fake compile",
        move |_device: &RenderDevice| {
            let _ = started_tx.send(());
            // A driver compile: no cancel check inside, it returns when it is done.
            let _ = resume.recv();
            done.store(true, Ordering::SeqCst);
            Ok(())
        },
    );
    queue.start(&device);
    started
        .recv_timeout(Duration::from_secs(120))
        .expect("the slow compile started");
    drop(queue);
    drop(device);

    let t = Instant::now();
    let report = run_clean_exit(
        &mut app,
        &[LifecycleEvent::Suspended, LifecycleEvent::WillTerminate],
    );
    let took = t.elapsed();
    let still_compiling = !finished.load(Ordering::SeqCst);
    let gpu = regia_render::last_gpu_exit_report().expect("the renderer's hooks ran");
    eprintln!("clean exit during a compile in {took:?}: {report:?}\nrenderer: {gpu:?}");
    let steps: Vec<ExitStep> = report.steps.iter().map(|s| s.step).collect();
    assert_eq!(steps, ExitStep::ALL);
    assert!(
        still_compiling,
        "the clean exit returned only after the compile it should have abandoned"
    );
    assert!(gpu.warm_stopped, "{gpu:?}");
    assert_eq!(gpu.compiles_abandoned, 1, "{gpu:?}");

    // The end of the process: its wait returns the compiler at once as abandoned (the budget
    // here is an hour; the compile is released only after the wait returned).
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let _ = tx.send(regia_platform::gpu_workers().wait(Duration::from_secs(3600)));
    });
    let left = rx
        .recv_timeout(Duration::from_secs(120))
        .expect("the end of the process waited for the abandoned compile");
    waiter.join().expect("waiter");
    assert!(
        left.iter()
            .any(|w| w.abandoned && w.name.starts_with("regia-pipeline-warm-")),
        "{left:?}"
    );
    assert!(
        left.iter().all(|w| w.abandoned),
        "only the abandoned compile is left: {left:?}"
    );

    release.send(()).expect("the compile is still waiting");
    assert!(
        regia_render::pipeline_warm::join_leftover_workers(Duration::from_secs(120)) == 0,
        "the released compile ended"
    );
    assert!(finished.load(Ordering::SeqCst));
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}
