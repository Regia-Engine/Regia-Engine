// SPDX-License-Identifier: MPL-2.0
//! The CPU cost of a runtime height edit re-placing the scatter tiles it touches (ADR-12625):
//! `ScatterField::heights_changed`, then the frame's `resit_step` under a re-sit budget, then the
//! next `update`, the work `resit_runtime_scatter` and the render extract do in an edit frame.
//!
//! A 4097 × 4097 map over 8192 m (2 m samples), two classes (rocks every 4 m, shrubs every
//! 1.5 m), the eye at the craters, and 20 craters of 128 × 128 samples (the largest height edit
//! of the runtime patch contract) near the eye, one edit every frame or one edit then frames
//! until its tiles are all placed again. Prints per-frame milliseconds; asserts no time, only
//! that every mode ends on the same instances bit for bit.
//!
//! Run: `cargo test --release -p regia_terrain --test suite scatter_resit_cost -- --ignored
//! --nocapture --test-threads 1`.

use std::sync::Arc;
use std::time::Instant;

use regia_terrain::{
    DirtyRect, RockStyle, ScatterClass, ScatterField, ScatterLibrary, ScatterMeshRef, ScatterSet,
    ScatterSource, TerrainMap, procedural_rock,
};

const N: u32 = 4097;
const WORLD: f32 = 8192.0;
const EYE: [f32; 3] = [0.0, 30.0, 0.0];
const EDITS: u32 = 21;

fn class(name: &str, cell: f32, fade: f32) -> ScatterClass {
    ScatterClass {
        name: name.into(),
        meshes: vec![ScatterMeshRef {
            mesh: "rock_a".into(),
            weight: 1.0,
            min_scale: 0.5,
            max_scale: 1.5,
            scale_bias: 1.0,
        }],
        cell_size: cell,
        density: 1.0,
        fade_start: fade * 0.75,
        fade_end: fade,
        align_to_normal: 1.0,
        tilt_max: 1.0,
        tilt_jitter: 0.0,
        ..ScatterClass::default()
    }
}

fn sample_world(s: u32) -> f32 {
    s as f32 / (N - 1) as f32 * WORLD - WORLD * 0.5
}

fn base_heights() -> Vec<f32> {
    let mut heights = Vec::with_capacity((N * N) as usize);
    for row in 0..N {
        for col in 0..N {
            let (x, z) = (sample_world(col), sample_world(row));
            heights
                .push(20.0 + 6.0 * (x / 97.0).sin() * (z / 131.0).cos() + 2.0 * (x / 23.0 + z / 37.0).sin());
        }
    }
    heights
}

/// Edit `i`: a 128 × 128 window centred near the eye, stepping 16 samples per edit, a bowl 6 m
/// deep, applied to `heights`; returns the edited map and the window.
fn crater(heights: &mut [f32], i: u32) -> (TerrainMap, DirtyRect) {
    let c0 = N / 2 - 64 + (i % 5) * 16;
    let r0 = N / 2 - 64 + (i % 3) * 16;
    let rect = DirtyRect {
        col_start: c0,
        col_end: c0 + 128,
        row_start: r0,
        row_end: r0 + 128,
    };
    for row in rect.row_start..rect.row_end {
        for col in rect.col_start..rect.col_end {
            let (dx, dz) = (col as f32 - (c0 + 64) as f32, row as f32 - (r0 + 64) as f32);
            let r = (dx * dx + dz * dz).sqrt() / 64.0;
            if r < 1.0 {
                heights[(row * N + col) as usize] -= 6.0 * (1.0 - r * r);
            }
        }
    }
    let map = TerrainMap::from_heights(N, N, heights.to_vec(), WORLD, 64.0, -32.0).expect("edited");
    (map, rect)
}

