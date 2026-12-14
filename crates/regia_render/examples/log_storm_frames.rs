// SPDX-License-Identifier: MPL-2.0
//! Renderer frame time under a log storm (ADR-11291 acceptance probe). Each frame renders the
//! lookdev hull close-up offscreen with its readback wait (GPU plus submit and readback), and in
//! the storm modes first emits `events` unique tick-formatted `tracing` events on the frame
//! thread. Four modes run in alternating blocks, so drift and clock changes hit each one alike:
//!
//! - `quiet`: no subscriber, no events (the renderer's own frame time);
//! - `format_only`: the same events formatted into a null sink (the formatting cost alone);
//! - `queued_file`: the same events into the standard bounded file worker (`AsyncFileSink`);
//! - `sync_file`: the same events into the write-through `FileSink` (one OS write per event).
//!
//! Prints per-mode frame wall and frame-thread CPU p50/p99 and the delta from `quiet`. A manual
//! probe: no timing assertions, no goldens.
//!
//! ```text
//! cargo run --release -p regia_render --example log_storm_frames -- [width] [height] [rounds] [block] [events]
//! ```
//!
//! Defaults: 1280 720 12 25 100 (300 measured frames per mode after 20 warm-up frames). Prints
//! `skip: <reason>` and exits 0 without a GPU adapter. Select the card with `REGIA_GPU_INDEX` /
//! `REGIA_GPU_NAME`.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use regia_core::log::{AsyncFileOptions, AsyncFileSink, FileSink, TickFormat, set_tick};
use regia_core::profiling::thread_cpu_time;
use regia_render::{FrameRenderer, FrameScene, RenderDevice, hard_surface};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;

const WARM_FRAMES: usize = 20;

fn arg<T: std::str::FromStr>(i: usize, default: T) -> T {
    std::env::args()
        .nth(i)
        .and_then(|a| a.parse().ok())
        .unwrap_or(default)
}

/// The fmt layer the standard file output uses: no ANSI, tick-prefixed lines.
fn dispatch<W>(writer: W) -> tracing::Dispatch
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing::Dispatch::new(
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .event_format(TickFormat(tracing_subscriber::fmt::format().with_ansi(false)))
                .with_writer(writer),
        ),
    )
}

struct Mode {
    name: &'static str,
    /// `None` = no subscriber and no events.
    dispatch: Option<tracing::Dispatch>,
    wall: Vec<u128>,
    cpu: Vec<u128>,
}

fn quantiles(samples: &[u128]) -> Option<(f64, f64)> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let ms = |ns: u128| ns as f64 / 1e6;
    Some((ms(sorted[sorted.len() / 2]), ms(sorted[sorted.len() * 99 / 100])))
}

fn fmt_q(q: Option<(f64, f64)>) -> String {
    q.map_or_else(|| "n/a".to_owned(), |(p50, p99)| format!("{p50:.4} / {p99:.4}"))
}

/// Renders one frame, after `events` storm events when `storm` is set. Returns `(wall_ns, cpu_ns)`.
fn frame(
    renderer: &mut FrameRenderer,
    device: &RenderDevice,
    scene: &FrameScene<'_>,
    index: u64,
    events: usize,
    storm: bool,
) -> Result<(u128, Option<u128>), regia_render::RenderError> {
    set_tick(index);
    let cpu_start = thread_cpu_time();
    let start = Instant::now();
    if storm {
        for event in 0..events {
            tracing::info!(target: "storm", frame = index, event, "log storm");
        }
    }
    renderer.render_offscreen(device, scene)?;
    let wall = start.elapsed().as_nanos();
    let cpu = match (cpu_start, thread_cpu_time()) {
        (Some(start), Some(end)) => Some(end.saturating_sub(start).as_nanos()),
        _ => None,
    };
    Ok((wall, cpu))
}

