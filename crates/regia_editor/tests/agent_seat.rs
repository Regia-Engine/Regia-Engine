// SPDX-License-Identifier: MPL-2.0
//! Project seat controls through the installed protocol and headless panel.
use regia_ecs::prelude::*;
use serde_json::{Value, json};

fn world(seat: Option<&str>) -> (World, std::path::PathBuf) {
    let root = regia_test_utils::unique_temp_dir("agent-seat");
    std::fs::create_dir_all(&root).expect("project directory");
    let agent = seat.map_or(String::new(), |s| format!("\n[agent]\nseat = {s:?}\n"));
    std::fs::write(
        root.join("Regia.toml"),
        format!("[project]\nname = \"Seat\"\n{agent}"),
    )
    .expect("manifest");
    let mut world = World::new();
    world.insert_resource(regia_app::prelude::Time::default());
    world.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    regia_editor::agent_ext::install(&mut world);
    (world, root)
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match regia_agent::call_local(world, method, params, None) {
        regia_agent::LocalReply::Done(result) => result,
        regia_agent::LocalReply::Pending(_) => panic!("unexpected deferred reply"),
    }
}

fn texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
    match shape {
        egui::epaint::Shape::Text(text) => out.push(text.galley.text().to_owned()),
        egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
        _ => {}
    }
}

