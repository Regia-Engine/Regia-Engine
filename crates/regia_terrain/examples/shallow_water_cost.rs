// SPDX-License-Identifier: MPL-2.0
//! GPU time and memory of the shallow-water window (spec 148 § 9), for windows of 256² and 512² cells.
//!
//! ```text
//! cargo run --release -p regia_terrain --example shallow_water_cost
//! ```
//!
//! Add `-- --sediment` to time matched spring-fed frames with the suspended layer off and on.

use std::error::Error;

use regia_render::RenderDevice;
use regia_terrain::AnalyticBed;
use regia_terrain::shallow_water::{ShallowSource, ShallowSourceKind, ShallowWaterConfig, ShallowWaterGpu};

/// Rolling hills; water at height 0 covers a little over half of them.
fn hills(x: f32, z: f32) -> f32 {
    2.0 * (x * 0.11).sin() * (z * 0.09).cos() - 0.3
}

fn main() -> Result<(), Box<dyn Error>> {
    let device = RenderDevice::shared_headless()?;
    let info = device.adapter.get_info();
    println!(
        "{} ({:?}, {} {})",
        info.name, info.backend, info.driver, info.driver_info
    );
    let sediment = std::env::args().any(|arg| arg == "--sediment");
    for size in [256, 512] {
        for substeps in [1, 2, 4, 8] {
            let mut config = ShallowWaterConfig {
                size,
                rest_level: Some(0.0),
                ..ShallowWaterConfig::default()
            };
            if sediment {
                config.sources.push(ShallowSource {
                    id: 1,
                    kind: ShallowSourceKind::Spring,
                    center: [0.0; 2],
                    radius: 4.0,
                    rate: 0.2,
                });
            }
            let measure = |config| {
                ShallowWaterGpu::measure_cost(&device, config, &AnalyticBed::new(hills), substeps, 200)
            };
            let cost = measure(config.clone())?;
            let time = cost
                .compute_ms
                .map_or_else(|| "no timestamps".to_owned(), |ms| format!("{ms:.4} ms"));
            println!(
                "{size}x{size}, {substeps} substeps: {time}, {:.2} MiB",
                cost.gpu_bytes as f64 / (1024.0 * 1024.0)
            );
            if sediment {
                config.sediment.enabled = true;
                let stirred = measure(config)?;
                let added = cost.compute_ms.zip(stirred.compute_ms).map_or_else(
                    || "no timestamps".to_owned(),
                    |(before, after)| format!("{after:.4} ms, added {:+.4} ms", after - before),
                );
                println!(
                    "  with sediment {added}, added {:.2} MiB",
                    (stirred.gpu_bytes - cost.gpu_bytes) as f64 / (1024.0 * 1024.0)
                );
            }
        }
    }
    Ok(())
}
