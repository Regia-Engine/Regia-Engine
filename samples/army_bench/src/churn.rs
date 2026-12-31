// SPDX-License-Identifier: MIT-0
//! Item churn: many small, authoritative, short-lived replicated items (pickups) spawned and
//! removed on top of the battle, in bursts or steadily.
//!
//! The server keeps a ledger of the items it holds; a headless client fed one peer's datagrams
//! keeps its own from the replicated copies, so a run can show that every spawn and removal
//! reached it. The recorder reports each churn event's tick and the ten after it against the
//! steady ticks: wall time, the spans that ran, and the bytes per connection by channel.

use std::collections::VecDeque;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_net::runtime::{Datagram, NetNode};
use regia_net::{LocalPeer, NetMode, NetSettings, PeerId, Replicate, ReplicateOptions, Replicated};
use regia_physics::{Collider, ColliderShape, CollisionLayer, RigidBody};
use regia_scene::Transform;
use serde_json::{Value, json};

use crate::config::Churn;
use crate::measure::Stats;
use crate::scene::{ArmyConfigRes, Battlefield, UnitNet, WORLD_LAYER, battle_point, unit_random};

/// Items of one burst.
pub const BURST_ITEMS: usize = 1000;
/// Ticks between bursts (2 s at 60 Hz).
pub const BURST_PERIOD: u64 = 120;
/// Ticks a burst's items live (1 s).
pub const BURST_HOLD: u64 = 60;
/// Items spawned, and as many removed, per tick in the steady mode.
pub const STEADY_PER_TICK: usize = 50;
/// Ticks a steady item lives.
pub const STEADY_LIFE: u64 = 20;
/// Radius of the disc a burst's items lie in, meters.
pub const BURST_RADIUS: f32 = 12.0;
/// Radius of an item's pickup sphere, meters.
pub const ITEM_RADIUS: f32 = 0.25;
/// Ticks after a churn event the recorder reports (the event tick is offset 0).
pub const AFTER_TICKS: usize = 10;

/// A pickup's server-side state.
#[derive(Component, Debug, Clone, Copy)]
pub struct Item {
    /// What the item is worth to whoever picks it up.
    pub value: u32,
    /// The churn tick the item is removed at.
    pub dies: u64,
}

/// The replicated state of an item.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
pub struct ItemNet {
    /// What the item is worth.
    pub value: u32,
}

/// The items one side holds: how many, and their summed value.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Ledger {
    /// Items alive.
    pub live: u32,
    /// Summed value of the items alive.
    pub value: u64,
}

/// What the churn did in one tick.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChurnTick {
    /// Items spawned.
    pub spawned: u32,
    /// Items removed.
    pub removed: u32,
}

/// The server's churn state.
#[derive(Resource, Debug, Default)]
pub struct ChurnState {
    /// Ticks run.
    pub tick: u64,
    /// Items by the tick they die at, oldest first.
    waves: VecDeque<(u64, Vec<Entity>)>,
    /// The server's items.
    pub ledger: Ledger,
    /// This tick's spawns and removals.
    pub this_tick: ChurnTick,
    /// Spawns and removals over the run.
    pub total: (u64, u64),
}

