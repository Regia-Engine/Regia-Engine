// SPDX-License-Identifier: MPL-2.0
#![cfg(test)]

use regia_agent::extension::AgentExtension;

#[test]
fn collab_agent_surface_is_registered() {
    let mut world = World::new();
    crate::agent_ext::install(&mut world);
    let extension = world.resource::<AgentExtension>();
    for method in [
        "editor.collab_host",
        "editor.collab_join",
        "editor.collab_leave",
        "editor.collab_participants",
        "editor.collab_jump",
        "editor.collab_follow",
    ] {
        assert!(extension.method(method).is_some(), "missing {method}");
    }
}

// The base lacks this module/surface: the initial registration check is the first
// acceptance failure. The tests below exercise the implemented presence contract.

use super::*;
use crate::selection::SelectMode;

fn pair() -> (World, World, transport::Loopback) {
    let hub = transport::Loopback::default();
    let mut host = World::new();
    let mut guest = World::new();
    host.insert_resource(Session::host(hub.bind(1), "Host".into()));
    guest.insert_resource(Session::join(hub.bind(2), hub.address(1), "Guest".into()));
    (host, guest, hub)
}

fn step(world: &mut World, n: u64) {
    tick_at(world, Duration::from_millis(n * 100));
}

/// Steps `world` once the datagram its peer sent in the step before has reached its real socket
/// (a blocking peek under a 5 s guard; immediate on Linux). The real-loopback test needs it on
/// macOS, where loopback delivery is asynchronous (ADR-10111).
fn step_when_delivered(world: &mut World, n: u64) {
    if let Some(transport) = world.get_resource::<Session>().and_then(|s| s.transport.as_ref()) {
        transport
            .wait_readable(Duration::from_secs(5))
            .expect("wait for the peer's datagram");
    }
    step(world, n);
}

fn accept(host: &mut World, id: u64) {
    agent::host(host, &serde_json::json!({"action":"accept", "participant":id})).expect("accept");
}

fn admit(host: &mut World, guest: &mut World) {
    step(guest, 0);
    step(host, 0);
    assert!(host.resource::<Session>().participants().len() == 1);
    accept(host, 2);
    step(host, 1);
    step(guest, 1);
    step(host, 2);
    step(guest, 2);
}

#[test]
fn collab_two_worlds_converge_in_three_ticks_and_jump_preserves_selection() {
    let (mut host, mut guest, _) = pair();
    // Different entity handles, same saved scene identity.
    let guid = EntityGuid(Guid::from_u128(42));
    let h = host.spawn(guid).id();
    guest.spawn_empty();
    let g = guest.spawn(guid).id();
    assert_ne!(h, g);
    let mut hs = Selection::default();
    hs.select(h, SelectMode::Replace);
    host.insert_resource(hs);
    let mut gs = Selection::default();
    gs.select(g, SelectMode::Replace);
    guest.insert_resource(gs);
    let camera = EditorCamera {
        yaw: 1.2,
        pitch: 0.3,
        distance: 12.0,
        ..Default::default()
    };
    host.insert_resource(camera.clone());
    let guest_camera = EditorCamera {
        yaw: -0.8,
        speed: 10.0,
        ..Default::default()
    };
    guest.insert_resource(guest_camera.clone());
    admit(&mut host, &mut guest);
    assert_eq!(host.resource::<Session>().participants().len(), 2);
    let remote = guest.resource::<Session>().remote_participants();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0].presence.selection, [guid.0]);
    assert_eq!(remote[0].presence.camera.yaw, camera.yaw);
    assert_eq!(selected_by(&guest, g).len(), 1);
    assert_eq!(selected_by(&host, h).len(), 1);
    agent::jump(&mut guest, &serde_json::json!({"participant":1})).expect("jump");
    assert_eq!(
        host.resource::<Session>().remote_participants()[0]
            .presence
            .camera
            .yaw,
        guest_camera.yaw
    );
    assert_eq!(
        guest.resource::<EditorCamera>(),
        &EditorCamera {
            speed: guest_camera.speed,
            ..camera
        }
    );
    assert!(guest.resource::<Selection>().contains(g));
    agent::leave(&mut guest, &serde_json::json!({})).expect("leave");
    assert!(selected_by(&guest, g).is_empty());
    step(&mut host, 3);
    assert!(selected_by(&host, h).is_empty());
    assert_eq!(host.resource::<Session>().participants().len(), 1);
}

#[test]
fn collab_follow_copies_ten_host_updates_then_stops_on_escape() {
    let (mut host, mut guest, _) = pair();
    host.insert_resource(EditorCamera::default());
    guest.insert_resource(EditorCamera::default());
    admit(&mut host, &mut guest);
    crate::agent_presence::collab_follow(&mut guest, &serde_json::json!({"participant": 1})).expect("follow");
    for step_index in 0..10u64 {
        let yaw = 0.1 * (step_index as f32 + 1.0);
        host.resource_mut::<EditorCamera>().yaw = yaw;
        step(&mut host, 10 + step_index);
        step(&mut guest, 10 + step_index);
        crate::agent_presence::tick(&mut guest);
        assert_eq!(guest.resource::<EditorCamera>().yaw, yaw);
    }
    let ctx = egui::Context::default();
    let input = egui::RawInput {
        events: vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..Default::default()
    };
    // run_ui allocates a font atlas. Clear it before drop; epaint panics if a delta is left.
    ctx.run_ui(input, |ui| {
        assert!(crate::agent_presence::take_escape(ui, &mut guest));
    })
    .textures_delta
    .clear();
    host.resource_mut::<EditorCamera>().yaw = 2.5;
    step(&mut host, 30);
    step(&mut guest, 30);
    crate::agent_presence::tick(&mut guest);
    assert_ne!(guest.resource::<EditorCamera>().yaw, 2.5);
}

#[test]
fn collab_third_join_has_no_presence_until_explicit_acceptance() {
    let (mut host, mut guest, hub) = pair();
    admit(&mut host, &mut guest);
    let mut third = World::new();
    third.insert_resource(Session::join(hub.bind(3), hub.address(1), "Third".into()));
    step(&mut third, 3);
    step(&mut host, 3);
    step(&mut third, 4);
    step(&mut guest, 4);
    assert!(third.resource::<Session>().participants().is_empty());
    assert_eq!(guest.resource::<Session>().participants().len(), 2);
    assert_eq!(host.resource::<Session>().pending().len(), 1);
    assert!(agent::jump(&mut host, &serde_json::json!({"participant":3})).is_err());
    accept(&mut host, 3);
    step(&mut host, 4);
    step(&mut third, 5);
    assert_eq!(third.resource::<Session>().participants().len(), 3);
}

#[test]
fn collab_rate_is_bounded_and_silence_clears_indicators() {
    let (mut host, mut guest, _) = pair();
    admit(&mut host, &mut guest);
    let sent = host.resource::<Session>().sent;
    for ms in 201..300 {
        tick_at(&mut host, Duration::from_millis(ms));
    }
    assert_eq!(host.resource::<Session>().sent, sent);
    step(&mut guest, 60);
    assert!(guest.resource::<Session>().participants().is_empty());
    assert_eq!(
        guest.resource::<Session>().error.as_deref(),
        Some("collab_timeout")
    );
    // The host reads the guest's last queued state while it is fresh, then hears five
    // seconds of silence. (Jumping straight from 0.2 s to 6 s would be a host hitch: the
    // queued state is read first and counts as fresh, see the hitch test below.)
    step(&mut host, 3);
    step(&mut host, 60);
    assert_eq!(host.resource::<Session>().participants().len(), 1);
}

/// A host hitch must read queued datagrams before judging silence.
#[test]
fn collab_host_hitch_reads_queued_presence_before_expiring_peers() {
    let (mut host, mut guest, _) = pair();
    admit(&mut host, &mut guest);
    // The host stalls after 0.2 s; the guest keeps publishing.
    for n in 3..=49 {
        step(&mut guest, n);
    }
    step(&mut host, 52);
    assert_eq!(
        host.resource::<Session>().participants().len(),
        2,
        "a live guest was expired before its queued presence was read"
    );
    step(&mut guest, 53);
    assert_eq!(guest.resource::<Session>().participants().len(), 2);
    assert_eq!(guest.resource::<Session>().error, None);
}

/// Client side: a joined editor's hitch must not close a live session.
#[test]
fn collab_client_hitch_reads_queued_snapshot_before_timing_out() {
    let (mut host, mut guest, _) = pair();
    admit(&mut host, &mut guest);
    // The guest stalls after 0.2 s; the host keeps publishing snapshots.
    for n in 3..=49 {
        step(&mut host, n);
    }
    step(&mut guest, 52);
    assert_eq!(
        guest.resource::<Session>().error.as_deref(),
        None,
        "the client timed out with a fresh snapshot queued"
    );
    assert_eq!(guest.resource::<Session>().participants().len(), 2);
    step(&mut host, 52);
    assert_eq!(host.resource::<Session>().participants().len(), 2);
}

/// A replayed (not newer) state never refreshes an accepted peer, so silence still expires it.
#[test]
fn collab_stale_sequence_does_not_keep_a_silent_peer_alive() {
    let (mut host, mut guest, _) = pair();
    admit(&mut host, &mut guest);
    step(&mut host, 3);
    let (from, nonce, epoch) = {
        let session = guest.resource::<Session>();
        let Role::Client(client) = &session.role else {
            panic!("client")
        };
        (
            session
                .transport
                .as_ref()
                .expect("transport")
                .address()
                .expect("address"),
            client.nonce,
            client.epoch.expect("epoch"),
        )
    };
    {
        let mut session = host.resource_mut::<Session>();
        let Role::Host(h) = &session.role else {
            panic!("host")
        };
        let seq = h.peers[&from].sequence;
        session.handle(
            from,
            Message::State {
                nonce,
                epoch,
                seq,
                presence: Presence::default(),
            },
            Duration::from_millis(5_000),
        );
    }
    step(&mut host, 54);
    assert_eq!(host.resource::<Session>().participants().len(), 1);
}

