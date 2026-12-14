// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::bits::BitWriter;
use crate::model::{NetMode, PeerId};

/// One message of a runtime message list (`type | has_target | target? | seq? | len | payload`).
fn write_message(w: &mut BitWriter, type_index: u16, target: Option<u32>, seq: Option<u32>, payload: &[u8]) {
    w.write_varint(u64::from(type_index));
    w.write_bool(target.is_some());
    if let Some(t) = target {
        w.write_varint(u64::from(t));
    }
    if let Some(s) = seq {
        w.write_varint(u64::from(s));
    }
    w.write_varint(payload.len() as u64);
    w.write_bytes(payload);
}

/// An unreliable message frame: one message at entity 7 (5 payload bytes), one untargeted.
fn umsg_frame() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_bits(u64::from(TAG_UMSG), 8);
    w.write_varint(300);
    w.write_varint(2);
    write_message(&mut w, 4, Some(7), Some(11), &[1, 2, 3, 4, 5]);
    write_message(&mut w, 2, None, Some(12), &[9]);
    w.finish()
}

/// A state frame of two records: entity 3 spawns (40 body bits), entity 5 updates (13 bits).
fn state_frame() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_bits(u64::from(TAG_STATE), 8);
    w.write_varint(42);
    w.write_varint(9);
    w.write_varint(2);
    for (id, kind, body) in [(3u32, 0u64, 40usize), (5, 2, 13)] {
        w.write_varint(u64::from(id));
        w.write_varint(body as u64);
        w.write_bits(kind, 2);
        let mut left = body - 2;
        while left > 0 {
            let take = left.min(32);
            w.write_bits(0x5555_5555 & ((1u64 << take) - 1), take as u32);
            left -= take;
        }
    }
    w.finish()
}

fn find(node: &PacketNode, field: PacketField) -> Vec<&PacketNode> {
    let mut out = Vec::new();
    if node.field == field {
        out.push(node);
    }
    for c in &node.children {
        out.extend(find(c, field));
    }
    out
}

/// PRF-13: a message frame opens into its fields with exact bit sizes; the targeted message names
/// its entity and counts as one call.
#[test]
fn packet_tree_bits_cover_a_message_frame() {
    let bytes = umsg_frame();
    let (root, costs) = describe_frame(&bytes);
    assert_eq!(root.bits, bytes.len() * 8);
    assert!(root.sums_hold(), "children cover their parent: {root:#?}");
    assert_eq!(root.value, Some(u64::from(TAG_UMSG)));
    let messages = find(&root, PacketField::Message);
    assert_eq!(messages.len(), 2);
    // type 8 + target bit 1 + id 8 + seq 8 + len 8 + payload 40.
    assert_eq!(messages[0].bits, 73);
    assert_eq!(messages[0].entity, Some(7));
    assert_eq!(find(messages[0], PacketField::Payload)[0].bits, 40);
    assert_eq!(messages[1].entity, None);
    assert_eq!(
        costs,
        vec![EntityCost {
            entity: 7,
            calls: 1,
            records: 0,
            bits: 73
        }]
    );
}

/// PRF-13: a state frame's records name their entity and kind; bits per record are exact.
#[test]
fn packet_tree_opens_state_records() {
    let bytes = state_frame();
    let (root, costs) = describe_frame(&bytes);
    assert!(root.sums_hold(), "{root:#?}");
    let records = find(&root, PacketField::Record);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].entity, Some(3));
    assert_eq!(records[0].value, Some(0), "spawn");
    assert_eq!(records[0].bits, 8 + 8 + 40);
    assert_eq!(records[1].value, Some(2), "update");
    assert_eq!(records[1].bits, 8 + 8 + 13);
    assert_eq!(RECORD_KINDS[2], "update");
    let ids: Vec<u32> = costs.iter().map(|c| c.entity).collect();
    assert_eq!(ids, vec![3, 5]);
    assert!(costs.iter().all(|c| c.records == 1 && c.calls == 0));
}

/// PRF-13: a client message frame's resync list names its entities.
#[test]
fn packet_tree_opens_client_messages_and_resync() {
    let mut w = BitWriter::new();
    w.write_bits(u64::from(TAG_CMSG), 8);
    w.write_varint(5);
    w.write_varint(1);
    write_message(&mut w, 1, Some(21), None, &[0xaa; 3]);
    w.write_varint(2);
    w.write_varint(21);
    w.write_varint(22);
    let bytes = w.finish();
    let (root, costs) = describe_frame(&bytes);
    assert!(root.sums_hold(), "{root:#?}");
    let resync = find(&root, PacketField::Resync);
    assert_eq!(resync.len(), 1);
    let ids: Vec<Option<u32>> = find(resync[0], PacketField::ResyncId)
        .iter()
        .map(|n| n.entity)
        .collect();
    assert_eq!(ids, vec![Some(21), Some(22)]);
    assert_eq!(costs.len(), 1);
    assert_eq!(costs[0].calls, 1);
}

