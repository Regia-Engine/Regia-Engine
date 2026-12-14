// SPDX-License-Identifier: MPL-2.0
//! Content scale proof sample and report aggregator (CT-32, ADR-8684).
//!
//! Measures the scale ladder on this machine, in this build, and writes one
//! `regia.content_scale.v1` report:
//!
//! ```text
//! cargo run --release -p regia_cli --example content_scale -- --device n150 --tier 1 --out n150.json
//! cargo run --release -p regia_cli --example content_scale -- --device deck --workload closure --size 100000 --out deck.json
//! cargo run --release -p regia_cli --example content_scale -- --merge n150.json deck.json pixel.json --out matrix.json
//! cargo run --release -p regia_cli --example content_scale -- --device pixel9pro --rows pixel-bench.txt --out pixel.json
//! cargo run --release -p regia_cli --example content_scale -- --write-samples samples/
//! ```
//!
//! Timing, allocations and peak RSS are benchmark output only: nothing here fails on a time
//! budget. The deterministic counters are the same ones `content_scale_counters` asserts. A row
//! over a limit is reported `incomplete`, never complete; a cell without evidence stays
//! `unverified` in the matrix with the command that measures it.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use regia_asset_pipeline::content_scale::{
    self, Measurement, ScaleControl, ScaleLimits, ScaleReport, ScaleRow, Workload, generate,
};
use regia_cli::package_hygiene::Policy;
use regia_cli::package_hygiene::scale::{StreamFill, run_package_stream};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

struct Args {
    device: String,
    tiers: Vec<usize>,
    workloads: Vec<Workload>,
    size: Option<u64>,
    repeat: usize,
    out: Option<PathBuf>,
    merge: Vec<PathBuf>,
    rows: Option<PathBuf>,
    samples: Option<PathBuf>,
    sparse_from: u64,
    hygiene_defaults: bool,
    limits: ScaleLimits,
}