/// A rejected joiner may retry from the same socket with a new request.
#[test]
fn collab_rejected_retry_from_same_socket_becomes_pending_again() {
    let (mut host, mut guest, hub) = pair();
    step(&mut guest, 0);
    step(&mut host, 0);
    agent::host(&mut host, &serde_json::json!({"action":"reject","participant":2})).expect("reject");
    step(&mut host, 1);
    step(&mut guest, 1);
    assert!(matches!(guest.resource::<Session>().role, Role::Off));
    // Same local address (a fixed port), new join nonce.
    guest.insert_resource(Session::join(hub.bind(2), hub.address(1), "Guest".into()));
    step(&mut guest, 2);
    step(&mut host, 2);
    step(&mut guest, 3);
    let pending = host.resource::<Session>().pending();
    assert_eq!(pending.len(), 1, "the retry never became pending");
    assert_eq!(pending[0]["id"], 3);
    assert!(matches!(guest.resource::<Session>().role, Role::Client(_)));
    assert_eq!(guest.resource::<Session>().error, None);
    // The new request still needs explicit acceptance; then it joins.
    assert!(guest.resource::<Session>().participants().is_empty());
    accept(&mut host, 3);
    step(&mut host, 3);
    step(&mut guest, 4);
    assert_eq!(guest.resource::<Session>().participants().len(), 2);
}

/// A pending joiner that restarts (its leave was lost) replaces its request.
#[test]
fn collab_pending_restart_from_same_socket_replaces_the_request() {
    let (mut host, mut guest, hub) = pair();
    step(&mut guest, 0);
    step(&mut host, 0);
    assert_eq!(host.resource::<Session>().pending()[0]["id"], 2);
    guest.insert_resource(Session::join(hub.bind(2), hub.address(1), "Guest 2".into()));
    step(&mut guest, 1);
    step(&mut host, 1);
    let pending = host.resource::<Session>().pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0]["id"], 3, "the restarted request was ignored");
    assert_eq!(pending[0]["name"], "Guest 2");
    assert!(agent::host(&mut host, &serde_json::json!({"action":"accept","participant":2})).is_err());
}

/// An accepted participant is never replaced by a different nonce from its address.
#[test]
fn collab_new_nonce_never_replaces_an_accepted_participant() {
    let (mut host, mut guest, hub) = pair();
    admit(&mut host, &mut guest);
    let mut intruder = World::new();
    intruder.insert_resource(Session::join(hub.bind(2), hub.address(1), "Other".into()));
    step(&mut intruder, 3);
    step(&mut host, 3);
    let session = host.resource::<Session>();
    assert!(session.pending().is_empty());
    let participants = session.participants();
    assert_eq!(participants.len(), 2);
    assert_eq!(participants[1].id, 2);
    assert_eq!(participants[1].name, "Guest");
}

#[test]
fn collab_host_leave_clears_remote_camera_and_selection() {
    let (mut host, mut guest, _) = pair();
    admit(&mut host, &mut guest);
    agent::leave(&mut host, &serde_json::json!({})).expect("leave host");
    step(&mut guest, 3);
    assert!(guest.resource::<Session>().remote_participants().is_empty());
    assert_eq!(
        guest.resource::<Session>().error.as_deref(),
        Some("collab_host_left")
    );
}

#[test]
fn collab_invalid_addresses_and_names_never_open_a_socket() {
    for address in [
        "example.com:48100",
        "8.8.8.8:48100",
        "224.0.0.1:48100",
        "127.0.0.1:0",
    ] {
        let mut world = World::new();
        assert!(agent::join(&mut world, &serde_json::json!({"address":address,"name":"Guest"})).is_err());
        assert!(!world.contains_resource::<Session>());
    }
    for name in ["", " \n", "a\u{001b}b"] {
        let mut world = World::new();
        assert!(
            agent::host(
                &mut world,
                &serde_json::json!({"name":name,"address":"127.0.0.1:0"})
            )
            .is_err()
        );
        assert!(!world.contains_resource::<Session>());
    }
}

#[test]
fn collab_panel_keyboard_path_hosts_and_leaves_without_pointer() {
    let mut world = World::new();
    world.insert_resource(ui::PanelState::default());
    world.resource_mut::<ui::PanelState>().address = "127.0.0.1:0".into();
    assert!(crate::command_palette::run(&mut world, "window.collaboration").is_some());
    assert!(world.resource::<ui::PanelState>().open);
    let ctx = egui::Context::default();
    let frame = |world: &mut World, events| {
        let mut controls = Vec::new();
        let mut output = ctx.run_ui(
            crate::canvas_keys::test_input::raw([800.0, 600.0], events),
            |ui| {
                controls = ui::panel(ui, world);
            },
        );
        output.textures_delta.clear();
        controls
    };
    let controls = frame(&mut world, vec![]);
    let host = controls.iter().find(|(name, _)| name == "Host").expect("Host").1;
    for _ in 0..10 {
        frame(
            &mut world,
            vec![crate::canvas_keys::test_input::key(
                egui::Key::Tab,
                egui::Modifiers::NONE,
            )],
        );
        if ctx.memory(|m| m.focused()) == Some(host) {
            break;
        }
    }
    assert_eq!(ctx.memory(|m| m.focused()), Some(host));
    frame(
        &mut world,
        vec![crate::canvas_keys::test_input::key(
            egui::Key::Enter,
            egui::Modifiers::NONE,
        )],
    );
    assert!(matches!(world.resource::<Session>().role, Role::Host(_)));
    let controls = frame(&mut world, vec![]);
    let leave = controls
        .iter()
        .find(|(name, _)| name == "Leave")
        .expect("Leave")
        .1;
    for _ in 0..10 {
        frame(
            &mut world,
            vec![crate::canvas_keys::test_input::key(
                egui::Key::Tab,
                egui::Modifiers::NONE,
            )],
        );
        if ctx.memory(|m| m.focused()) == Some(leave) {
            break;
        }
    }
    assert_eq!(ctx.memory(|m| m.focused()), Some(leave));
    frame(
        &mut world,
        vec![crate::canvas_keys::test_input::key(
            egui::Key::Enter,
            egui::Modifiers::NONE,
        )],
    );
    assert!(matches!(world.resource::<Session>().role, Role::Off));
}

#[test]
fn collab_stale_wrong_epoch_and_unaccepted_packets_cannot_change_presence() {
    let (mut host, mut guest, _) = pair();
    admit(&mut host, &mut guest);
    let (from, nonce, epoch) = {
        let session = guest.resource::<Session>();
        let Role::Client(client) = &session.role else {
            panic!("client")
        };
        (
            session
                .transport
                .as_ref()
                .expect("transport")
                .address()
                .expect("address"),
            client.nonce,
            client.epoch.expect("epoch"),
        )
    };
    let mut session = host.resource_mut::<Session>();
    let original = session
        .participants()
        .into_iter()
        .find(|p| p.id == 2)
        .expect("guest")
        .presence;
    let mut changed = original.clone();
    changed.camera.yaw += 1.0;
    for (token, session_epoch, seq) in [
        (nonce, epoch, 1),
        (nonce, Guid::from_u128(3), 99),
        (Guid::from_u128(4), epoch, 99),
    ] {
        session.handle(
            from,
            Message::State {
                nonce: token,
                epoch: session_epoch,
                seq,
                presence: changed.clone(),
            },
            Duration::from_millis(300),
        );
    }
    assert_eq!(
        session
            .participants()
            .into_iter()
            .find(|p| p.id == 2)
            .expect("guest")
            .presence,
        original
    );
    session.handle(
        from,
        Message::State {
            nonce,
            epoch,
            seq: 100,
            presence: changed.clone(),
        },
        Duration::from_millis(300),
    );
    assert_eq!(
        session
            .participants()
            .into_iter()
            .find(|p| p.id == 2)
            .expect("guest")
            .presence,
        changed
    );
}

#[test]
fn collab_limits_bound_names_selection_roster_and_input_work() {
    assert!(!valid_name(&"x".repeat(65)));
    let mut presence = Presence {
        selection: vec![Guid::from_u128(1); MAX_SELECTION + 1],
        ..Default::default()
    };
    assert!(!presence.valid());
    presence.selection.clear();
    presence.camera.distance = f32::NAN;
    assert!(!presence.valid());
    let (mut host, mut guest, hub) = pair();
    admit(&mut host, &mut guest);
    let mut roster = host.resource::<Session>().participants();
    assert!(valid_roster(&roster, 2));
    roster[1].id = 1;
    assert!(!valid_roster(&roster, 2));
    let sender = hub.bind(99);
    for _ in 0..64 {
        sender.send(b"invalid JSON", hub.address(1)).expect("send");
    }
    let received = host.resource::<Session>().received;
    step(&mut host, 3);
    assert_eq!(host.resource::<Session>().received - received, MAX_RECEIVE as u64);
    // Sending after a large time jump never catches up with a burst.
    let before = host.resource::<Session>().sent;
    step(&mut host, 40);
    assert_eq!(host.resource::<Session>().sent - before, 1);
}

#[test]
fn collab_rejection_and_reconnect_require_fresh_acceptance() {
    let (mut host, mut guest, hub) = pair();
    step(&mut guest, 0);
    step(&mut host, 0);
    agent::host(&mut host, &serde_json::json!({"action":"reject","participant":2})).expect("reject");
    step(&mut host, 1);
    step(&mut guest, 1);
    assert!(matches!(guest.resource::<Session>().role, Role::Off));
    assert_eq!(
        guest.resource::<Session>().error.as_deref(),
        Some("collab_rejected")
    );
    guest.insert_resource(Session::join(hub.bind(3), hub.address(1), "Guest".into()));
    step(&mut guest, 2);
    step(&mut host, 2);
    step(&mut guest, 3);
    assert!(guest.resource::<Session>().participants().is_empty());
    assert_eq!(host.resource::<Session>().pending().len(), 1);
}

#[test]
fn collab_presence_overlay_uses_theme_and_leave_restores_control_image() {
    use crate::picking::IdBuffer;
    use crate::render::{PaneFrame, PaneInfo};
    use crate::views::ViewCamera;
    let (mut host, mut guest, _) = pair();
    let guid = EntityGuid(Guid::from_u128(49));
    let host_entity = host.spawn(guid).id();
    let guest_entity = guest.spawn(guid).id();
    let mut selection = Selection::default();
    selection.select(host_entity, SelectMode::Replace);
    host.insert_resource(selection);
    admit(&mut host, &mut guest);
    let view = ViewCamera::of(ViewKind::Perspective, &EditorCamera::default());
    let image = egui::ColorImage::filled([9, 9], crate::theme::tokens(&guest).panel);
    let mut ids = vec![0; 81];
    ids[40] = 1;
    let mut frame = PaneFrame {
        image: image.clone(),
        view,
        ids: Some(IdBuffer {
            width: 9,
            height: 9,
            ids,
            distance: vec![1.0; 81],
            entities: vec![guest_entity],
        }),
        info: PaneInfo::default(),
    };
    indicators::paint(&mut frame, &guest);
    assert_ne!(
        frame.image, image,
        "remote selection draws without a local selection"
    );
    assert!(
        frame
            .image
            .pixels
            .contains(&crate::theme::tokens(&guest).overlay.icon_camera)
    );
    agent::leave(&mut guest, &serde_json::json!({})).expect("leave");
    frame.image = image.clone();
    indicators::paint(&mut frame, &guest);
    assert_eq!(frame.image, image);
}