#[test]
fn seat_missing_defaults_assist() {
    let (mut world, root) = world(None);
    assert_eq!(
        call(&mut world, "project.seat", json!({})).expect("seat")["seat"],
        "assist"
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn seat_set_raise_refused_seat_owner_only() {
    let (mut world, root) = world(Some("drive"));
    assert_eq!(
        call(&mut world, "project.seat_set", json!({"seat":"assist"})).expect("lower")["seat"],
        "assist"
    );
    let error = call(&mut world, "project.seat_set", json!({"seat":"drive"})).expect_err("cannot raise");
    assert_eq!(error.data.expect("detail")["code"], "seat_owner_only");
    assert_eq!(
        call(&mut world, "project.seat_set", json!({"seat":"off"})).expect("lower")["seat"],
        "off"
    );
    let error = call(&mut world, "project.seat_set", json!({"seat":"pilot"})).expect_err("unknown seat");
    assert_eq!(error.data.expect("detail")["code"], "seat_invalid");
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn seat_off_hides_agent_panel() {
    let (mut world, root) = world(Some("off"));
    call(
        &mut world,
        "editor.notifications_post",
        json!({"text":"Seat suggestion", "source":"agent"}),
    )
    .expect("suggestion");
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(Default::default(), |ui| {
        regia_editor::agent_panel::panel(ui, &mut world);
        regia_editor::notifications::frame_ui(ui.ctx(), &mut world, 20.0);
    });
    output.textures_delta.clear();
    let mut labels = Vec::new();
    for shape in output.shapes {
        texts(&shape.shape, &mut labels);
    }
    assert!(
        !labels.iter().any(|text| text.contains("Agent commands")),
        "off panel: {labels:?}"
    );
    assert!(
        !labels.iter().any(|text| text.contains("Seat suggestion")),
        "off suggestions: {labels:?}"
    );
    let actions = call(&mut world, "editor.actions", json!({})).expect("actions");
    assert!(
        !actions.to_string().contains("agent_panel.rs"),
        "off panel controls: {actions}"
    );
    assert!(
        !actions.to_string().contains("window.agent"),
        "off actions: {actions}"
    );
    assert!(
        call(&mut world, "agent.hello", json!({})).is_ok(),
        "maker automation still works"
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

struct Connected {
    app: regia_app::prelude::App,
    root: std::path::PathBuf,
    inbox: crossbeam_channel::Receiver<regia_agent::server::Inbound>,
    client: Option<regia_agent::client::Client>,
    local_inbox: crossbeam_channel::Receiver<regia_agent::server::Inbound>,
}
impl Connected {
    fn new(seat: &str, assistant: bool) -> Self {
        use regia_app::prelude::*;
        let root = regia_test_utils::unique_temp_dir("seat-connection");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(
            root.join("Regia.toml"),
            format!("[project]\nname=\"Seat\"\n[agent]\nseat={seat:?}\n"),
        )
        .expect("manifest");
        let dir = regia_agent::endpoint::agent_dir(&root);
        std::fs::create_dir_all(&dir).expect("agent dir");
        std::fs::write(dir.join("assistant-token"), "assistant-fixture").expect("credential");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.clone()),
        });
        app.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.finish_plugins();
        regia_editor::agent_ext::install(app.world_mut());
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions
            .config
            .permissions
            .extend(["tools".into(), "build".into(), "review".into()]);
        permissions.config.rate_limit_per_second = 10_000;
        app.insert_resource(permissions);
        let (endpoint, maker) = regia_agent::endpoint::read(&dir).expect("endpoint");
        let client = regia_agent::client::Client::connect(
            &endpoint.url,
            if assistant { "assistant-fixture" } else { &maker },
        )
        .expect("authenticated connection");
        let inbox = app.world().resource::<regia_agent::AgentInbox>().0.clone();
        let local_inbox = app
            .world()
            .get_resource::<regia_agent::local::LocalServer>()
            .map_or_else(crossbeam_channel::never, |server| server.inbox.clone());
        Self {
            app,
            root,
            inbox,
            client: Some(client),
            local_inbox,
        }
    }
    fn call(&mut self, method: &str, params: Value) -> Result<Value, regia_agent::client::ClientError> {
        let mut client = self.client.take().expect("client");
        let method = method.to_owned();
        let (done, answer) = crossbeam_channel::bounded(1);
        let thread = std::thread::spawn(move || {
            let result = client.call(&method, params);
            done.send((client, result)).expect("completion");
        });
        let result = loop {
            crossbeam_channel::select! {
                recv(answer) -> result => break result.expect("reply"),
                recv(self.inbox) -> inbound => {
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    tx.send(inbound.expect("inbound")).expect("forward");
                    self.app.insert_resource(regia_agent::AgentInbox(rx));
                    self.app.update();
                },
                recv(self.local_inbox) -> inbound => {
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    tx.send(inbound.expect("local inbound")).expect("forward");
                    self.app.insert_resource(regia_agent::AgentInbox(rx));
                    self.app.update();
                },
                default(std::time::Duration::from_secs(90)) => panic!("protocol hang"),
            }
        };
        thread.join().expect("client thread");
        self.client = Some(result.0);
        result.1
    }
}
impl Drop for Connected {
    fn drop(&mut self) {
        self.client.take();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
fn rpc_code(result: Result<Value, regia_agent::client::ClientError>) -> String {
    match result.expect_err("refused") {
        regia_agent::client::ClientError::Rpc(error) => error.data.expect("data")["code"]
            .as_str()
            .expect("code")
            .to_owned(),
        other => panic!("unexpected transport error: {other}"),
    }
}
#[test]
fn seat_off_client_notification() {
    let mut c = Connected::new("off", true);
    let event = c
        .inbox
        .recv_timeout(std::time::Duration::from_secs(90))
        .expect("connection event without a request");
    let (tx, rx) = crossbeam_channel::bounded(1);
    tx.send(event).expect("event");
    c.app.insert_resource(regia_agent::AgentInbox(rx));
    c.app.update();
    let initial =
        call(c.app.world_mut(), "editor.notifications", json!({})).expect("connection notification");
    assert!(initial.to_string().contains("Disconnect"), "{initial}");
    assert_eq!(rpc_code(c.call("scene.query_entities", json!({}))), "seat_off");
    assert_eq!(rpc_code(c.call("scene.query_entities", json!({}))), "seat_off");
    assert_eq!(
        rpc_code(c.call("project.seat_set", json!({"seat":"drive"}))),
        "seat_owner_only"
    );
    assert_eq!(
        rpc_code(c.call("project.seat_set", json!({"seat":"pilot"}))),
        "seat_invalid"
    );
    let notes = call(c.app.world_mut(), "editor.notifications", json!({})).expect("notifications");
    let text = notes.to_string();
    assert!(
        text.contains("Disconnect") && text.contains("Allow for this session"),
        "{notes}"
    );
    assert_eq!(text.matches("An agent client connected").count(), 1, "{notes}");
    let sessions = call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({"action":"list"}),
    )
    .expect("sessions");
    let id = sessions["sessions"][0]["id"].clone();
    call(
        c.app.world_mut(),
        "editor.seat_client",
        json!({"session":id, "action":"allow"}),
    )
    .expect("allow");
    assert!(c.call("scene.query_entities", json!({})).is_ok());
    let proposal = c
        .call("editor.spawn", json!({"name":"Allowed proposal"}))
        .expect("proposal");
    assert_eq!(proposal["staged"], true);
    let actions = call(c.app.world_mut(), "editor.actions", json!({})).expect("actions");
    assert!(actions.to_string().contains("agent_changes.session_accept"));
    call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({
            "action":"staged", "session":proposal["session"], "approve":true
        }),
    )
    .expect("maker accepts allowed session proposal");
    assert_eq!(
        call(c.app.world_mut(), "editor.undo", json!({})).expect("undo")["undone"],
        true
    );
    assert_eq!(
        call(c.app.world_mut(), "project.seat", json!({})).expect("seat")["seat"],
        "off"
    );
}
#[test]
fn assistant_class_cannot_be_raised_by_request_labels() {
    let mut c = Connected::new("assist", true);
    let _ = c.call(
        "agent.hello",
        json!({"client":"maker", "class":"project", "role":"owner", "seat":"drive"}),
    );
    assert_eq!(
        rpc_code(c.call("project.seat_set", json!({"seat":"drive"}))),
        "seat_owner_only"
    );
    // A label is not a parameter of the method: the call is refused before the seat is looked at.
    assert!(
        c.call("project.seat_set", json!({"seat":"drive", "class":"project"}))
            .is_err()
    );
    assert_eq!(
        call(c.app.world_mut(), "project.seat", json!({})).expect("seat")["seat"],
        "assist"
    );
    let before = call(c.app.world_mut(), "editor.agent_changes_state", json!({}));
    let staged = c
        .call("editor.spawn", json!({"name":"Proposal", "class":"project"}))
        .expect("proposal");
    assert_eq!(staged["staged"], true, "{staged}; before={before:?}");
}
#[test]
fn assist_permission_table_refuses_history_disk_and_non_editor_mutations() {
    let mut c = Connected::new("assist", true);
    for method in ["editor.undo", "editor.redo", "editor.save", "scene.spawn"] {
        assert_eq!(
            rpc_code(c.call(method, json!({}))),
            "seat_staging_unsupported",
            "{method}"
        );
    }
    assert!(c.call("scene.query_entities", json!({})).is_ok());
    assert!(
        c.call(
            "editor.notifications_post",
            json!({"text":"Review this proposal"})
        )
        .is_ok()
    );
}
#[test]
fn maker_local_tools_remain_available_while_off() {
    let (mut world, root) = world(Some("off"));
    assert!(call(&mut world, "agent.hello", json!({})).is_ok());
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn assist_permission_table_build_tools_and_review_are_refused() {
    let mut c = Connected::new("assist", true);
    assert_eq!(
        rpc_code(c.call("plugin.enable", json!({"id":"fixture"}))),
        "seat_permission_denied"
    );
    assert_eq!(
        rpc_code(c.call(
            "editor.agent_sessions",
            json!({"action":"start","command":"fixture"})
        )),
        "session_owner_only"
    );
    assert_eq!(
        rpc_code(c.call("review.accept", json!({"all":true}))),
        "session_owner_only"
    );
    assert!(c.call("review.reject", json!({"all":true})).is_ok());
}
#[test]
fn drive_applies_editor_edits_and_lists_them_in_agent_changes() {
    let mut c = Connected::new("drive", true);
    let reply = c.call("editor.spawn", json!({"name":"Driven"})).expect("applied");
    assert!(reply["entity"].is_u64(), "{reply}");
    let changes = call(c.app.world_mut(), "editor.agent_changes_state", json!({})).expect("changes");
    assert!(
        changes["applied"].to_string().contains("editor.spawn"),
        "{changes}"
    );
    let actions = call(
        c.app.world_mut(),
        "editor.actions",
        json!({"panel":"agent_changes"}),
    )
    .expect("actions");
    assert!(actions.to_string().contains("editor.save"), "{actions}");
    let undo = c.call("editor.undo", json!({})).expect("undo");
    assert_eq!(undo["undone"], true, "{undo}");
    c.call(
        "editor.create_asset",
        json!({"kind":"folder", "path":"assets/driven"}),
    )
    .expect("applied asset edit");
    let changes = call(c.app.world_mut(), "editor.agent_changes_state", json!({})).expect("changes");
    assert!(
        changes["applied"].to_string().contains("editor.create_asset"),
        "{changes}"
    );
    c.call("editor.undo", json!({})).expect("undo asset");
    assert!(!c.root.join("assets/driven").exists());
    c.call("editor.redo", json!({})).expect("redo asset");
    assert!(c.root.join("assets/driven").is_dir());
}
#[test]
fn assist_suggestions_have_an_optional_show_me_action() {
    let mut c = Connected::new("assist", true);
    let entity = c.app.world_mut().spawn_empty().id();
    let note = c
        .call(
            "editor.notifications_post",
            json!({"text":"Check selection", "show_me":{"entity":entity.to_bits()}}),
        )
        .expect("suggestion");
    let notes = call(c.app.world_mut(), "editor.notifications", json!({})).expect("notifications");
    assert!(notes.to_string().contains("Show me"), "{note}: {notes}");
}

#[test]
fn assist_permission_table_play_and_file_proposals_run_directly() {
    let mut c = Connected::new("assist", true);
    let play = c.call("editor.play", json!({})).expect("play directly");
    assert!(play.get("staged").is_none(), "{play}");
    let proposed = c
        .call(
            "review.propose",
            json!({"changes":[{"path":"notes.txt", "text":"Review this"}], "reason":"Example"}),
        )
        .expect("file proposal");
    assert!(proposed["set"].is_u64(), "{proposed}");
    assert!(!c.root.join("notes.txt").exists());
}
#[test]
fn assist_ceiling_never_grants_a_profile_permission() {
    let mut c = Connected::new("assist", true);
    c.app
        .world_mut()
        .resource_mut::<regia_agent::AgentPermissions>()
        .config
        .read_only = true;
    let refused = c.call("editor.spawn", json!({"name":"Denied"}));
    assert!(refused.is_err(), "read-only profile must refuse, not queue");
    let changes = call(c.app.world_mut(), "editor.agent_changes_state", json!({})).expect("changes");
    assert_eq!(changes["proposals"].as_array().map(Vec::len), Some(0));
}

#[test]
fn assist_assets_are_staged_and_maker_approval_applies_scene_proposals() {
    let mut c = Connected::new("assist", true);
    let asset = c
        .call(
            "editor.create_asset",
            json!({"kind":"folder", "path":"assets/proposed"}),
        )
        .expect("asset proposal");
    assert_eq!(asset["staged"], true, "{asset}");
    assert!(!c.root.join("assets/proposed").exists());
    let spawn = c
        .call("editor.spawn", json!({"name":"Approved"}))
        .expect("scene proposal");
    let state = call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({"action":"staged", "session":spawn["session"], "items":[spawn["staged_id"]], "approve":true}),
    )
    .expect("maker approval");
    assert_eq!(state["staged"].as_array().map(Vec::len), Some(1));
    let applied = call(c.app.world_mut(), "editor.agent_changes_state", json!({})).expect("changes");
    assert!(
        applied["applied"].to_string().contains("editor.spawn"),
        "{applied}"
    );
    call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({"action":"staged", "session":asset["session"], "items":[asset["staged_id"]], "approve":true}),
    )
    .expect("approve asset");
    assert!(c.root.join("assets/proposed").is_dir());
    call(c.app.world_mut(), "editor.undo", json!({})).expect("undo approved asset");
    assert!(!c.root.join("assets/proposed").exists());
}

#[test]
fn disconnect_closes_an_off_seat_connection() {
    let mut c = Connected::new("off", true);
    assert_eq!(rpc_code(c.call("scene.query_entities", json!({}))), "seat_off");
    let sessions = call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({"action":"list"}),
    )
    .expect("sessions");
    call(
        c.app.world_mut(),
        "editor.seat_client",
        json!({"session":sessions["sessions"][0]["id"], "action":"disconnect"}),
    )
    .expect("disconnect");
    assert!(c.call("scene.query_entities", json!({})).is_err());
}

