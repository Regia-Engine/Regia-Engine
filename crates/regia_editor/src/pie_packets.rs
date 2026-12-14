// SPDX-License-Identifier: MPL-2.0
//! The Net tab's packet view (ADR-13396): the play world's sent and received frames, each opened
//! into a tree of its fields with bit sizes, filtered by connection, entity and direction, with a
//! per-entity table of message calls, state records and bandwidth.
//!
//! The play world (the PIE server) runs `regia_net::packet_view::PacketJournalPlugin`; every
//! editor frame [`sync`] copies the frames journaled since the last copy into [`PiePackets`], an
//! edit-world resource the panel and the agent methods read. Everything here is view state: no
//! command, nothing on the undo stack.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_net::packet_view::{
    EntityTraffic, JournalPacket, PacketDirection, PacketField, PacketFilter, PacketJournal, PacketNode,
    RECORD_KINDS, entity_traffic,
};
use serde_json::{Value, json};

use crate::engine::ecs::prelude::*;
use crate::l10n::EdStr;
use crate::viewport_agent::Handler;

/// Frames the editor keeps; the oldest goes first.
pub const MIRROR_CAPACITY: usize = 512;
/// Rows the per-entity table draws (the heaviest by bits); the agent method answers them all.
pub const ENTITY_ROWS_SHOWN: usize = 128;
/// Rows `editor.pie_net_packets` answers by default.
pub const PACKET_ROWS_DEFAULT: u64 = 100;

/// A per-entity table and the (`last_seq`, filter) it was built for.
type EntityTable = (u64, PacketFilter, Vec<(u32, EntityTraffic)>);

/// The packet view's state: the copied frames and the panel's filters. An edit-world resource.
#[derive(Resource, Debug, Clone)]
pub struct PiePackets {
    /// Whether the play world journals frames.
    pub capture: bool,
    /// The copied frames, oldest first.
    packets: VecDeque<JournalPacket>,
    /// The newest journal sequence number copied.
    last_seq: u64,
    /// The connection filter.
    pub peer: Option<u32>,
    /// The entity filter (net id).
    pub entity: Option<u32>,
    /// The direction filter.
    pub direction: Option<PacketDirection>,
    /// The frame opened in the tree view.
    pub opened: Option<u64>,
    /// Cached per-entity table: valid for (`last_seq`, filter).
    table: Option<EntityTable>,
}

impl Default for PiePackets {
    fn default() -> Self {
        Self {
            capture: true,
            packets: VecDeque::new(),
            last_seq: 0,
            peer: None,
            entity: None,
            direction: None,
            opened: None,
            table: None,
        }
    }
}

impl PiePackets {
    /// The panel's filter.
    #[must_use]
    pub fn filter(&self) -> PacketFilter {
        PacketFilter {
            peer: self.peer,
            entity: self.entity,
            direction: self.direction,
        }
    }

    /// The kept frames, oldest first.
    pub fn packets(&self) -> impl DoubleEndedIterator<Item = &JournalPacket> {
        self.packets.iter()
    }

    /// The kept frame numbered `seq`.
    #[must_use]
    pub fn get(&self, seq: u64) -> Option<&JournalPacket> {
        let i = self.packets.binary_search_by_key(&seq, |p| p.seq).ok()?;
        self.packets.get(i)
    }

    /// The connections seen in the kept frames.
    #[must_use]
    pub fn peers(&self) -> BTreeSet<u32> {
        self.packets.iter().map(|p| p.peer).collect()
    }

    /// Adds frames copied from the journal (sequence numbers above the last copied).
    pub fn extend<'a>(&mut self, frames: impl IntoIterator<Item = &'a JournalPacket>) {
        for p in frames {
            if p.seq <= self.last_seq {
                continue;
            }
            self.last_seq = p.seq;
            if self.packets.len() == MIRROR_CAPACITY {
                self.packets.pop_front();
            }
            self.packets.push_back(p.clone());
        }
    }

    /// Drops the kept frames and the opened one; filters and capture stay.
    pub fn clear(&mut self) {
        self.packets.clear();
        self.opened = None;
        self.table = None;
    }

    /// The per-entity table of the kept frames under `filter`, by net id; cached until a frame
    /// arrives or the filter changes.
    pub fn entity_rows(&mut self, filter: PacketFilter) -> &[(u32, EntityTraffic)] {
        let _span = tracing::trace_span!("pie_packets_entity_rows").entered();
        let fresh = self
            .table
            .as_ref()
            .is_some_and(|(seq, f, _)| *seq == self.last_seq && *f == filter);
        if !fresh {
            let rows: Vec<(u32, EntityTraffic)> =
                entity_traffic(self.packets.iter(), &filter).into_iter().collect();
            self.table = Some((self.last_seq, filter, rows));
        }
        self.table.as_ref().map_or(&[], |(_, _, rows)| rows.as_slice())
    }
}