fn run(width: u32, height: u32, rounds: usize, block: usize, events: usize) -> Result<(), String> {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            println!("skip: no GPU adapter ({err})");
            return Ok(());
        }
    };
    println!(
        "adapter {} ({:?}); {width}x{height}; {rounds} rounds x {block} frames per mode; {events} events/frame",
        device.capabilities.adapter_name, device.capabilities.backend
    );
    let mut lab = hard_surface::hull_closeup_scene();
    lab.width = width;
    lab.height = height;
    let scene = lab.as_frame_scene_with_quality(hard_surface::hull_closeup_quality());
    let mut renderer = FrameRenderer::new();

    let queued_dir = regia_test_utils::unique_temp_dir("log-storm-frames-queued");
    let sync_dir = regia_test_utils::unique_temp_dir("log-storm-frames-sync");
    let queued = AsyncFileSink::create(
        &queued_dir,
        1,
        AsyncFileOptions {
            // Keep the whole run under the cap so later frames do not become cheaper.
            max_file_bytes: 1024 * 1024 * 1024,
            ..Default::default()
        },
    )
    .map_err(|e| format!("queued sink: {e}"))?;
    let sync = FileSink::create(&sync_dir, 1).map_err(|e| format!("sync sink: {e}"))?;

    let mut modes = vec![
        Mode {
            name: "quiet",
            dispatch: None,
            wall: Vec::new(),
            cpu: Vec::new(),
        },
        Mode {
            name: "format_only",
            dispatch: Some(dispatch(std::io::sink)),
            wall: Vec::new(),
            cpu: Vec::new(),
        },
        Mode {
            name: "queued_file",
            dispatch: Some(dispatch(queued.clone())),
            wall: Vec::new(),
            cpu: Vec::new(),
        },
        Mode {
            name: "sync_file",
            dispatch: Some(dispatch(sync)),
            wall: Vec::new(),
            cpu: Vec::new(),
        },
    ];

    let mut index = 0_u64;
    for _ in 0..WARM_FRAMES {
        frame(&mut renderer, &device, &scene, index, events, false).map_err(|e| e.to_string())?;
        index += 1;
    }
    for round in 0..rounds {
        // Rotate the start mode each round so no mode always follows the same neighbour.
        let count = modes.len();
        for offset in 0..count {
            let mode = &mut modes[(round + offset) % count];
            let active = mode.dispatch.clone();
            let (wall, cpu) = (&mut mode.wall, &mut mode.cpu);
            let mut block_frames = || -> Result<(), String> {
                for _ in 0..block {
                    let (w, c) = frame(&mut renderer, &device, &scene, index, events, active.is_some())
                        .map_err(|e| e.to_string())?;
                    index += 1;
                    wall.push(w);
                    if let Some(c) = c {
                        cpu.push(c);
                    }
                }
                Ok(())
            };
            match &active {
                Some(d) => tracing::dispatcher::with_default(d, block_frames)?,
                None => block_frames()?,
            }
        }
    }

    let quiet_wall = quantiles(&modes[0].wall);
    let quiet_cpu = quantiles(&modes[0].cpu);
    println!("mode: frames; wall p50 / p99 ms; CPU p50 / p99 ms; wall p50 delta; CPU p50 delta");
    for mode in &modes {
        let wall = quantiles(&mode.wall);
        let cpu = quantiles(&mode.cpu);
        let delta = |a: Option<(f64, f64)>, b: Option<(f64, f64)>| match (a, b) {
            (Some(a), Some(b)) => format!("{:+.4} ms", a.0 - b.0),
            _ => "n/a".to_owned(),
        };
        println!(
            "{}: {}; {}; {}; {}; {}",
            mode.name,
            mode.wall.len(),
            fmt_q(wall),
            fmt_q(cpu),
            delta(wall, quiet_wall),
            delta(cpu, quiet_cpu)
        );
    }
    drop(modes);
    let drained = queued.flush_within(Duration::from_secs(60));
    println!("queued_file worker: drained={drained}; {:?}", queued.stats());
    drop(queued);
    let _ = std::fs::remove_dir_all(&queued_dir);
    let _ = std::fs::remove_dir_all(&sync_dir);
    if drained {
        Ok(())
    } else {
        Err("file worker did not drain".to_owned())
    }
}

fn main() -> ExitCode {
    let width = arg(1, 1280_u32);
    let height = arg(2, 720_u32);
    let rounds = arg(3, 12_usize).max(1);
    let block = arg(4, 25_usize).max(1);
    let events = arg(5, 100_usize);
    match run(width, height, rounds, block, events) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("log_storm_frames: {err}");
            ExitCode::FAILURE
        }
    }
}
