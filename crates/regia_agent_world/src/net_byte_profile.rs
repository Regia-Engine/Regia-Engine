// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of the bandwidth profiler per entity and component (spec 22 T2.3 tools,
//! `book/agents/net-bandwidth-profiler.md`, ADR-3258): `net.profile_bytes`,
//! `net.bandwidth_entities`, `net.bandwidth_components`.
//!
//! Errors are `F0002` with `data.reason` set to one of: `net_not_running`, `net_not_server`,
//! `peer_unknown` (no connected peer has the `connection` id), `profile_off` (the profiler was
//! never turned on: call `net.profile_bytes { "on": true }`), `window_out_of_range`
//! (`window_ticks` is 0 or larger than the profiler's window), `top_out_of_range` (`top` is 0 or
//! above 1000).

use regia_app::prelude::*;
use regia_net::model::{NetMode, PeerId};
use regia_net::replication::byte_profile::{
    ByteKind, ComponentBits, ConnByteProfile, DEFAULT_EVENT_CAPACITY, MAX_WINDOW_TICKS, NetByteProfile,
    component_name,
};
use regia_net::replication::{ReplicationRegistry, ServerReplication};
use regia_net::runtime::NetNode;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most entities `net.bandwidth_entities` returns per connection.
const MAX_TOP: u64 = 1000;
/// Entities returned when `top` is omitted.
const DEFAULT_TOP: u64 = 32;