/// Copies the play world's newly journaled frames into the edit world's [`PiePackets`] and turns
/// the journal on or off with it. A journal that restarted (a new play session) empties the copy.
pub fn sync(edit: &mut World, server: &mut World) {
    let _span = tracing::trace_span!("pie_packets_sync").entered();
    let Some(mut journal) = server.get_resource_mut::<PacketJournal>() else {
        return;
    };
    let mut view = edit.get_resource_or_insert_with(PiePackets::default);
    if journal.enabled != view.capture {
        journal.enabled = view.capture;
    }
    if journal.last_seq() < view.last_seq {
        view.clear();
        view.last_seq = 0;
    }
    let after = view.last_seq;
    view.extend(journal.since(after));
}

/// Empties the copy (a new play session starts).
pub fn reset(edit: &mut World) {
    if let Some(mut view) = edit.get_resource_mut::<PiePackets>() {
        view.clear();
        view.last_seq = 0;
    }
}

// ---- panel -------------------------------------------------------------------------------------

/// The tree label of a field.
#[must_use]
pub fn field_label(field: PacketField) -> EdStr {
    match field {
        PacketField::Frame => ed_str!("ed-pie-packets-field-frame", "Frame"),
        PacketField::Tag => ed_str!("ed-pie-packets-field-tag", "Tag"),
        PacketField::Tick => ed_str!("ed-pie-packets-field-tick", "Tick"),
        PacketField::Seq => ed_str!("ed-pie-packets-field-seq", "Sequence"),
        PacketField::Count => ed_str!("ed-pie-packets-field-count", "Count"),
        PacketField::Message => ed_str!("ed-pie-packets-field-message", "Message"),
        PacketField::MessageType => ed_str!("ed-pie-packets-field-message-type", "Message type"),
        PacketField::HasTarget => ed_str!("ed-pie-packets-field-has-target", "Has target"),
        PacketField::Target => ed_str!("ed-pie-packets-field-target", "Target entity"),
        PacketField::Length => ed_str!("ed-pie-packets-field-length", "Length"),
        PacketField::Payload => ed_str!("ed-pie-packets-field-payload", "Payload"),
        PacketField::Section => ed_str!("ed-pie-packets-field-section", "Replication section"),
        PacketField::Record => ed_str!("ed-pie-packets-field-record", "State record"),
        PacketField::RecordId => ed_str!("ed-pie-packets-field-record-id", "Entity id"),
        PacketField::RecordBits => ed_str!("ed-pie-packets-field-record-bits", "Body length"),
        PacketField::RecordKind => ed_str!("ed-pie-packets-field-record-kind", "Record kind"),
        PacketField::Body => ed_str!("ed-pie-packets-field-body", "Body"),
        PacketField::Flags => ed_str!("ed-pie-packets-field-flags", "Flags"),
        PacketField::Coded => ed_str!("ed-pie-packets-field-coded", "Coded bytes"),
        PacketField::Decoded => ed_str!("ed-pie-packets-field-decoded", "Decoded records (before coding)"),
        PacketField::Resync => ed_str!("ed-pie-packets-field-resync", "Resync requests"),
        PacketField::ResyncId => ed_str!("ed-pie-packets-field-resync-id", "Resync entity"),
        PacketField::Undecoded => ed_str!("ed-pie-packets-field-undecoded", "Undecoded"),
        PacketField::Padding => ed_str!("ed-pie-packets-field-padding", "Padding"),
    }
}

fn direction_label(direction: Option<PacketDirection>) -> String {
    match direction {
        None => tr!("ed-pie-packets-direction-both", "Both ways"),
        Some(PacketDirection::Sent) => tr!("ed-pie-packets-direction-sent", "Sent"),
        Some(PacketDirection::Received) => tr!("ed-pie-packets-direction-received", "Received"),
    }
}

/// One tree line: label, bits, value and entity.
fn node_text(node: &PacketNode) -> String {
    let label = field_label(node.field).text();
    let mut text = tr!(
        "ed-pie-packets-node",
        "{ $label }: { $bits } bits",
        label = label,
        bits = node.bits
    );
    if let Some(v) = node.value {
        if node.field == PacketField::RecordKind || node.field == PacketField::Record {
            let kind = RECORD_KINDS.get(v as usize).copied().unwrap_or("?");
            text.push_str(&format!(" = {kind}"));
        } else {
            text.push_str(&format!(" = {v}"));
        }
    }
    if let Some(e) = node.entity {
        let entity = tr!("ed-pie-packets-node-entity", "entity { $id }", id = e);
        text.push_str(&format!(" ({entity})"));
    }
    text
}

