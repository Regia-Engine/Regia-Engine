// SPDX-License-Identifier: MPL-2.0
//! `lobby.hub_load` end to end through the agent protocol (book/agents/net-lobby-hub-load.md,
//! ADR-11065): a hub core with presence on request, a flush interval and a request policy; its
//! report is published the way `HubHost::publish` does, and the agent reads the presence watchers,
//! the flush counters and the policy's refusals by code.

use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_agent::{AgentConfig, AgentInbox, AgentPermissions, AgentPlugin, AgentSettings};
use regia_app::prelude::*;
use regia_net::NetAgentState;
use regia_net::lobby::hub::{GameProtocolPolicy, HubServer, HubSettings, PresencePolicy};
use regia_net::lobby::{LobbySpec, LobbyVisibility};
use regia_test_utils::unique_temp_dir;
use serde_json::{Value, json};

struct Harness {
    app: App,
    inbox: Sender<Inbound>,
    replies: Receiver<Response>,
    reply: Sender<Response>,
    project: std::path::PathBuf,
}

impl Harness {
    fn new() -> Self {
        let project = unique_temp_dir("agent-lobby-hub-load");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(AgentSettings {
                project_dir: Some(project.clone()),
            })
            .add_plugins(AgentPlugin)
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
        app.finish_plugins();
        let (inbox, inbox_rx) = unbounded();
        app.insert_resource(AgentInbox(inbox_rx));
        app.insert_resource(AgentPermissions {
            config: AgentConfig {
                rate_limit_per_second: u32::MAX,
                ..AgentConfig::default()
            },
            source: None,
        });
        app.update();
        let (reply, replies) = unbounded();
        Self {
            app,
            inbox,
            replies,
            reply,
            project,
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: method.into(),
            params,
        };
        self.inbox
            .send(Inbound {
                request,
                reply: self.reply.clone(),
            })
            .expect("inbox open");
        for _ in 0..2 {
            self.app.update();
        }
        let response = self.replies.try_recv().expect("one reply per request");
        match (response.result, response.error) {
            (Some(result), None) => Ok(result),
            (None, Some(error)) => Err(serde_json::to_value(error).expect("error serializes")),
            other => panic!("malformed response {other:?}"),
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.project);
    }
}