/// Spawns this tick's items and removes the ones whose time is up.
pub fn churn_items(
    mut commands: Commands,
    mut state: ResMut<ChurnState>,
    config: Res<ArmyConfigRes>,
    field: Res<Battlefield>,
    meshes: Option<Res<crate::render::ArmyMeshes>>,
) {
    let Some(mode) = config.0.churn else {
        return;
    };
    let seed = config.0.seed;
    state.tick += 1;
    let tick = state.tick;
    state.this_tick = ChurnTick::default();
    {
        let _span = tracing::debug_span!("army_churn_remove").entered();
        while state.waves.front().is_some_and(|(dies, _)| *dies <= tick) {
            let Some((_, wave)) = state.waves.pop_front() else {
                break;
            };
            state.this_tick.removed += wave.len() as u32;
            // One command for the wave, applied where the per-entity despawns were and in the
            // same order, so its hooks and observers show under one span.
            commands.queue(move |world: &mut World| {
                let _span = tracing::debug_span!("army_churn_despawn").entered();
                for entity in wave {
                    world.despawn(entity);
                }
            });
        }
    }
    let (count, life, center) = match mode {
        Churn::Burst if tick % BURST_PERIOD == 1 => (
            BURST_ITEMS,
            BURST_HOLD,
            battle_point(seed, 900, tick / BURST_PERIOD),
        ),
        Churn::Burst => (0, 0, Vec3::ZERO),
        Churn::Steady => (STEADY_PER_TICK, STEADY_LIFE, battle_point(seed, 901, tick)),
    };
    if count > 0 {
        let _span = tracing::debug_span!("army_churn_spawn").entered();
        let mut wave = Vec::with_capacity(count);
        for i in 0..count as u64 {
            let angle = unit_random(seed, 902 + tick, i) * std::f32::consts::TAU;
            let radius = BURST_RADIUS * unit_random(seed, 903 + tick, i).sqrt();
            let at = center + Vec3::new(angle.cos() * radius, 0.0, angle.sin() * radius);
            let value = 1 + (i % 5) as u32;
            let mut item = commands.spawn((
                Transform::from_translation(field.on_ground(at, ITEM_RADIUS)),
                Item {
                    value,
                    dies: tick + life,
                },
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Sphere { radius: ITEM_RADIUS },
                    sensor: true,
                    layer: CollisionLayer::new(WORLD_LAYER),
                    ..Collider::default()
                },
                Replicated::default(),
                ItemNet { value },
            ));
            if let Some(meshes) = &meshes {
                // The shared unit cube at item size, on a child so the body keeps scale 1.
                item.with_child((
                    Transform {
                        scale: Vec3::splat(ITEM_RADIUS),
                        ..Transform::default()
                    },
                    meshes.prop.clone(),
                ));
            }
            wave.push(item.id());
        }
        state.this_tick.spawned = count as u32;
        state.waves.push_back((tick + life, wave));
    }
    let ChurnTick { spawned, removed } = state.this_tick;
    state.total.0 += u64::from(spawned);
    state.total.1 += u64::from(removed);
}

/// Counts the server's items after the tick's commands ran.
pub fn count_items(mut state: ResMut<ChurnState>, items: Query<&Item>) {
    let _span = tracing::debug_span!("army_churn_ledger").entered();
    let mut ledger = Ledger::default();
    for item in &items {
        ledger.live += 1;
        ledger.value += u64::from(item.value);
    }
    state.ledger = ledger;
}

/// The datagrams the server sent this tick, per connection and channel.
#[derive(Resource, Debug, Default)]
pub struct TickTraffic {
    /// Bytes per peer index (peer id − 1): `(reliable, unreliable)`.
    pub bytes: Vec<(u64, u64)>,
    /// Peer 1's datagrams of the tick, for the headless client.
    pub client_feed: Vec<Datagram>,
}

impl TickTraffic {
    /// Adds one datagram.
    pub fn add(&mut self, datagram: &Datagram, feed: bool) {
        let index = datagram.peer.0.saturating_sub(1) as usize;
        if self.bytes.len() <= index {
            self.bytes.resize(index + 1, (0, 0));
        }
        let len = datagram.bytes.len() as u64;
        if datagram.channel.is_reliable() {
            self.bytes[index].0 += len;
        } else {
            self.bytes[index].1 += len;
        }
        if feed && datagram.peer == PeerId(1) {
            self.client_feed.push(datagram.clone());
        }
    }

    /// The largest connection's `(reliable, unreliable)` bytes, then clears the counts.
    pub fn take_max(&mut self) -> (u64, u64) {
        let max = self
            .bytes
            .iter()
            .copied()
            .max_by_key(|(r, u)| r + u)
            .unwrap_or_default();
        self.bytes.iter_mut().for_each(|b| *b = (0, 0));
        max
    }
}

/// A headless client fed peer 1's datagrams: it receives and applies them the way a game client
/// does, with no renderer.
pub struct ChurnClient {
    world: World,
}

impl ChurnClient {
    /// A client world with the server's replicated components, registered in the same order.
    #[must_use]
    pub fn new(settings: NetSettings) -> Self {
        let mut world = World::new();
        world.insert_resource(NetMode::Client);
        world.insert_resource(LocalPeer(Some(PeerId(1))));
        world.insert_resource(settings);
        regia_net::replication::register_replicated::<UnitNet>(&mut world, ReplicateOptions::default());
        regia_net::replication::register_replicated::<ItemNet>(&mut world, ReplicateOptions::default());
        regia_net::runtime::ensure_resources(&mut world);
        Self { world }
    }

    /// Receives and applies `datagrams`; returns the client's items after the apply.
    pub fn apply(&mut self, datagrams: Vec<Datagram>) -> Ledger {
        let _span = tracing::debug_span!("army_churn_client_apply").entered();
        if let Some(mut node) = self.world.get_resource_mut::<NetNode>() {
            node.inbox.extend(datagrams);
        }
        regia_net::runtime::net_receive(&mut self.world);
        regia_net::runtime::net_apply(&mut self.world);
        self.world.flush();
        self.ledger()
    }