/// PRF-13: a cut or garbage frame never panics; its tree still covers every bit, the rest as one
/// `undecoded` leaf.
#[test]
fn packet_tree_of_a_broken_frame_is_whole() {
    for full in [umsg_frame(), state_frame()] {
        for cut in 0..full.len() {
            let (root, _) = describe_frame(&full[..cut]);
            assert_eq!(root.bits, cut * 8);
            assert!(root.sums_hold(), "cut at {cut}: {root:#?}");
        }
    }
    let garbage: Vec<u8> = (0..200u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    for tag in 0..=12u8 {
        let mut bytes = garbage.clone();
        bytes[0] = tag;
        let (root, _) = describe_frame(&bytes);
        assert!(root.sums_hold(), "tag {tag}");
        assert!(
            root.count() <= MAX_TREE_NODES + 8,
            "tag {tag}: {} nodes",
            root.count()
        );
    }
}

/// PRF-13: the journal keeps the newest frames, finds one by number and filters by connection,
/// entity and direction; the per-entity table sums calls, records and bits.
#[test]
fn packet_journal_ring_filters_and_entity_traffic() {
    let mut j = PacketJournal::enabled();
    for i in 0..300u32 {
        let (frame, dir) = if i % 2 == 0 {
            (umsg_frame(), PacketDirection::Sent)
        } else {
            (state_frame(), PacketDirection::Received)
        };
        j.record(1 + i % 3, dir, Channel::Unreliable, &frame);
    }
    assert_eq!(j.packets().count(), JOURNAL_CAPACITY);
    assert_eq!(j.last_seq(), 300);
    assert!(j.get(44).is_none(), "dropped from the ring");
    let p = j.get(250).expect("kept");
    assert_eq!(p.seq, 250);
    assert_eq!(j.since(290).count(), 10);
    let only_7 = PacketFilter {
        entity: Some(7),
        ..PacketFilter::default()
    };
    assert!(
        j.packets()
            .filter(|p| p.matches(&only_7))
            .all(|p| p.kind == "unreliable_messages")
    );
    let peer_2_sent = PacketFilter {
        peer: Some(2),
        direction: Some(PacketDirection::Sent),
        ..PacketFilter::default()
    };
    assert!(
        j.packets()
            .filter(|p| p.matches(&peer_2_sent))
            .all(|p| p.peer == 2 && p.direction == PacketDirection::Sent)
    );
    let table = entity_traffic(j.packets(), &PacketFilter::default());
    let sent = j
        .packets()
        .filter(|p| p.direction == PacketDirection::Sent)
        .count() as u64;
    assert_eq!(table[&7].calls, sent);
    assert_eq!(table[&7].bits, 73 * sent);
    assert_eq!(table[&3].records, JOURNAL_CAPACITY as u64 - sent);
    let filtered = entity_traffic(j.packets(), &only_7);
    assert_eq!(filtered.keys().copied().collect::<Vec<_>>(), vec![7]);
}

/// PRF-13: the taps record the node's inbox and outbox only while enabled.
#[test]
fn packet_journal_taps_inbox_and_outbox() {
    let mut world = World::new();
    world.insert_resource(NetMode::ListenServer);
    crate::runtime::ensure_resources(&mut world);
    world.insert_resource(PacketJournal::default());
    {
        let mut node = world.resource_mut::<NetNode>();
        node.inbox.push(Datagram {
            peer: PeerId(2),
            channel: Channel::ReliableOrdered,
            bytes: umsg_frame(),
        });
        node.outbox.push(Datagram {
            peer: PeerId(3),
            channel: Channel::Unreliable,
            bytes: state_frame(),
        });
    }
    journal_inbox(&mut world);
    journal_outbox(&mut world);
    assert_eq!(world.resource::<PacketJournal>().packets().count(), 0, "disabled");
    world.resource_mut::<PacketJournal>().enabled = true;
    journal_inbox(&mut world);
    journal_outbox(&mut world);
    let j = world.resource::<PacketJournal>();
    let got: Vec<(u32, PacketDirection, &str)> = j.packets().map(|p| (p.peer, p.direction, p.kind)).collect();
    assert_eq!(
        got,
        vec![
            (2, PacketDirection::Received, "unreliable_messages"),
            (3, PacketDirection::Sent, "state"),
        ]
    );
    assert_eq!(j.get(2).map(|p| p.frame), Some(0));
}