#[test]
fn off_seat_connections_have_separate_notification_controls() {
    let mut c = Connected::new("off", true);
    assert_eq!(rpc_code(c.call("scene.query_entities", json!({}))), "seat_off");
    let (endpoint, _) =
        regia_agent::endpoint::read(&regia_agent::endpoint::agent_dir(&c.root)).expect("endpoint");
    let second =
        regia_agent::client::Client::connect(&endpoint.url, "assistant-fixture").expect("second assistant");
    let _first = c.client.replace(second);
    assert_eq!(rpc_code(c.call("scene.query_entities", json!({}))), "seat_off");
    let notes = call(c.app.world_mut(), "editor.notifications", json!({})).expect("notifications");
    assert_eq!(
        notes.to_string().matches("An agent client connected").count(),
        2,
        "{notes}"
    );
}

#[test]
fn suggestion_show_me_opens_a_panel_after_the_maker_clicks() {
    use regia_editor::editor_layout::{LayoutRequest, LayoutRequests};
    use regia_editor::shell::Panel;
    let mut c = Connected::new("assist", true);
    let note = c
        .call(
            "editor.notifications_post",
            json!({
                "text":"Inspect the selection", "show_me":{"panel":"inspector"}
            }),
        )
        .expect("panel suggestion");
    assert!(c.app.world().get_resource::<LayoutRequests>().is_none());
    call(
        c.app.world_mut(),
        "editor.notifications_action",
        json!({"id":note["id"], "action":"show_me"}),
    )
    .expect("maker clicks");
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(Default::default(), |ui| {
        regia_editor::notifications::frame_ui(ui.ctx(), c.app.world_mut(), 20.0);
    });
    output.textures_delta.clear();
    assert!(
        c.app
            .world()
            .resource::<LayoutRequests>()
            .pending
            .contains(&LayoutRequest::Open(Panel::Inspector))
    );
}

