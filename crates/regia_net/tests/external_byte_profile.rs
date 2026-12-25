// SPDX-License-Identifier: MPL-2.0
//! The ECS-free replication path's byte profile, reached through the public API.
//! The library tests cover the same accounting with `--no-default-features`; this binary is the
//! integration check that a game outside the crate can turn the profile on, keep identical
//! packets, and read the published snapshot.

use glam::Vec3;
use regia_net::external_replication::{
    ExternalAck, ExternalByteBy, ExternalClass, ExternalConfig, ExternalReplication, ExternalSource,
    NetExternalStats,
};
use regia_net::interest::RelevanceShape;
use regia_net::snapshot_delta::{FieldDef, FieldKind, FieldValue, SnapshotDecoder, SnapshotSchema};
use regia_net::{NetTick, PeerId};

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

fn run(profile: bool) -> (Vec<Vec<u8>>, Option<u64>) {
    let mut rep = ExternalReplication::<u32>::new(schema(), config()).expect("new");
    if profile {
        rep.set_byte_profile(Some(32)).expect("profile");
    }
    let peer = PeerId(2);
    rep.add_client(peer).expect("client");
    let mut body = Body { pos: Vec3::ZERO };
    let mut dec = SnapshotDecoder::new(schema());
    let mut packets = Vec::new();
    let mut bytes = Vec::new();
    for tick in 1..=12u32 {
        body.pos.x = tick as f32 * 3.0;
        rep.upsert(9, body.pos, 0).expect("upsert");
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
            bytes.push(packet.bytes.clone());
        }
    }
    let field_bits = if profile {
        let account = rep.last_packet_account(peer).expect("account");
        let sum: u64 = account.field_bits.iter().sum();
        assert_eq!(sum + account.record_header_bits, account.pre_entropy_bits);
        let view = rep.byte_profile(peer, ExternalByteBy::Field, None).expect("view");
        let est: u64 = view.rows.iter().map(|row| row.est_bytes).sum();
        assert_eq!(est + view.header_bytes, view.packet_bytes);
        assert_eq!(view.rows[0].key, "pos");
        assert!(view.rows[0].share >= 0.90, "{}", view.rows[0].share);
        let mut published = NetExternalStats::default();
        assert!(rep.publish_stats("bodies", NetTick(12), &mut published));
        let queried = published
            .query_byte_profile(Some("bodies"), Some(peer), ExternalByteBy::Class, None)
            .expect("published");
        assert_eq!(queried[0].1.rows[0].key, "0");
        Some(view.packet_bytes)
    } else {
        None
    };
    (bytes, field_bits)
}

#[test]
fn the_ecs_free_path_profiles_without_changing_packets() {
    let (plain, _) = run(false);
    let (profiled, bytes) = run(true);
    assert_eq!(plain, profiled);
    assert!(bytes.is_some_and(|n| n > 0));
}
