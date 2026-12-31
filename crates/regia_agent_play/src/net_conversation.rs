// SPDX-License-Identifier: MPL-2.0
//! `net.conversation_state`: conversations over the network on this process (ADR-3243, spec 56 § 14,
//! `book/agents/net-conversations.md`).

use regia_app::prelude::*;
use regia_framework::conversation::net::{MAX_HISTORY, NetConversationClient, NetConversations};
use regia_net::model::NetMode;
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn not_installed() -> RpcError {
    let mut err = RpcError::not_found(
        "no net conversations in this app",
        "add regia_framework::conversation::net::NetConversationPlugin on every process, after NetPlugin and ConversationPlugin",
    );
    if let Some(data) = err.data.as_mut() {
        data["reason"] = json!("net_conversation_not_installed");
    }
    err
}

/// `net.conversation_state { history? }`: the server's runs (state, audience, line, choice with
/// votes) and counters, and the presenting side's runs, the last `history` shown lines (default 16,
/// at most 256), voice seek outcomes and counters.
#[doc(hidden)]
pub fn conversation_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let history = match params.get("history") {
        None => 16,
        Some(v) => v.as_u64().filter(|&n| n <= MAX_HISTORY as u64).ok_or_else(|| {
            RpcError::invalid_params(format!("`history` must be an integer 0..={MAX_HISTORY}"))
        })? as usize,
    };
    let server = world.get_resource::<NetConversations>();
    let client = world.get_resource::<NetConversationClient>();
    if server.is_none() && client.is_none() {
        return Err(not_installed());
    }
    let mode = world.get_resource::<NetMode>().copied().unwrap_or_default();
    let server = server.filter(|_| mode.is_server()).map(|s| {
        json!({
            "config": s.config,
            "runs": s.runs(),
            "stats": s.stats(),
        })
    });
    let client = client.map(|c| {
        let shown: Vec<_> = c.history().collect();
        let skip = shown.len().saturating_sub(history);
        let last_refusal = c
            .last_refusal()
            .map(|r| json!({ "run": r.run, "choice": r.choice, "reason": r.reason.code() }));
        json!({
            "est_tick": c.est_tick(),
            "runs": c.runs(),
            "history": &shown[skip..],
            "last_refusal": last_refusal,
            "last_voice_seek": c.last_voice_seek(),
            "voice_seeks": {
                "unsupported": c.voice_seek_unsupported(),
                "past_end": c.voice_seek_past_end(),
                "failed": c.voice_seek_failed(),
            },
            "stats": c.stats(),
        })
    });
    Ok(json!({
        "mode": format!("{mode:?}").to_ascii_lowercase(),
        "server": server,
        "client": client,
    }))
}

#[cfg(test)]
mod tests {
    use regia_framework::conversation::net::{NetConversationStart, install_net_conversations};
    use regia_framework::conversation::{
        ConversationAsset, ConversationLibrary, ConversationLine, DurationSource, Speaker, Step, VoiceSpec,
    };

    use super::*;

    fn reason(err: &RpcError) -> Option<String> {
        err.data.as_ref()?.get("reason")?.as_str().map(str::to_string)
    }

    #[test]
    fn state_reports_runs_and_refuses_without_the_plugin() {
        let mut world = World::new();
        let err = conversation_state(&mut world, &json!({})).expect_err("not installed");
        assert_eq!(reason(&err).as_deref(), Some("net_conversation_not_installed"));

        install_net_conversations(&mut world);
        world.insert_resource(NetMode::DedicatedServer);
        let mut lib = ConversationLibrary::default();
        lib.speakers.speakers.insert("guard".into(), Speaker::default());
        lib.conversations.insert(
            "gate".into(),
            ConversationAsset {
                format_version: 1,
                id: "gate".into(),
                notes: String::new(),
                lines: vec![ConversationLine {
                    id: "l1".into(),
                    speaker: "guard".into(),
                    text: "k-l1".into(),
                    note: String::new(),
                    emotion: None,
                    tags: Vec::new(),
                    voice: VoiceSpec::None,
                    duration: DurationSource::Fixed(1000),
                    cues: Vec::new(),
                    priority: None,
                    keep_breaks: false,
                }],
                steps: vec![Step::Line("l1".into()), Step::End],
            },
        );
        let run = world
            .resource_mut::<NetConversations>()
            .start(&lib, NetConversationStart::new("gate"))
            .expect("starts");
        let v = conversation_state(&mut world, &json!({ "history": 4 })).expect("state");
        assert_eq!(v["mode"], "dedicatedserver");
        assert_eq!(v["server"]["runs"][0]["run"], run.0);
        assert_eq!(v["server"]["runs"][0]["state"], "running");
        assert_eq!(v["server"]["runs"][0]["policy"], "initiator");
        assert_eq!(v["server"]["stats"]["runs_started"], 1);
        assert_eq!(v["server"]["config"]["lead_ticks"], 6);
        assert!(v["client"]["history"].as_array().is_some_and(Vec::is_empty));
        let err = conversation_state(&mut world, &json!({ "history": 999 })).expect_err("range");
        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
        // A client shows no server part.
        world.insert_resource(NetMode::Client);
        let v = conversation_state(&mut world, &json!({})).expect("state");
        assert!(v["server"].is_null());
        assert!(v["client"]["stats"]["lines_presented"].is_u64());
        assert_eq!(v["client"].get("last_voice_seek"), Some(&Value::Null));
        assert_eq!(
            v["client"]["voice_seeks"],
            json!({ "unsupported": 0, "past_end": 0, "failed": 0 })
        );
    }
}