fn parse() -> Result<Args, String> {
    let mut args = Args {
        device: "dev".into(),
        tiers: vec![0],
        workloads: Workload::ALL.to_vec(),
        size: None,
        repeat: 5,
        out: None,
        merge: Vec::new(),
        rows: None,
        samples: None,
        sparse_from: 2 * content_scale::GIB,
        hygiene_defaults: false,
        limits: ScaleLimits::default(),
    };
    let mut it = std::env::args().skip(1);
    let mut workloads = Vec::new();
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        let number = |v: String| v.parse::<u64>().map_err(|e| format!("{v}: {e}"));
        match flag.as_str() {
            "--device" => args.device = value()?,
            "--tier" => {
                let v = value()?;
                args.tiers = if v == "all" {
                    vec![0, 1, 2]
                } else {
                    vec![number(v)?.min(2) as usize]
                };
            }
            "--workload" => {
                let v = value()?;
                workloads.push(Workload::from_id(&v).ok_or_else(|| format!("unknown workload {v}"))?);
            }
            "--size" => args.size = Some(number(value()?)?),
            "--repeat" => args.repeat = number(value()?)?.clamp(1, 1000) as usize,
            "--out" => args.out = Some(PathBuf::from(value()?)),
            "--rows" => args.rows = Some(PathBuf::from(value()?)),
            "--write-samples" => args.samples = Some(PathBuf::from(value()?)),
            "--hygiene-default-rules" => args.hygiene_defaults = true,
            "--sparse-from" => args.sparse_from = number(value()?)?,
            "--max-work" => args.limits.max_work = Some(number(value()?)?),
            "--max-charged-bytes" => args.limits.max_charged_bytes = Some(number(value()?)?),
            "--merge" => {
                for path in it.by_ref() {
                    if path == "--out" {
                        args.out = it.next().map(PathBuf::from);
                        break;
                    }
                    args.merge.push(PathBuf::from(path));
                }
            }
            "--help" | "-h" => return Err(String::new()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if !workloads.is_empty() {
        args.workloads = workloads;
    }
    Ok(args)
}

/// The package-stream policy: the bounded-width rules that stream (a planted forbidden string,
/// default limits), or with `--hygiene-default-rules` the default rule set, whose secret signatures
/// stream through bounded forms (KI-TL-031); the e-mail rule, when enabled, still refuses a file
/// over `max_memory_bytes` (`unbounded_regex`).
fn stream_policy(defaults: bool) -> Policy {
    if defaults {
        return Policy::default();
    }
    Policy {
        forbidden_strings: vec!["scale-proof-planted-term".into()],
        scan_names: false,
        scan_secrets: false,
        scan_emails: false,
        ..Policy::default()
    }
}

/// Peak resident set (`VmHWM`) where the platform reports it; `None` elsewhere.
fn peak_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

fn measure_row(workload: Workload, size: u64, args: &Args, scratch: &Path) -> ScaleRow {
    let dir = scratch.join(format!("{}-{size}", workload.id()));
    let control = ScaleControl::default();
    let run = || -> ScaleRow {
        match workload {
            Workload::PackageStream => {
                let fill = if size >= args.sparse_from {
                    StreamFill::Sparse
                } else {
                    StreamFill::Pattern
                };
                run_package_stream(size, &stream_policy(args.hygiene_defaults), &dir, fill)
            }
            _ => content_scale::run_row(workload, size, &control, &dir),
        }
    };
    let mut elapsed = Vec::with_capacity(args.repeat);
    let mut first: Option<ScaleRow> = None;
    let mut allocs = None;
    // The warm-lint row is the second scan by construction; one repetition is cold + warm.
    let repeat = if workload == Workload::WarmLint {
        args.repeat.min(3)
    } else {
        args.repeat
    };
    for i in 0..repeat {
        let start = Instant::now();
        let (row, counted) = alloc_counter::measure(run);
        elapsed.push(start.elapsed().as_nanos() as u64);
        if i == 0 {
            allocs = Some(counted);
            first = Some(row);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    let mut row = first.unwrap_or_else(|| ScaleRow::complete(workload, size, Default::default()));
    row.apply_limits(&args.limits);
    let mut m = Measurement::from_elapsed(elapsed);
    m.allocations = allocs.as_ref().map(|a| a.allocs);
    m.allocated_bytes = allocs.as_ref().map(|a| a.bytes);
    m.peak_rss_bytes = peak_rss_bytes();
    row.measurement = Some(m);
    row
}

/// 44.1 kHz mono 16-bit PCM WAV of `frames` samples.
fn wav(frames: u32, sample: impl Fn(u32) -> i16) -> Vec<u8> {
    let data = frames * 2;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&44_100_u32.to_le_bytes());
    out.extend_from_slice(&88_200_u32.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for i in 0..frames {
        out.extend_from_slice(&sample(i).to_le_bytes());
    }
    out
}

/// One triangle and a joint whose translation clip has the given key times (two keys).
fn clip_glb(times: &[f32; 2]) -> Vec<u8> {
    let floats: Vec<f32> = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
        .into_iter()
        .chain(times.iter().copied())
        .chain([0.0, 0.0, 0.0, 0.0, 1.0, 0.0])
        .collect();
    let bin: Vec<u8> = floats.iter().flat_map(|f| f.to_le_bytes()).collect();
    let json = serde_json::json!({
        "asset": {"version": "2.0", "generator": "regia content_scale sample"},
        "scene": 0, "scenes": [{"nodes": [0, 1]}],
        "nodes": [{"mesh": 0}, {"name": "joint"}],
        "skins": [{"joints": [1]}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]},
            {"bufferView": 1, "componentType": 5126, "count": 2, "type": "SCALAR",
             "min": [times[0].min(times[1])], "max": [times[0].max(times[1])]},
            {"bufferView": 2, "componentType": 5126, "count": 2, "type": "VEC3"},
        ],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": 36},
            {"buffer": 0, "byteOffset": 36, "byteLength": 8},
            {"buffer": 0, "byteOffset": 44, "byteLength": 24},
        ],
        "buffers": [{"byteLength": bin.len()}],
        "animations": [{"samplers": [{"input": 1, "output": 2}],
            "channels": [{"sampler": 0, "target": {"node": 1, "path": "translation"}}]}],
    });
    generate::glb(&json, bin)
}

fn write_samples(root: &Path) -> std::io::Result<()> {
    let mesh = root.join("mesh-material");
    std::fs::create_dir_all(mesh.join("assets"))?;
    std::fs::write(
        mesh.join("assets/duplicated.glb"),
        generate::geometry_glb(64, 4, false),
    )?;
    std::fs::write(mesh.join("assets/pile.glb"), generate::geometry_glb(64, 0, true))?;
    let media = root.join("texture-audio-clip");
    std::fs::create_dir_all(media.join("assets"))?;
    let checker = image::RgbaImage::from_fn(64, 64, |x, y| {
        let on = (x / 8 + y / 8) % 2 == 0;
        image::Rgba(if on {
            [200, 200, 200, 255]
        } else {
            [40, 40, 40, 255]
        })
    });
    checker
        .save(media.join("assets/checker.png"))
        .map_err(std::io::Error::other)?;
    std::fs::write(
        media.join("assets/tone.wav"),
        wav(4_410, |i| {
            ((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 8_000.0) as i16
        }),
    )?;
    std::fs::write(media.join("assets/silent_short.wav"), wav(64, |_| 0))?;
    std::fs::write(
        media.join("assets/clip_times_not_increasing.glb"),
        clip_glb(&[0.0, 0.0]),
    )?;
    std::fs::write(media.join("assets/clip_ok.glb"), clip_glb(&[0.0, 1.0]))?;
    let terrain = root.join("terrain");
    std::fs::create_dir_all(&terrain)?;
    std::fs::write(terrain.join("heightfield.json"), generate::terrain_json(64))?;
    let closure = root.join("package-closure");
    std::fs::create_dir_all(closure.join("assets/levels"))?;
    std::fs::write(
        closure.join("Regia.toml"),
        format!(
            "[project]\nname = \"closure-sample\"\n{}",
            generate::CLOSURE_RULES
        ),
    )?;
    std::fs::write(closure.join("assets/levels/root.level.ron"), "(entities: [])\n")?;
    std::fs::write(closure.join("planted.txt"), "scale-proof-planted-term\n")?;
    let logs = root.join("two-peer-logs");
    let row = content_scale::run_log(200, Default::default(), &logs);
    println!(
        "two-peer logs: {:?} ({} lines accounted)",
        row.status, row.counters.work
    );
    println!("samples written under {}", root.display());
    Ok(())
}

fn main() {
    let args = match parse() {
        Ok(args) => args,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("{message}");
            }
            eprintln!(
                "usage: content_scale [--device ID] [--tier 0|1|2|all] [--workload ID]... [--size N] [--repeat N] [--out FILE]\n       content_scale --merge FILE... [--out FILE]\n       content_scale --device ID --rows BENCH_OUTPUT [--out FILE]\n       content_scale --write-samples DIR"
            );
            std::process::exit(2);
        }
    };
    if let Some(root) = &args.samples {
        if let Err(e) = write_samples(root) {
            eprintln!("content_scale_io: {e}");
            std::process::exit(1);
        }
        return;
    }
    let report = if let Some(rows) = &args.rows {
        // Bench output of a device without the desktop tools (adb shell ... --nocapture > FILE).
        let parsed = std::fs::read_to_string(rows)
            .map_err(|e| e.to_string())
            .and_then(|text| content_scale::rows_from_lines(&text).map_err(|e| e.to_string()));
        match parsed {
            Ok(rows) => {
                // The rows came from the device's bench binary, not from this process.
                let host = content_scale::HostInfo {
                    device: args.device.clone(),
                    os: if args.device == "pixel9pro" {
                        "android"
                    } else {
                        "unknown"
                    }
                    .into(),
                    arch: if args.device == "pixel9pro" {
                        "aarch64"
                    } else {
                        "unknown"
                    }
                    .into(),
                    profile: "release".into(),
                };
                ScaleReport::new(host, rows)
            }
            Err(e) => {
                eprintln!("{}: {e}", rows.display());
                std::process::exit(1);
            }
        }
    } else if args.merge.is_empty() {
        let scratch = std::env::temp_dir().join(format!("regia-content-scale-{}", std::process::id()));
        let mut rows = Vec::new();
        for &workload in &args.workloads {
            let sizes: Vec<u64> = match args.size {
                Some(size) => vec![size],
                None => args.tiers.iter().map(|t| workload.tiers()[*t]).collect(),
            };
            for size in sizes {
                eprintln!("{} {size} {}...", workload.id(), workload.unit());
                let row = measure_row(workload, size, &args, &scratch);
                let m = row.measurement.clone().unwrap_or_default();
                println!(
                    "{:<15} {:>12} {:<10} p50 {:>10.3} ms  p90 {:>10.3} ms  work {:>12} ({})  charged {:>12} B  allocs {:>10}  rss {:>12}",
                    workload.id(),
                    size,
                    format!("{:?}", row.status),
                    m.p50_ns as f64 / 1e6,
                    m.p90_ns as f64 / 1e6,
                    row.counters.work,
                    row.counters.work_kind,
                    row.counters.peak_charged_bytes,
                    m.allocations.map_or("n/a".into(), |a| a.to_string()),
                    m.peak_rss_bytes.map_or("n/a".into(), |b| b.to_string()),
                );
                rows.push(row);
            }
        }
        let _ = std::fs::remove_dir_all(&scratch);
        ScaleReport::new(content_scale::HostInfo::current(&args.device), rows)
    } else {
        let mut reports = Vec::new();
        for path in &args.merge {
            match std::fs::read(path)
                .map_err(|e| e.to_string())
                .and_then(|bytes| ScaleReport::from_json(&bytes).map_err(|e| e.to_string()))
            {
                Ok(report) => reports.push(report),
                Err(e) => {
                    eprintln!("{}: {e}", path.display());
                    std::process::exit(1);
                }
            }
        }
        match ScaleReport::merge(reports) {
            Ok(report) => report,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    };
    for cell in &report.matrix {
        println!(
            "matrix {:<15} {:<10} {:<12?} target {:>10} measured {:>10}",
            cell.workload.id(),
            cell.device,
            cell.status,
            cell.target_ns
                .map_or("-".into(), |t| format!("{:.0} ms", t as f64 / 1e6)),
            cell.measured_ns
                .map_or("-".into(), |t| format!("{:.1} ms", t as f64 / 1e6)),
        );
    }
    println!("identity {}", report.identity);
    if let Some(out) = &args.out {
        if let Err(e) = report.write_atomic(out) {
            eprintln!("content_scale_io: {e}");
            std::process::exit(1);
        }
        println!("wrote {}", out.display());
    }
    if !report.all_complete() {
        std::process::exit(3);
    }
}