/// How a run spreads the re-sit.
#[derive(Clone, Copy, Debug)]
enum Mode {
    /// Every touched tile inside `heights_changed`, placed on the calling thread (the cost
    /// before ADR-12625).
    Serial,
    /// Every touched tile inside `heights_changed`, placed on the compute pool.
    AtOnce,
    /// At most `n` tiles a frame; an edit every frame.
    Budget(usize),
    /// At most `n` tiles a frame; one edit, then frames until its queue is empty.
    BudgetDrain(usize),
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn summary(label: &str, values: &mut [f64]) -> String {
    if values.is_empty() {
        return format!("{label}: none");
    }
    values.sort_by(f64::total_cmp);
    format!(
        "{label}: min {:.3} p50 {:.3} max {:.3} ms over {}",
        values[0],
        values[values.len() / 2],
        values[values.len() - 1],
        values.len()
    )
}

/// Runs the edits under `mode`; returns the final instance matrices as bits.
fn run(
    mode: Mode,
    map: &Arc<TerrainMap>,
    heights: &[f32],
    set: &ScatterSet,
    library: &ScatterLibrary,
) -> Vec<u32> {
    let mut field = ScatterField::new(set, ScatterSource::new(Arc::clone(map)), library, 1).expect("field");
    match mode {
        Mode::Serial => field.set_parallel_collect(false),
        Mode::AtOnce => {}
        Mode::Budget(n) | Mode::BudgetDrain(n) => field.set_resit_budget(n),
    }
    let t = Instant::now();
    field.settle_streaming(EYE);
    eprintln!("RESIT {mode:?}: field build + settle {:.1} ms", ms(t));
    let mut edited = heights.to_vec();
    let (mut edit_frames, mut drain_frames) = (Vec::new(), Vec::new());
    let mut drain_counts = Vec::new();
    for i in 0..EDITS {
        let (map_i, rect) = crater(&mut edited, i);
        let t = Instant::now();
        let mut stats = field.heights_changed(&map_i, &rect);
        if field.resit_queued() > 0 {
            stats.accumulate(&field.resit_step());
        }
        let resit = ms(t);
        let t = Instant::now();
        field.update(EYE);
        let update = ms(t);
        eprintln!(
            "RESIT {mode:?} edit {i}: resit {resit:.3} ms, update {update:.3} ms, touched {} rebuilt {} resat {} resident {} copied {} B, queued after {}",
            stats.tiles_touched,
            stats.tiles_rebuilt,
            stats.instances_resat,
            stats.tiles_resident,
            stats.heights_copied_bytes,
            field.resit_queued()
        );
        // Edit 0 carries the one copy of the whole height map (ADR-7638).
        if i > 0 {
            edit_frames.push(resit + update);
        }
        if let Mode::BudgetDrain(_) = mode {
            let mut frames = 1u32;
            while field.resit_queued() > 0 {
                let t = Instant::now();
                field.resit_step();
                field.update(EYE);
                if i > 0 {
                    drain_frames.push(ms(t));
                }
                frames += 1;
            }
            if i > 0 {
                drain_counts.push(f64::from(frames));
            }
        }
    }
    let t = Instant::now();
    let rest = field.finish_resit();
    let finish = ms(t);
    eprintln!(
        "RESIT {mode:?} result: {}",
        summary("edit frames 1..20 (resit + update)", &mut edit_frames)
    );
    if let Mode::BudgetDrain(_) = mode {
        eprintln!(
            "RESIT {mode:?} result: {}",
            summary("drain frames (step + update)", &mut drain_frames)
        );
        eprintln!(
            "RESIT {mode:?} result: {}",
            summary("frames per edit (count)", &mut drain_counts)
        );
    }
    eprintln!(
        "RESIT {mode:?} result: tiles left at the end {} (finished in {finish:.3} ms); instances {}",
        rest.tiles_touched,
        field.instance_models().len()
    );
    field
        .instance_models()
        .iter()
        .flatten()
        .flatten()
        .map(|v| v.to_bits())
        .collect()
}

#[test]
#[ignore = "measurement: prints per-edit re-sit milliseconds (ADR-12625); no timing assertion"]
fn runtime_crater_resit_cost() {
    let heights = base_heights();
    let map = Arc::new(TerrainMap::from_heights(N, N, heights.clone(), WORLD, 64.0, -32.0).expect("map"));
    let set = ScatterSet {
        classes: vec![class("rocks", 4.0, 400.0), class("shrubs", 1.5, 150.0)],
        ..ScatterSet::default()
    };
    let mut library = ScatterLibrary::new();
    library.insert(
        "rock_a".into(),
        procedural_rock(3, RockStyle::angular([0.5, 0.4, 0.35])),
    );
    eprintln!(
        "RESIT host threads {}",
        std::thread::available_parallelism().map_or(0, |n| n.get())
    );
    let reference = run(Mode::Serial, &map, &heights, &set, &library);
    for mode in [
        Mode::AtOnce,
        Mode::Budget(4),
        Mode::Budget(8),
        Mode::Budget(16),
        Mode::BudgetDrain(4),
        Mode::BudgetDrain(8),
        Mode::BudgetDrain(16),
    ] {
        let bits = run(mode, &map, &heights, &set, &library);
        assert!(
            bits == reference,
            "{mode:?} ends on other instances than the serial re-sit"
        );
    }
}
