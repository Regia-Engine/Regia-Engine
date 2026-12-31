// SPDX-License-Identifier: MPL-2.0
//! After the rings and the per-packet scratch exist, a profiled send tick allocates the same
//! number of times as a send tick with the profile off. The packet buffer itself is allocated
//! either way; the profile adds none.

use glam::Vec3;
use regia_net::external_replication::{
    ExternalAck, ExternalClass, ExternalConfig, ExternalReplication, ExternalSource,
};
use regia_net::interest::RelevanceShape;
use regia_net::snapshot_delta::{FieldDef, FieldKind, FieldValue, SnapshotDecoder, SnapshotSchema};
use regia_net::{NetTick, PeerId};
use regia_test_utils::alloc_counter::{CountingAlloc, measure};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

struct Body {
    pos: Vec3,
}

impl ExternalSource<u32> for Body {
    fn record(&self, _key: u32, out: &mut Vec<FieldValue>) {
        out.push(FieldValue::Vec3(self.pos));
        out.push(FieldValue::U8(1));
    }
}

fn schema() -> SnapshotSchema {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-512.0),
                max: Vec3::splat(512.0),
                bits: 16,
            },
        ),
        FieldDef::new("flag", FieldKind::U8),
    ])
    .expect("schema")
}

fn config() -> ExternalConfig {
    ExternalConfig {
        classes: vec![ExternalClass {
            relevance: RelevanceShape::World,
            ..ExternalClass::default()
        }],
        ..ExternalConfig::default()
    }
}

fn warmup(profile: bool) -> ExternalReplication<u32> {
    let mut rep = ExternalReplication::new(schema(), config()).expect("new");
    if profile {
        rep.set_byte_profile(Some(16)).expect("profile");
    }
    let peer = PeerId(1);
    rep.add_client(peer).expect("client");
    let mut body = Body { pos: Vec3::ZERO };
    let mut dec = SnapshotDecoder::new(schema());
    let mut packets = Vec::new();
    for tick in 1..=4u32 {
        body.pos.x = tick as f32;
        rep.upsert(1, body.pos, 0).expect("upsert");
        packets.clear();
        rep.send_tick(NetTick(tick), &body, &mut packets).expect("send");
        for packet in &packets {
            let decoded = dec.decode(&packet.bytes).expect("decode");
            rep.ack(
                peer,
                ExternalAck {
                    baseline: decoded.seq,
                    applied: decoded.seq,
                    applied_bits: 0,
                },
            )
            .expect("ack");
        }
    }
    rep
}

fn one_tick(rep: &mut ExternalReplication<u32>, tick: u32) {
    let body = Body {
        pos: Vec3::new(tick as f32, 0.0, 0.0),
    };
    rep.upsert(1, body.pos, 0).expect("upsert");
    let mut packets = Vec::new();
    rep.send_tick(NetTick(tick), &body, &mut packets).expect("send");
    assert_eq!(packets.len(), 1);
}

#[test]
fn profiling_adds_no_allocation_per_send_tick_after_warmup() {
    let mut off = warmup(false);
    let mut on = warmup(true);
    let (_, off_stats) = measure(|| one_tick(&mut off, 5));
    let (_, on_stats) = measure(|| one_tick(&mut on, 5));
    assert_eq!(
        on_stats.allocs, off_stats.allocs,
        "profile on {on_stats:?} profile off {off_stats:?}"
    );
}