fn draw_node(ui: &mut egui::Ui, node: &PacketNode, path: &mut Vec<usize>, depth: usize) {
    if node.children.is_empty() {
        ui.label(node_text(node));
        return;
    }
    egui::CollapsingHeader::new(node_text(node))
        .id_salt(("pie-packet-node", path.clone()))
        .default_open(depth == 0)
        .show(ui, |ui| {
            for (i, child) in node.children.iter().enumerate() {
                path.push(i);
                draw_node(ui, child, path, depth + 1);
                path.pop();
            }
        });
}

/// The Net tab's Packets section: capture, filters, the frame list, the opened frame's tree and
/// the per-entity table.
pub fn packets_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::trace_span!("pie_packets_panel").entered();
    let mut view = world.remove_resource::<PiePackets>().unwrap_or_default();
    egui::CollapsingHeader::new(tr!("ed-pie-packets-title", "Packets"))
        .id_salt("pie-packets")
        .show(ui, |ui| draw(ui, &mut view));
    world.insert_resource(view);
}

fn draw(ui: &mut egui::Ui, view: &mut PiePackets) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut view.capture, tr!("ed-pie-packets-capture", "Capture"))
            .on_hover_text(tr!(
                "ed-pie-packets-capture-hint",
                "Record the play world's frames while it runs"
            ));
        if ui.button(tr!("ed-pie-packets-clear", "Clear")).clicked() {
            view.clear();
        }
    });
    ui.horizontal(|ui| {
        let any = tr!("ed-pie-packets-any", "Any");
        let peer_text = view.peer.map_or_else(
            || any.clone(),
            |p| tr!("ed-pie-packets-peer-n", "Peer { $n }", n = p),
        );
        egui::ComboBox::from_label(tr!("ed-pie-packets-connection", "Connection"))
            .selected_text(peer_text)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut view.peer, None, any.clone());
                for p in view.peers() {
                    ui.selectable_value(
                        &mut view.peer,
                        Some(p),
                        tr!("ed-pie-packets-peer-n", "Peer { $n }", n = p),
                    );
                }
            });
        egui::ComboBox::from_label(tr!("ed-pie-packets-direction", "Direction"))
            .selected_text(direction_label(view.direction))
            .show_ui(ui, |ui| {
                for d in [None, Some(PacketDirection::Sent), Some(PacketDirection::Received)] {
                    ui.selectable_value(&mut view.direction, d, direction_label(d));
                }
            });
        let mut by_entity = view.entity.is_some();
        let by_entity_response = ui.checkbox(&mut by_entity, tr!("ed-pie-packets-entity-filter", "Entity"));
        let mut id = view.entity.unwrap_or(0);
        ui.add_enabled(by_entity, egui::DragValue::new(&mut id))
            .on_hover_text(tr!(
                "ed-pie-packets-entity-filter-hint",
                "Net id of the entity to show"
            ))
            .labelled_by(by_entity_response.id);
        view.entity = by_entity.then_some(id);
    });
    let filter = view.filter();
    // Newest first; only the rows on screen are formatted.
    let shown: Vec<&JournalPacket> = view.packets().rev().filter(|p| p.matches(&filter)).collect();
    ui.label(tr!(
        "ed-pie-packets-shown",
        "{ $shown } of { $kept } frames",
        shown = shown.len(),
        kept = view.packets.len()
    ));
    let mut open = view.opened;
    crate::virtual_list::rows(
        ui,
        "pie-packets-list",
        shown.len(),
        crate::virtual_list::DROP_DOWN_HEIGHT,
        |ui, i| {
            let Some(p) = shown.get(i) else {
                return;
            };
            let text = tr!(
                "ed-pie-packets-row",
                "#{ $seq } frame { $frame } { $dir } peer { $peer } { $kind } { $bits } bits",
                seq = p.seq,
                frame = p.frame,
                dir = p.direction.name(),
                peer = p.peer,
                kind = p.kind,
                bits = p.bits
            );
            if ui.selectable_label(open == Some(p.seq), text).clicked() {
                open = Some(p.seq);
            }
        },
    );
    view.opened = open;
    if let Some(p) = open.and_then(|seq| view.get(seq)) {
        ui.separator();
        ui.strong(tr!("ed-pie-packets-opened", "Frame #{ $seq }", seq = p.seq));
        let mut path = Vec::new();
        draw_node(ui, &p.root, &mut path, 0);
    }
    ui.separator();
    ui.strong(tr!("ed-pie-packets-entities", "Traffic by entity"));
    let mut pick = None;
    let mut table: Vec<(u32, EntityTraffic)> = view.entity_rows(filter).to_vec();
    table.sort_by(|a, b| b.1.bits.cmp(&a.1.bits).then(a.0.cmp(&b.0)));
    egui::Grid::new("pie-packets-entities")
        .striped(true)
        .show(ui, |ui| {
            ui.strong(tr!("ed-pie-packets-col-entity", "Entity"));
            ui.strong(tr!("ed-pie-packets-col-calls", "Calls"));
            ui.strong(tr!("ed-pie-packets-col-records", "Records"));
            ui.strong(tr!("ed-pie-packets-col-bits", "Bits"));
            ui.strong(tr!("ed-pie-packets-col-frames", "Frames"));
            ui.end_row();
            for (id, t) in table.iter().take(ENTITY_ROWS_SHOWN) {
                if ui
                    .selectable_label(view.entity == Some(*id), id.to_string())
                    .on_hover_text(tr!(
                        "ed-pie-packets-entity-pick",
                        "Show only this entity's frames"
                    ))
                    .clicked()
                {
                    pick = Some(*id);
                }
                ui.label(t.calls.to_string());
                ui.label(t.records.to_string());
                ui.label(t.bits.to_string());
                ui.label(t.packets.to_string());
                ui.end_row();
            }
        });
    if table.len() > ENTITY_ROWS_SHOWN {
        let muted = crate::theme::ui_tokens(ui.ctx()).muted;
        ui.colored_label(
            muted,
            tr!(
                "ed-pie-packets-entities-more",
                "{ $more } lighter entities not shown",
                more = table.len() - ENTITY_ROWS_SHOWN
            ),
        );
    }
    if let Some(id) = pick {
        view.entity = if view.entity == Some(id) { None } else { Some(id) };
    }
}

