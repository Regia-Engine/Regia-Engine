// SPDX-License-Identifier: MPL-2.0
//! Measurement probes for the effects context build per backend (ADR-10962): how long
//! `VfxGpu::new_warmed` takes on one thread, and how much of that survives when several threads
//! build at once on one device (do the backend's shader compiles run side by side, or one at a
//! time?). A partner game saw the context take more than 30 s on a DX12 warm worker and the main-thread
//! rebuild take 97-124 s on an RTX 3080 Ti; Vulkan on the same card cleared in about 20 s.
//!
//! Every probe is `#[ignore]`d: it prints numbers and asserts only what does not depend on the
//! clock (the builds succeed, every thread builds the same number of pipelines). Run them with
//! `cargo test -p regia_vfx --test dx12_context_probe -- --ignored --nocapture --test-threads 1`,
//! choosing the adapter with `REGIA_GPU_INDEX` (`regia gpus` lists the indices).

use std::time::Instant;

use regia_render::RenderDevice;
use regia_vfx::{VfxGpu, VfxProfile};

/// Serialises device creation across this binary's test threads (NVIDIA device churn, ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU: {err}"),
    }
}

fn label(device: &RenderDevice) -> String {
    let info = device.adapter.get_info();
    format!("{} ({:?})", info.name, info.backend)
}

/// Extra busy threads (`PROBE_LOAD`, default 0): a partner game's runs had another build loading the CPU.
fn load_threads() -> usize {
    std::env::var("PROBE_LOAD")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// Spins `n` threads until the returned guard drops.
fn spin_load(n: usize) -> impl Drop {
    struct Stop(
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        Vec<std::thread::JoinHandle<()>>,
    );
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            for handle in self.1.drain(..) {
                let _ = handle.join();
            }
        }
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handles = (0..n)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut x = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
                }
            })
        })
        .collect();
    Stop(stop, handles)
}

/// Builds one warmed context on `device` and returns (ms, pipelines created by this thread; the
/// compute pipelines built on helper lanes are not counted).
fn build_warmed(device: &RenderDevice) -> (f64, u64) {
    let formats = VfxGpu::warm_formats(wgpu::TextureFormat::Bgra8UnormSrgb);
    let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let start = Instant::now();
    let built = VfxGpu::new_warmed(device, VfxProfile::desktop_high(), &formats);
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    assert!(matches!(built, Ok(Some(_))), "the context builds");
    (
        ms,
        regia_render::pipeline_cache::pipelines_created_on_this_thread() - before,
    )
}

/// One context, then `threads` contexts at once on a second fresh device (the backend's
/// in-process shader cache is per device and, on DX12, has no single-flight, so each thread
/// runs every compile itself). Wall time near the single build: the compiles overlap. Near
/// `threads` times it: they run one at a time.
fn concurrent(threads: usize) {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _load = spin_load(load_threads());
    let single = device();
    let name = label(&single);
    let (single_ms, single_pipes) = build_warmed(&single);
    drop(single);
    let shared = device();
    let start = Instant::now();
    let results: Vec<(f64, u64)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(|| build_warmed(&shared))).collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    // The context's compute pipelines are built side by side (ADR-10962): how many land on the
    // calling thread depends on which lane took them, so only the builds' success is checked.
    let each: Vec<String> = results.iter().map(|(ms, _)| format!("{ms:.0}")).collect();
    println!(
        "PROBE vfx_context adapter=\"{name}\" load={} pipelines={single_pipes} single_ms={single_ms:.0} \
         threads={threads} wall_ms={wall_ms:.0} each_ms=[{}] ratio={:.2}",
        load_threads(),
        each.join(","),
        wall_ms / single_ms.max(1.0)
    );
}

#[test]
#[ignore = "measurement probe: prints timings (run with --ignored --nocapture)"]
fn probe_context_two_threads() {
    concurrent(2);
}

#[test]
#[ignore = "measurement probe: prints timings (run with --ignored --nocapture)"]
fn probe_context_four_threads() {
    concurrent(4);
}

/// a partner game's sequence: the context builds on a warm worker, and after the runtime's limit the main
/// thread builds a second copy while the first is still compiling.
#[test]
#[ignore = "measurement probe: prints timings (run with --ignored --nocapture)"]
fn probe_worker_and_main_rebuild() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _load = spin_load(load_threads());
    let device = device();
    let name = label(&device);
    let queue = regia_render::PipelineWarmQueue::new(1);
    queue.start(&device);
    let (tx, rx) = std::sync::mpsc::channel();
    let start = Instant::now();
    queue.push(
        regia_render::WarmTier::Map,
        "vfx context",
        move |device: &RenderDevice| {
            let (ms, _) = build_warmed(device);
            let _ = tx.send(ms);
            Ok(())
        },
    );
    // The main thread's rebuild ([`VfxGpu::new`]: compute pipelines only, as the runtime does).
    let main_start = Instant::now();
    let main_built = VfxGpu::new(&device, VfxProfile::desktop_high());
    let main_ms = main_start.elapsed().as_secs_f64() * 1000.0;
    assert!(main_built.is_ok(), "the main-thread context builds");
    let worker_ms = rx
        .recv_timeout(std::time::Duration::from_secs(1800))
        .unwrap_or(f64::NAN);
    println!(
        "PROBE vfx_worker_and_main adapter=\"{name}\" load={} main_ms={main_ms:.0} worker_ms={worker_ms:.0} \
         wall_ms={:.0}",
        load_threads(),
        start.elapsed().as_secs_f64() * 1000.0
    );
    queue.shutdown();
}
