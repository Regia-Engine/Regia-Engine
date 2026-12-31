// SPDX-License-Identifier: MPL-2.0
//! Host encode milliseconds per tick for a game-owned replication (ADR-16441).
//!
//! One process runs one client count, serial then jobs, so the two modes share the machine and
//! not a replication. The pool is 4 compute threads. Serial is `send_tick`. Jobs is
//! `send_tick_parallel` with `set_send_workers(4)`.
//!
//! `cargo run --release -p regia_net --no-default-features --example net_host_encode_bench -- <clients>`
//! (`64`, `128` or `256`). Prints the median milliseconds per tick, the last encode-job report,
//! the byte digest of the measured sends, and `/proc/loadavg`. A timing difference is printed,
//! not failed. GPU clocks are not read: this is a CPU encode.

use std::time::Instant;

use glam::Vec3;
use regia_core::tasks::{TaskPoolOptions, init};
use regia_net::external_replication::{
    ExternalClass, ExternalConfig, ExternalInterpolator, ExternalReplication, ExternalSource,
    InterpolatorConfig,
};
use regia_net::interest::RelevanceShape;
use regia_net::{FieldDef, FieldKind, FieldValue, NetTick, PeerId, SnapshotSchema};

const ENTITIES: u32 = 96;
const WORKERS: usize = 4;
const WARM: u32 = 6;
const MEASURED: u32 = 16;
const TICK_HZ: f64 = 60.0;

struct Sim {
    tick: u32,
}

impl Sim {
    fn position(index: u32, tick: u32) -> Vec3 {
        let angle = index as f32 * 0.17 + tick as f32 * 0.05;
        Vec3::new(angle.cos() * 40.0 + index as f32 * 0.25, 1.5, angle.sin() * 40.0)
    }
}

impl ExternalSource<u32> for Sim {
    fn priority(&self, _key: u32, _client: PeerId, _distance: Option<f32>) -> f32 {
        1.0
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        let position = Self::position(key, self.tick);
        out.push(FieldValue::Vec3(position));
        out.push(FieldValue::U8((key % 4) as u8));
    }
}

fn schema() -> Result<SnapshotSchema, String> {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-4096.0),
                max: Vec3::splat(4096.0),
                bits: 16,
            },
        ),
        FieldDef::new("kind", FieldKind::U8),
    ])
    .map_err(|error| format!("schema: {error}"))
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

fn spread(values: &[f64]) -> (f64, f64) {
    let mut min = f64::MAX;
    let mut max = 0.0_f64;
    for value in values {
        min = min.min(*value);
        max = max.max(*value);
    }
    if values.is_empty() { (0.0, 0.0) } else { (min, max) }
}

fn loadavg() -> String {
    match regia_test_utils::regia::platform::procfs::load_average() {
        Ok(text) => text.split_whitespace().take(3).collect::<Vec<_>>().join(" "),
        Err(_) => "unavailable".to_owned(),
    }
}

/// FNV-1a over every measured packet's peer, sequence and bytes.
fn digest(packets: &[(u32, u32, Vec<u8>)]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for (peer, seq, bytes) in packets {
        eat(&peer.to_le_bytes());
        eat(&seq.to_le_bytes());
        eat(&(bytes.len() as u64).to_le_bytes());
        eat(bytes);
    }
    hash
}

struct Row {
    mode: &'static str,
    median_ms: f64,
    min_ms: f64,
    max_ms: f64,
    workers: u32,
    jobs: u32,
    work_ns: u64,
    wait_ns: u64,
    wall_ns: u64,
    over_budget: u32,
    bytes: u64,
    digest: u64,
}