// ---- agent methods -----------------------------------------------------------------------------

fn opt_u32(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                RpcError::invalid_params(format!("`{key}` must be a whole number up to 4294967295"))
            }),
    }
}

fn filter_param(params: &Value) -> Result<PacketFilter, RpcError> {
    let direction = match params.get("direction") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s == "sent" => Some(PacketDirection::Sent),
        Some(Value::String(s)) if s == "received" => Some(PacketDirection::Received),
        Some(_) => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "pie_net_packets_direction",
                "`direction` must be \"sent\" or \"received\"",
                "see book/agents/pie-net.md",
            ));
        }
    };
    Ok(PacketFilter {
        peer: opt_u32(params, "peer")?,
        entity: opt_u32(params, "entity")?,
        direction,
    })
}

fn row(p: &JournalPacket) -> Value {
    json!({
        "seq": p.seq,
        "frame": p.frame,
        "peer": p.peer,
        "direction": p.direction.name(),
        "channel": p.channel,
        "kind": p.kind,
        "bits": p.bits,
        "entities": p.entities.iter().map(|c| c.entity).collect::<Vec<_>>(),
    })
}

/// `editor.pie_net_packets`.
fn pie_net_packets(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let filter = filter_param(params)?;
    let limit = match params.get("limit") {
        None | Some(Value::Null) => PACKET_ROWS_DEFAULT,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("`limit` must be a whole number"))?,
    };
    let running = world.get_non_send::<crate::pie_worlds::PieWorlds>().is_some();
    let mut view = world.remove_resource::<PiePackets>().unwrap_or_default();
    let matching: Vec<&JournalPacket> = view.packets().rev().filter(|p| p.matches(&filter)).collect();
    let total = matching.len();
    let packets: Vec<Value> = matching
        .into_iter()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(row)
        .collect();
    let capture = view.capture;
    let last_seq = view.last_seq;
    let kept = view.packets.len();
    let entities: Vec<Value> = view
        .entity_rows(filter)
        .iter()
        .map(|(id, t)| {
            json!({ "entity": id, "calls": t.calls, "records": t.records, "bits": t.bits, "packets": t.packets })
        })
        .collect();
    world.insert_resource(view);
    Ok(json!({
        "running": running,
        "capture": capture,
        "last_seq": last_seq,
        "kept": kept,
        "total": total,
        "count": packets.len(),
        "packets": packets,
        "entities": entities,
    }))
}