#[test]
fn outside_session_tracks_maker_seat_changes_and_explicit_propose() {
    let mut c = Connected::new("assist", true);
    let proposed = c
        .call("editor.spawn", json!({"name":"Before"}))
        .expect("proposal");
    assert_eq!(proposed["staged"], true);
    regia_test_utils::write_atomic(&c.root.join("Regia.toml"), b"[agent]\nseat=\"drive\"\n")
        .expect("maker changes seat");
    let applied = c.call("editor.spawn", json!({"name":"After"})).expect("applied");
    assert!(applied["entity"].is_u64(), "{applied}");
    call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({
            "action":"mode", "session":proposed["session"], "mode":"propose"
        }),
    )
    .expect("maker selects Propose");
    let staged = c
        .call("editor.spawn", json!({"name":"Narrower"}))
        .expect("proposal");
    assert_eq!(staged["staged"], true);
}

#[test]
fn seat_panel_modes_and_driving_badge_follow_the_ceiling() {
    for (seat, driving) in [("assist", false), ("drive", true)] {
        let mut c = Connected::new(seat, true);
        c.call("scene.query_entities", json!({}))
            .expect("connection registered");
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            regia_editor::agent_panel::panel(ui, c.app.world_mut());
            regia_editor::shell_status::indicators(ui, c.app.world_mut());
        });
        output.textures_delta.clear();
        let mut labels = Vec::new();
        for shape in output.shapes {
            texts(&shape.shape, &mut labels);
        }
        assert!(labels.iter().any(|s| s == "Propose"), "{seat}: {labels:?}");
        assert_eq!(labels.iter().any(|s| s == "Act"), driving, "{seat}: {labels:?}");
        assert_eq!(
            labels.iter().any(|s| s == "Driving"),
            driving,
            "{seat}: {labels:?}"
        );
    }
}

