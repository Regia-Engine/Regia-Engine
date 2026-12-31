// SPDX-License-Identifier: MPL-2.0
//! CPU time of body imprints per fixed step with 32 bodies dragging at once: the imprint
//! operations, the slump of the awake windows and the journal commit.
//!
//! `cargo run --release -p regia_terrain --example imprint_cost`

use std::time::Instant;

use regia_terrain::{ImprintContact, ImprintRuntime, ImprintSettings, TerrainDeformation, TerrainMap};

/// Samples per side: 0.25 m spacing over 128 m.
const SIDE: u32 = 513;
const WORLD_M: f32 = 128.0;
/// Length of a 60 Hz fixed step in microseconds.
const STEP_US: u32 = 16_667;
const BODIES: u64 = 32;
const COLUMNS: u64 = 8;
const WARM_STEPS: usize = 60;
const STEPS: usize = 600;
/// Drag speed in meters per second.
const SPEED_M_PER_S: f32 = 1.0;
/// Weight of a 500 kg crate in newtons.
const LOAD_N: f32 = 500.0 * 9.81;

/// The contact of body `body` after `step` fixed steps: a 1 m crate dragged along +X, the bodies
/// set out in rows so their furrows do not meet.
fn contact(body: u64, step: usize) -> ImprintContact {
    let column = (body % COLUMNS) as f32;
    let row = (body / COLUMNS) as f32;
    let travelled = step as f32 / 60.0 * SPEED_M_PER_S;
    let center = [-56.0 + column * 14.0 + travelled, -36.0 + row * 24.0];
    ImprintContact::pressed_box(body + 1, center, [0.5, 0.5], LOAD_N).sliding([SPEED_M_PER_S, 0.0])
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut map = TerrainMap::from_heights(
        SIDE,
        SIDE,
        vec![0.0; (SIDE * SIDE) as usize],
        WORLD_M,
        100.0,
        -50.0,
    )?;
    let settings = ImprintSettings {
        enabled: true,
        ..ImprintSettings::default()
    };
    let mut deform = TerrainDeformation::default();
    let mut runtime = ImprintRuntime::default();
    let mut contacts = Vec::with_capacity(BODIES as usize);
    let mut times_ms = Vec::with_capacity(STEPS);
    let (mut imprint_ops, mut slump_ops, mut cells) = (0_u64, 0_u64, 0_u64);
    for step in 0..WARM_STEPS + STEPS {
        contacts.clear();
        contacts.extend((0..BODIES).map(|body| contact(body, step)));
        let start = Instant::now();
        let report = runtime.step(&settings, &mut deform, &mut map, None, &contacts, STEP_US);
        let elapsed = start.elapsed();
        if step >= WARM_STEPS {
            times_ms.push(elapsed.as_secs_f64() * 1000.0);
            imprint_ops += u64::from(report.imprint_ops);
            slump_ops += u64::from(report.slump_ops);
            cells += u64::from(runtime.last_step_cells());
        }
    }
    times_ms.sort_by(f64::total_cmp);
    let mean = times_ms.iter().sum::<f64>() / times_ms.len() as f64;
    let median = times_ms[times_ms.len() / 2];
    let p95 = times_ms[times_ms.len() * 95 / 100];
    let max = times_ms[times_ms.len() - 1];
    println!(
        "{BODIES} bodies dragging at {SPEED_M_PER_S} m/s on a {SIDE}x{SIDE} grid of {} m, {STEPS} fixed steps",
        WORLD_M / (SIDE - 1) as f32
    );
    println!(
        "per step: {:.1} imprint ops, {:.1} slump ops, {:.0} relaxed samples x passes, {} windows awake at the end",
        imprint_ops as f64 / STEPS as f64,
        slump_ops as f64 / STEPS as f64,
        cells as f64 / STEPS as f64,
        runtime.windows().len()
    );
    println!("CPU ms per fixed step: mean {mean:.3}, median {median:.3}, p95 {p95:.3}, max {max:.3}");
    println!(
        "journal entries {}, moved volume {:.3} m^3",
        deform.journal_len(),
        runtime.moved_volume_m3()
    );
    Ok(())
}
