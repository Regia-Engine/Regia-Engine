// SPDX-License-Identifier: MPL-2.0
//! Project creation through the agent inbox and dispatcher, without a window or network server.

use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use serde_json::{Value, json};

fn dispatch(method: &str, params: Value) -> Result<Value, RpcError> {
    let scratch = regia_test_utils::unique_temp_dir("wizard-dispatch");
    regia_editor::project::set_recent_file_for_tests(scratch.join("recent.txt"));
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(scratch.clone()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    regia_editor::agent_ext::install(app.world_mut());
    let (sender, inbox) = crossbeam_channel::unbounded();
    app.world_mut().insert_resource(regia_agent::AgentInbox(inbox));
    app.finish_plugins();
    app.update();
    let (reply, answer) = crossbeam_channel::bounded(1);
    sender
        .send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: method.into(),
                params,
            },
            reply,
        })
        .expect("inbox");
    app.update();
    let response = answer.try_recv().expect("one dispatch frame answers the request");
    drop(app);
    std::fs::remove_dir_all(scratch).expect("dispatch cleanup");
    match (response.result, response.error) {
        (_, Some(error)) => Err(error),
        (Some(value), None) => Ok(value),
        _ => panic!("empty response to {method}"),
    }
}

#[test]
fn descriptors_are_available_through_the_protocol() {
    let response = dispatch("project.templates", json!({})).expect("template list");
    let templates = response["templates"].as_array().expect("templates");
    assert!(templates.iter().any(|template| template["id"] == "first_person"));
    for template in templates {
        let thumbnail = template["thumbnail"].as_str().expect("thumbnail path");
        assert!(std::path::Path::new(thumbnail).is_absolute());
    }
}

fn check_creation_choices(method: &str) {
    let parent = regia_test_utils::unique_temp_dir("wizard-protocol");
    let response = dispatch(
        method,
        json!({
            "name": "Protocol Game",
            "path": parent,
            "template": "blank",
            "gameplay": "rust",
            "starter": false,
            "platforms": ["linux", "android"],
            "seat": "off",
        }),
    )
    .unwrap_or_else(|error| panic!("{method}: {error:?}"));
    assert_eq!(response["seat"], json!("off"));
    let text = std::fs::read_to_string(parent.join("protocol_game/Regia.toml")).expect("manifest");
    let manifest: toml::Value = toml::from_str(&text).expect("TOML");
    assert_eq!(manifest["agent"]["seat"].as_str(), Some("off"));
    assert_eq!(manifest["platforms"]["android"]["enabled"].as_bool(), Some(true));
    assert_eq!(manifest["platforms"]["windows"]["enabled"].as_bool(), Some(false));
    assert!(manifest.get("starter").is_none());
    std::fs::remove_dir_all(parent).expect("cleanup");
}

#[test]
fn project_new_writes_the_protocol_choices() {
    check_creation_choices("project.new");
}

#[test]
fn editor_new_project_writes_the_protocol_choices() {
    check_creation_choices("editor.new_project");
}

#[test]
fn the_wizard_defaults_to_the_gallery_game() {
    assert_eq!(
        regia_editor::project::ProjectBrowserState::default().template,
        "first_person"
    );
}

#[test]
fn creation_accepts_the_specified_parent_directory() {
    // An ignored parent must encounter an occupied fallback, never write into the source tree.
    assert!(
        std::fs::read_dir("src")
            .expect("test package source")
            .next()
            .is_some()
    );
    for method in ["project.new", "editor.new_project"] {
        let parent = regia_test_utils::unique_temp_dir("wizard-parent");
        let response = dispatch(
            method,
            json!({ "name": "src", "parent": parent, "template": "blank" }),
        )
        .unwrap_or_else(|error| panic!("{method} must honor parent: {error:?}"));
        let root = std::path::PathBuf::from(response["root"].as_str().expect("root"));
        assert_eq!(
            root.canonicalize().expect("created root"),
            parent.join("src").canonicalize().expect("requested root")
        );
        assert!(root.join("Regia.toml").is_file());
        std::fs::remove_dir_all(parent).expect("cleanup");
    }
}

#[test]
fn conflicting_parent_aliases_are_refused_before_writing() {
    for method in ["project.new", "editor.new_project"] {
        let parent = regia_test_utils::unique_temp_dir("wizard-parent-conflict");
        let result = dispatch(
            method,
            json!({ "name": "Alias Game", "path": parent.join("one"), "parent": parent.join("two") }),
        );
        let wrote = parent.join("one/alias_game").exists() || parent.join("two/alias_game").exists();
        std::fs::remove_dir_all(parent).expect("cleanup");
        let error = result.expect_err("conflicting parent values must be refused");
        assert_eq!(
            error.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("invalid_params"),
            "{method}: {error:?}"
        );
        assert!(!wrote, "refusal must precede all writes");
    }
}