#[test]
fn lowering_cancels_proposals_and_session_allowance() {
    let mut c = Connected::new("drive", true);
    c.call("scene.query_entities", json!({})).expect("connected");
    let sessions = call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({"action":"list"}),
    )
    .expect("sessions");
    let id = sessions["sessions"][0]["id"].clone();
    call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({"action":"mode", "session":id, "mode":"propose"}),
    )
    .expect("propose mode");
    let proposal = c
        .call("editor.spawn", json!({"name":"Cancelled"}))
        .expect("proposal");
    c.call("project.seat_set", json!({"seat":"assist"}))
        .expect("lower immediately");
    assert!(
        call(
            c.app.world_mut(),
            "editor.agent_sessions",
            json!({"action":"staged", "session":proposal["session"], "approve":true})
        )
        .is_err()
    );
    assert_eq!(
        call(c.app.world_mut(), "editor.agent_changes_state", json!({})).expect("changes")["proposals"],
        json!([])
    );
    c.call("project.seat_set", json!({"seat":"off"}))
        .expect("lower off");
    call(
        c.app.world_mut(),
        "editor.seat_client",
        json!({"session":id,"action":"allow"}),
    )
    .expect("allow");
    call(c.app.world_mut(), "project.seat", json!({})).expect("read off");
    let manifest = c.root.join("Regia.toml");
    std::fs::write(&manifest, "[project]\nname='Seat'\n[agent]\nseat='drive'\n").expect("maker raise");
    c.call("project.seat", json!({})).expect("refresh drive");
    c.call("project.seat_set", json!({"seat":"off"}))
        .expect("lower revokes allowance");
    assert_eq!(
        rpc_code(c.call("editor.spawn", json!({"name":"Refused"}))),
        "seat_off"
    );
}

