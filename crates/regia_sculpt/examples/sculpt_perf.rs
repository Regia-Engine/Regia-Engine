// SPDX-License-Identifier: MPL-2.0
//! Run on a CPU build host with `cargo run -p regia_sculpt --release --example sculpt_perf`.

use std::time::Instant;

use regia_sculpt::{Brush, Mesh, Sample, Sculpt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mesh = Mesh::uv_sphere(500, 501, 1.0)?;
    let mut sculpt = Sculpt::new(mesh.clone())?;
    let brush = Brush {
        radius: 0.08,
        strength: 0.2,
        ..Brush::default()
    };
    sculpt.begin(brush.clone())?;
    let samples: Vec<_> = (0..200)
        .map(|i| Sample {
            center: [-0.4 + i as f32 * 0.004, 0.0, 1.0],
            normal: [0.0, 0.0, 1.0],
            pressure: 1.0,
            delta: [0.004, 0.0, 0.0],
            world_per_pixel: 0.001,
        })
        .collect();
    let mut times = Vec::new();
    let mut changed = 0;
    for &sample in &samples {
        let start = Instant::now();
        changed += sculpt.stroke(sample)?.changed_vertices;
        times.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    sculpt.end()?;
    let hash = sculpt.hash();
    let mut replay = Sculpt::new(mesh)?;
    replay.begin(brush)?;
    for sample in samples {
        replay.stroke(sample)?;
    }
    replay.end()?;
    if hash != replay.hash() {
        return Err("stroke replay hash mismatch".into());
    }
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    times.sort_by(f64::total_cmp);
    println!(
        "triangles=500000 samples=200 radius=0.08 changed_writes={changed} mean_ms={mean:.4} p50_ms={:.4} p95_ms={:.4} max_ms={:.4} replay_hash={hash}",
        times[100], times[190], times[199]
    );
    let start = Instant::now();
    let remesh = sculpt.remesh(0.08)?;
    println!(
        "remesh_ms={:.3} grid_points={} output_triangles={} input_volume={:.9} raw_volume={:.9} output_volume={:.9} volume_scale={:.9} relative_volume_error={:.9}",
        start.elapsed().as_secs_f64() * 1000.0,
        remesh.grid_points,
        sculpt.mesh().triangles.len(),
        remesh.input_volume,
        remesh.uncorrected_volume,
        remesh.output_volume,
        remesh.volume_scale,
        (remesh.output_volume / remesh.input_volume - 1.0).abs()
    );
    Ok(())
}