fn f0002(reason: &str, message: impl Into<String>, hint: &str) -> RpcError {
    let mut e = RpcError::new(INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = e.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    e
}

fn server(world: &World, method: &str) -> Result<(), RpcError> {
    if world.get_resource::<NetNode>().is_none() {
        return Err(f0002(
            "net_not_running",
            "the app has no regia_net runtime",
            "add regia_net::NetPlugin (or call regia_net::runtime::ensure_resources) and set a NetMode",
        ));
    }
    if world
        .get_resource::<NetMode>()
        .copied()
        .unwrap_or_default()
        .is_server()
    {
        Ok(())
    } else {
        Err(f0002(
            "net_not_server",
            format!("{method} runs on the server; this process is a client"),
            "call it on the server, the listen host or an offline process",
        ))
    }
}

/// The `connection` parameter: a connected peer, or `None` for every connection.
fn connection(world: &World, params: &Value) -> Result<Option<PeerId>, RpcError> {
    let Some(id) = crate::params::opt_u64(params, "connection")? else {
        return Ok(None);
    };
    let p = u32::try_from(id)
        .map(PeerId)
        .map_err(|_| RpcError::invalid_params("`connection` must be a peer id (an integer)"))?;
    if !world.get_resource::<NetNode>().is_some_and(|n| n.has_peer(p)) {
        return Err(f0002(
            "peer_unknown",
            format!("no connected peer has id {}", p.0),
            "net.status lists the connected peers",
        ));
    }
    Ok(Some(p))
}

fn profile_off() -> RpcError {
    f0002(
        "profile_off",
        "the bandwidth profiler was never turned on on this server",
        "call net.profile_bytes { \"on\": true }, let a few send ticks run, then ask again",
    )
}

/// The `window_ticks` parameter, inside `1..=` the profiler's window (its window by default).
fn window(params: &Value, profile: &NetByteProfile) -> Result<u32, RpcError> {
    let max = profile.window_ticks();
    match crate::params::opt_u64(params, "window_ticks")? {
        None => Ok(max),
        Some(w) if w >= 1 && w <= u64::from(max) => Ok(w as u32),
        Some(w) => Err(f0002(
            "window_out_of_range",
            format!("window_ticks {w} is outside 1..={max} (the profiler's window)"),
            "ask for a shorter window, or widen it with net.profile_bytes { \"on\": true, \"window_ticks\": N }",
        )),
    }
}

fn kinds_json(bits: &[u64; 4]) -> Value {
    let mut m = serde_json::Map::new();
    for k in ByteKind::ALL {
        m.insert(
            format!("{}_bytes", k.as_str()),
            json!(bits[k as usize] as f64 / 8.0),
        );
    }
    Value::Object(m)
}

fn short(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

fn component_json(registry: &ReplicationRegistry, c: &ComponentBits, of_all: u64) -> Value {
    let name = component_name(registry, c.component);
    let mut row = json!({
        "component": short(name),
        "type_name": name,
        "bits": c.bits(),
        "bytes": c.bits() as f64 / 8.0,
        "share": if of_all == 0 { 0.0 } else { c.bits() as f64 / of_all as f64 },
    });
    if let (Value::Object(r), Value::Object(k)) = (&mut row, kinds_json(&c.bits_by_kind)) {
        r.extend(k);
    }
    row
}

/// The connection header every answer carries: the window, the wire bytes, the frame bytes and
/// the full-versus-delta split.
fn conn_json(peer: PeerId, c: &ConnByteProfile, window_ticks: u32) -> Value {
    let s = c.summary(window_ticks);
    let mut row = json!({
        "connection": peer.0,
        "from_tick": s.from_tick.0,
        "to_tick": s.to_tick.0,
        "send_ticks": s.send_ticks,
        "wire_bytes": s.wire_bytes,
        "entity_bytes": s.entity_bits as f64 / 8.0,
        "frame_bytes": s.frame_bits as f64 / 8.0,
        "full_ratio": s.full_ratio(),
        "starved_events": s.starved,
        "truncated": s.truncated,
    });
    if let (Value::Object(r), Value::Object(k)) = (&mut row, kinds_json(&s.bits_by_kind)) {
        r.extend(k);
    }
    row
}

/// The connections to answer for: one, or every profiled connection that is still connected.
fn conns<'a>(
    world: &World,
    profile: &'a NetByteProfile,
    only: Option<PeerId>,
) -> Vec<(PeerId, &'a ConnByteProfile)> {
    let rep = world.get_resource::<ServerReplication>();
    profile
        .peers()
        .filter(|p| only.is_none_or(|o| o == *p))
        .filter(|p| rep.is_none_or(|r| r.has_conn(*p)))
        .filter_map(|p| profile.conn(p).map(|c| (p, c)))
        .collect()
}

/// `net.profile_bytes`: turns the profiler on or off; `window_ticks` sets its window (a new window
/// drops what was profiled).
#[doc(hidden)]
pub fn profile_bytes(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    server(world, "net.profile_bytes")?;
    let on = crate::params::opt_bool(params, "on")?
        .ok_or_else(|| RpcError::invalid_params("`on` (boolean) is required"))?;
    let window_ticks = match crate::params::opt_u64(params, "window_ticks")? {
        None => None,
        Some(w) if (1..=u64::from(MAX_WINDOW_TICKS)).contains(&w) => Some(w as u32),
        Some(w) => {
            return Err(f0002(
                "window_out_of_range",
                format!("window_ticks {w} is outside 1..={MAX_WINDOW_TICKS}"),
                "use 1 to 3600 ticks (one minute at 60 Hz)",
            ));
        }
    };
    let mut profile = match world.remove_resource::<NetByteProfile>() {
        Some(p) => p,
        None => NetByteProfile::on(
            window_ticks.unwrap_or(regia_net::replication::byte_profile::DEFAULT_WINDOW_TICKS),
            DEFAULT_EVENT_CAPACITY,
        ),
    };
    if let Some(w) = window_ticks {
        profile.set_window_ticks(w);
    }
    profile.set_enabled(on);
    let out = json!({
        "on": profile.is_enabled(),
        "window_ticks": profile.window_ticks(),
        "event_capacity": profile.event_capacity(),
        "connections": profile.peers().map(|p| p.0).collect::<Vec<_>>(),
    });
    world.insert_resource(profile);
    Ok(out)
}

/// `net.bandwidth_entities`: the top entities by bytes per connection over a window, each with its
/// components and starvation, plus the starved entities.
#[doc(hidden)]
pub fn bandwidth_entities(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    server(world, "net.bandwidth_entities")?;
    let only = connection(world, params)?;
    let top = match crate::params::opt_u64(params, "top")? {
        None => DEFAULT_TOP,
        Some(t) if (1..=MAX_TOP).contains(&t) => t,
        Some(t) => {
            return Err(f0002(
                "top_out_of_range",
                format!("top {t} is outside 1..={MAX_TOP}"),
                "ask for 1 to 1000 entities",
            ));
        }
    };
    let profile = world.get_resource::<NetByteProfile>().ok_or_else(profile_off)?;
    let window_ticks = window(params, profile)?;
    let registry = world
        .get_resource::<ReplicationRegistry>()
        .cloned()
        .unwrap_or_default();
    let rep = world.get_resource::<ServerReplication>();
    let mut out = Vec::new();
    for (peer, c) in conns(world, profile, only) {
        let mut row = conn_json(peer, c, window_ticks);
        let entities: Vec<Value> = c
            .entities(window_ticks, top as usize)
            .iter()
            .map(|e| {
                let comps: Vec<Value> = e
                    .components
                    .iter()
                    .map(|cb| component_json(&registry, cb, e.bits()))
                    .collect();
                let mut ent = json!({
                    "net_id": e.net_id.0,
                    "entity": rep.and_then(|r| r.entity_of(e.net_id)).map(|x| x.to_bits()),
                    "bits": e.bits(),
                    "bytes": e.bits() as f64 / 8.0,
                    "starved_ticks": e.starved_ticks,
                    "components": comps,
                });
                if let (Value::Object(r), Value::Object(k)) = (&mut ent, kinds_json(&e.bits_by_kind)) {
                    r.extend(k);
                }
                ent
            })
            .collect();
        let starved: Vec<Value> = c
            .starved(window_ticks)
            .iter()
            .take(top as usize)
            .map(|s| {
                json!({
                    "net_id": s.net_id.0,
                    "starved_ticks": s.starved_ticks,
                    "reason": s.reason.as_str(),
                    "last_starved_tick": s.last_starved.0,
                    "ticks_since_sent": s.ticks_since_sent,
                })
            })
            .collect();
        if let Value::Object(r) = &mut row {
            r.insert("entities".into(), json!(entities));
            r.insert("starved".into(), json!(starved));
            r.insert(
                "starved_truncated".into(),
                json!(c.starved_truncated(window_ticks)),
            );
        }
        out.push(row);
    }
    Ok(json!({
        "on": profile.is_enabled(),
        "window_ticks": window_ticks,
        "connections": out,
    }))
}

/// `net.bandwidth_components`: bytes per component type per connection over a window, by kind.
#[doc(hidden)]
pub fn bandwidth_components(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    server(world, "net.bandwidth_components")?;
    let only = connection(world, params)?;
    let profile = world.get_resource::<NetByteProfile>().ok_or_else(profile_off)?;
    let window_ticks = window(params, profile)?;
    let registry = world
        .get_resource::<ReplicationRegistry>()
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for (peer, c) in conns(world, profile, only) {
        let mut row = conn_json(peer, c, window_ticks);
        let comps = c.components(window_ticks);
        let all: u64 = comps.iter().map(ComponentBits::bits).sum();
        let comps: Vec<Value> = comps
            .iter()
            .map(|cb| component_json(&registry, cb, all))
            .collect();
        if let Value::Object(r) = &mut row {
            r.insert("components".into(), json!(comps));
        }
        out.push(row);
    }
    Ok(json!({
        "on": profile.is_enabled(),
        "window_ticks": window_ticks,
        "connections": out,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ecs::prelude::Component;
    use regia_net::replication::register_replicated;
    use regia_net::testing::LoopbackHub;
    use regia_net::{
        NetProfile, NetProfiles, RelevanceShape, ReplicateOptions, Replicated, TransformReplication,
    };

    #[derive(Component, Clone, Debug, PartialEq, Default, regia_net::Replicate)]
    struct Hp(u32);

    fn setup(world: &mut World) {
        register_replicated::<Hp>(world, ReplicateOptions::default());
        if world.resource::<NetMode>().is_server() {
            regia_net::install_net_interest(world);
            let mut ps = world.resource_mut::<NetProfiles>();
            let _ = ps.insert(
                "everywhere",
                NetProfile {
                    relevance: RelevanceShape::World,
                    linger_ticks: 0,
                    ..NetProfile::default()
                },
            );
            ps.set_default("everywhere");
        }
    }

    fn reason(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d["reason"].as_str())
            .map(str::to_string)
    }

    #[test]
    fn profiler_methods_round_trip_and_every_reason() {
        let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 3, setup);
        for i in 0..6u32 {
            hub.server.world.spawn((
                Replicated {
                    transform: TransformReplication::None,
                    ..Replicated::default()
                },
                Hp(i),
            ));
        }
        let a = hub.add_client();
        let peer = hub.clients[a].peer;
        let w = &mut hub.server.world;
        assert_eq!(
            reason(&bandwidth_entities(w, &json!({})).expect_err("off")).as_deref(),
            Some("profile_off")
        );
        assert_eq!(
            reason(&bandwidth_components(w, &json!({})).expect_err("off")).as_deref(),
            Some("profile_off")
        );
        assert!(profile_bytes(w, &json!({})).is_err(), "`on` is required");
        assert_eq!(
            reason(&profile_bytes(w, &json!({ "on": true, "window_ticks": 0 })).expect_err("0")).as_deref(),
            Some("window_out_of_range")
        );
        let on = profile_bytes(w, &json!({ "on": true, "window_ticks": 120 })).expect("on");
        assert_eq!(on["on"], true);
        assert_eq!(on["window_ticks"], 120);
        for t in 0..20u32 {
            let mut q = hub.server.world.query::<&mut Hp>();
            for mut hp in q.iter_mut(&mut hub.server.world) {
                hp.0 += t % 2;
            }
            hub.step();
        }
        let w = &mut hub.server.world;
        let ents = bandwidth_entities(w, &json!({ "connection": peer.0, "top": 3 })).expect("entities");
        let conn = &ents["connections"][0];
        assert_eq!(conn["connection"], peer.0);
        assert_eq!(conn["entities"].as_array().map(Vec::len), Some(3));
        assert!(conn["spawn_bytes"].as_f64().is_some_and(|b| b > 0.0));
        assert!(conn["delta_bytes"].as_f64().is_some_and(|b| b > 0.0));
        let e0 = &conn["entities"][0];
        assert!(e0["entity"].as_u64().is_some());
        assert!(
            e0["components"]
                .as_array()
                .is_some_and(|c| c.iter().any(|r| r["component"] == "Hp"))
        );
        let comps = bandwidth_components(w, &json!({ "window_ticks": 10 })).expect("components");
        let rows = comps["connections"][0]["components"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let share: f64 = rows.iter().filter_map(|r| r["share"].as_f64()).sum();
        assert!((share - 1.0).abs() < 1e-9, "{rows:?}");
        assert_eq!(
            reason(&bandwidth_components(w, &json!({ "window_ticks": 121 })).expect_err("wide")).as_deref(),
            Some("window_out_of_range")
        );
        assert_eq!(
            reason(&bandwidth_entities(w, &json!({ "top": 0 })).expect_err("top")).as_deref(),
            Some("top_out_of_range")
        );
        assert_eq!(
            reason(&bandwidth_entities(w, &json!({ "connection": 99 })).expect_err("peer")).as_deref(),
            Some("peer_unknown")
        );
        let off = profile_bytes(w, &json!({ "on": false })).expect("off");
        assert_eq!(off["on"], false);
        // Off keeps what was profiled readable.
        assert!(bandwidth_entities(w, &json!({})).is_ok());
        // A client answers net_not_server; a bare world net_not_running.
        let c = &mut hub.clients[a].world;
        assert_eq!(
            reason(&profile_bytes(c, &json!({ "on": true })).expect_err("client")).as_deref(),
            Some("net_not_server")
        );
        let mut bare = World::new();
        assert_eq!(
            reason(&bandwidth_components(&mut bare, &json!({})).expect_err("bare")).as_deref(),
            Some("net_not_running")
        );
    }
}
