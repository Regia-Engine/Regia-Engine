// SPDX-License-Identifier: MPL-2.0
//! Native/compat column costs on the full T3 query set. Run pinned to one idle CPU.
#![allow(clippy::unwrap_used)]
#[path = "../tests/native_support/mod.rs"]
pub mod native_support;
use native_support::*;
use regia_world_geom::SpanBuf;
use regia_world_geom::compat::surface::column;
use std::hint::black_box;
use std::time::Instant;

#[expect(
    clippy::disallowed_methods,
    reason = "bench timing: wall-clock cost of each query call, never an input to one (ADR-8367)"
)]
fn measure(points: &[[f32; 3]], mut query: impl FnMut([f32; 3])) -> (f64, f64) {
    // One call per column and per at-row, in source order, in every measured sweep.
    // Each observation times exactly one call. Timer overhead is retained equally in all kernels.
    for &p in points {
        query(black_box(p));
    }
    let mut times = Vec::new();
    for _ in 0..31 {
        for &p in points {
            let p = black_box(p);
            let start = Instant::now();
            query(p);
            times.push(start.elapsed().as_nanos() as f64);
        }
    }
    times.sort_by(f64::total_cmp);
    (times[times.len() / 2], times[(times.len() - 1) * 99 / 100])
}
/// The whole sweep under one timer: nanoseconds per call without a clock read around each call
/// (the median of 31 sweeps). Diagnostic; the bar reads the per-call medians of `measure`.
#[expect(
    clippy::disallowed_methods,
    reason = "bench timing: wall-clock cost of a sweep of query calls, never an input to one (ADR-8367)"
)]
fn sweep(points: &[[f32; 3]], mut query: impl FnMut([f32; 3])) -> f64 {
    let mut times = Vec::new();
    for _ in 0..31 {
        let start = Instant::now();
        for &p in points {
            query(black_box(p));
        }
        times.push(start.elapsed().as_nanos() as f64 / points.len() as f64);
    }
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}
/// How the per-call timings of `measure` are spread: their mean, and the share of calls at each
/// distinct reading around the median (a coarse clock gives few distinct readings: the median
/// is the reading at which the running share passes one half). Diagnostic (ADR-10159).
#[cfg(feature = "support_pages")]
#[expect(
    clippy::disallowed_methods,
    reason = "bench timing: wall-clock cost of each query call, never an input to one (ADR-8367)"
)]
fn spread(points: &[[f32; 3]], mut query: impl FnMut([f32; 3])) -> String {
    let mut times = Vec::new();
    for _ in 0..31 {
        for &p in points {
            let p = black_box(p);
            let start = Instant::now();
            query(p);
            times.push(start.elapsed().as_nanos() as u64);
        }
    }
    times.sort_unstable();
    let total = times.len() as f64;
    // The mean without the slowest 1 % (preemptions and first touches).
    let kept = &times[..times.len() * 99 / 100];
    let mean = kept.iter().sum::<u64>() as f64 / kept.len() as f64;
    let mut out = format!("mean_ns={mean:.1} readings");
    let mut at = 0usize;
    let mut shown = 0;
    while at < times.len() && shown < 9 {
        let value = times[at];
        let end = at + times[at..].partition_point(|&t| t == value);
        if end as f64 / total > 0.03 {
            out.push_str(&format!(" {value}:{:.3}", (end - at) as f64 / total));
            shown += 1;
        }
        if end as f64 / total > 0.97 {
            break;
        }
        at = end;
    }
    out
}
/// Runs of 16 consecutive calls under one clock pair: the median run, nanoseconds per call. For a
/// host whose clock ticks coarser than a call (ADR-10127 item 8, ADR-10159): it says how far under
/// or over a tick the call is. Diagnostic; the bar reads the per-call medians of `measure`.
#[cfg(feature = "support_pages")]
#[expect(
    clippy::disallowed_methods,
    reason = "bench timing: wall-clock cost of 16 query calls, never an input to one (ADR-8367)"
)]
fn runs16(points: &[[f32; 3]], mut query: impl FnMut([f32; 3])) -> f64 {
    let mut times = Vec::new();
    for _ in 0..31 {
        for run in points.as_chunks::<16>().0 {
            let run = black_box(*run);
            let start = Instant::now();
            for p in run {
                query(p);
            }
            times.push(start.elapsed().as_nanos() as f64 / 16.0);
        }
    }
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}
/// `COLUMN_PROFILE=<support|floors|ground|compat>[:<fixture>]` runs that kernel's sweep alone,
/// 300 times, for a sampling profiler (`perf record`, `simpleperf`), and prints nothing else.
#[expect(
    clippy::disallowed_methods,
    reason = "bench option: which kernel to loop for a profiler, read once before any query (ADR-8367)"
)]
fn profile_request() -> Option<(String, Option<String>)> {
    let value = std::env::var("COLUMN_PROFILE").ok()?;
    let mut parts = value.splitn(2, ':');
    let kernel = parts.next()?.to_owned();
    Some((kernel, parts.next().map(str::to_owned)))
}
fn main() {
    let profile = profile_request();
    for name in FIXTURES {
        if let Some((_, Some(only))) = &profile
            && only != name
        {
            continue;
        }
        let file = read(name);
        let geom = native(&file, name, 16.0);
        let state = geom.new_state();
        let mut ground_cooked = geom.cooked().clone();
        ground_cooked.tiles.clear();
        let ground_geom = regia_world_geom::WorldGeom::from_canonical_bytes(
            &regia_world_geom::cooked::encode_canonical(&ground_cooked).unwrap(),
        )
        .unwrap();
        let ground_state = ground_geom.new_state();
        let reference = mesh(&file, name);
        let terrain = terrain(name);
        let mut points = Vec::new();
        for row in file["columns"].as_array().unwrap() {
            let x = hex(&row["x"]);
            let z = hex(&row["z"]);
            points.push([x, 0.0, z]);
            for at in row["at"].as_array().unwrap() {
                points.push([x, hex(&at[0]), z]);
            }
        }
        #[cfg(feature = "support_pages")]
        let profile_pages = regia_world_geom::SupportPages::build(&geom);
        if let Some((kernel, _)) = &profile {
            let mut spans = SpanBuf::default();
            for _ in 0..300 {
                for &[x, y, z] in &points {
                    match kernel.as_str() {
                        "support" => {
                            black_box(geom.support(&state, x, z, y));
                        }
                        "floors" => {
                            geom.floors_at(&state, x, z, &mut spans);
                            black_box(&spans);
                        }
                        "ground" => {
                            black_box(ground_geom.support(&ground_state, x, z, y));
                        }
                        #[cfg(feature = "support_pages")]
                        "paged" => {
                            black_box(profile_pages.support(&geom, &state, x, z, y));
                        }
                        _ => {
                            black_box(column(terrain.as_ref(), Some(&reference), x, z).span_at(y));
                        }
                    }
                }
            }
            continue;
        }
        let support = measure(&points, |[x, y, z]| {
            black_box(geom.support(&state, x, z, y));
        });
        // The v0.8 support layout (ADR-10127) on the same points, after a check that it answers
        // what `support` answers on every one of them.
        #[cfg(feature = "support_pages")]
        let paged = {
            let pages = &profile_pages;
            let mut from_pages = 0usize;
            let mut probed = [0u64; 5];
            // Calls that read the ground, sit on a seam, ran the cluster rule, had several
            // footprints holding the point (`SupportPages::path`).
            let mut paths = [0u64; 4];
            for &[x, y, z] in &points {
                assert_eq!(
                    pages.support(&geom, &state, x, z, y),
                    geom.support(&state, x, z, y),
                    "{name}: x={x} z={z} y={y}"
                );
                from_pages += usize::from(pages.answers(&geom, &state, x, z, y));
                if let Some(path) = pages.path(&geom, &state, x, z, y) {
                    for (bit, count) in paths.iter_mut().enumerate() {
                        *count += u64::from((path >> bit) & 1);
                    }
                }
                for (sum, n) in probed.iter_mut().zip(pages.probe(x, z)) {
                    *sum += u64::from(n);
                }
            }
            let per_call = probed.map(|n| n as f64 / points.len() as f64);
            eprintln!(
                "COLUMN_DETAIL {name} paged per_call (footprints): cell_entries={:.2} covering={:.2} evaluated={:.2} holding={:.2} triangles_over_them={:.2}",
                per_call[0], per_call[1], per_call[2], per_call[3], per_call[4]
            );
            let share = paths.map(|n| n as f64 / points.len() as f64);
            eprintln!(
                "COLUMN_DETAIL {name} paged share_of_calls: ground_read={:.3} on_a_seam={:.3} cluster_rule={:.3} several_footprints={:.3}",
                share[0], share[1], share[2], share[3]
            );
            let timed = measure(&points, |[x, y, z]| {
                black_box(pages.support(&geom, &state, x, z, y));
            });
            let swept = sweep(&points, |[x, y, z]| {
                black_box(pages.support(&geom, &state, x, z, y));
            });
            let runs = runs16(&points, |[x, y, z]| {
                black_box(pages.support(&geom, &state, x, z, y));
            });
            eprintln!(
                "COLUMN_DETAIL {name} paged per_call_spread {}",
                spread(&points, |[x, y, z]| {
                    black_box(pages.support(&geom, &state, x, z, y));
                })
            );
            eprintln!(
                "COLUMN_DETAIL {name} empty per_call_spread {}",
                spread(&points, |p| {
                    black_box(p);
                })
            );
            (
                timed,
                swept,
                runs,
                from_pages,
                pages.resident_bytes(),
                pages.parts(),
            )
        };
        let mut spans = SpanBuf::default();
        let floors = measure(&points, |[x, _, z]| {
            geom.floors_at(&state, x, z, &mut spans);
            black_box(&spans);
        });
        let ground = measure(&points, |[x, y, z]| {
            black_box(ground_geom.support(&ground_state, x, z, y));
        });
        eprintln!(
            "COLUMN_DETAIL {name} ground_only_median_ns={:.3} resident_bytes={}",
            ground.0,
            geom.resident_bytes()
        );
        let compat = measure(&points, |[x, y, z]| {
            black_box(column(terrain.as_ref(), Some(&reference), x, z).span_at(y));
        });
        // What one timed call costs with nothing in it (the meter's own floor), and each kernel
        // without the per-call clock reads.
        let floor = measure(&points, |p| {
            black_box(p);
        });
        let support_sweep = sweep(&points, |[x, y, z]| {
            black_box(geom.support(&state, x, z, y));
        });
        let ground_sweep = sweep(&points, |[x, y, z]| {
            black_box(ground_geom.support(&ground_state, x, z, y));
        });
        let compat_sweep = sweep(&points, |[x, y, z]| {
            black_box(column(terrain.as_ref(), Some(&reference), x, z).span_at(y));
        });
        eprintln!(
            "COLUMN_DETAIL {name} timer_floor_median_ns={:.3} sweep_ns_per_call support={support_sweep:.1} ground_only={ground_sweep:.1} compat={compat_sweep:.1} sweep_ratio={:.4}",
            floor.0,
            support_sweep / compat_sweep
        );
        // The same columns moved off the mesh's vertices and seams (the T3 probes sit on them): what
        // a body standing inside a face costs. Diagnostic; the bar reads the T3 points below.
        let inside: Vec<[f32; 3]> = points.iter().map(|&[x, y, z]| [x + 0.37, y, z + 0.21]).collect();
        let inside_support = measure(&inside, |[x, y, z]| {
            black_box(geom.support(&state, x, z, y));
        });
        let inside_compat = measure(&inside, |[x, y, z]| {
            black_box(column(terrain.as_ref(), Some(&reference), x, z).span_at(y));
        });
        eprintln!(
            "COLUMN_DETAIL {name} inside_faces support_median_ns={:.3} support_p99_ns={:.3} compat_median_ns={:.3} ratio={:.4}",
            inside_support.0,
            inside_support.1,
            inside_compat.0,
            inside_support.0 / inside_compat.0
        );
        #[cfg(feature = "support_pages")]
        {
            let pages = &profile_pages;
            let inside_paged = measure(&inside, |[x, y, z]| {
                black_box(pages.support(&geom, &state, x, z, y));
            });
            let (timed, swept, runs, from_pages, bytes, parts) = paged;
            let compat_runs = runs16(&points, |[x, y, z]| {
                black_box(column(terrain.as_ref(), Some(&reference), x, z).span_at(y));
            });
            eprintln!(
                "COLUMN_DETAIL {name} runs_of_16_ns_per_call paged={runs:.1} compat={compat_runs:.1} ratio={:.4}",
                runs / compat_runs
            );
            println!(
                "COLUMN_V08 {name} calls={} paged_median_ns={:.3} paged_p99_ns={:.3} compat_median_ns={:.3} ratio={:.4} meets_bar={} sweep_ns_per_call={swept:.1} sweep_ratio={:.4} inside_faces_median_ns={:.3} inside_faces_ratio={:.4} answered_from_pages={from_pages} pages_bytes={bytes} directory_bytes={} mirror_bytes={} ground_table_bytes={} mirror_triangles={} footprints={}",
                points.len(),
                timed.0,
                timed.1,
                compat.0,
                timed.0 / compat.0,
                timed.0 <= 150.0 && timed.0 / compat.0 <= 0.25,
                swept / compat_sweep,
                inside_paged.0,
                inside_paged.0 / inside_compat.0,
                parts[0],
                parts[1],
                parts[2],
                parts[3],
                parts[4]
            );
        }
        println!(
            "COLUMN {name} calls={} support_median_ns={:.3} support_p99_ns={:.3} floors_median_ns={:.3} floors_p99_ns={:.3} compat_median_ns={:.3} compat_p99_ns={:.3} ratio={:.4} meets_bar={}",
            points.len(),
            support.0,
            support.1,
            floors.0,
            floors.1,
            compat.0,
            compat.1,
            support.0 / compat.0,
            support.0 <= 150.0 && support.0 / compat.0 <= 0.25
        );
    }
}