/// Acceptance: `lobby.hub_load` reports the presence policy and its watchers, the flush
/// interval and counters, and the request policy with its refusals by code.
#[test]
fn lobby_hub_load_reports_watchers_flushes_and_policy_refusals() {
    let mut hub = HubServer::with_secret(
        HubSettings {
            presence: PresencePolicy::OnRequest,
            flush_ms: 100,
            ..HubSettings::default()
        },
        [4; 32],
    );
    hub.set_request_policy(GameProtocolPolicy {
        game_key: "regia.game".into(),
        game: "partner-game".into(),
        protocol_key: "regia.protocol".into(),
        allowed: vec!["17".into()],
        other_games: false,
        text: None,
    });
    let owner = hub.connect("owner", 0).expect("owner");
    let watcher = hub.connect("watcher", 0).expect("watcher");
    hub.set_member_address(owner, "198.51.100.77".parse().expect("address"));
    hub.set_member_address(watcher, "198.51.100.78".parse().expect("address"));
    for i in 0..5 {
        hub.connect(&format!("browser{i}"), 0).expect("browser");
    }
    hub.set_watch_presence(watcher, true, 0).expect("watch");
    let spec = |protocol: &str| LobbySpec {
        visibility: LobbyVisibility::Public,
        max_members: 8,
        joinable: true,
        data: [("regia.game", "partner-game"), ("regia.protocol", protocol)]
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    };
    assert!(hub.create(owner, &spec("16"), 0).is_err());
    let lobby = hub.create(owner, &spec("17"), 0).expect("release listing");
    assert!(hub.flush_at(0));
    assert!(!hub.flush_at(50), "inside the interval");
    drop(hub.list_once_pages());

    let mut h = Harness::new();
    let empty = h
        .call("lobby.hub_load", json!({}))
        .expect("answers without a report");
    assert_eq!(empty["hubs"], json!([]));
    h.app
        .world_mut()
        .get_resource_or_insert_with(NetAgentState::default)
        .publish_hub("hub", hub.report());
    let v = h.call("lobby.hub_load", json!({"hub": "hub"})).expect("answers");
    let r = &v["hubs"][0];
    assert_eq!(r["label"], "hub");
    assert_eq!(r["sessions"], 7);
    assert_eq!(r["presence"]["policy"], "on_request");
    assert_eq!(r["presence"]["watchers"], 1);
    assert_eq!(r["flush"]["interval_ms"], 100);
    assert_eq!(r["flush"]["flushes"], 1);
    assert_eq!(r["flush"]["session_updates"], 7, "one snapshot per session");
    assert_eq!(r["flush"]["snapshots"], 7);
    assert_eq!(r["list_once"], 1);
    assert_eq!(r["admission"]["lobbies_per_address"], 2);
    assert_eq!(r["admission"]["asks_per_address"], 4);
    assert_eq!(r["admission"]["ask_timeout_ms"], 30_000);
    assert_eq!(r["admission"]["pending_asks"], 0);
    assert_eq!(r["admission"]["expired_asks"], 0);
    assert_eq!(r["request_policy"]["name"], "game_protocol");
    assert_eq!(r["request_policy"]["refused"]["protocol_mismatch"], 1, "{r}");
    // The same protocol surface observes a live and then an expired exchange, without addresses.
    let second = hub.member_by_handle("browser0").expect("browser");
    let third = hub.member_by_handle("browser1").expect("browser");
    for m in [second, third] {
        hub.set_member_address(m, "198.51.100.77".parse().expect("same source"));
    }
    hub.create(second, &spec("17"), 100).expect("second room");
    assert_eq!(
        hub.create(third, &spec("17"), 100),
        Err(regia_net::lobby::hub::HubError::AddressLobbyCap)
    );
    hub.join(watcher, lobby, None, 100).expect("join");
    hub.offer_reach(
        owner,
        lobby,
        {
            // `ReachOffer` is `non_exhaustive` (ADR-10378): another crate assigns its fields.
            let mut offer = regia_net::lobby::hub::ReachOffer::default();
            offer.candidates = vec![regia_net::nat::Candidate::new(
                regia_net::nat::CandidateKind::Mapped,
                "203.0.113.77:7777".parse().expect("mapped"),
            )];
            offer
        },
        100,
    )
    .expect("offer");
    hub.ask_reach(watcher, lobby, Default::default(), 100)
        .expect("ask");
    hub.approve(owner, lobby, watcher, true, 100).expect("plan");
    h.app
        .world_mut()
        .resource_mut::<NetAgentState>()
        .publish_hub("hub", hub.report());
    let live = h
        .call("lobby.hub_load", json!({"hub":"hub"}))
        .expect("live counters");
    assert_eq!(live["hubs"][0]["admission"]["pending_asks"], 1);
    hub.expire_reach(30_100);
    h.app
        .world_mut()
        .resource_mut::<NetAgentState>()
        .publish_hub("hub", hub.report());
    let expired = h
        .call("lobby.hub_load", json!({"hub":"hub"}))
        .expect("expiry counters");
    assert_eq!(expired["hubs"][0]["admission"]["pending_asks"], 0);
    assert_eq!(expired["hubs"][0]["admission"]["expired_asks"], 1);
    assert_eq!(
        expired["hubs"][0]["admission"]["refused"]["hub_address_lobby_cap"],
        1
    );
    assert!(!expired.to_string().contains("198.51.100"));
    assert!(!expired.to_string().contains("203.0.113"));
    let bad = h
        .call("lobby.hub_load", json!({"hub": 3}))
        .expect_err("bad params");
    assert_eq!(bad["data"]["code"], "hub_bad_params", "{bad}");
    let unknown = h
        .call("lobby.hub_load", json!({"hub": "other"}))
        .expect_err("unknown");
    assert_eq!(unknown["data"]["code"], "hub_unknown", "{unknown}");
}
