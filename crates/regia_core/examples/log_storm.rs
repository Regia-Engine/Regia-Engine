// SPDX-License-Identifier: MPL-2.0
//! Manual producer CPU/wall-time probe: `cargo run -p regia_core --example log_storm`.
//! Compares formatting into a null sink with queued file output. No timing assertions or GPU.
//! CPU quantiles are `None` where the platform does not expose a thread CPU clock.

use std::time::{Duration, Instant};

use regia_core::log::{AsyncFileOptions, AsyncFileSink, TickFormat};
use regia_core::profiling::thread_cpu_time;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;

#[cfg(target_os = "linux")]
#[path = "log_storm/platform/linux.rs"]
mod platform;
#[cfg(not(target_os = "linux"))]
mod platform {
    /// Scheduler counters are optional on platforms without the Linux proc interface.
    pub(super) fn snapshot() -> Option<[u64; 5]> {
        None
    }
}

const FRAMES: usize = 10_000;
const EVENTS: usize = 100;

fn quantiles(mut samples: Vec<u128>) -> Option<(u128, u128)> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    Some((samples[samples.len() / 2], samples[samples.len() * 99 / 100]))
}

fn measure<W>(name: &str, writer: W)
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .event_format(TickFormat(tracing_subscriber::fmt::format().with_ansi(false)))
            .with_writer(writer),
    );
    let dispatch = tracing::Dispatch::new(subscriber);
    let mut wall = Vec::with_capacity(FRAMES);
    let mut cpu = Vec::with_capacity(FRAMES);
    let before = platform::snapshot();
    tracing::dispatcher::with_default(&dispatch, || {
        for frame in 0..FRAMES {
            let cpu_start = thread_cpu_time();
            let start = Instant::now();
            for event in 0..EVENTS {
                tracing::info!(target: "storm", frame, event, "log storm");
            }
            wall.push(start.elapsed().as_nanos());
            if let (Some(start), Some(end)) = (cpu_start, thread_cpu_time()) {
                cpu.push(end.saturating_sub(start).as_nanos());
            }
        }
    });
    let after = platform::snapshot();
    let wall_total: u128 = wall.iter().sum();
    let cpu_total: u128 = cpu.iter().sum();
    println!(
        "{name}: {FRAMES} frames, {EVENTS} events/frame; wall p50/p99 ns {:?}; CPU p50/p99 ns {:?}; wall total ns {wall_total}; CPU total ns {cpu_total}",
        quantiles(wall),
        quantiles(cpu)
    );
    if let (Some(before), Some(after)) = (before, after) {
        let delta: Vec<u64> = after
            .iter()
            .zip(before)
            .map(|(after, before)| after.saturating_sub(before))
            .collect();
        println!(
            "{name}: Linux scheduler deltas [run_ns, runnable_wait_ns, slices, voluntary_switches, involuntary_switches] {delta:?}"
        );
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = regia_test_utils::unique_temp_dir("log-storm-cpu-probe");
    measure("format_only", std::io::sink);
    let sink = AsyncFileSink::create(
        &dir,
        1,
        AsyncFileOptions {
            // Keep the entire measurement under the cap so later frames do not become cheaper.
            max_file_bytes: 1024 * 1024 * 1024,
            ..Default::default()
        },
    )?;
    measure("queued_file", sink.clone());
    let drained = sink.flush_within(Duration::from_secs(30));
    println!("queued_file: drained={drained}; {:?}", sink.stats());
    drop(sink);
    std::fs::remove_dir_all(dir)?;
    if !drained {
        return Err(std::io::Error::other("file worker did not drain").into());
    }
    Ok(())
}
