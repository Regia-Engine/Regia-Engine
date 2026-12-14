// SPDX-License-Identifier: MPL-2.0
use regia_net::message::Channel;

use super::*;

/// An unreliable message frame (tag 2, tick 1) with one message at `target`.
fn message_frame(target: u32) -> Vec<u8> {
    let mut w = regia_net::bits::BitWriter::new();
    w.write_bits(2, 8);
    w.write_varint(1);
    w.write_varint(1);
    w.write_varint(3);
    w.write_bool(true);
    w.write_varint(u64::from(target));
    w.write_varint(1);
    w.write_varint(2);
    w.write_bytes(&[7, 7]);
    w.finish()
}

/// A play world with a journal of `n` frames: even ones sent to peer 1 at entity 4, odd ones
/// received from peer 2 at entity 9.
fn server(n: u32) -> World {
    let mut world = World::new();
    let mut journal = PacketJournal::enabled();
    for i in 0..n {
        if i % 2 == 0 {
            journal.record(1, PacketDirection::Sent, Channel::Unreliable, &message_frame(4));
        } else {
            journal.record(
                2,
                PacketDirection::Received,
                Channel::ReliableOrdered,
                &message_frame(9),
            );
        }
    }
    world.insert_resource(journal);
    world
}

fn code(result: Result<Value, RpcError>) -> String {
    result
        .expect_err("refused")
        .data
        .and_then(|d| d["code"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = methods()
        .into_iter()
        .find(|(s, _)| s.name == name)
        .unwrap_or_else(|| panic!("{name}"));
    handler(world, &params)
}

/// PRF-13: the editor copies the journal's new frames each frame, keeps the newest, turns the
/// journal off with capture, and starts over when the journal restarts.
#[test]
fn packet_view_sync_copies_new_frames_and_follows_capture() {
    let mut edit = World::new();
    let mut play = server(10);
    sync(&mut edit, &mut play);
    assert_eq!(edit.resource::<PiePackets>().packets().count(), 10);
    play.resource_mut::<PacketJournal>().record(
        1,
        PacketDirection::Sent,
        Channel::Unreliable,
        &message_frame(4),
    );
    sync(&mut edit, &mut play);
    let view = edit.resource::<PiePackets>();
    assert_eq!(view.packets().count(), 11, "only the new frame is added");
    assert_eq!(
        view.packets().map(|p| p.seq).collect::<Vec<_>>(),
        (1..=11).collect::<Vec<_>>()
    );

    edit.resource_mut::<PiePackets>().capture = false;
    sync(&mut edit, &mut play);
    assert!(
        !play.resource::<PacketJournal>().enabled,
        "capture off turns the journal off"
    );

    // A new session's journal starts again at 1.
    let mut fresh = server(3);
    sync(&mut edit, &mut fresh);
    assert_eq!(edit.resource::<PiePackets>().packets().count(), 3);

    // The copy keeps the newest MIRROR_CAPACITY frames.
    let mut view = PiePackets::default();
    let mut j = PacketJournal::enabled();
    for _ in 0..(MIRROR_CAPACITY + 40) {
        j.record(1, PacketDirection::Sent, Channel::Unreliable, &message_frame(4));
        let last = view.packets().last().map_or(0, |p| p.seq);
        view.extend(j.since(last));
    }
    assert_eq!(view.packets().count(), MIRROR_CAPACITY);
    assert_eq!(view.packets().next().map(|p| p.seq), Some(41));
    assert!(view.get(40).is_none() && view.get(41).is_some());
}

/// PRF-13: the agent twin lists frames newest first under filters, opens one into its tree and
/// toggles capture; bad parameters and unknown frames are refused by code.
#[test]
fn packet_view_agent_methods_list_open_and_capture() {
    let mut edit = World::new();
    let mut play = server(20);
    sync(&mut edit, &mut play);

    let all = call(&mut edit, "editor.pie_net_packets", json!({ "limit": 5 })).expect("list");
    assert_eq!(all["kept"], 20);
    assert_eq!(all["total"], 20);
    assert_eq!(all["count"], 5);
    assert_eq!(all["packets"][0]["seq"], 20, "newest first");
    assert_eq!(all["running"], false, "no client worlds");
    let entities: Vec<(u64, u64)> = all["entities"]
        .as_array()
        .expect("table")
        .iter()
        .map(|e| {
            (
                e["entity"].as_u64().unwrap_or(0),
                e["calls"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(entities, vec![(4, 10), (9, 10)]);

    let sent = call(
        &mut edit,
        "editor.pie_net_packets",
        json!({ "direction": "sent", "peer": 1 }),
    )
    .expect("sent");
    assert_eq!(sent["total"], 10);
    assert!(
        sent["packets"]
            .as_array()
            .expect("rows")
            .iter()
            .all(|p| p["direction"] == "sent" && p["peer"] == 1 && p["channel"] == "unreliable")
    );
    let by_entity = call(&mut edit, "editor.pie_net_packets", json!({ "entity": 9 })).expect("entity");
    assert_eq!(by_entity["total"], 10);
    assert_eq!(by_entity["entities"].as_array().map(Vec::len), Some(1));

    let opened = call(&mut edit, "editor.pie_net_packet", json!({ "seq": 3 })).expect("open");
    assert_eq!(opened["seq"], 3);
    assert_eq!(opened["kind"], "unreliable_messages");
    assert_eq!(opened["tree"]["field"], "frame");
    assert_eq!(opened["tree"]["bits"], opened["bits"]);
    assert_eq!(opened["entities"][0]["entity"], 4);

    assert_eq!(
        code(call(&mut edit, "editor.pie_net_packet", json!({ "seq": 99 }))),
        "pie_net_packet_unknown"
    );
    assert!(call(&mut edit, "editor.pie_net_packet", json!({})).is_err());
    assert_eq!(
        code(call(
            &mut edit,
            "editor.pie_net_packets",
            json!({ "direction": "up" })
        )),
        "pie_net_packets_direction"
    );
    assert!(call(&mut edit, "editor.pie_net_packets", json!({ "peer": -1 })).is_err());
    assert!(call(&mut edit, "editor.pie_net_packets", json!({ "limit": "x" })).is_err());

    let off = call(
        &mut edit,
        "editor.pie_net_packet_capture",
        json!({ "on": false, "clear": true }),
    )
    .expect("off");
    assert_eq!(off, json!({ "capture": false, "kept": 0 }));
    assert!(call(&mut edit, "editor.pie_net_packet_capture", json!({})).is_err());
    assert!(
        call(
            &mut edit,
            "editor.pie_net_packet_capture",
            json!({ "on": true, "clear": 1 })
        )
        .is_err()
    );
    // View state only: nothing on the undo stack.
    assert!(edit.get_resource::<crate::command::UndoStack>().is_none());
}

/// PRF-13: the panel draws the list, an opened frame's tree and the table without a play session,
/// and keeps its filters as view state.
#[test]
fn packet_view_panel_draws_an_opened_frame() {
    let mut edit = World::new();
    let mut play = server(6);
    sync(&mut edit, &mut play);
    {
        let mut view = edit.resource_mut::<PiePackets>();
        view.opened = Some(2);
        view.peer = Some(2);
    }
    let ctx = egui::Context::default();
    for _ in 0..2 {
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| packets_panel(ui, &mut edit));
        output.textures_delta.clear();
    }
    // The section body (collapsed in the tab until opened).
    let mut view = edit.resource::<PiePackets>().clone();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| draw(ui, &mut view));
    output.textures_delta.clear();
    edit.insert_resource(view);
    let view = edit.resource::<PiePackets>();
    assert_eq!(view.opened, Some(2));
    assert_eq!(view.peer, Some(2));
    let mut view = view.clone();
    let table = entity_table(
        &mut view,
        PacketFilter {
            peer: Some(2),
            ..PacketFilter::default()
        },
    );
    assert_eq!(table.keys().copied().collect::<Vec<_>>(), vec![9]);
}

/// PRF-13: every tree field has its own label key.
#[test]
fn packet_view_field_labels_are_distinct() {
    use PacketField as F;
    let fields = [
        F::Frame,
        F::Tag,
        F::Tick,
        F::Seq,
        F::Count,
        F::Message,
        F::MessageType,
        F::HasTarget,
        F::Target,
        F::Length,
        F::Payload,
        F::Section,
        F::Record,
        F::RecordId,
        F::RecordBits,
        F::RecordKind,
        F::Body,
        F::Flags,
        F::Coded,
        F::Decoded,
        F::Resync,
        F::ResyncId,
        F::Undecoded,
        F::Padding,
    ];
    let keys: BTreeSet<&str> = fields.iter().map(|f| field_label(*f).key).collect();
    assert_eq!(keys.len(), fields.len());
}
