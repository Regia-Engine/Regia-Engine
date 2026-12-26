// SPDX-License-Identifier: MPL-2.0
//! Automation grants are separate from ordinary protocol credentials.
use regia_agent::{automation::AutomationTokens, schema::Permission, scope::ToolScope};
use regia_app::prelude::*;
use serde_json::json;

#[test]
fn maker_grant_is_scoped_and_revoked_on_lowering() {
    let root = regia_test_utils::unique_temp_dir("seat-grant");
    std::fs::write(root.join("Regia.toml"), "[agent]\nseat='off'\n").expect("manifest");
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(root.clone()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    app.finish_plugins();
    regia_editor::agent_ext::install(app.world_mut());
    let tokens = app.world().resource::<AutomationTokens>().clone();
    let (token, _) = tokens.issue(ToolScope::new(
        "smoke",
        [Permission::Read, Permission::EditScene],
        vec![
            "agent.hello".into(),
            "scene.spawn".into(),
            "editor.seat_client".into(),
        ],
    ));
    let (endpoint, _) =
        regia_agent::endpoint::read(&regia_agent::endpoint::agent_dir(&root)).expect("endpoint");
    let inbox = app.world().resource::<regia_agent::AgentInbox>().0.clone();
    let mut client =
        regia_agent::client::Client::connect(&endpoint.url, &token).expect("grant authentication");
    for (method, expected) in [
        ("agent.hello", None),
        ("project.seat", Some("seat_grant_scope")),
        ("editor.seat_client", Some("seat_grant_scope")),
        ("scene.spawn", Some("F0012")),
        ("agent.hello", Some("seat_grant_revoked")),
    ] {
        if method == "scene.spawn" {
            app.world_mut()
                .resource_mut::<regia_agent::AgentPermissions>()
                .config
                .read_only = true;
        }
        if expected == Some("seat_grant_revoked") {
            regia_agent::seat::set_owner(app.world_mut(), regia_agent::seat::Seat::Drive)
                .expect("maker raises");
            regia_agent::seat::set_owner(app.world_mut(), regia_agent::seat::Seat::Off).expect("lower");
        }
        let (done, answer) = crossbeam_channel::bounded(1);
        let thread = std::thread::spawn(move || {
            let result = client.call(method, json!({}));
            done.send((client, result)).expect("completion");
        });
        let (returned, result) = loop {
            crossbeam_channel::select! {
                recv(answer) -> result => break result.expect("reply"),
                recv(inbox) -> inbound => {
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    tx.send(inbound.expect("inbound")).expect("forward");
                    app.insert_resource(regia_agent::AgentInbox(rx));
                    app.update();
                },
                default(std::time::Duration::from_secs(90)) => panic!("protocol hang"),
            }
        };
        thread.join().expect("client thread");
        client = returned;
        match expected {
            None => assert!(result.is_ok(), "{result:?}"),
            Some(code) => {
                let error = result.expect_err("grant refusal");
                assert!(error.to_string().contains(code), "{error}");
            }
        }
    }
    drop(client);
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn hosted_transport_waits_for_dispatch_before_fast_quit() {
    let tokens = regia_agent::scope::ToolTokens::new();
    let (token, _) = tokens.issue(ToolScope::new(
        "assistant",
        [Permission::Play],
        vec!["quit.request".into()],
    ));
    let server = regia_agent::server::start_hosted(tokens, None).expect("listener");
    let mut client =
        regia_agent::client::Client::connect(&format!("ws://{}", server.addr), &token).expect("connect");
    let response = client.call("quit.request", json!({"mode":"fast", "timeout_ms":50}));
    let message = response
        .expect_err("host has not dispatched the request")
        .to_string();
    assert!(message.contains("F0006"), "{message}");
    assert!(!message.contains("process ends now"), "{message}");
}