#[test]
fn collab_host_capacity_is_an_atomic_refusal_and_pending_never_publishes() {
    let (mut host, _, hub) = pair();
    let mut guests = Vec::new();
    for id in 2..=9 {
        let mut guest = World::new();
        guest.insert_resource(Session::join(hub.bind(id), hub.address(1), format!("Guest {id}")));
        step(&mut guest, u64::from(id));
        step(&mut host, u64::from(id));
        if id < 9 {
            accept(&mut host, u64::from(id));
        }
        guests.push(guest);
    }
    assert_eq!(host.resource::<Session>().participants().len(), MAX_PARTICIPANTS);
    let error =
        agent::host(&mut host, &serde_json::json!({"action":"accept","participant":9})).expect_err("full");
    assert_eq!(error.data.as_ref().expect("data")["code"], "collab_full");
    assert_eq!(host.resource::<Session>().pending().len(), 1);
    let snapshot = host.resource::<Session>().participants();
    assert!(snapshot.iter().all(|p| p.id != 9));
    assert!(valid_roster(&snapshot, 2));
}

#[test]
fn collab_schema_contracts_and_guide_cover_every_method() {
    for (schema, _) in methods() {
        let contract = regia_agent::contract::contract(schema.name).expect("contract");
        assert!(regia_agent::guide_mentions(schema.name));
        for key in contract.example_json().as_object().expect("object").keys() {
            assert!(schema.params.iter().any(|param| param.name == key));
        }
        let mut errors = contract.errors.to_vec();
        errors.sort_unstable();
        errors.dedup();
        assert_eq!(errors, contract.errors);
        for error in errors {
            assert!(include_str!("../../../../book/agents/collaboration.md").contains(error));
        }
    }
}

struct Dispatcher {
    app: regia_app::App,
    inbox: crossbeam_channel::Sender<regia_agent::server::Inbound>,
    project: std::path::PathBuf,
}

impl Dispatcher {
    fn new() -> Self {
        use regia_app::prelude::*;
        let project = regia_test_utils::unique_temp_dir("collab-dispatch");
        std::fs::create_dir_all(&project).expect("project");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.clone()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        crate::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, receiver) = crossbeam_channel::unbounded();
        app.world_mut().insert_resource(regia_agent::AgentInbox(receiver));
        Self { app, inbox, project }
    }

    fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, regia_agent::protocol::RpcError> {
        use regia_agent::protocol::Request;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(regia_agent::server::Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(serde_json::json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("send");
        self.app.update();
        let response = answer.try_recv().expect("one frame answer");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(result), _) => Ok(result),
            _ => panic!("empty response"),
        }
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.project);
    }
}

#[test]
fn collab_dispatcher_two_editors_real_loopback_admission_jump_leave_and_permissions() {
    use serde_json::json;
    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();
    let status = host.call("editor.collab_participants", json!({})).expect("off");
    assert_eq!(status["state"], "off");
    let hosted = host
        .call(
            "editor.collab_host",
            json!({"address":"127.0.0.1:0","name":"Host"}),
        )
        .expect("host");
    guest
        .call(
            "editor.collab_join",
            json!({"address":hosted["address"],"name":"Guest"}),
        )
        .expect("join");
    step(guest.app.world_mut(), 0);
    step_when_delivered(host.app.world_mut(), 0);
    let status = host
        .call("editor.collab_participants", json!({}))
        .expect("pending");
    assert_eq!(status["pending"].as_array().expect("array").len(), 1);
    host.call("editor.collab_host", json!({"action":"accept","participant":2}))
        .expect("accept");
    step(host.app.world_mut(), 1);
    step_when_delivered(guest.app.world_mut(), 1);
    step_when_delivered(host.app.world_mut(), 2);
    step_when_delivered(guest.app.world_mut(), 2);
    assert_eq!(
        guest
            .call("editor.collab_participants", json!({}))
            .expect("joined")["state"],
        "joined"
    );
    guest
        .call("editor.collab_jump", json!({"participant":1}))
        .expect("jump");
    guest.call("editor.collab_leave", json!({})).expect("leave");
    step_when_delivered(host.app.world_mut(), 3);
    assert_eq!(
        host.call("editor.collab_participants", json!({})).expect("host")["participants"]
            .as_array()
            .expect("array")
            .len(),
        1
    );
    // A read-only caller cannot start a listener, join, leave or jump.
    let mut permissions = regia_agent::AgentPermissions::default();
    permissions.config.permissions = ["read".into()].into_iter().collect();
    guest.app.world_mut().insert_resource(permissions);
    assert!(
        guest
            .call(
                "editor.collab_host",
                json!({"address":"127.0.0.1:0","name":"Denied"})
            )
            .is_err()
    );
    assert_eq!(
        guest
            .call("editor.collab_participants", json!({}))
            .expect("read allowed")["state"],
        "off"
    );
    host.call("editor.collab_leave", json!({})).expect("host leave");
}

#[test]
fn collab_camera_gizmo_changes_pixels_without_any_selection() {
    use crate::render::{PaneFrame, PaneInfo};
    use crate::views::ViewCamera;
    let (mut host, mut guest, _) = pair();
    host.insert_resource(EditorCamera {
        target: regia_core::math::Vec3::ZERO,
        distance: 1.0,
        yaw: 0.0,
        pitch: 0.0,
        ..Default::default()
    });
    admit(&mut host, &mut guest);
    let camera = EditorCamera {
        target: regia_core::math::Vec3::ZERO,
        distance: 8.0,
        yaw: 1.0,
        pitch: 0.4,
        ..Default::default()
    };
    let image = egui::ColorImage::filled([100, 100], crate::theme::tokens(&guest).panel);
    let mut frame = PaneFrame {
        image: image.clone(),
        view: ViewCamera::of(ViewKind::Perspective, &camera),
        ids: None,
        info: PaneInfo::default(),
    };
    indicators::paint(&mut frame, &guest);
    assert_ne!(frame.image, image);
    agent::leave(&mut host, &serde_json::json!({})).expect("leave");
    step(&mut guest, 3);
    frame.image = image.clone();
    indicators::paint(&mut frame, &guest);
    assert_eq!(frame.image, image);
}

#[test]
fn collab_keyboard_can_accept_reject_and_jump() {
    let (mut world, mut guest, hub) = pair();
    step(&mut guest, 0);
    step(&mut world, 0);
    let mut third = World::new();
    third.insert_resource(Session::join(hub.bind(3), hub.address(1), "Third".into()));
    step(&mut third, 1);
    step(&mut world, 1);
    let ctx = egui::Context::default();
    let frame = |world: &mut World, events| {
        let mut controls = Vec::new();
        let mut output = ctx.run_ui(
            crate::canvas_keys::test_input::raw([800.0, 600.0], events),
            |ui| {
                controls = ui::panel(ui, world);
            },
        );
        output.textures_delta.clear();
        controls
    };
    for label in ["Accept 2", "Reject 3", "Jump to 2"] {
        let controls = frame(&mut world, vec![]);
        let id = controls.iter().find(|(name, _)| name == label).expect(label).1;
        for _ in 0..20 {
            frame(
                &mut world,
                vec![crate::canvas_keys::test_input::key(
                    egui::Key::Tab,
                    egui::Modifiers::NONE,
                )],
            );
            if ctx.memory(|m| m.focused()) == Some(id) {
                break;
            }
        }
        assert_eq!(ctx.memory(|m| m.focused()), Some(id), "{label} reachable");
        frame(
            &mut world,
            vec![crate::canvas_keys::test_input::key(
                egui::Key::Enter,
                egui::Modifiers::NONE,
            )],
        );
    }
    assert!(world.resource::<Session>().pending().is_empty());
    assert_eq!(world.resource::<Session>().participants().len(), 2);
    assert!(world.contains_resource::<EditorCamera>());
}

#[test]
fn collab_pending_presence_injection_does_not_bypass_admission() {
    let (mut host, mut guest, _) = pair();
    step(&mut guest, 0);
    step(&mut host, 0);
    let (from, nonce) = {
        let session = guest.resource::<Session>();
        let Role::Client(client) = &session.role else {
            panic!("client")
        };
        (
            session
                .transport
                .as_ref()
                .expect("socket")
                .address()
                .expect("address"),
            client.nonce,
        )
    };
    let mut session = host.resource_mut::<Session>();
    let Role::Host(h) = &session.role else {
        panic!("host")
    };
    let epoch = h.epoch;
    session.handle(
        from,
        Message::State {
            nonce,
            epoch,
            seq: 100,
            presence: Presence::default(),
        },
        Duration::from_millis(200),
    );
    assert_eq!(session.participants().len(), 1);
    assert_eq!(session.pending().len(), 1);
}

#[test]
fn collab_large_local_selection_is_truncated_without_changing_local_selection() {
    let mut world = World::new();
    let mut selection = Selection::default();
    for n in 1..=100 {
        let entity = world.spawn(EntityGuid(Guid::from_u128(n))).id();
        selection.select(entity, SelectMode::Add);
    }
    world.insert_resource(selection);
    let captured = Presence::capture(&world);
    assert_eq!(captured.selection.len(), MAX_SELECTION);
    assert_eq!(world.resource::<Selection>().len(), 100);
}

#[test]
fn collab_schema_params_and_error_codes_match_contract() {
    let mut world = World::new();
    for (schema, handler) in methods() {
        let error = handler(&mut world, &serde_json::json!({"unknown":true})).expect_err("unknown field");
        let code = error.data.as_ref().expect("error data")["code"]
            .as_str()
            .expect("code");
        assert!(
            regia_agent::contract::contract(schema.name)
                .expect("contract")
                .errors
                .contains(&code)
        );
    }
}

