// SPDX-License-Identifier: MPL-2.0
//! Agent methods `net.external_bandwidth` and `net.external_byte_profile`
//! (`book/agents/net-external-replication.md`, spec 120 addendum A2, ADR-16395).
//!
//! The replication value is not in the world. `net.external_byte_profile` stores a request on
//! [`regia_net::NetExternalStats`]; the game applies it with
//! `ExternalReplication::apply_byte_profile_request` beside `publish_stats`.
//! `net.external_bandwidth` reads the snapshot `publish_stats` copied.

use std::cell::Cell;

use regia_app::prelude::*;
use regia_net::external_replication::{
    DEFAULT_BYTE_PROFILE_WINDOW, ExternalByteBy, ExternalByteView, ExternalProfileError,
    MAX_BYTE_PROFILE_WINDOW,
};
use regia_net::{NetExternalStats, NetMode, PeerId};
use serde_json::{Map, Number, Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

const BANDWIDTH: &str = "net.external_bandwidth";
const SETTER: &str = "net.external_byte_profile";

thread_local! {
    /// `Some` forces the development-build gate on this thread. `None` follows `debug_assertions`.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static DEV_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Forces the development-build gate for later setter calls on this thread.
/// `false` answers `dev_only`. [`clear_byte_profile_dev_gate`] restores the build default.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn byte_profile_dev_gate(allowed: bool) {
    DEV_OVERRIDE.with(|cell| cell.set(Some(allowed)));
}

/// Drops a [`byte_profile_dev_gate`] override on this thread.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn clear_byte_profile_dev_gate() {
    DEV_OVERRIDE.with(|cell| cell.set(None));
}

fn dev_builds() -> bool {
    DEV_OVERRIDE
        .with(|cell| cell.get())
        .unwrap_or(cfg!(debug_assertions))
}

fn bad(method: &str, message: String) -> RpcError {
    let hint = if method == SETTER {
        "pass { \"label\": \"<label>\", \"window_ticks\": 300 } to turn it on, or \
         \"window_ticks\": null to turn it off"
    } else {
        "pass { \"by\": \"field\" | \"class\" | \"kind\" }, optional label, peer and window_ticks"
    };
    RpcError::new(
        INVALID_PARAMS,
        "external_bad_params",
        format!("{method}: {message}"),
        hint,
    )
}

fn profile_off() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "profile_off",
        "the external byte profile is off",
        "call net.external_byte_profile with a window, then publish_stats after the game applies it",
    )
}

fn label_unknown(label: &str) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "label_unknown",
        format!("no external replication snapshot named `{label}`"),
        "call net.external_stats with {} to list published labels",
    )
}

fn peer_unknown(peer: u32) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "peer_unknown",
        format!("no published external client has peer {peer}"),
        "use a peer from net.external_stats clients",
    )
}

fn window_out_of_range(n: u64) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "window_out_of_range",
        format!(
            "window_ticks {n} is outside 1..={MAX_BYTE_PROFILE_WINDOW} or longer than the profile window"
        ),
        format!(
            "use a whole number from 1 to {MAX_BYTE_PROFILE_WINDOW}, and no longer than the profile window"
        ),
    )
}

fn dev_only() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "dev_only",
        "net.external_byte_profile is available in development builds only",
        "run a debug build",
    )
}

fn net_not_server() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "net_not_server",
        "external byte profile methods are server-only",
        "call them on the server, the listen host or an offline process",
    )
}

fn require_server(world: &World) -> Result<(), RpcError> {
    if let Some(mode) = world.get_resource::<NetMode>()
        && !mode.is_server()
    {
        return Err(net_not_server());
    }
    Ok(())
}

fn object<'a>(
    method: &str,
    params: &'a Value,
    empty: &'a Map<String, Value>,
) -> Result<&'a Map<String, Value>, RpcError> {
    match params {
        Value::Null => Ok(empty),
        Value::Object(map) => Ok(map),
        _ => Err(bad(method, "takes an object".to_owned())),
    }
}

fn reject_unknown(method: &str, map: &Map<String, Value>, known: &[&str]) -> Result<(), RpcError> {
    if let Some(key) = map.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(bad(method, format!("unknown parameter `{key}`")));
    }
    Ok(())
}

