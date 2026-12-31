// SPDX-License-Identifier: MPL-2.0
//! The voice-chat section against a session with synthetic speakers (no device, no clock).

use std::sync::Mutex;

use regia_audio::voice_chat::{TestSource, VoiceChatSettings, VoiceChatUserSettings, VoiceQuality};
use serde_json::json;

use super::*;
use crate::canvas_keys::test_input::frame;

/// A world whose session hears the speakers `senders`, after `ticks` voice frames.
fn voice_world(senders: &[u16], ticks: usize) -> World {
    let settings = VoiceChatSettings {
        deterministic: true,
        quality: VoiceQuality::Narrow,
        ..VoiceChatSettings::default()
    };
    let mut session = VoiceChatSession::new(settings, VoiceChatUserSettings::default()).expect("session");
    // Packets of a channel the listener has not joined are dropped.
    session
        .set_channel(2, Some(true), Some(true), None)
        .expect("join");
    for sender in senders {
        session.set_fake_speaker(*sender, Some(TestSource::sine(440.0, -12.0)));
    }
    let mut world = World::new();
    world.insert_resource(VoiceChatResource(Mutex::new(session)));
    tick(&world, ticks);
    world
}

fn tick(world: &World, frames: usize) {
    let mut session = world.resource::<VoiceChatResource>().0.lock().expect("lock");
    for _ in 0..frames {
        session.tick(false);
        session.take_outgoing();
    }
}

fn muted(world: &World, sender: u16) -> bool {
    let session = world.resource::<VoiceChatResource>().0.lock().expect("lock");
    session.speaker(sender).is_some_and(|s| s.muted)
}

/// The section lists the play world's speakers with their levels, a click on one speaker's Mute
/// switch mutes that speaker in the session on the next pump, and the agent sees the same rows.
#[test]
fn voice_panel_lists_speakers_and_mutes() {
    use egui::accesskit::{Action, ActionRequest, Role, TreeId};
    let mut edit = World::new();
    edit.insert_resource(crate::theme::ThemeTokens::regia_default());
    let mut play = voice_world(&[3, 7], 25);
    pump(&mut edit, Some(&mut play));

    let panel = edit.resource::<VoiceChatPanel>();
    assert_eq!(panel.source(), Source::Play);
    let readout = panel.readout().expect("the play world has a session");
    let senders: Vec<u16> = readout.speakers.iter().map(|s| s.sender).collect();
    assert_eq!(senders, [3, 7]);
    for speaker in &readout.speakers {
        assert_eq!(speaker.state, "speaking");
        assert!(!speaker.muted);
        assert!((-20.0..=0.0).contains(&speaker.level_db), "{speaker:?}");
        assert!(speaker.received > 0);
    }

    let ctx = egui::Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let size = [900.0, 600.0];
    let draw = |events: Vec<egui::Event>, edit: &mut World| {
        frame(&ctx, size, events, |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| voice_section(ui, edit));
        })
    };
    let node = |update: &egui::accesskit::TreeUpdate, role: Option<Role>, name: &str| {
        update
            .nodes
            .iter()
            .find(|(_, n)| role.is_none_or(|r| n.role() == r) && n.label() == Some(name))
            .map(|(id, _)| *id)
            .unwrap_or_else(|| panic!("{name}: {:?}", crate::a11y_audit::widget_names(update)))
    };
    let click = |target| {
        vec![egui::Event::AccessKitActionRequest(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: target,
            data: None,
        })]
    };
    draw(vec![], &mut edit);
    let update = draw(vec![], &mut edit);
    draw(click(node(&update, None, "Voice chat")), &mut edit);
    draw(vec![], &mut edit);
    let update = draw(vec![], &mut edit);
    assert!(crate::a11y_audit::unnamed_widgets(&update).is_empty());
    let target = node(&update, Some(Role::CheckBox), "Mute speaker 7");
    node(&update, Some(Role::CheckBox), "Mute speaker 3");
    draw(click(target), &mut edit);
    draw(vec![], &mut edit);
    assert!(!muted(&play, 7), "drawing never writes the session");

    pump(&mut edit, Some(&mut play));
    assert!(muted(&play, 7));
    assert!(!muted(&play, 3));
    let state = state_json(edit.resource::<VoiceChatPanel>());
    assert_eq!(state["source"], "play");
    assert_eq!(state["session"]["speakers"][1]["muted"], true);
    assert_eq!(state["session"]["speakers"][1]["blocked"], false);
    assert_eq!(state["pending_mutes"], json!([]));
}

#[test]
fn agent_get_and_mute_follow_the_session() {
    let mut world = voice_world(&[3], 25);
    crate::agent_ext::install(&mut world);
    let extension = world.resource::<regia_agent::extension::AgentExtension>();
    let (_, get) = extension
        .method("editor.voice_panel_get")
        .expect("registered get");
    let (_, mute) = extension
        .method("editor.voice_panel_mute")
        .expect("registered mute");

    let state = get(&mut world, &json!({})).expect("get");
    assert_eq!(state["source"], "edit");
    assert_eq!(state["session"]["noise_suppression"]["active"], "off");
    assert_eq!(state["session"]["speakers"][0]["sender"], 3);
    assert_eq!(state["session"]["hrtf"], false);

    let state = mute(&mut world, &json!({ "sender": 3, "muted": true })).expect("mute");
    assert_eq!(state["session"]["speakers"][0]["muted"], true);
    assert!(muted(&world, 3));
    let state = mute(&mut world, &json!({ "sender": 3, "muted": false })).expect("unmute");
    assert_eq!(state["session"]["speakers"][0]["muted"], false);
    assert!(!muted(&world, 3));

    let reason = |params: Value, world: &mut World| {
        let error = mute(world, &params).expect_err("refused");
        error.data.and_then(|d| d["reason"].as_str().map(str::to_owned))
    };
    for (params, code) in [
        (json!({ "sender": 70_000, "muted": true }), ERROR_CODES[0]),
        (json!({ "sender": 3 }), ERROR_CODES[0]),
        (json!({ "sender": 9, "muted": true }), ERROR_CODES[2]),
    ] {
        assert_eq!(reason(params, &mut world).as_deref(), Some(code));
    }
    world.remove_resource::<VoiceChatResource>();
    assert_eq!(
        reason(json!({ "sender": 3, "muted": true }), &mut world).as_deref(),
        Some(ERROR_CODES[1])
    );
    assert_eq!(get(&mut world, &json!({})).expect("get")["session"], Value::Null);
}

/// A mute queued for one world's session never reaches another world's.
#[test]
fn a_queued_mute_does_not_cross_worlds() {
    let mut edit = voice_world(&[3], 25);
    let mut play = voice_world(&[3], 25);
    pump(&mut edit, None);
    edit.resource_mut::<VoiceChatPanel>()
        .request_mute(3, true)
        .expect("listed");
    pump(&mut edit, Some(&mut play));
    assert!(!muted(&play, 3));
    assert!(!muted(&edit, 3));
}

#[test]
fn a_project_without_voice_chat_gets_no_panel_state() {
    let mut world = World::new();
    pump(&mut world, None);
    assert!(!world.contains_resource::<VoiceChatPanel>());
}

#[test]
fn loss_counts_every_frame_without_its_own_packet() {
    let stats = JitterStats {
        played: 90,
        recovered: 4,
        spare_filled: 1,
        concealed: 3,
        silenced: 2,
        ..JitterStats::default()
    };
    assert!((loss_pct(&stats) - 10.0).abs() < 1e-4);
    assert!(loss_pct(&JitterStats::default()).abs() < f32::EPSILON);
}
