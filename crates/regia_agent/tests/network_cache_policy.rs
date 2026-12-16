// SPDX-License-Identifier: MPL-2.0
//! ADR-11296: policy surfaces through the real agent dispatcher, without a GPU or window.
use regia_agent::{LocalReply, call_local};
use regia_ecs::prelude::World;
use regia_net::{
    NetAgentState,
    host_check::{CpuSample, HostCheckReport, HostingAdvice},
    nat::{CandidateSource, CandidateView, NatReport, stun::StunCandidates},
    relay::RelayReport,
};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Value {
    match call_local(world, method, params, Some("network-cache-policy")) {
        LocalReply::Done(reply) => reply.expect("agent fixture"),
        LocalReply::Pending(_) => panic!("unexpected deferred {method}"),
    }
}

#[test]
fn reports_and_private_logs_are_available_through_existing_methods() {
    let mut world = World::new();
    let server = "203.0.113.1:3478".parse().expect("test operation");
    let base = "0.0.0.0:7777".parse().expect("test operation");
    let mut source = StunCandidates::new(server, base, [7; 12], 0, 1000);
    let mut response = source.request(0).expect("test operation").to_vec();
    response[..4].copy_from_slice(&[1, 1, 0, 12]);
    response.extend_from_slice(&[0, 0x20, 0, 8, 0, 1, 0x3f, 0x73, 0xea, 0x12, 0xd5, 0x4b]);
    assert!(source.on_response(server, &response, 1));
    let candidates = source
        .candidates(base, 2)
        .iter()
        .map(CandidateView::from)
        .collect();
    let advice = HostingAdvice::assess(
        "slow",
        &[
            CpuSample {
                name: "slow".into(),
                tick_us: 9000,
            },
            CpuSample {
                name: "fast".into(),
                tick_us: 1000,
            },
        ],
        8000,
        Some("192.168.1.8:7777".parse().expect("test operation")),
    );
    let mut state = NetAgentState::default();
    state.publish_relay(
        "test",
        RelayReport {
            nat: Some(NatReport {
                candidates,
                ..Default::default()
            }),
            host_check: Some(HostCheckReport {
                advice: Some(advice),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    world.insert_resource(state);
    let relay = call(&mut world, "net.relay_status", json!({}));
    assert_eq!(relay["relays"][0]["nat"]["candidates"][0]["kind"], "srflx");
    assert_eq!(
        relay["relays"][0]["nat"]["candidates"][0]["addr"],
        "203.0.113.9:7777"
    );
    let check = call(&mut world, "net.host_check", json!({}));
    assert_eq!(check["hosts"][0]["advice"]["suggested_host"], "fast");
    assert_eq!(check["hosts"][0]["advice"]["forward_to"], "192.168.1.8:7777");
    assert!(call(&mut world, "platform.paths", json!({}))["xwayland_preferred"].is_boolean());
    assert!(call(&mut world, "platform.cache_cap", json!({}))["cap_bytes"].is_u64());
    let guide = call(&mut world, "agent.guide", json!({"topic":"net-cache-policy"}));
    assert!(
        guide["text"]
            .as_str()
            .expect("test operation")
            .contains("REGIA_WINDOW_BACKEND")
    );
    regia_core::log::ring::push(
        "WARN",
        "network_cache_policy",
        "LAN peer=192.168.1.8 [fd01::1]".into(),
    );
    let logs = call(&mut world, "logs.read", json!({"target":"network_cache_policy"}));
    let text = logs.to_string();
    assert!(!text.contains("192.168.1.8"));
    assert!(!text.contains("fd01::1"));
    assert!(text.contains("[network]"));
    let expected = call(
        &mut world,
        "play.expect",
        json!({"assertions":[{"name":"network redacted", "condition":{"logs_contain":"LAN peer=[network]"}}]}),
    );
    assert_eq!(expected["pass"], true);
}