fn opt_label(method: &str, map: &Map<String, Value>) -> Result<Option<String>, RpcError> {
    match map.get("label") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(_) => Err(bad(method, "`label` must be a non-empty string".to_owned())),
    }
}

fn require_label(map: &Map<String, Value>) -> Result<String, RpcError> {
    match opt_label(SETTER, map)? {
        Some(label) => Ok(label),
        None => Err(bad(SETTER, "`label` is required".to_owned())),
    }
}

fn whole_number(method: &str, name: &str, number: &Number) -> Result<u64, RpcError> {
    number
        .as_u64()
        .ok_or_else(|| bad(method, format!("`{name}` must be a whole number")))
}

fn opt_peer(map: &Map<String, Value>) -> Result<Option<PeerId>, RpcError> {
    match map.get("peer") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let value = whole_number(BANDWIDTH, "peer", number)?;
            let value =
                u32::try_from(value).map_err(|_| bad(BANDWIDTH, "`peer` must fit in u32".to_owned()))?;
            Ok(Some(PeerId(value)))
        }
        Some(_) => Err(bad(BANDWIDTH, "`peer` must be a whole number".to_owned())),
    }
}

fn require_by(map: &Map<String, Value>) -> Result<ExternalByteBy, RpcError> {
    match map.get("by") {
        Some(Value::String(text)) => ExternalByteBy::parse(text)
            .ok_or_else(|| bad(BANDWIDTH, "`by` must be field, class or kind".to_owned())),
        Some(_) => Err(bad(BANDWIDTH, "`by` must be field, class or kind".to_owned())),
        None => Err(bad(BANDWIDTH, "`by` is required".to_owned())),
    }
}

/// Bandwidth window: omitted or null uses the profile window.
fn bandwidth_window(map: &Map<String, Value>) -> Result<Option<u32>, RpcError> {
    match map.get("window_ticks") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let value = whole_number(BANDWIDTH, "window_ticks", number)?;
            if value == 0 || value > u64::from(MAX_BYTE_PROFILE_WINDOW) {
                return Err(window_out_of_range(value));
            }
            Ok(Some(value as u32))
        }
        Some(_) => Err(bad(BANDWIDTH, "`window_ticks` must be a whole number".to_owned())),
    }
}

/// Setter window: omitted turns the profile on for the default window; null turns it off.
fn setter_window(map: &Map<String, Value>) -> Result<Option<u32>, RpcError> {
    match map.get("window_ticks") {
        None => Ok(Some(DEFAULT_BYTE_PROFILE_WINDOW)),
        Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let value = whole_number(SETTER, "window_ticks", number)?;
            if value == 0 || value > u64::from(MAX_BYTE_PROFILE_WINDOW) {
                return Err(window_out_of_range(value));
            }
            Ok(Some(value as u32))
        }
        Some(_) => Err(bad(
            SETTER,
            "`window_ticks` must be a whole number or null".to_owned(),
        )),
    }
}

fn map_profile(
    err: ExternalProfileError,
    peer: Option<PeerId>,
    label: Option<&str>,
    window: Option<u32>,
) -> RpcError {
    match err {
        ExternalProfileError::ProfileOff => profile_off(),
        ExternalProfileError::LabelUnknown => label_unknown(label.unwrap_or("")),
        ExternalProfileError::PeerUnknown => peer_unknown(peer.map(|id| id.0).unwrap_or(0)),
        ExternalProfileError::WindowOutOfRange => window_out_of_range(u64::from(window.unwrap_or(0))),
    }
}

fn totals_of(stats: &NetExternalStats, label: &str) -> Value {
    let Some(entry) = stats.get(label) else {
        return json!({
            "clients": 0, "packets": 0, "bytes": 0, "full_packets": 0, "records": 0,
            "omitted": 0, "tier_held": 0, "tier_sent": [0, 0, 0], "budget_skips": 0,
            "acks": 0, "stale_acks": 0, "relevant": 0
        });
    };
    match crate::net_external_stats::entry_json(label, entry).get("totals") {
        Some(totals) => totals.clone(),
        None => Value::Null,
    }
}