#[test]
fn collab_join_keyboard_path_works_at_increased_ui_scale() {
    let mut world = World::new();
    let ctx = egui::Context::default();
    ctx.set_pixels_per_point(1.75);
    let frame = |world: &mut World, events| {
        let mut controls = vec![];
        let mut output = ctx.run_ui(
            crate::canvas_keys::test_input::raw([800.0, 600.0], events),
            |ui| {
                controls = ui::panel(ui, world);
            },
        );
        output.textures_delta.clear();
        controls
    };
    let controls = frame(&mut world, vec![]);
    let join = controls.iter().find(|(name, _)| name == "Join").expect("Join").1;
    for _ in 0..12 {
        frame(
            &mut world,
            vec![crate::canvas_keys::test_input::key(
                egui::Key::Tab,
                egui::Modifiers::NONE,
            )],
        );
        if ctx.memory(|m| m.focused()) == Some(join) {
            break;
        }
    }
    assert_eq!(ctx.memory(|m| m.focused()), Some(join));
    frame(
        &mut world,
        vec![crate::canvas_keys::test_input::key(
            egui::Key::Space,
            egui::Modifiers::NONE,
        )],
    );
    assert!(matches!(world.resource::<Session>().role, Role::Client(_)));
    agent::leave(&mut world, &serde_json::json!({})).expect("leave");
}

#[test]
fn collab_datagrams_cannot_dispatch_scene_edits() {
    let (mut host, _, hub) = pair();
    let sender = hub.bind(2);
    sender
        .send(
            br#"{"jsonrpc":"2.0","id":1,"method":"editor.spawn","params":{"name":"Injected"}}"#,
            hub.address(1),
        )
        .expect("packet");
    let entities = host.entities().len();
    step(&mut host, 0);
    assert_eq!(host.entities().len(), entities);
    assert_eq!(host.resource::<Session>().invalid, 1);
    assert!(host.resource::<Session>().pending().is_empty());
}

#[test]
fn collab_jump_copies_orthographic_view_kind_and_cancels_main_ease() {
    let (mut host, mut guest, _) = pair();
    let mut layout = ViewportLayout {
        quad: true,
        active: 2,
        ..Default::default()
    };
    layout.panes[2].camera.target = regia_core::math::Vec3::new(4.0, 5.0, 6.0);
    host.insert_resource(layout.clone());
    admit(&mut host, &mut guest);
    let mut eases = crate::viewport_ops::CameraEases::default();
    eases.start(
        crate::viewport_ops::MAIN_CAMERA,
        EditorCamera::default(),
        EditorCamera::default(),
    );
    guest.insert_resource(eases);
    agent::jump(&mut guest, &serde_json::json!({"participant":1})).expect("jump");
    let result = guest.resource::<ViewportLayout>();
    assert_eq!(result.panes[0].kind, ViewKind::Front);
    assert_eq!(result.panes[0].camera.target, layout.panes[2].camera.target);
    assert!(
        guest
            .resource::<crate::viewport_ops::CameraEases>()
            .moves
            .is_empty()
    );
}

#[test]
fn collab_largest_legal_roster_fits_the_packet_budget() {
    let participants: Vec<_> = (0..MAX_PARTICIPANTS)
        .map(|n| Participant {
            id: n as u64 + 1,
            name: "\"".repeat(64),
            color: n as u8,
            presence: Presence {
                selection: (1..=MAX_SELECTION)
                    .map(|id| Guid::from_u128(id as u128))
                    .collect(),
                ..Default::default()
            },
        })
        .collect();
    assert!(valid_roster(&participants, 2));
    let packet = Envelope {
        version: 1,
        message: Message::Snapshot {
            nonce: Guid::from_u128(1),
            epoch: Guid::from_u128(2),
            seq: u64::MAX,
            you: 2,
            participants,
        },
    };
    assert!(serde_json::to_vec(&packet).expect("packet").len() <= MAX_PACKET);
}

#[test]
fn collab_shared_selection_keeps_local_and_both_remote_colors_visible() {
    use crate::picking::IdBuffer;
    use crate::render::{PaneFrame, PaneInfo};
    use crate::views::ViewCamera;
    let (mut host, mut guest, hub) = pair();
    let mut third = World::new();
    third.insert_resource(Session::join(hub.bind(3), hub.address(1), "Third".into()));
    let guid = EntityGuid(Guid::from_u128(71));
    let mut guest_entity = None;
    for (index, world) in [&mut host, &mut guest, &mut third].into_iter().enumerate() {
        let entity = world.spawn(guid).id();
        let mut selection = Selection::default();
        selection.select(entity, SelectMode::Replace);
        world.insert_resource(selection);
        if index == 1 {
            guest_entity = Some(entity);
        }
    }
    admit(&mut host, &mut guest);
    step(&mut third, 3);
    step(&mut host, 3);
    accept(&mut host, 3);
    step(&mut host, 4);
    step(&mut third, 4);
    step(&mut host, 5);
    step(&mut guest, 5);
    let mut ids = vec![0; 289];
    ids[144] = 1;
    let mut frame = PaneFrame {
        image: egui::ColorImage::filled([17, 17], crate::theme::tokens(&guest).panel),
        // Keep camera markers off screen so only selection silhouettes can supply these colors.
        view: ViewCamera::of(
            ViewKind::Perspective,
            &EditorCamera {
                target: regia_core::math::Vec3::new(10_000.0, 0.0, 0.0),
                yaw: 0.0,
                pitch: 0.0,
                ..Default::default()
            },
        ),
        ids: Some(IdBuffer {
            width: 17,
            height: 17,
            ids,
            distance: vec![1.0; 289],
            entities: vec![guest_entity.expect("guest entity")],
        }),
        info: PaneInfo::default(),
    };
    crate::overlays::paint_outline(&mut frame, &guest);
    let tokens = &crate::theme::tokens(&guest).overlay;
    for color in [tokens.selection_outline, tokens.icon_camera, tokens.icon_decal] {
        assert!(
            frame.image.pixels.contains(&color),
            "shared selection color {color:?}"
        );
    }
}

#[test]
fn collab_transient_udp_errors_do_not_end_the_host_session() {
    for error in [
        std::io::ErrorKind::Interrupted,
        std::io::ErrorKind::ConnectionRefused,
        std::io::ErrorKind::ConnectionReset,
    ] {
        let (mut host, mut guest, hub) = pair();
        admit(&mut host, &mut guest);
        guest.insert_resource(EditorCamera {
            yaw: 1.7,
            ..Default::default()
        });
        step(&mut guest, 3);
        hub.fail_next(1, error).expect("receive error");
        step(&mut host, 3);
        assert!(matches!(host.resource::<Session>().role, Role::Host(_)));
        assert_eq!(
            host.resource::<Session>().remote_participants()[0]
                .presence
                .camera
                .yaw,
            1.7
        );
    }
}

#[test]
fn collab_local_unidentified_selection_does_not_reset_camera_presence() {
    let mut world = World::new();
    let identified = world.spawn(EntityGuid(Guid::from_u128(93))).id();
    let unidentified = world.spawn(EntityGuid::default()).id();
    let mut selection = Selection::default();
    selection.select(identified, SelectMode::Replace);
    selection.select(unidentified, SelectMode::Add);
    world.insert_resource(selection);
    world.insert_resource(EditorCamera {
        yaw: 1.1,
        ..Default::default()
    });
    let presence = Presence::capture(&world);
    assert_eq!(presence.selection, [Guid::from_u128(93)]);
    assert_eq!(presence.camera.yaw, 1.1);
    assert_eq!(world.resource::<Selection>().len(), 2);
}

// ---------------------------------------------------------------------------------------------
// Live co-editing on the presence session (spec 127 § 3, § 6.1, § 12)
// ---------------------------------------------------------------------------------------------

/// The live entity with `guid`, if any.
fn coedit_entity(world: &mut World, guid: Guid) -> Option<Entity> {
    world
        .query::<(Entity, &EntityGuid)>()
        .iter(world)
        .find(|(_, g)| g.0 == guid)
        .map(|(e, _)| e)
}

fn coedit_digest(world: &mut World) -> String {
    use coedit::EditWorld as _;
    coedit::ecs::EcsEditWorld(world).digest()
}

/// Applies `command` and records it as one undo entry, as an editor panel does.
fn coedit_record(world: &mut World, mut command: Box<dyn crate::command::EditorCommand>) {
    command.apply(world);
    world.resource_mut::<crate::command::UndoStack>().push(command);
}

/// A plain one-entity spawn command (what a create menu item records).
fn coedit_spawn_command(
    world: &World,
    guid: Guid,
    name: &str,
    transform: regia_scene::prelude::Transform,
) -> crate::command::SpawnEntities {
    crate::command::SpawnEntities::new_entity(world, guid, name, transform).expect("spawn command")
}

/// Records a spawn of two records (no request plan); returns the first record's GUID.
fn coedit_unplanned_spawn(world: &mut World, name: &str) -> Guid {
    let guid = Guid::new_random();
    let transform = regia_scene::prelude::Transform::default();
    let mut spawn = coedit_spawn_command(world, guid, name, transform);
    let second = coedit_spawn_command(world, Guid::new_random(), "Second", transform);
    spawn.file.entities.extend(second.file.entities);
    coedit_record(world, Box::new(spawn));
    guid
}

/// The GUID of the live parent of the entity `guid` names.
fn coedit_parent(world: &mut World, guid: Guid) -> Option<Guid> {
    let entity = coedit_entity(world, guid)?;
    coedit::ecs::parent_guid(world, entity)
}

fn coedit_translation(world: &mut World, guid: Guid) -> [f32; 3] {
    let entity = coedit_entity(world, guid).expect("entity");
    world
        .get::<regia_scene::prelude::Transform>(entity)
        .expect("transform")
        .translation
        .to_array()
}

/// Runs presence ticks on both editors (each waits until the peer's datagram of the step before
/// has arrived; bounded) until `done` holds, at most 40 rounds. No time is measured.
fn coedit_rounds(
    host: &mut Dispatcher,
    guest: &mut Dispatcher,
    clock: &mut u64,
    mut done: impl FnMut(&mut Dispatcher, &mut Dispatcher) -> bool,
) -> bool {
    for _ in 0..40 {
        if done(host, guest) {
            return true;
        }
        *clock += 1;
        step_when_delivered(host.app.world_mut(), *clock);
        step_when_delivered(guest.app.world_mut(), *clock);
    }
    done(host, guest)
}