/// `editor.pie_net_packet`.
fn pie_net_packet(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let seq = params.get("seq").and_then(Value::as_u64).ok_or_else(|| {
        RpcError::invalid_params("`seq` is required: a frame number from editor.pie_net_packets")
    })?;
    let view = world.get_resource::<PiePackets>();
    let Some(p) = view.and_then(|v| v.get(seq)) else {
        return Err(RpcError::new(
            NOT_FOUND,
            "pie_net_packet_unknown",
            format!("frame {seq} is not kept"),
            "take numbers from editor.pie_net_packets; the view keeps the newest 512 frames",
        ));
    };
    let mut out = row(p);
    out["entities"] = json!(p.entities);
    out["tree"] = json!(p.root);
    Ok(out)
}

/// `editor.pie_net_packet_capture`.
fn pie_net_packet_capture(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let on = match params.get("on") {
        Some(Value::Bool(b)) => *b,
        _ => return Err(RpcError::invalid_params("`on` is required: true or false")),
    };
    let clear = match params.get("clear") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(RpcError::invalid_params("`clear` must be a boolean")),
    };
    let mut view = world.get_resource_or_insert_with(PiePackets::default);
    view.capture = on;
    if clear {
        view.clear();
    }
    Ok(json!({ "capture": view.capture, "kept": view.packets.len() }))
}

const P_PEER: ParamSchema = ParamSchema {
    name: "peer",
    kind: "integer",
    required: false,
    description: "Only this connection's frames (the client peer number on the play world).",
};
const P_ENTITY: ParamSchema = ParamSchema {
    name: "entity",
    kind: "integer",
    required: false,
    description: "Only frames carrying this entity (net id): a message targeted at it or a state record about it.",
};
const P_DIRECTION: ParamSchema = ParamSchema {
    name: "direction",
    kind: "string",
    required: false,
    description: "\"sent\" or \"received\", seen from the play world.",
};

/// The `editor.pie_net_packets`, `editor.pie_net_packet` and `editor.pie_net_packet_capture`
/// methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.pie_net_packets",
                tool: "pie_net_packets",
                description: "List the play world's journaled network frames, newest first, with the per-entity table (message calls, state records, bits, frames) of the kept frames under the same filters. Filters: peer, entity, direction. A bad direction: `pie_net_packets_direction`.",
                params: &[
                    P_PEER,
                    P_ENTITY,
                    P_DIRECTION,
                    ParamSchema {
                        name: "limit",
                        kind: "integer",
                        required: false,
                        description: "Most frames to answer (default 100); total still counts them all.",
                    },
                ],
                result: "{ running, capture, last_seq, kept, total, count, packets: [{ seq, frame, peer, direction, channel, kind, bits, entities }], entities: [{ entity, calls, records, bits, packets }] }",
                mutating: false,
                permission: Permission::Read,
            },
            pie_net_packets as Handler,
        ),
        (
            MethodSchema {
                name: "editor.pie_net_packet",
                tool: "pie_net_packet",
                description: "Open one journaled frame: its fields as a tree with bit sizes (children cover their parent's bits exactly), the entity of each message and state record, and each entity's share. A frame no longer kept: `pie_net_packet_unknown`.",
                params: &[ParamSchema {
                    name: "seq",
                    kind: "integer",
                    required: true,
                    description: "The frame number (editor.pie_net_packets).",
                }],
                result: "{ seq, frame, peer, direction, channel, kind, bits, entities: [{ entity, calls, records, bits }], tree: { field, bits, value?, entity?, children? } }",
                mutating: false,
                permission: Permission::Read,
            },
            pie_net_packet as Handler,
        ),
        (
            MethodSchema {
                name: "editor.pie_net_packet_capture",
                tool: "pie_net_packet_capture",
                description: "Turn the play world's packet journal on or off (on by default), optionally dropping the kept frames. View state: nothing goes on the undo stack.",
                params: &[
                    ParamSchema {
                        name: "on",
                        kind: "boolean",
                        required: true,
                        description: "true records frames, false stops.",
                    },
                    ParamSchema {
                        name: "clear",
                        kind: "boolean",
                        required: false,
                        description: "Also drop the kept frames. Default false.",
                    },
                ],
                result: "{ capture, kept }",
                mutating: true,
                permission: Permission::Play,
            },
            pie_net_packet_capture as Handler,
        ),
    ]
}

/// The per-entity table as a map (tests and the agent methods' callers).
#[must_use]
pub fn entity_table(view: &mut PiePackets, filter: PacketFilter) -> BTreeMap<u32, EntityTraffic> {
    view.entity_rows(filter).iter().copied().collect()
}

#[cfg(test)]
mod tests;