fn view_json(label: &str, view: &ExternalByteView, totals: Value) -> Value {
    let rows: Vec<Value> = view
        .rows
        .iter()
        .map(|row| {
            json!({
                "key": row.key,
                "bits": row.bits,
                "est_bytes": row.est_bytes,
                "records": row.records,
                "share": row.share,
            })
        })
        .collect();
    json!({
        "label": label,
        "by": view.by.as_str(),
        "window_ticks": view.window_ticks,
        "peer": view.peer,
        "rows": rows,
        "packet_bytes": view.packet_bytes,
        "header_bytes": view.header_bytes,
        "pre_entropy_bits": view.pre_entropy_bits,
        "record_header_bits": view.record_header_bits,
        "lifetime_packet_bytes": view.lifetime_packet_bytes,
        "lifetime_header_bytes": view.lifetime_header_bytes,
        "lifetime_field_est_bytes": view.lifetime_field_est_bytes,
        "totals": totals,
    })
}

/// `net.external_bandwidth`: per-field, per-class or per-kind bytes of a published profile.
pub fn external_bandwidth(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(BANDWIDTH, params, &empty)?;
    reject_unknown(
        BANDWIDTH,
        map,
        &["label", "peer", "by", "window_ticks", "timeout_ms"],
    )?;
    require_server(world)?;
    let by = require_by(map)?;
    let label = opt_label(BANDWIDTH, map)?;
    let peer = opt_peer(map)?;
    let window = bandwidth_window(map)?;
    let Some(stats) = world.get_resource::<NetExternalStats>() else {
        return Err(match &label {
            Some(name) => label_unknown(name),
            None => profile_off(),
        });
    };
    let views = stats
        .query_byte_profile(label.as_deref(), peer, by, window)
        .map_err(|err| map_profile(err, peer, label.as_deref(), window))?;
    let replications: Vec<Value> = views
        .iter()
        .map(|(name, view)| view_json(name, view, totals_of(stats, name)))
        .collect();
    Ok(json!({ "replications": replications }))
}

/// `net.external_byte_profile`: asks the game to turn the profile on or off. Development builds.
pub fn external_byte_profile(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(SETTER, params, &empty)?;
    reject_unknown(SETTER, map, &["label", "window_ticks", "timeout_ms"])?;
    require_server(world)?;
    let label = require_label(map)?;
    let window = setter_window(map)?;
    if !dev_builds() {
        return Err(dev_only());
    }
    let Some(mut stats) = world.get_resource_mut::<NetExternalStats>() else {
        return Err(label_unknown(&label));
    };
    if !stats.has_label(&label) {
        return Err(label_unknown(&label));
    }
    stats.request_byte_profile(&label, window);
    Ok(json!({
        "label": label,
        "window_ticks": window,
        "pending": true,
    }))
}

#[cfg(test)]
mod tests {
    use regia_app::prelude::*;
    use regia_core::math::Vec3;
    use regia_net::external_replication::{
        ExternalAck, ExternalClass, ExternalConfig, ExternalReplication, ExternalSource,
    };
    use regia_net::interest::RelevanceShape;
    use regia_net::snapshot_delta::{FieldDef, FieldKind, FieldValue, SnapshotDecoder, SnapshotSchema};
    use regia_net::{NetExternalStats, NetMode, NetTick, PeerId};
    use serde_json::{Value, json};

    // The dispatcher links its own build of this module, so its types are the ones to name.
    use crate::contract::{assert_listed, assert_result_named};
    use crate::protocol::RpcError;
    use regia_agent::internals::net_external_byte_profile::{
        byte_profile_dev_gate, clear_byte_profile_dev_gate,
    };

    struct Body {
        pos: Vec3,
    }

    impl ExternalSource<u32> for Body {
        fn record(&self, _key: u32, out: &mut Vec<FieldValue>) {
            out.push(FieldValue::Vec3(self.pos));
            out.push(FieldValue::U8(1));
        }
    }

    struct GateGuard;