fn coedit_status(editor: &mut Dispatcher) -> serde_json::Value {
    editor
        .call("editor.collab_participants", serde_json::json!({}))
        .expect("status")
}

/// Hosts on loopback, joins, accepts, and runs ticks until the participant's edit channel is
/// welcomed and caught up. Returns the presence address and the clock.
fn coedit_session(host: &mut Dispatcher, guest: &mut Dispatcher) -> (serde_json::Value, u64) {
    use serde_json::json;
    let hosted = host
        .call(
            "editor.collab_host",
            json!({"address":"127.0.0.1:0","name":"Host"}),
        )
        .expect("host");
    step(host.app.world_mut(), 0);
    let status = coedit_status(host);
    assert_eq!(
        status["edit_channel"], hosted["address"],
        "hosting opens the edit channel on the presence address: {status}"
    );
    guest
        .call(
            "editor.collab_join",
            json!({"address":hosted["address"],"name":"Guest"}),
        )
        .expect("join");
    step(guest.app.world_mut(), 0);
    step_when_delivered(host.app.world_mut(), 1);
    host.call(
        "editor.collab_edit_scope",
        json!({"participant":2,"capabilities":["edit"]}),
    )
    .expect("grant edit");
    host.call("editor.collab_host", json!({"action":"accept","participant":2}))
        .expect("accept");
    let mut clock = 1;
    let welcomed = coedit_rounds(host, guest, &mut clock, |_, guest| {
        let s = coedit_status(guest);
        s["state"] == "joined" && !s["epoch"].is_null() && s["syncing"] == false
    });
    assert!(
        welcomed,
        "the participant's edit channel is welcomed: {}",
        coedit_status(guest)
    );
    let (h, g) = (coedit_status(host), coedit_status(guest));
    assert_eq!(h["epoch"], g["epoch"], "one epoch");
    assert_eq!(g["edit_channel"], hosted["address"]);
    assert_eq!(h["observers"], json!([]), "the participant has an open channel");
    (hosted["address"].clone(), clock)
}

/// The presence session opens the edit channel (§ 3), local edit calls on either side are
/// packaged as requests (§ 6.1, § 12: the same `editor.*` methods, unmodified), the participant's
/// edit lands only when its commit comes back, remote entries carry the author, and leaving ends
/// the channel with the committed work kept. Two real editors, real loopback UDP (presence) and
/// TCP (edit channel).
#[test]
fn coedit_a_presence_session_carries_the_edit_channel_and_local_calls_replicate() {
    use serde_json::json;
    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();
    let (_, mut clock) = coedit_session(&mut host, &mut guest);
    assert_eq!(
        coedit_digest(host.app.world_mut()),
        coedit_digest(guest.app.world_mut()),
        "the participant starts from the host's world"
    );

    // The host's own `editor.spawn`: committed at once through the pipeline, sent to the participant.
    let spawned = host
        .call(
            "editor.spawn",
            json!({"name":"Crate","translation":[1.0, 0.0, 0.0]}),
        )
        .expect("host spawn");
    assert_eq!(spawned["pending"], false, "{spawned}");
    assert_eq!(spawned["seq"], 1, "{spawned}");
    assert!(
        spawned["entity"].is_u64(),
        "the host's world has it now: {spawned}"
    );
    let guid: Guid = serde_json::from_value(spawned["guid"].clone()).expect("guid");
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |_, g| {
            coedit_status(g)["sequence"] == 1
        }),
        "the commit reached the participant"
    );
    assert!(coedit_entity(guest.app.world_mut(), guid).is_some());
    assert_eq!(
        coedit_digest(host.app.world_mut()),
        coedit_digest(guest.app.world_mut())
    );

    // Release the host's spawn lease so the participant can take the entity lease and edit it.
    host.call("editor.collab_lock", json!({"action": "release_all"}))
        .expect("release host leases");

    // The participant's `editor.set_property` is a request: nothing applies locally until the
    // host commits it.
    let entity = coedit_entity(guest.app.world_mut(), guid).expect("guest entity");
    let answer = guest
        .call(
            "editor.set_property",
            json!({"entity": entity.to_bits(), "component":"Transform", "path":"translation", "value":[4.0, 5.0, 6.0]}),
        )
        .expect("submitted");
    assert_eq!(answer["pending"], true, "{answer}");
    assert!(answer["request_id"].is_string(), "{answer}");
    assert_eq!(
        coedit_translation(guest.app.world_mut(), guid),
        [1.0, 0.0, 0.0],
        "not applied before the commit"
    );
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |_, g| {
            coedit_status(g)["sequence"] == 2
        }),
        "the participant's edit was committed and came back"
    );
    assert_eq!(coedit_translation(host.app.world_mut(), guid), [4.0, 5.0, 6.0]);
    assert_eq!(coedit_translation(guest.app.world_mut(), guid), [4.0, 5.0, 6.0]);
    assert_eq!(
        coedit_digest(host.app.world_mut()),
        coedit_digest(guest.app.world_mut())
    );
    let history = host.call("editor.history", json!({})).expect("history");
    assert!(
        history["undo"][0]
            .as_str()
            .is_some_and(|label| label.contains("— by Guest (participant 2)")),
        "the host's undo entry names the remote author: {history}"
    );
    assert_eq!(coedit_status(&mut host)["unreplicated_edits"], 0);
    assert_eq!(coedit_status(&mut guest)["unreplicated_edits"], 0);

    // The host leaves: the channel closes `collab_host_left`; committed work stays everywhere.
    host.call("editor.collab_leave", json!({})).expect("leave");
    assert_eq!(coedit_status(&mut host)["edit_channel"], serde_json::Value::Null);
    clock += 1;
    step_when_delivered(guest.app.world_mut(), clock);
    let status = coedit_status(&mut guest);
    assert_eq!(status["state"], "off", "{status}");
    assert_eq!(status["error"], "collab_host_left", "{status}");
    assert_eq!(status["edit_channel"], serde_json::Value::Null, "{status}");
    assert_eq!(coedit_translation(guest.app.world_mut(), guid), [4.0, 5.0, 6.0]);
    assert_eq!(coedit_translation(host.app.world_mut(), guid), [4.0, 5.0, 6.0]);
}

/// A local edit outside the channel that has no request plan (here a spawn of two records, as a
/// paste or a multi-entity import records) is never silently left out: the host pushes the level
/// to the participant as a snapshot; a participant's is put back from the host's snapshot. Both are
/// counted in `unreplicated_edits`, and the worlds converge either way.
#[test]
fn coedit_edits_outside_the_channel_never_diverge_silently() {
    use serde_json::json;
    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();
    let (_, mut clock) = coedit_session(&mut host, &mut guest);

    // The host: a local edit outside the pipeline reaches the participant as a snapshot.
    let host_guid = coedit_unplanned_spawn(host.app.world_mut(), "Host stray");
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_status(h)["unreplicated_edits"] == 1
                && coedit_entity(g.app.world_mut(), host_guid).is_some()
        }),
        "the host's outside edit reached the participant: {}",
        coedit_status(&mut host)
    );
    assert_eq!(
        coedit_digest(host.app.world_mut()),
        coedit_digest(guest.app.world_mut())
    );

    // The participant: a local edit outside the channel is put back from the host's snapshot.
    let guest_guid = coedit_unplanned_spawn(guest.app.world_mut(), "Guest stray");
    assert!(coedit_entity(guest.app.world_mut(), guest_guid).is_some());
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |_, g| {
            coedit_status(g)["unreplicated_edits"] == 1
                && coedit_entity(g.app.world_mut(), guest_guid).is_none()
                && coedit_status(g)["syncing"] == false
        }),
        "the participant's outside edit was put back: {}",
        coedit_status(&mut guest)
    );
    assert!(
        coedit_entity(host.app.world_mut(), guest_guid).is_none(),
        "never sent"
    );
    assert!(coedit_entity(guest.app.world_mut(), host_guid).is_some());
    assert_eq!(
        coedit_digest(host.app.world_mut()),
        coedit_digest(guest.app.world_mut())
    );

    // Edits through the channel still work after both.
    let entity = coedit_entity(guest.app.world_mut(), host_guid).expect("entity");
    guest
        .call("editor.delete", json!({"entities": [entity.to_bits()]}))
        .expect("submitted");
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_entity(h.app.world_mut(), host_guid).is_none()
                && coedit_entity(g.app.world_mut(), host_guid).is_none()
        }),
        "the participant's delete committed"
    );
    assert_eq!(
        coedit_digest(host.app.world_mut()),
        coedit_digest(guest.app.world_mut())
    );
    assert_eq!(
        coedit_status(&mut host)["unreplicated_edits"],
        1,
        "the delete came through the channel"
    );
    host.call("editor.collab_leave", json!({})).expect("leave");
}

/// § 3: the joiner refuses a session whose edit channel cannot be reached. A presence "host" that
/// accepts the join but has no edit channel listening ends the join with
/// `collab_no_edit_channel`.
#[test]
fn coedit_a_joiner_without_a_reachable_edit_channel_leaves_with_collab_no_edit_channel() {
    use serde_json::json;
    // A port with no TCP listener: take a free TCP port, bind presence UDP on the same number,
    // release the TCP port.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
    let port = probe.local_addr().expect("port").port();
    let fake = std::net::UdpSocket::bind(("127.0.0.1", port)).expect("fake presence host");
    drop(probe);
    let mut guest = Dispatcher::new();
    guest
        .call(
            "editor.collab_join",
            json!({"address": format!("127.0.0.1:{port}"), "name":"Guest"}),
        )
        .expect("join");
    step(guest.app.world_mut(), 0);
    fake.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let mut bytes = vec![0; 65_536];
    let (len, from) = fake.recv_from(&mut bytes).expect("hello");
    let Ok(Envelope {
        message: Message::Hello { nonce, .. },
        ..
    }) = serde_json::from_slice::<Envelope>(&bytes[..len])
    else {
        panic!("expected a presence hello");
    };
    let participant = |id: u64, name: &str, color: u8| Participant {
        id,
        name: name.into(),
        color,
        presence: Presence::default(),
    };
    let accepted = Envelope {
        version: 1,
        message: Message::Snapshot {
            nonce,
            epoch: Guid::new_random(),
            seq: 1,
            you: 2,
            participants: vec![participant(1, "Host", 0), participant(2, "Guest", 1)],
        },
    };
    fake.send_to(&serde_json::to_vec(&accepted).expect("encode"), from)
        .expect("send");
    step_when_delivered(guest.app.world_mut(), 1);
    let status = coedit_status(&mut guest);
    assert_eq!(status["state"], "off", "{status}");
    assert_eq!(status["error"], "collab_no_edit_channel", "{status}");
    assert_eq!(status["edit_channel"], serde_json::Value::Null);
}

