// SPDX-License-Identifier: MPL-2.0
//! Metadata edits through the agent inbox, including reflected conditions and global undo.

use regia_agent::protocol::Request;
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_scene::prelude::Name;
use serde_json::{Value, json};

struct Agent {
    app: App,
    inbox: crossbeam_channel::Sender<Inbound>,
    next: u64,
    project: std::path::PathBuf,
}

impl Agent {
    fn new() -> Self {
        let project = regia_test_utils::unique_temp_dir("entity-metadata-agent");
        std::fs::create_dir_all(&project).expect("project");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.init_resource::<UndoStack>();
        app.insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(
            project.join("config"),
        ));
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.clone()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded();
        app.insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.insert_resource(permissions);
        Self {
            app,
            inbox,
            next: 0,
            project,
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.next)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("inbox open");
        for _ in 0..3 {
            self.app.update();
            if let Ok(response) = answer.try_recv() {
                assert!(response.error.is_none(), "{method}: {:?}", response.error);
                return response.result.expect("result");
            }
        }
        panic!("{method} did not answer within three fixed frames");
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.project);
    }
}

#[test]
fn metadata_dispatch_conditions_and_undo_use_the_same_component() {
    let mut agent = Agent::new();
    let ecs_entity = agent.app.world_mut().spawn(Name::new("Chest")).id();
    let entity = ecs_entity.to_bits();
    let set = agent.call(
        "editor.metadata_set",
        json!({"entity": entity, "key": "quest", "value": "q7"}),
    );
    assert_eq!(set["entry"], json!({"type": "text", "value": "q7"}));
    let condition = json!({"entity": entity, "component": "EntityMetadata", "path": "entries[0].key", "op": "eq", "value": "quest"});
    let waited = agent.call("play.wait_until", json!({"condition": condition}));
    assert_eq!(waited["satisfied"], true, "{waited}");
    let expected = agent.call(
        "play.expect",
        json!({"assertions": [{"name": "reflected metadata key", "condition": condition}]}),
    );
    assert_eq!(expected["pass"], true, "{expected}");
    assert_eq!(
        agent.call("editor.metadata_list", json!({"entity": entity}))["count"],
        1
    );
    assert_eq!(agent.app.world().resource::<UndoStack>().undo_depth(), 1);
    agent.call(
        "editor.metadata_remove",
        json!({"entity": entity, "key": "quest"}),
    );
    assert_eq!(
        agent.call("editor.metadata_list", json!({"entity": entity}))["count"],
        0
    );
    agent.call("editor.undo", json!({}));
    assert_eq!(
        agent.call("editor.metadata_list", json!({"entity": entity}))["entries"][0]["value"],
        "q7"
    );
    agent.call("editor.undo", json!({}));
    assert!(
        agent
            .app
            .world()
            .get::<regia_scene::entity_data::EntityMetadata>(ecs_entity)
            .is_none()
    );
    agent.call("editor.redo", json!({}));
    assert_eq!(
        agent.call("editor.metadata_list", json!({"entity": entity}))["entries"][0]["key"],
        "quest"
    );
}