    impl Drop for GateGuard {
        fn drop(&mut self) {
            clear_byte_profile_dev_gate();
        }
    }

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        crate::dispatch::call_in_process(world, method, params).expect("answers at once")
    }

    fn code(err: &RpcError) -> String {
        let Some(data) = err.data.as_ref() else {
            return String::new();
        };
        let Some(object) = data.as_object() else {
            return String::new();
        };
        match object.get("code") {
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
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

    fn seeded() -> (ExternalReplication<u32>, NetExternalStats) {
        let mut rep = ExternalReplication::<u32>::new(
            schema(),
            ExternalConfig {
                classes: vec![ExternalClass {
                    relevance: RelevanceShape::World,
                    ..ExternalClass::default()
                }],
                ..ExternalConfig::default()
            },
        )
        .expect("new");
        rep.set_byte_profile(Some(32)).expect("profile");
        let peer = PeerId(4);
        rep.add_client(peer).expect("client");
        let mut body = Body { pos: Vec3::ZERO };
        let mut dec = SnapshotDecoder::new(schema());
        let mut packets = Vec::new();
        for tick in 1..=24u32 {
            body.pos.x = tick as f32 * 40.0;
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
            }
        }
        let mut stats = NetExternalStats::default();
        assert!(rep.publish_stats("sim", NetTick(24), &mut stats));
        (rep, stats)
    }

    #[test]
    fn bandwidth_and_the_setter_round_trip() {
        let (mut rep, stats) = seeded();
        let mut world = World::new();
        world.insert_resource(stats);
        let answer = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "field", "label": "sim" }),
        )
        .expect("bandwidth");
        assert_result_named("net.external_bandwidth", &answer);
        let row = &answer["replications"][0];
        let est: u64 = row["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|item| item["est_bytes"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(
            est + row["header_bytes"].as_u64().unwrap_or(0),
            row["packet_bytes"].as_u64().unwrap_or(0)
        );
        assert_eq!(row["rows"][0]["key"], "pos");
        assert!(row["rows"][0]["share"].as_f64().unwrap_or(0.0) >= 0.90);
        assert_eq!(
            row["totals"]["bytes"].as_u64().unwrap_or(0),
            row["lifetime_packet_bytes"].as_u64().unwrap_or(0)
        );
        let kinds = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "kind", "label": "sim", "peer": 4 }),
        )
        .expect("kinds");
        assert_eq!(kinds["replications"][0]["rows"][0]["key"], "add");
        let classes = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "class", "label": "sim" }),
        )
        .expect("class");
        assert_eq!(classes["replications"][0]["rows"][0]["key"], "0");

        let err = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "field", "peer": 99 }),
        )
        .expect_err("peer");
        assert_eq!(code(&err), "peer_unknown");
        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
        assert_listed("net.external_bandwidth", "peer_unknown");
        let err = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "field", "window_ticks": 33 }),
        )
        .expect_err("window");
        assert_eq!(code(&err), "window_out_of_range");
        assert_listed("net.external_bandwidth", "window_out_of_range");

        let set = call(
            &mut world,
            "net.external_byte_profile",
            json!({ "label": "sim", "window_ticks": 64 }),
        )
        .expect("set");
        assert_result_named("net.external_byte_profile", &set);
        assert_eq!(set["pending"], true);
        assert_eq!(set["window_ticks"], 64);
        {
            let mut published = world.resource_mut::<NetExternalStats>();
            assert!(
                rep.apply_byte_profile_request("sim", &mut published)
                    .expect("apply")
            );
        }
        assert_eq!(rep.byte_profile_window(), Some(64));

        let off = call(
            &mut world,
            "net.external_byte_profile",
            json!({ "label": "sim", "window_ticks": null }),
        )
        .expect("off");
        assert!(off["window_ticks"].is_null());
        {
            let mut published = world.resource_mut::<NetExternalStats>();
            assert!(
                rep.apply_byte_profile_request("sim", &mut published)
                    .expect("apply off")
            );
        }
        assert_eq!(rep.byte_profile_window(), None);
        {
            let mut published = world.resource_mut::<NetExternalStats>();
            assert!(rep.publish_stats("sim", NetTick(25), &mut published));
        }
        let err = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "field", "label": "sim" }),
        )
        .expect_err("off");
        assert_eq!(code(&err), "profile_off");
        assert_listed("net.external_bandwidth", "profile_off");
    }

    #[test]
    fn every_error_code_round_trips() {
        let mut world = World::new();
        let err = call(&mut world, "net.external_bandwidth", json!({ "by": "field" })).expect_err("off");
        assert_eq!(code(&err), "profile_off");
        let err = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "field", "label": "sim" }),
        )
        .expect_err("label");
        assert_eq!(code(&err), "label_unknown");
        assert_eq!(err.code, crate::protocol::NOT_FOUND);
        assert_listed("net.external_bandwidth", "label_unknown");
        let err = call(&mut world, "net.external_bandwidth", json!({ "window_ticks": 0 })).expect_err("by");
        assert_eq!(code(&err), "external_bad_params");
        let err = call(&mut world, "net.external_bandwidth", json!({ "by": "nope" })).expect_err("by");
        assert_eq!(code(&err), "external_bad_params");
        let err = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "field", "window_ticks": 0 }),
        )
        .expect_err("range");
        assert_eq!(code(&err), "window_out_of_range");
        let err = call(
            &mut world,
            "net.external_bandwidth",
            json!({ "by": "field", "window_ticks": 3601 }),
        )
        .expect_err("range");
        assert_eq!(code(&err), "window_out_of_range");
        let err = call(
            &mut world,
            "net.external_byte_profile",
            json!({ "window_ticks": 0 }),
        )
        .expect_err("label");
        assert_eq!(code(&err), "external_bad_params");
        assert_listed("net.external_byte_profile", "external_bad_params");
        let err =
            call(&mut world, "net.external_byte_profile", json!({ "label": "sim" })).expect_err("missing");
        assert_eq!(code(&err), "label_unknown");
        assert_listed("net.external_byte_profile", "label_unknown");
        let err = call(
            &mut world,
            "net.external_byte_profile",
            json!({ "label": "sim", "window_ticks": 0 }),
        )
        .expect_err("zero");
        assert_eq!(code(&err), "window_out_of_range");
        let err = call(
            &mut world,
            "net.external_byte_profile",
            json!({ "label": "sim", "window_ticks": 3601 }),
        )
        .expect_err("high");
        assert_eq!(code(&err), "window_out_of_range");
        assert_listed("net.external_byte_profile", "window_out_of_range");
        assert_listed("net.external_bandwidth", "net_not_server");
        assert_listed("net.external_byte_profile", "net_not_server");
        assert_listed("net.external_byte_profile", "dev_only");
    }

    #[test]
    fn a_client_is_not_a_server() {
        let mut world = World::new();
        world.insert_resource(NetMode::Client);
        let err = call(&mut world, "net.external_bandwidth", json!({ "by": "field" })).expect_err("client");
        assert_eq!(code(&err), "net_not_server");
        let err =
            call(&mut world, "net.external_byte_profile", json!({ "label": "sim" })).expect_err("client");
        assert_eq!(code(&err), "net_not_server");
    }

    #[test]
    fn the_setter_is_development_only() {
        let _guard = GateGuard;
        byte_profile_dev_gate(false);
        let mut world = World::new();
        let err = call(&mut world, "net.external_byte_profile", json!({ "label": "sim" })).expect_err("dev");
        assert_eq!(code(&err), "dev_only");
        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
        let err = call(&mut world, "net.external_bandwidth", json!({ "by": "field" })).expect_err("read");
        assert_eq!(code(&err), "profile_off");
    }

    #[test]
    fn omitted_window_turns_the_profile_on_and_null_is_off() {
        let mut stats = NetExternalStats::default();
        stats.publish(
            "sim",
            NetTick(1),
            regia_net::external_replication::ExternalStats {
                entities: 0,
                band_radii_m: Vec::new(),
                clients: Vec::new(),
                join_wave: Default::default(),
            },
        );
        let mut world = World::new();
        world.insert_resource(stats);
        let on = call(&mut world, "net.external_byte_profile", json!({ "label": "sim" })).expect("default");
        assert_eq!(on["window_ticks"], 300);
        assert_eq!(
            world
                .resource_mut::<NetExternalStats>()
                .take_byte_profile_request("sim"),
            Some(Some(300))
        );
        let off = call(
            &mut world,
            "net.external_byte_profile",
            json!({ "label": "sim", "window_ticks": null }),
        )
        .expect("null");
        assert!(off["window_ticks"].is_null());
        assert_eq!(
            world
                .resource_mut::<NetExternalStats>()
                .take_byte_profile_request("sim"),
            Some(None)
        );
    }
}