/// § 3: the host opens the edit channel's port at Host time; when it cannot, there is no session
/// (`collab_no_edit_channel`), never a presence-only half-session.
#[test]
fn coedit_a_host_whose_edit_port_is_taken_ends_with_collab_no_edit_channel() {
    use serde_json::json;
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("blocker");
    let port = blocker.local_addr().expect("port").port();
    let mut host = Dispatcher::new();
    host.call(
        "editor.collab_host",
        json!({"address": format!("127.0.0.1:{port}"), "name":"Host"}),
    )
    .expect("presence host");
    step(host.app.world_mut(), 0);
    let status = coedit_status(&mut host);
    assert_eq!(status["state"], "off", "{status}");
    assert_eq!(status["error"], "collab_no_edit_channel", "{status}");
    drop(blocker);
}

/// The routed edit methods without a network: outside a session they are the local handlers;
/// with a host session they commit through the pipeline; with a participant session they are
/// requests that change nothing locally; calls the request form cannot carry are refused whole.
#[test]
fn coedit_routed_edit_methods_package_calls_and_refuse_what_cannot_replicate() {
    use serde_json::json;
    let mut editor = Dispatcher::new();
    let local = editor
        .call("editor.spawn", json!({"name":"Local"}))
        .expect("local spawn");
    assert!(
        local.get("request_id").is_none(),
        "no session: the local handler ran: {local}"
    );
    let local_entity = local["entity"].as_u64().expect("entity");

    let document = coedit::frame::Document {
        project: "p".into(),
        level: "l".into(),
    };
    let address: SocketAddr = "127.0.0.1:1".parse().expect("address");
    editor
        .app
        .world_mut()
        .insert_resource(coedit::CoeditSession::Host {
            host: coedit::host::EditHost::new(7, 1, document),
            address,
        });
    let committed = editor
        .call(
            "editor.spawn",
            json!({"name":"Committed","translation":[0.0, 2.0, 0.0]}),
        )
        .expect("host spawn");
    assert_eq!(committed["seq"], 1, "{committed}");
    assert_eq!(committed["pending"], false);
    assert!(committed["entity"].is_u64());
    let duplicated = editor
        .call("editor.duplicate", json!({"entity": local_entity}))
        .expect("host duplicate replicates");
    assert_eq!(duplicated["seq"], 2, "{duplicated}");
    assert_eq!(duplicated["pending"], false, "{duplicated}");
    assert!(duplicated["copies"].is_object(), "{duplicated}");
    let dry = editor
        .call("editor.spawn", json!({"name":"Dry","dry_run":true}))
        .ok();
    assert!(
        dry.as_ref().is_none_or(|d| d.get("seq").is_none()),
        "dry_run is never packaged: {dry:?}"
    );
    let code = |error: regia_agent::protocol::RpcError| {
        error.data.and_then(|d| d["code"].as_str().map(str::to_owned))
    };
    for (method, params, expected) in [
        (
            "editor.set_property",
            json!({"entities":[local_entity],"component":"Transform","path":"translation","value":[0.0, 0.0, 0.0]}),
            "collab_schema_mismatch",
        ),
        (
            "editor.spawn",
            json!({"name":"Turned","rotation":[0.0, 0.0, 0.0, 1.0]}),
            "collab_schema_mismatch",
        ),
        (
            "editor.reparent",
            json!({"entity": local_entity, "keep_world": false}),
            "collab_schema_mismatch",
        ),
        (
            "editor.delete",
            json!({"entities":[u64::from(u32::MAX) << 8]}),
            "collab_target_gone",
        ),
    ] {
        let error = editor.call(method, params.clone()).expect_err(method);
        assert_eq!(code(error).as_deref(), Some(expected), "{method} {params}");
    }
    let sequence = match editor.app.world().resource::<coedit::CoeditSession>() {
        coedit::CoeditSession::Host { host, .. } => host.sequence(),
        coedit::CoeditSession::Client { .. } => unreachable!(),
    };
    assert_eq!(sequence, 2, "refusals committed nothing");

    // A participant: the call is a request; the local world does not change.
    let before = coedit_digest(editor.app.world_mut());
    editor
        .app
        .world_mut()
        .insert_resource(coedit::CoeditSession::Client {
            client: coedit::client::EditClient::new(Guid::from_u128(5), None),
            address,
        });
    let pending = editor
        .call("editor.set_property", json!({"entity": local_entity, "component":"Transform", "path":"translation", "value":[9.0, 9.0, 9.0]}))
        .expect("queued until welcome");
    assert_eq!(pending["pending"], true, "{pending}");
    assert_eq!(
        before,
        coedit_digest(editor.app.world_mut()),
        "nothing applied locally"
    );
}

/// § 6.1 / § 6.4: a settled property edit made outside the edit calls (the gizmo's
/// `editor.set_transform` on the host, the Inspector's `SetProperty` path on a participant) is
/// packaged as `editor.set_property` requests with its final values: it replicates as a commit,
/// not as a snapshot or a put-back, and is not counted in `unreplicated_edits`.
#[test]
fn coedit_settled_property_edits_outside_the_calls_replicate_as_requests() {
    use serde_json::json;
    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();
    let (_, mut clock) = coedit_session(&mut host, &mut guest);
    let spawned = host
        .call("editor.spawn", json!({"name":"Lamp"}))
        .expect("host spawn");
    let guid: Guid = serde_json::from_value(spawned["guid"].clone()).expect("guid");
    assert!(coedit_rounds(&mut host, &mut guest, &mut clock, |_, g| {
        coedit_status(g)["sequence"] == 1
    }));

    // The host's gizmo path: not a routed call, so it lands on the undo stack first.
    let entity = coedit_entity(host.app.world_mut(), guid).expect("host entity");
    host.call(
        "editor.set_transform",
        json!({"entity": entity.to_bits(), "translation":[2.0, 3.0, 4.0]}),
    )
    .expect("gizmo edit");
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |_, g| {
            coedit_status(g)["sequence"] == 2
        }),
        "the gizmo edit went out as one commit: {}",
        coedit_status(&mut host)
    );
    assert_eq!(coedit_translation(guest.app.world_mut(), guid), [2.0, 3.0, 4.0]);
    assert_eq!(coedit_translation(host.app.world_mut(), guid), [2.0, 3.0, 4.0]);
    let local = host.app.world().resource::<coedit::session::LocalState>();
    assert_eq!(
        (local.packaged, local.caught),
        (1, 0),
        "packaged, not snapshotted"
    );

    host.call("editor.collab_lock", json!({"action": "release_all"}))
        .expect("release host leases");

    // The participant's Inspector path: undone locally, sent, and applied with its commit.
    let entity = coedit_entity(guest.app.world_mut(), guid).expect("guest entity");
    crate::agent_ext::test_support::set_property(
        guest.app.world_mut(),
        &json!({"entity": entity.to_bits(), "component":"Transform", "path":"translation", "value":[7.0, 8.0, 9.0]}),
    )
    .expect("inspector edit");
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_status(g)["sequence"] == 3 && coedit_status(h)["sequence"] == 3
        }),
        "the inspector edit was committed by the host: {}",
        coedit_status(&mut guest)
    );
    assert_eq!(coedit_translation(host.app.world_mut(), guid), [7.0, 8.0, 9.0]);
    assert_eq!(coedit_translation(guest.app.world_mut(), guid), [7.0, 8.0, 9.0]);
    let local = guest.app.world().resource::<coedit::session::LocalState>();
    assert_eq!((local.packaged, local.caught), (1, 0), "packaged, not put back");
    assert_eq!(coedit_status(&mut guest)["unreplicated_edits"], 0);
    assert_eq!(
        coedit_digest(host.app.world_mut()),
        coedit_digest(guest.app.world_mut())
    );
    host.call("editor.collab_leave", json!({})).expect("leave");
}

