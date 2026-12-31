// SPDX-License-Identifier: MPL-2.0
//! CT-32 runtime terrain scale bench (ADR-8684): the terrain half of the content scale proof that
//! also runs on Android (`cargo ndk -t arm64-v8a test --release -p regia_terrain --test
//! content_scale_runtime --no-run`, then the binary over adb with `--ignored --nocapture`). The
//! bench prints one `REGIA_SCALE_ROW {json}` line per size; `regia_cli`'s `content_scale` sample
//! turns them into a report with `--rows`. The always-on test checks only counters.

use std::time::Instant;

use regia_terrain::overview::{OverviewSettings, bake_overview};
use regia_terrain::source::{ImportLimits, JsonImportProgress, TerrainSource};

/// Same generator as `regia_asset_pipeline::content_scale::generate::terrain_json`.
fn terrain_json(side: u32) -> Vec<u8> {
    let n = u64::from(side) * u64::from(side);
    let mut out = Vec::with_capacity(n as usize * 6 + 256);
    out.extend_from_slice(
        format!(
            "{{\"schema\":2,\"grid\":{{\"cols\":{side},\"rows\":{side},\"cell_m\":2.0}},\
             \"units\":{{\"kind\":\"counts\",\"meters_per_count\":0.125,\"zero_counts\":1000}},\"counts\":["
        )
        .as_bytes(),
    );
    for i in 0..n {
        let (x, z) = (i % u64::from(side), i / u64::from(side));
        let count = 1000 + (x + z) % 4096 + ((x / 32 + z / 32) % 2) * 100;
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(count.to_string().as_bytes());
    }
    out.extend_from_slice(b"]}");
    out
}

fn import(json: &[u8]) -> (TerrainSource, JsonImportProgress) {
    let mut peak = JsonImportProgress::default();
    let source = TerrainSource::from_json_with_observer(json, ImportLimits::default(), |p| {
        peak.samples_charged = peak.samples_charged.max(p.samples_charged);
        peak.sample_capacity = peak.sample_capacity.max(p.sample_capacity);
        std::ops::ControlFlow::Continue(())
    })
    .expect("import");
    (source, peak)
}

#[test]
fn runtime_import_keeps_one_copy_of_the_samples() {
    let (source, peak) = import(&terrain_json(128));
    assert_eq!(source.counts().len(), 128 * 128);
    assert_eq!(peak.samples_charged, 128 * 128);
    assert!(peak.sample_capacity <= 128 * 128);
}

#[test]
#[ignore = "CT-32 benchmark: prints REGIA_SCALE_ROW lines; no timing assertion"]
fn terrain_scale_bench() {
    let sides: Vec<u32> = std::env::var("REGIA_SCALE_SIDES")
        .ok()
        .map(|v| v.split(',').filter_map(|s| s.trim().parse().ok()).collect())
        .unwrap_or_else(|| vec![1024, 2048, 4096]);
    for side in sides {
        let json = terrain_json(side);
        let samples = u64::from(side) * u64::from(side);
        let mut elapsed = Vec::new();
        let mut peak = JsonImportProgress::default();
        for _ in 0..3 {
            let start = Instant::now();
            let (source, p) = import(&json);
            let image = bake_overview(
                &source,
                &OverviewSettings {
                    size: [512, 512],
                    ..Default::default()
                },
            )
            .expect("overview");
            assert_eq!(image.dimensions(), [512, 512]);
            elapsed.push(start.elapsed().as_nanos() as u64);
            peak = p;
        }
        elapsed.sort_unstable();
        let rss = regia_test_utils::regia::platform::procfs::self_status()
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmHWM:"))
                    .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
                    .map(|kib| kib * 1024)
            });
        let row = serde_json::json!({
            "workload": "terrain",
            "size": samples,
            "status": "complete",
            "detail": "runtime bench: import + 512x512 overview",
            "counters": {
                "elements": samples,
                "work": peak.samples_charged,
                "work_kind": "samples_charged",
                "work_bound": samples,
                "reads": 1,
                "read_bytes": json.len(),
                "decodes": 1,
                "decoded_bytes": samples * 2,
                "peak_charged_bytes": peak.sample_capacity * 2,
                "charged_limit_bytes": samples * 2,
                "findings": 512 * 512,
            },
            "measurement": {
                "elapsed_ns": elapsed,
                "min_ns": elapsed[0],
                "p50_ns": elapsed[1],
                "p90_ns": elapsed[2],
                "p99_ns": elapsed[2],
                "max_ns": elapsed[2],
                "peak_rss_bytes": rss,
                "sample_unit": "repetition",
            },
        });
        println!("REGIA_SCALE_ROW {row}");
    }
}