    /// The client's items.
    pub fn ledger(&mut self) -> Ledger {
        let mut ledger = Ledger::default();
        let mut items = self.world.query::<&ItemNet>();
        for item in items.iter(&self.world) {
            ledger.live += 1;
            ledger.value += u64::from(item.value);
        }
        ledger
    }
}

/// One measured tick of a churn run.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChurnRow {
    /// Wall time of the server tick, ms.
    pub time_ms: f32,
    /// Wall time of the client's receive and apply, ms.
    pub client_ms: f32,
    /// The tick's churn.
    pub churn: ChurnTick,
    /// The largest connection's reliable bytes.
    pub reliable: u64,
    /// The same connection's unreliable bytes.
    pub unreliable: u64,
    /// The server's items after the tick.
    pub server: Ledger,
    /// The client's items after its apply.
    pub client: Ledger,
}

/// The measured ticks of a churn run.
#[derive(Debug, Default)]
pub struct ChurnRecorder {
    rows: Vec<ChurnRow>,
    /// Ticks whose client ledger lagged the server's by more than the send cadence allows.
    pub mismatched: u32,
}

impl ChurnRecorder {
    /// Adds one tick.
    pub fn push(&mut self, row: ChurnRow) {
        self.rows.push(row);
    }

    /// Ticks recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether no tick was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The rows.
    #[must_use]
    pub fn rows(&self) -> &[ChurnRow] {
        &self.rows
    }