/// § 6.4: structural edits made outside the edit calls (a create menu item that also parents, in
/// one undo entry; an added and a removed component; an Outliner move that keeps the world pose;
/// a delete) replicate as requests from the host and from a participant: no snapshot, no
/// put-back, the same parent GUIDs and the same world on both sides.
#[test]
fn coedit_structural_edits_outside_the_calls_replicate_as_requests() {
    use regia_core::math::{Quat, Vec3};
    use regia_scene::components::MapLayer;
    use regia_scene::prelude::Transform;
    use serde_json::json;

    use crate::command::{
        AddComponent, CommandGroup, DespawnEntities, EditorCommand as _, RemoveComponent, Reparent,
    };
    use crate::hierarchy_dnd::{EntityMove, MoveEntities};
    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();
    let (_, mut clock) = coedit_session(&mut host, &mut guest);
    let same = |h: &mut Dispatcher, g: &mut Dispatcher| {
        coedit_digest(h.app.world_mut()) == coedit_digest(g.app.world_mut())
    };

    // The host: spawn a parent (rotated and scaled) and a child, and parent the child.
    let (parent, child) = (Guid::new_random(), Guid::new_random());
    {
        let world = host.app.world_mut();
        let mut group = CommandGroup::new("Create pair");
        let posed = Transform {
            translation: Vec3::new(1.0, 2.0, 3.0),
            rotation: Quat::from_rotation_y(0.5),
            scale: Vec3::splat(2.0),
        };
        let plain = Transform {
            translation: Vec3::new(0.0, 1.0, 0.0),
            ..Transform::default()
        };
        for (guid, name, transform) in [(parent, "Pair parent", posed), (child, "Pair child", plain)] {
            let mut spawn = coedit_spawn_command(world, guid, name, transform);
            spawn.apply(world);
            group.push(Box::new(spawn));
        }
        let p = coedit_entity(world, parent).expect("parent");
        let c = coedit_entity(world, child).expect("child");
        let mut reparent = Reparent::capture(world, c, Some(p));
        reparent.apply(world);
        group.push(Box::new(reparent));
        world
            .resource_mut::<crate::command::UndoStack>()
            .push(Box::new(group));
    }
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_parent(g.app.world_mut(), child) == Some(parent) && same(h, g)
        }),
        "the host's create and parent replicated: {}",
        coedit_status(&mut host)
    );
    assert_eq!(coedit_parent(host.app.world_mut(), child), Some(parent));
    assert_eq!(coedit_translation(guest.app.world_mut(), parent), [1.0, 2.0, 3.0]);
    host.call("editor.collab_lock", json!({"action": "release_all"}))
        .expect("release host leases");

    // The participant: add a component.
    {
        let world = guest.app.world_mut();
        let c = coedit_entity(world, child).expect("child");
        let add = AddComponent::capture(world, c, "MapLayer", Box::new(MapLayer(3))).expect("add");
        coedit_record(world, Box::new(add));
    }
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            let c = coedit_entity(h.app.world_mut(), child).expect("child");
            h.app.world().get::<MapLayer>(c) == Some(&MapLayer(3)) && same(h, g)
        }),
        "the participant's added component replicated: {}",
        coedit_status(&mut guest)
    );

    guest
        .call("editor.collab_lock", json!({"action": "release_all"}))
        .expect("release guest leases");
    assert!(coedit_rounds(&mut host, &mut guest, &mut clock, |h, _| {
        h.call("editor.collab_locks", json!({}))
            .ok()
            .and_then(|v| v["leases"].as_array().map(Vec::is_empty))
            .unwrap_or(false)
    }));

    // The host: remove it again.
    {
        let world = host.app.world_mut();
        let c = coedit_entity(world, child).expect("child");
        let remove = RemoveComponent::capture(world, c, "MapLayer").expect("remove");
        coedit_record(world, Box::new(remove));
    }
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            let c = coedit_entity(g.app.world_mut(), child).expect("child");
            g.app.world().get::<MapLayer>(c).is_none() && same(h, g)
        }),
        "the host's removed component replicated: {}",
        coedit_status(&mut host)
    );

    host.call("editor.collab_lock", json!({"action": "release_all"}))
        .expect("release host leases");

    // The participant: an Outliner move to the root that keeps the world pose.
    {
        let world = guest.app.world_mut();
        let c = coedit_entity(world, child).expect("child");
        let p = coedit_entity(world, parent).expect("parent");
        let old_local = world.get::<Transform>(c).copied();
        let new_local = Transform {
            translation: Vec3::new(5.0, 6.0, 7.0),
            ..Transform::default()
        };
        let moved = MoveEntities {
            moves: vec![EntityMove {
                entity: c.to_bits(),
                old_parent: Some(p.to_bits()),
                new_parent: None,
                old_local,
                new_local: Some(new_local),
            }],
            keep_world: true,
        };
        coedit_record(world, Box::new(moved));
    }
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_parent(h.app.world_mut(), child).is_none() && same(h, g)
        }),
        "the participant's move replicated: {}",
        coedit_status(&mut guest)
    );
    assert_eq!(coedit_translation(host.app.world_mut(), child), [5.0, 6.0, 7.0]);
    guest
        .call("editor.collab_lock", json!({"action": "release_all"}))
        .expect("release guest leases");
    assert!(coedit_rounds(&mut host, &mut guest, &mut clock, |h, _| {
        h.call("editor.collab_locks", json!({}))
            .ok()
            .and_then(|v| v["leases"].as_array().map(Vec::is_empty))
            .unwrap_or(false)
    }));

    // The host: delete both.
    {
        let world = host.app.world_mut();
        let entities = [parent, child]
            .map(|guid| coedit_entity(world, guid).expect("entity").to_bits())
            .to_vec();
        coedit_record(
            world,
            Box::new(DespawnEntities {
                entities,
                snapshot: None,
            }),
        );
    }
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_entity(g.app.world_mut(), parent).is_none()
                && coedit_entity(g.app.world_mut(), child).is_none()
                && same(h, g)
        }),
        "the host's delete replicated: {}",
        coedit_status(&mut host)
    );

    for (side, expected) in [(&mut host, 3), (&mut guest, 2)] {
        let local = side.app.world().resource::<coedit::session::LocalState>();
        assert_eq!(
            (local.packaged, local.caught),
            (expected, 0),
            "packaged, never snapshotted"
        );
        assert_eq!(coedit_status(side)["unreplicated_edits"], 0);
    }
    host.call("editor.collab_leave", json!({})).expect("leave");
}

/// Switching levels on the host updates the session document, pushes a snapshot even when the
/// undo stack's `state_id` stays 0 (no prior edits), and updates the participant's `OpenLevel`
/// (clearing the old level's save path) so subsequent edits target the new level and worlds
/// converge.
#[test]
fn coedit_host_level_switch_updates_document_pushes_snapshot_and_updates_guest_open_level() {
    use std::path::PathBuf;

    use regia_scene::prelude::{LevelMember, Transform};
    use serde_json::json;

    use crate::command::EditorCommand as _;

    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();

    // Both start on level A with a save path and one entity, undo stack clean (`state_id == 0`).
    let open_a = crate::level_io::new_level(host.app.world_mut());
    let level_a = open_a.id;
    let path_a = PathBuf::from("level_a.level.ron");
    let ent_a = Guid::new_random();
    {
        let world = host.app.world_mut();
        world.insert_resource(crate::level_io::OpenLevel {
            id: level_a,
            path: Some(path_a.clone()),
        });
        let mut spawn = coedit_spawn_command(world, ent_a, "LevelAEntity", Transform::default());
        spawn.apply(world);
        let entity = coedit_entity(world, ent_a).expect("ent_a");
        world.entity_mut(entity).insert(LevelMember::from_level(level_a));
        crate::level_io::reset_edit_state(world);
    }
    guest.app.world_mut().insert_resource(crate::level_io::OpenLevel {
        id: level_a,
        path: Some(path_a.clone()),
    });
    assert_eq!(
        host.app
            .world()
            .resource::<crate::command::UndoStack>()
            .state_id(),
        0
    );

    let (_, mut clock) = coedit_session(&mut host, &mut guest);
    assert!(coedit_entity(guest.app.world_mut(), ent_a).is_some());
    assert_eq!(
        guest.app.world().resource::<crate::level_io::OpenLevel>().id,
        level_a
    );
    assert_eq!(
        guest.app.world().resource::<crate::level_io::OpenLevel>().path,
        Some(path_a.clone()),
        "same-level initial snapshot preserves the guest's save path"
    );

    // Part A: Host has not edited (`state_id == 0`) and switches to level B (`state_id` stays 0).
    let open_b = crate::level_io::new_level(host.app.world_mut());
    let level_b = open_b.id;
    assert_ne!(level_b, level_a);
    {
        let world = host.app.world_mut();
        world.insert_resource(open_b);
        crate::level_io::reset_edit_state(world);
    }
    assert_eq!(
        host.app
            .world()
            .resource::<crate::command::UndoStack>()
            .state_id(),
        0,
        "state_id stayed 0 across the level switch"
    );
    assert!(coedit_entity(host.app.world_mut(), ent_a).is_none());

    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_entity(g.app.world_mut(), ent_a).is_none()
                && g.app.world().resource::<crate::level_io::OpenLevel>().id == level_b
                && coedit_digest(h.app.world_mut()) == coedit_digest(g.app.world_mut())
        }),
        "guest did not receive level B snapshot when host state_id stayed 0"
    );
    assert_eq!(
        guest.app.world().resource::<crate::level_io::OpenLevel>().path,
        None,
        "switching to level B clears level A's save path so Save cannot overwrite level A"
    );
    let host_doc = match host.app.world().resource::<coedit::CoeditSession>() {
        coedit::CoeditSession::Host { host, .. } => host.document().clone(),
        coedit::CoeditSession::Client { .. } => unreachable!(),
    };
    let guest_doc = match guest.app.world().resource::<coedit::CoeditSession>() {
        coedit::CoeditSession::Client { client, .. } => client.document().clone(),
        coedit::CoeditSession::Host { .. } => unreachable!(),
    };
    assert_eq!(host_doc.level, level_b.to_string());
    assert_eq!(guest_doc.level, level_b.to_string());

    // Host creates an entity on level B; both sides commit and converge on level B only.
    let spawned_b = host
        .call("editor.spawn", json!({"name":"LevelBEntity"}))
        .expect("spawn in level B");
    let ent_b: Guid = serde_json::from_value(spawned_b["guid"].clone()).expect("guid");
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_entity(g.app.world_mut(), ent_b).is_some()
                && coedit_entity(g.app.world_mut(), ent_a).is_none()
                && coedit_digest(h.app.world_mut()) == coedit_digest(g.app.world_mut())
        }),
        "spawn on level B did not converge"
    );

    // Part B: Host now has edits (`state_id > 0`) and switches to level C.
    assert_ne!(
        host.app
            .world()
            .resource::<crate::command::UndoStack>()
            .state_id(),
        0
    );
    {
        let world = host.app.world_mut();
        let entity = coedit_entity(world, ent_b).expect("ent_b");
        world.entity_mut(entity).insert(LevelMember::from_level(level_b));
    }
    let open_c = crate::level_io::new_level(host.app.world_mut());
    let level_c = open_c.id;
    assert_ne!(level_c, level_b);
    {
        let world = host.app.world_mut();
        world.insert_resource(open_c);
        crate::level_io::reset_edit_state(world);
    }
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_entity(g.app.world_mut(), ent_b).is_none()
                && g.app.world().resource::<crate::level_io::OpenLevel>().id == level_c
                && coedit_digest(h.app.world_mut()) == coedit_digest(g.app.world_mut())
        }),
        "guest did not switch to level C after host had prior edits"
    );
    assert_eq!(
        guest.app.world().resource::<crate::level_io::OpenLevel>().path,
        None
    );

    // Guest edits on level C succeed against the updated session document.
    let spawned_c = guest
        .call("editor.spawn", json!({"name":"LevelCEntity"}))
        .expect("guest spawn in level C");
    let ent_c: Guid = serde_json::from_value(spawned_c["guid"].clone()).expect("guid");
    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_entity(h.app.world_mut(), ent_c).is_some()
                && coedit_entity(g.app.world_mut(), ent_c).is_some()
                && coedit_digest(h.app.world_mut()) == coedit_digest(g.app.world_mut())
        }),
        "guest spawn on level C did not commit and converge"
    );

    host.call("editor.collab_leave", json!({})).expect("leave");
}