#[test]
fn ordinary_project_token_does_not_claim_automation() {
    let mut c = Connected::new("off", false);
    assert_eq!(
        rpc_code(c.call("scene.query_entities", json!({"automation":true,"class":"maker"}))),
        "seat_off"
    );
}

#[test]
fn ordinary_local_transport_obeys_off_and_posts_a_connection_notice() {
    let mut c = Connected::new("off", false);
    c.client = Some(regia_agent::client::Client::connect_project(&c.root).expect("local token"));
    assert_eq!(
        rpc_code(c.call("editor.spawn", json!({"name":"Refused"}))),
        "seat_off"
    );
    let notes = call(c.app.world_mut(), "editor.notifications", json!({})).expect("notice");
    assert!(notes.to_string().contains("Allow for this session"));
}

#[test]
fn assist_command_wrapper_cannot_run_a_live_edit() {
    let mut c = Connected::new("assist", true);
    assert_eq!(
        rpc_code(c.call("editor.command", json!({"run":"edit.undo"}))),
        "seat_staging_unsupported"
    );
}

#[test]
fn lowering_cancels_file_proposals_before_acceptance() {
    let mut c = Connected::new("assist", true);
    let proposed = c.call("review.propose", json!({"title":"Cancelled file", "reason":"test", "changes":[{"path":"assets/cancelled.txt","text":"cancelled"}]})).expect("proposal");
    assert!(proposed.is_object());
    c.call("project.seat_set", json!({"seat":"off"})).expect("lower");
    let listed = call(c.app.world_mut(), "review.list", json!({"status":"pending"})).expect("list");
    assert!(!listed.to_string().contains("assets/cancelled.txt"), "{listed}");
    assert!(!c.root.join("assets/cancelled.txt").exists());
}