    /// Indices of the ticks that removed (`removal`) or spawned items in a burst.
    fn events(&self, removal: bool) -> Vec<usize> {
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                let n = if removal { r.churn.removed } else { r.churn.spawned };
                n as usize >= BURST_ITEMS
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Ticks more than [`AFTER_TICKS`] after every burst event.
    fn steady(&self) -> Vec<usize> {
        let mut quiet = vec![true; self.rows.len()];
        for event in self.events(true).into_iter().chain(self.events(false)) {
            for q in quiet.iter_mut().skip(event).take(AFTER_TICKS + 1) {
                *q = false;
            }
        }
        quiet
            .iter()
            .enumerate()
            .filter(|(_, q)| **q)
            .map(|(i, _)| i)
            .collect()
    }

    fn offsets(&self, events: &[usize], spans: &dyn Fn(usize) -> Value) -> Value {
        let rows = (0..=AFTER_TICKS)
            .map(|offset| {
                let at: Vec<usize> = events
                    .iter()
                    .map(|e| e + offset)
                    .filter(|&i| i < self.rows.len())
                    .collect();
                let time: Vec<f32> = at.iter().map(|&i| self.rows[i].time_ms).collect();
                let client: Vec<f32> = at.iter().map(|&i| self.rows[i].client_ms).collect();
                let reliable = at.iter().map(|&i| self.rows[i].reliable).max().unwrap_or(0);
                let unreliable = at.iter().map(|&i| self.rows[i].unreliable).max().unwrap_or(0);
                json!({
                    "offset": offset,
                    "server_ms": stats_json(Stats::of(&time)),
                    "client_apply_ms": stats_json(Stats::of(&client)),
                    "max_conn_reliable_bytes": reliable,
                    "max_conn_unreliable_bytes": unreliable,
                    "spans_mean_ms": spans(offset),
                })
            })
            .collect::<Vec<_>>();
        Value::Array(rows)
    }

    /// The summary: steady ticks, then each kind of burst event with the ten ticks after it.
    /// `span_row` gives a span's per-tick milliseconds.
    #[must_use]
    pub fn json(&self, span_row: &dyn Fn(&str) -> Option<Vec<f32>>) -> Value {
        let steady = self.steady();
        let time: Vec<f32> = steady.iter().map(|&i| self.rows[i].time_ms).collect();
        let client: Vec<f32> = steady.iter().map(|&i| self.rows[i].client_ms).collect();
        let reliable: Vec<f32> = steady.iter().map(|&i| self.rows[i].reliable as f32).collect();
        let unreliable: Vec<f32> = steady.iter().map(|&i| self.rows[i].unreliable as f32).collect();
        let span_names = CHURN_SPANS;
        let mean_at = |events: &[usize], offset: usize| -> Value {
            let mut out = serde_json::Map::new();
            for name in span_names {
                let Some(row) = span_row(name) else { continue };
                let values: Vec<f32> = events
                    .iter()
                    .filter_map(|e| row.get(e + offset).copied())
                    .collect();
                if values.is_empty() {
                    continue;
                }
                let mean = values.iter().sum::<f32>() / values.len() as f32;
                out.insert(
                    (*name).to_owned(),
                    json!((f64::from(mean) * 1000.0).round() / 1000.0),
                );
            }
            Value::Object(out)
        };
        let steady_spans = {
            let mut out = serde_json::Map::new();
            for name in span_names {
                let Some(row) = span_row(name) else { continue };
                let values: Vec<f32> = steady.iter().filter_map(|&i| row.get(i).copied()).collect();
                if values.is_empty() {
                    continue;
                }
                let mean = values.iter().sum::<f32>() / values.len() as f32;
                out.insert(
                    (*name).to_owned(),
                    json!((f64::from(mean) * 1000.0).round() / 1000.0),
                );
            }
            Value::Object(out)
        };
        let removals = self.events(true);
        let spawns = self.events(false);
        json!({
            "ticks": self.rows.len(),
            "mismatched_ticks": self.mismatched,
            "steady": {
                "ticks": steady.len(),
                "server_ms": stats_json(Stats::of(&time)),
                "client_apply_ms": stats_json(Stats::of(&client)),
                "max_conn_reliable_bytes": stats_json(Stats::of(&reliable)),
                "max_conn_unreliable_bytes": stats_json(Stats::of(&unreliable)),
                "spans_mean_ms": steady_spans,
            },
            "removal_bursts": {
                "count": removals.len(),
                "after": self.offsets(&removals, &|o| mean_at(&removals, o)),
            },
            "spawn_bursts": {
                "count": spawns.len(),
                "after": self.offsets(&spawns, &|o| mean_at(&spawns, o)),
            },
        })
    }
}

/// The spans the churn summary lists per event offset.
pub const CHURN_SPANS: &[&str] = &[
    "army_churn_remove",
    "army_churn_despawn",
    "army_churn_spawn",
    "army_churn_ledger",
    "army_churn_client_apply",
    "net_apply_state",
    "net_client_spawn_place",
    "net_client_despawns",
    "net_client_despawn_state",
    "net_client_despawn_map",
    "net_client_despawn_links",
    "net_client_despawn_lists",
    "net_client_despawn_world",
    "sync_removed",
    "sync_removed_bodies",
    "sync_added_bodies",
    "step_physics",
    "phys_v2.step",
    "phys_v2.drain",
    "phys_v2.sync_orphans",
    "phys_v2.query_index",
    "phys_v2.sensor_overlaps",
    "phys_v2.push_sleep_transitions",
    "step_write_back",
    "net_gather",
    "net_assign",
    "net_despawns",
    "net_baselines",
    "net_relevance",
    "net_conns",
    "net_conns_walk",
    "net_shared",
    "net_shared_keys",
    "net_shared_encode",
    "net_conns_commit",
    "net_claim",
    "net_owner_resolve",
    "net_sleep",
    "net_snapshot_full",
    "net_snapshot_delta",
    "net_conn",
    "net_conn_removals",
    "net_priority",
    "net_commit",
    "net_pack",
    "net_encode",
    "net_frames",
    "army_net_deliver",
];

fn stats_json(stats: Stats) -> Value {
    let round = |v: f32| (f64::from(v) * 1000.0).round() / 1000.0;
    json!({"p50": round(stats.p50), "p95": round(stats.p95), "max": round(stats.max), "mean": round(stats.mean)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_ticks_leave_out_each_event_and_the_ten_after_it() {
        let mut recorder = ChurnRecorder::default();
        for i in 0..40 {
            let churn = match i {
                5 => ChurnTick {
                    spawned: BURST_ITEMS as u32,
                    removed: 0,
                },
                25 => ChurnTick {
                    spawned: 0,
                    removed: BURST_ITEMS as u32,
                },
                _ => ChurnTick::default(),
            };
            recorder.push(ChurnRow {
                churn,
                ..ChurnRow::default()
            });
        }
        let steady = recorder.steady();
        assert_eq!(steady.len(), 40 - 2 * (AFTER_TICKS + 1));
        assert!(!steady.contains(&5) && !steady.contains(&15) && steady.contains(&16));
        assert!(!steady.contains(&25) && !steady.contains(&35) && steady.contains(&36));
    }

    #[test]
    fn traffic_splits_channels_and_feeds_peer_one() {
        let mut traffic = TickTraffic::default();
        let datagram = |peer: u32, channel, n: usize| Datagram {
            peer: PeerId(peer),
            channel,
            bytes: vec![0; n],
        };
        traffic.add(
            &datagram(1, regia_net::message::Channel::ReliableOrdered, 10),
            true,
        );
        traffic.add(&datagram(1, regia_net::message::Channel::Unreliable, 30), true);
        traffic.add(&datagram(2, regia_net::message::Channel::Unreliable, 5), true);
        assert_eq!(traffic.client_feed.len(), 2);
        assert_eq!(traffic.take_max(), (10, 30));
        assert_eq!(traffic.take_max(), (0, 0));
    }
}