/// Switching levels locally on a participant (even with `UndoStack::state_id() == 0`) is caught as
/// an outside change and put back from the host's snapshot, restoring both the entities and
/// `OpenLevel`.
#[test]
fn coedit_guest_local_level_switch_with_zero_state_id_reverts_to_host_level() {
    use regia_scene::prelude::{LevelMember, Transform};
    use serde_json::json;

    use crate::command::EditorCommand as _;

    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();

    let open_a = crate::level_io::new_level(host.app.world_mut());
    let level_a = open_a.id;
    let ent_a = Guid::new_random();
    {
        let world = host.app.world_mut();
        world.insert_resource(open_a);
        let mut spawn = coedit_spawn_command(world, ent_a, "HostA", Transform::default());
        spawn.apply(world);
        let entity = coedit_entity(world, ent_a).expect("ent_a");
        world.entity_mut(entity).insert(LevelMember::from_level(level_a));
        crate::level_io::reset_edit_state(world);
    }

    let (_, mut clock) = coedit_session(&mut host, &mut guest);
    assert_eq!(
        guest.app.world().resource::<crate::level_io::OpenLevel>().id,
        level_a
    );
    assert!(coedit_entity(guest.app.world_mut(), ent_a).is_some());

    // Guest opens another level locally with state_id staying 0.
    let open_other = crate::level_io::new_level(guest.app.world_mut());
    let level_other = open_other.id;
    assert_ne!(level_other, level_a);
    {
        let world = guest.app.world_mut();
        world.insert_resource(open_other);
        crate::level_io::reset_edit_state(world);
    }
    assert_eq!(
        guest
            .app
            .world()
            .resource::<crate::command::UndoStack>()
            .state_id(),
        0
    );

    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_status(g)["unreplicated_edits"] == 1
                && g.app.world().resource::<crate::level_io::OpenLevel>().id == level_a
                && coedit_entity(g.app.world_mut(), ent_a).is_some()
                && coedit_digest(h.app.world_mut()) == coedit_digest(g.app.world_mut())
        }),
        "guest local level switch was not reverted to host level: {}",
        coedit_status(&mut guest)
    );
    host.call("editor.collab_leave", json!({})).expect("leave");
}

/// A participant that switches levels and then calls a routed edit (`editor.spawn`) before the
/// next pump must still be put back on the host level. The routed call records the undo state
/// only; it must not mark the switched level as already handled, or the pump skips the snapshot
/// and later commits apply onto the wrong level.
#[test]
fn coedit_guest_level_switch_then_routed_spawn_before_pump_reverts_to_host_level() {
    use regia_scene::prelude::{LevelMember, Transform};
    use serde_json::json;

    use crate::command::EditorCommand as _;

    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();

    let open_a = crate::level_io::new_level(host.app.world_mut());
    let level_a = open_a.id;
    let ent_a = Guid::new_random();
    {
        let world = host.app.world_mut();
        world.insert_resource(open_a);
        let mut spawn = coedit_spawn_command(world, ent_a, "HostA", Transform::default());
        spawn.apply(world);
        let entity = coedit_entity(world, ent_a).expect("ent_a");
        world.entity_mut(entity).insert(LevelMember::from_level(level_a));
        crate::level_io::reset_edit_state(world);
    }

    let (_, mut clock) = coedit_session(&mut host, &mut guest);
    assert_eq!(
        guest.app.world().resource::<crate::level_io::OpenLevel>().id,
        level_a
    );
    assert!(coedit_entity(guest.app.world_mut(), ent_a).is_some());

    // Same outside-channel switch as `editor.open_level`: `OpenLevel` and the saved entities are
    // replaced and `UndoStack::state_id` stays 0. A snapshot's entities are not level members, so
    // `new_level` does not unload them; drop them here. No pump runs between this and the spawn.
    let open_other = crate::level_io::new_level(guest.app.world_mut());
    let level_other = open_other.id;
    assert_ne!(level_other, level_a);
    {
        let world = guest.app.world_mut();
        let doomed: Vec<Entity> = world
            .query::<(Entity, &EntityGuid)>()
            .iter(world)
            .map(|(entity, _)| entity)
            .collect();
        for entity in doomed {
            let _ = world.despawn(entity);
        }
        world.insert_resource(open_other);
        crate::level_io::reset_edit_state(world);
    }
    assert_eq!(
        guest
            .app
            .world()
            .resource::<crate::command::UndoStack>()
            .state_id(),
        0
    );
    assert!(coedit_entity(guest.app.world_mut(), ent_a).is_none());

    let spawned = guest
        .call("editor.spawn", json!({"name":"SwitchedLevelEntity"}))
        .expect("spawn after the level switch, before the next pump");
    assert_eq!(spawned["pending"], json!(true));
    assert_eq!(
        guest.app.world().resource::<crate::level_io::OpenLevel>().id,
        level_other,
        "the routed spawn runs before the pump and must not itself restore the host level"
    );

    assert!(
        coedit_rounds(&mut host, &mut guest, &mut clock, |h, g| {
            coedit_status(g)["unreplicated_edits"] == 1
                && g.app.world().resource::<crate::level_io::OpenLevel>().id == level_a
                && coedit_entity(g.app.world_mut(), ent_a).is_some()
                && coedit_digest(h.app.world_mut()) == coedit_digest(g.app.world_mut())
        }),
        "guest level switch followed by a routed spawn was not reverted to the host level: {}",
        coedit_status(&mut guest)
    );
    host.call("editor.collab_leave", json!({})).expect("leave");
}

#[test]
fn rv2_port_zero_reserves_both_protocols_before_first_tick() {
    let mut editor = Dispatcher::new();
    let hosted = editor
        .call(
            "editor.collab_host",
            serde_json::json!({
                "address": "127.0.0.1:0", "name": "Host"
            }),
        )
        .expect("host");
    let address: std::net::SocketAddr = hosted["address"]
        .as_str()
        .expect("address")
        .parse()
        .expect("socket");
    assert!(
        std::net::TcpListener::bind(address).is_err(),
        "TCP reserved before publishing address"
    );
    assert!(
        std::net::UdpSocket::bind(address).is_err(),
        "UDP reserved before publishing address"
    );
    editor
        .call("editor.collab_leave", serde_json::json!({}))
        .expect("leave");
}

#[test]
fn rv2_leave_before_first_tick_releases_edit_listener() {
    let mut editor = Dispatcher::new();
    let hosted = editor
        .call(
            "editor.collab_host",
            serde_json::json!({
                "address": "127.0.0.1:0", "name": "Host"
            }),
        )
        .expect("host");
    let address: std::net::SocketAddr = hosted["address"]
        .as_str()
        .expect("address")
        .parse()
        .expect("socket");
    editor
        .call("editor.collab_leave", serde_json::json!({}))
        .expect("leave");
    let _tcp = std::net::TcpListener::bind(address).expect("leave releases reserved TCP listener");
    let _udp = std::net::UdpSocket::bind(address).expect("leave releases presence socket");
}

#[test]
fn rv2_ephemeral_presence_address_keeps_ipv6_scope_and_flow() {
    use std::net::{Ipv6Addr, SocketAddrV6};
    let requested = SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
        0,
        17,
        9,
    ));
    assert_eq!(
        agent::ephemeral_presence_address(requested, 34567),
        SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            34567,
            17,
            9,
        )),
        "changing the port retains IPv6 routing information"
    );
    assert_eq!(
        agent::ephemeral_presence_address("127.0.0.1:0".parse().expect("IPv4"), 34567),
        "127.0.0.1:34567".parse().expect("IPv4 with port")
    );
}

#[test]
fn reconcile_ui_lock_badge_inspector_notice_and_soft_silhouette() {
    use crate::picking::IdBuffer;
    use crate::render::{PaneFrame, PaneInfo};
    use crate::views::ViewCamera;

    let mut host = Dispatcher::new();
    let mut guest = Dispatcher::new();
    let (_, mut clock) = coedit_session(&mut host, &mut guest);
    let spawned = host
        .call("editor.spawn", serde_json::json!({"name": "Leased"}))
        .expect("spawn");
    let guid: Guid = serde_json::from_value(spawned["guid"].clone()).expect("guid");
    assert!(coedit_rounds(&mut host, &mut guest, &mut clock, |_, g| {
        coedit_status(g)["sequence"] == 1
    }));
    let guest_entity = coedit_entity(guest.app.world_mut(), guid).expect("guest entity");
    let host_entity = coedit_entity(host.app.world_mut(), guid).expect("host entity");

    // Host owns the spawn lease: guest sees the Inspector lock notice, host does not.
    assert!(inspector_lock_notice(host.app.world(), host_entity).is_none());
    let notice = inspector_lock_notice(guest.app.world(), guest_entity).expect("guest sees host lock");
    assert!(notice.contains("Host") && notice.contains('1'), "{notice}");

    // Viewport soft silhouette tints the leased entity on the guest.
    let base = egui::ColorImage::filled([9, 9], egui::Color32::from_rgba_unmultiplied(40, 40, 40, 255));
    let make_frame = || PaneFrame {
        image: base.clone(),
        view: ViewCamera::of(ViewKind::Perspective, &EditorCamera::default()),
        ids: Some(IdBuffer {
            width: 9,
            height: 9,
            ids: vec![1; 81],
            distance: vec![1.0; 81],
            entities: vec![guest_entity],
        }),
        info: PaneInfo::default(),
    };
    let mut tinted = make_frame();
    indicators::paint(&mut tinted, guest.app.world());
    assert_ne!(
        tinted.image.pixels[40], base.pixels[40],
        "remote lease tints the viewport silhouette"
    );

    // Host releases the lease: guest lock notice and viewport tint clear.
    host.call("editor.collab_lock", serde_json::json!({"action": "release_all"}))
        .expect("release");
    assert!(coedit_rounds(&mut host, &mut guest, &mut clock, |_, g| {
        inspector_lock_notice(g.app.world(), guest_entity).is_none()
    }));
    let mut clean = make_frame();
    indicators::paint(&mut clean, guest.app.world());
    assert_eq!(
        clean.image.pixels[40], base.pixels[40],
        "no tint after lease release"
    );
    host.call("editor.collab_leave", serde_json::json!({}))
        .expect("leave");
}