fn run(clients: u32, parallel: bool) -> Result<Row, String> {
    let schema = schema()?;
    let config = ExternalConfig {
        tick_hz: TICK_HZ,
        send_every_ticks: 1,
        rate: 2_000_000,
        max_packet_bytes: 16_384,
        cell_m: 64.0,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::World,
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> =
        ExternalReplication::new(schema.clone(), config).map_err(|error| format!("replication: {error}"))?;
    if parallel {
        rep.set_send_workers(WORKERS);
    }
    let mut clients_state = Vec::with_capacity(clients as usize);
    for index in 0..clients {
        let peer = PeerId(index + 1);
        rep.add_client(peer).map_err(|error| format!("client: {error}"))?;
        let view = Vec3::new((index % 8) as f32 * 20.0, 2.0, (index / 8) as f32 * 20.0);
        rep.set_viewpoints(peer, &[view])
            .map_err(|error| format!("viewpoint: {error}"))?;
        clients_state.push((
            peer,
            ExternalInterpolator::<u32>::new(schema.clone(), InterpolatorConfig::default()),
        ));
    }
    let mut sim = Sim { tick: 0 };
    let mut samples = Vec::new();
    let mut recorded = Vec::new();
    let mut bytes = 0u64;
    let mut packets = Vec::new();
    let sends = WARM + MEASURED;
    for _ in 0..sends {
        sim.tick += 1;
        for key in 0..ENTITIES {
            rep.upsert(key, Sim::position(key, sim.tick), 0)
                .map_err(|error| format!("upsert: {error}"))?;
        }
        packets.clear();
        let started = Instant::now();
        if parallel {
            rep.send_tick_parallel(NetTick(sim.tick), &sim, &mut packets)
        } else {
            rep.send_tick(NetTick(sim.tick), &sim, &mut packets)
        }
        .map_err(|error| format!("send: {error}"))?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
        let measured = sim.tick > WARM;
        if measured {
            samples.push(elapsed_ms);
            for packet in &packets {
                bytes += packet.bytes.len() as u64;
                recorded.push((packet.peer.0, packet.seq.0, packet.bytes.clone()));
            }
        }
        for packet in packets.drain(..) {
            let Some((_, interp)) = clients_state.iter_mut().find(|(peer, _)| *peer == packet.peer) else {
                return Err("a packet for an unknown client".into());
            };
            interp
                .receive(&packet.bytes)
                .map_err(|error| format!("receive: {error}"))?;
            if let Some(ack) = interp.ack() {
                rep.ack(packet.peer, ack)
                    .map_err(|error| format!("ack: {error}"))?;
            }
        }
    }
    let report = rep.encode_jobs();
    let (min_ms, max_ms) = spread(&samples);
    Ok(Row {
        mode: if parallel { "jobs" } else { "serial" },
        median_ms: median(&mut samples),
        min_ms,
        max_ms,
        workers: report.workers,
        jobs: report.jobs,
        work_ns: report.work_ns,
        wait_ns: report.wait_ns,
        wall_ns: report.wall_ns,
        over_budget: report.over_budget,
        bytes,
        digest: digest(&recorded),
    })
}

fn print_row(clients: u32, row: &Row, load: &str) {
    println!(
        "encode clients={clients} entities={ENTITIES} mode={} workers_set={} median_ms={:.3} \
         min_ms={:.3} max_ms={:.3} report_workers={} jobs={} work_ns={} wait_ns={} wall_ns={} \
         over_budget={} bytes={} digest={:#x} loadavg={load}",
        row.mode,
        if row.mode == "jobs" { WORKERS } else { 1 },
        row.median_ms,
        row.min_ms,
        row.max_ms,
        row.workers,
        row.jobs,
        row.work_ns,
        row.wait_ns,
        row.wall_ns,
        row.over_budget,
        row.bytes,
        row.digest,
    );
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let clients: u32 = match args.next() {
        Some(text) => text
            .parse()
            .map_err(|error| format!("client count ({text}): {error}"))?,
        None => return Err("usage: net_host_encode_bench <clients>".into()),
    };
    if !matches!(clients, 64 | 128 | 256) {
        return Err("client count must be 64, 128 or 256".into());
    }
    init(TaskPoolOptions {
        compute_threads: Some(WORKERS),
        ..Default::default()
    });
    let serial = run(clients, false)?;
    let jobs = run(clients, true)?;
    let load = loadavg();
    print_row(clients, &serial, &load);
    print_row(clients, &jobs, &load);
    if serial.digest != jobs.digest || serial.bytes != jobs.bytes {
        println!(
            "encode clients={clients} bytes_differ serial_digest={:#x} jobs_digest={:#x} \
             serial_bytes={} jobs_bytes={}",
            serial.digest, jobs.digest, serial.bytes, jobs.bytes
        );
    }
    Ok(())
}