#[test]
fn lowering_cancels_requests_already_in_the_protocol_queue() {
    let (mut world, root) = world(Some("drive"));
    call(&mut world, "project.seat", json!({})).expect("load seat");
    let (send, receive) = crossbeam_channel::bounded(1);
    let (reply, answer) = crossbeam_channel::bounded(1);
    world.insert_resource(regia_agent::AgentInbox(receive));
    send.send(regia_agent::server::Inbound {
        request: regia_agent::protocol::Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "editor.spawn".into(),
            params: json!({"name":"Queued"}),
        },
        reply,
    })
    .expect("queued edit");
    call(&mut world, "project.seat_set", json!({"seat":"assist"})).expect("lower");
    let response = answer.try_recv().expect("queued edit cancelled synchronously");
    assert_eq!(
        response.error.expect("cancelled").data.expect("code")["code"],
        "seat_lowered"
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn created_assets_join_the_shared_undo_history() {
    let (mut world, root) = world(Some("drive"));
    for (kind, path) in [
        ("folder", "assets/folder"),
        ("material", "assets/paint.material.ron"),
    ] {
        call(
            &mut world,
            "editor.create_asset",
            json!({"kind":kind,"path":path}),
        )
        .expect("create");
        let full = root.join(path);
        let original = full.is_file().then(|| std::fs::read(&full).expect("asset bytes"));
        assert!(full.exists());
        let undo = call(&mut world, "editor.undo", json!({})).expect("undo");
        assert_eq!(undo["undone"], true, "{undo}");
        assert!(!full.exists());
        call(&mut world, "editor.redo", json!({})).expect("redo");
        assert!(full.exists());
        if let Some(original) = original {
            assert_eq!(std::fs::read(&full).expect("restored bytes"), original);
        }
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn external_lowering_cancels_the_request_that_observes_it() {
    let mut c = Connected::new("drive", false);
    c.call("scene.query_entities", json!({})).expect("connected read");
    std::fs::write(c.root.join("Regia.toml"), "[agent]\nseat='assist'\n").expect("external lowering");
    assert_eq!(
        rpc_code(c.call("editor.spawn", json!({"name":"Cancelled"}))),
        "seat_lowered"
    );
    let next = c
        .call("editor.spawn", json!({"name":"New proposal"}))
        .expect("new proposal");
    assert_eq!(next["staged"], true, "{next}");
}

#[test]
fn project_open_reloads_the_permission_profile() {
    let (mut world, root) = world(Some("drive"));
    world.insert_resource(regia_agent::AgentPermissions::default());
    let other = regia_test_utils::unique_temp_dir("seat-profile-project");
    std::fs::create_dir_all(other.join(".regia")).expect("state directory");
    std::fs::write(
        other.join("Regia.toml"),
        "[project]\nname='Other'\n[agent]\nseat='drive'\n",
    )
    .expect("manifest");
    std::fs::write(
        other.join(".regia/agent.toml"),
        "read_only=true\npermissions=['read']\n",
    )
    .expect("profile");
    let (reply, answer) = crossbeam_channel::bounded(1);
    regia_agent::process_hosted_request(
        &mut world,
        regia_agent::scope::ScopedInbound {
            request: regia_agent::protocol::Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: "editor.open_project".into(),
                params: json!({"path":other}),
            },
            reply,
            scope: std::sync::Arc::new(regia_agent::scope::ToolScope::new(
                "project switch",
                [regia_agent::schema::Permission::EditScene],
                vec!["*".into()],
            )),
        },
        None,
        |_| Ok(()),
    );
    let opened = answer.try_recv().expect("open response");
    assert!(opened.error.is_none(), "{opened:?}");
    assert!(world.resource::<regia_agent::AgentPermissions>().config.read_only);
    std::fs::remove_dir_all(root).expect("cleanup");
    std::fs::remove_dir_all(other).expect("cleanup");
}

#[test]
fn project_switch_requires_a_fresh_outside_session_and_reconnect_uses_destination_seat() {
    for local in [false, true] {
        let mut c = Connected::new("assist", false);
        if local {
            c.client = Some(regia_agent::client::Client::connect_project(&c.root).expect("local connection"));
        }
        let proposed = c
            .call("editor.spawn", json!({"name":"Old proposal"}))
            .expect("proposal");
        assert_eq!(proposed["staged"], true);
        let other = regia_test_utils::unique_temp_dir("seat-reconnect-project");
        std::fs::write(
            other.join("Regia.toml"),
            "[project]\nname='Other'\n[agent]\nseat='drive'\n",
        )
        .expect("manifest");
        regia_editor::project::open_project(c.app.world_mut(), &other).expect("maker opens destination");
        let changes = call(c.app.world_mut(), "editor.agent_changes_state", json!({})).expect("changes");
        assert_eq!(
            changes["proposals"].as_array().expect("proposals").len(),
            0,
            "old proposals cannot cross projects"
        );
        assert_eq!(
            rpc_code(c.call("editor.spawn", json!({"name":"Old connection"}))),
            "session_stopped"
        );
        let (endpoint, token) =
            regia_agent::endpoint::read(&regia_agent::endpoint::agent_dir(&c.root)).expect("endpoint");
        c.client = Some(if local {
            regia_agent::client::Client::connect_project(&c.root).expect("local reconnect")
        } else {
            regia_agent::client::Client::connect(&endpoint.url, &token).expect("WebSocket reconnect")
        });
        let applied = c
            .call("editor.spawn", json!({"name":"Destination entity"}))
            .expect("destination Drive edit");
        assert!(applied["entity"].is_number(), "{applied}");
        assert_ne!(applied["staged"], true);
        let state =
            call(c.app.world_mut(), "editor.agent_changes_state", json!({})).expect("applied changes");
        assert!(
            state["applied"]
                .as_array()
                .expect("applied")
                .iter()
                .any(|v| v.to_string().contains("editor.spawn")),
            "{state}"
        );
        std::fs::remove_dir_all(other).expect("cleanup");
    }
}

/// Queues one folder edit as a notification on a second, local connection and ends that connection
/// with `end` before the edit is dispatched. Returns whether the edit ran.
#[cfg(unix)]
fn edit_queued_before_the_end(end: fn(&mut Connected, std::os::unix::net::UnixStream)) -> bool {
    use std::io::{Read, Write};
    let wait = std::time::Duration::from_secs(90);
    fn write(stream: &mut std::os::unix::net::UnixStream, value: Value) {
        let body = serde_json::to_vec(&value).expect("json");
        stream
            .write_all(&(body.len() as u32).to_le_bytes())
            .expect("header");
        stream.write_all(&body).expect("body");
    }
    let mut c = Connected::new("drive", true);
    let address = c
        .app
        .world()
        .resource::<regia_agent::local::LocalServer>()
        .address
        .clone();
    let (_, token) =
        regia_agent::endpoint::read(&regia_agent::endpoint::agent_dir(&c.root)).expect("endpoint");
    let mut stream = std::os::unix::net::UnixStream::connect(address).expect("local connection");
    stream.set_read_timeout(Some(wait)).expect("hang bound");
    write(&mut stream, json!({"bearer":token}));
    let mut header = [0; 4];
    stream.read_exact(&mut header).expect("handshake header");
    let mut body = vec![0; u32::from_le_bytes(header) as usize];
    stream.read_exact(&mut body).expect("handshake");
    assert_eq!(body, regia_agent::local::HANDSHAKE_ACCEPTED.as_bytes());
    let (queue, inbox) = crossbeam_channel::unbounded();
    c.app.insert_resource(regia_agent::AgentInbox(inbox));
    queue
        .send(c.local_inbox.recv_timeout(wait).expect("connection notice"))
        .expect("forward");
    c.app.update();
    write(
        &mut stream,
        json!({"jsonrpc":"2.0", "method":"editor.create_asset",
            "params":{"kind":"folder", "path":"assets/queued"}}),
    );
    let edit = c.local_inbox.recv_timeout(wait).expect("queued edit");
    end(&mut c, stream);
    queue.send(edit).expect("forward");
    c.app.update();
    c.root.join("assets/queued").is_dir()
}

#[cfg(unix)]
fn local_session(c: &mut Connected) -> Value {
    let list = call(
        c.app.world_mut(),
        "editor.agent_sessions",
        json!({"action":"list"}),
    )
    .expect("sessions");
    list["sessions"][0].clone()
}

#[cfg(unix)]
fn leave(c: &mut Connected, stream: std::os::unix::net::UnixStream) {
    drop(stream);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while local_session(c)["running"] == true {
        assert!(std::time::Instant::now() < deadline, "the close never arrived");
        std::thread::yield_now();
    }
}

#[cfg(unix)]
#[test]
fn edits_queued_by_an_assistant_that_left_still_run() {
    assert!(
        edit_queued_before_the_end(leave),
        "dispatched before the session ends"
    );
    assert!(
        edit_queued_before_the_end(|c, stream| {
            leave(c, stream);
            regia_editor::agent_sessions::tick(c.app.world_mut());
        }),
        "dispatched after the session ended"
    );
}

#[cfg(unix)]
#[test]
fn edits_queued_by_an_assistant_the_maker_disconnected_are_refused() {
    let ran = edit_queued_before_the_end(|c, stream| {
        let id = local_session(c)["id"].clone();
        call(
            c.app.world_mut(),
            "editor.seat_client",
            json!({"session":id, "action":"disconnect"}),
        )
        .expect("disconnect");
        drop(stream);
    });
    assert!(!ran, "a disconnected client's queued edit ran");
}
