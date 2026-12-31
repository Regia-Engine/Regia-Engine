// SPDX-License-Identifier: MPL-2.0
//! Cost of the per-client visibility filter of the external replication (spec 72 § 5.1, spec 120
//! § 8.6; recorded, not asserted). Two groups: 16 clients over 200 and 1,000 moving entities
//! (no rule, the stored masks hiding half the entities from every client, and the game's
//! predicate hiding the same half), then the benchmark row of 64 clients × 400 entities at 0 %,
//! 50 % and 100 % hidden so the filter's cost on the all-visible case can be checked.
//! Run: `cargo bench -p regia_net --bench external_visibility`.

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use glam::Vec3;
use regia_net::external_replication::{
    ExternalAck, ExternalClass, ExternalConfig, ExternalReplication, ExternalSource,
};
use regia_net::interest::RelevanceShape;
use regia_net::{FieldDef, FieldKind, FieldValue, NetTick, PeerId, SnapshotSchema};

const CLIENTS: u32 = 16;
/// The brief's per-client load: 64 clients × 400 entities.
const BRIEF_CLIENTS: u32 = 64;
const BRIEF_COUNT: u32 = 400;

/// Which rule hides entities in a bench case.
#[derive(Clone, Copy)]
enum Rule {
    /// Nothing is hidden: the filter must cost nothing.
    None,
    /// The per-entity mask hides half the entities (odd keys) from every client.
    Mask,
    /// The game predicate hides half the entities (odd keys) from every client.
    Predicate,
    /// The predicate hides every entity from every client.
    HideAll,
}

/// A moving grid of entities; with `hide_odd`, the predicate hides odd keys from every client.
struct Field {
    count: u32,
    time: f32,
    hide_odd: bool,
    hide_all: bool,
}

impl Field {
    fn position(&self, key: u32) -> Vec3 {
        let x = (key % 32) as f32 * 8.0 - 128.0;
        let z = (key / 32) as f32 * 8.0 - 128.0;
        let a = self.time + key as f32 * 0.37;
        Vec3::new(x + a.cos() * 2.0, 0.0, z + a.sin() * 2.0)
    }
}

impl ExternalSource<u32> for Field {
    fn priority(&self, _key: u32, _client: PeerId, _distance: Option<f32>) -> f32 {
        1.0
    }

    fn record(&self, key: u32, out: &mut Vec<FieldValue>) {
        out.push(FieldValue::Vec3(self.position(key)));
        out.push(FieldValue::U8((key % 7) as u8));
    }

    fn visible(&self, key: u32, _client: PeerId) -> bool {
        !self.hide_all && !(self.hide_odd && key % 2 == 1)
    }
}

fn schema() -> SnapshotSchema {
    let pos = FieldKind::Vec3Quantised {
        min: Vec3::splat(-1024.0),
        max: Vec3::splat(1024.0),
        bits: 18,
    };
    SnapshotSchema::new(vec![
        FieldDef::new("pos", pos),
        FieldDef::new("state", FieldKind::U8),
    ])
    .expect("bench schema")
}

/// A replication of `count` entities, `clients` clients at the grid's center, warmed for 8 ticks.
fn setup(count: u32, clients: u32, rule: Rule) -> (ExternalReplication<u32>, Field, u32) {
    let config = ExternalConfig {
        rate: 4_000_000,
        classes: vec![ExternalClass {
            relevance: RelevanceShape::Spatial {
                radius: 2000.0,
                hysteresis: 0.1,
            },
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    };
    let mut rep = ExternalReplication::new(schema(), config).expect("bench config");
    let mut field = Field {
        count,
        time: 0.0,
        hide_odd: matches!(rule, Rule::Predicate),
        hide_all: matches!(rule, Rule::HideAll),
    };
    for key in 0..count {
        rep.upsert(key, field.position(key), 0).expect("upsert");
        if matches!(rule, Rule::Mask) && key % 2 == 1 {
            let _ = rep.set_entity_mask(key, 0b10);
        }
        if matches!(rule, Rule::HideAll) {
            let _ = rep.set_entity_mask(key, 0);
        }
    }
    for c in 1..=clients {
        rep.add_client(PeerId(c)).expect("client");
        rep.set_viewpoints(PeerId(c), &[Vec3::ZERO]).expect("viewpoint");
        if matches!(rule, Rule::Mask) {
            rep.set_client_mask(PeerId(c), 0b01).expect("client mask");
        }
        if matches!(rule, Rule::HideAll) {
            rep.set_client_mask(PeerId(c), 0).expect("client mask");
        }
    }
    let mut tick = 0;
    for _ in 0..8 {
        tick += 1;
        step(&mut rep, &mut field, tick);
    }
    (rep, field, tick)
}

/// One tick: move every entity, send, ack every packet at once.
fn step(rep: &mut ExternalReplication<u32>, field: &mut Field, tick: u32) -> usize {
    field.time = tick as f32 / 60.0;
    for key in 0..field.count {
        let _ = rep.upsert(key, field.position(key), 0);
    }
    let mut packets = Vec::new();
    rep.send_tick(NetTick(tick), &*field, &mut packets).expect("send");
    let mut bytes = 0;
    for p in &packets {
        bytes += p.bytes.len();
        let ack = ExternalAck {
            baseline: p.seq,
            applied: p.seq,
            applied_bits: !0,
        };
        let _ = rep.ack(p.peer, ack);
    }
    bytes
}

fn bench_visibility(c: &mut Criterion) {
    let mut group = c.benchmark_group("net_external_visibility");
    group.sample_size(20);
    for count in [200u32, 1000] {
        for (name, rule) in [
            ("none", Rule::None),
            ("mask_half", Rule::Mask),
            ("predicate_half", Rule::Predicate),
        ] {
            let (mut rep, mut field, mut tick) = setup(count, CLIENTS, rule);
            group.bench_with_input(BenchmarkId::new(name, count), &count, |b, _| {
                b.iter(|| {
                    tick += 1;
                    std::hint::black_box(step(&mut rep, &mut field, tick))
                });
            });
        }
    }
    group.finish();

    // Benchmark row: 64 clients × 400 entities at 0 %, 50 % and 100 % hidden, so a cost check
    // can confirm the filter adds nothing to the all-visible case. Recorded, never asserted.
    let mut brief = c.benchmark_group("net_external_visibility_64c_400e");
    brief.sample_size(20);
    for (name, rule) in [
        ("none", Rule::None),
        ("mask_half", Rule::Mask),
        ("predicate_half", Rule::Predicate),
        ("all_hidden", Rule::HideAll),
    ] {
        let (mut rep, mut field, mut tick) = setup(BRIEF_COUNT, BRIEF_CLIENTS, rule);
        brief.bench_with_input(BenchmarkId::new(name, 400), &BRIEF_COUNT, |b, _| {
            b.iter(|| {
                tick += 1;
                std::hint::black_box(step(&mut rep, &mut field, tick))
            });
        });
    }
    brief.finish();
}

criterion_group!(benches, bench_visibility);
criterion_main!(benches);
