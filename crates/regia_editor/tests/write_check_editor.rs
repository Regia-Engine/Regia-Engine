// SPDX-License-Identifier: MPL-2.0
//! End-to-end editor protocol tests for spec 32 § 14 (ADR-16449):
//! - inline write check on `scene.apply_edits`, `editor.edit_material`, and `editor.edit_asset`,
//! - Problems panel receives all findings (even past the 50-finding inline cap),
//! - `config/validation.ron` v1 loads with default `Report` policy; v2 `Block` holds `editor.play`
//!   with `play_check_failed` (first 10 findings),
//! - fixing the fault lets `editor.play` start,
//! - `editor.play { ignore_check: true }` needs `edit_scene` permission and logs `ignore_check: true`
//!   in `audit.jsonl`.

use std::path::Path;

use crossbeam_channel::{Sender, bounded};
use regia_agent::protocol::{PERMISSION_DENIED, Request, RpcError};
use regia_agent::server::Inbound;
use regia_agent::write_check::{MISSING_REFERENCE_CODE, PLAY_CHECK_FAILED};
use regia_agent::{AgentInbox, AgentPermissions, AgentPlugin, AgentSettings, AuditLog};
use regia_app::prelude::*;
use regia_editor::asset_panels::AssetPanels;
use regia_editor::command::UndoStack;
use regia_editor::level_io::OpenLevel;
use regia_editor::selection::Selection;
use regia_scene::level::{LevelId, LevelLibrary};
use serde_json::{Value, json};

#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component)]
struct Door {
    key_item: Entity,
}

struct EditorClient {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
    audit_path: std::path::PathBuf,
}

impl EditorClient {
    fn new(project: &Path) -> Self {
        std::fs::create_dir_all(project.join("assets/materials")).expect("mkdir materials");
        std::fs::create_dir_all(project.join("config")).expect("mkdir config");
        let audit_path = project.join(".regia/agent/audit.jsonl");

        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(AgentPlugin);
        app.register_type::<Door>();
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<LevelLibrary>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        app.world_mut().insert_resource(OpenLevel {
            id: LevelId::default(),
            path: None,
        });
        app.world_mut()
            .insert_resource(regia_editor::agent_ext::EditorProject {
                root: Some(project.to_path_buf()),
            });
        app.world_mut()
            .insert_resource(AuditLog::open(audit_path.clone()));
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();

        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(AgentInbox(requests));
        let mut permissions = AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 1,
            audit_path,
        }
    }

    fn raw_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let (reply_tx, reply_rx) = bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(id)),
                    method: method.into(),
                    params,
                },
                reply: reply_tx,
            })
            .expect("send");
        self.app.update();
        let resp = reply_rx.recv().expect("response");
        match (resp.result, resp.error) {
            (Some(v), None) => Ok(v),
            (None, Some(e)) => Err(e),
            other => panic!("unexpected response: {other:?}"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.raw_call(method, params)
            .unwrap_or_else(|e| panic!("{method} failed: {e:?}"))
    }
}

/// Acceptance 3: under `Block`, `editor.play` returns `play_check_failed` (first 10 findings);
/// with `ignore_check: true` (and `edit_scene` permission) it starts and the audit log records it;
/// after fixing the fault, `editor.play` starts without `ignore_check`.
#[test]
fn block_mode_holds_play_until_fixed_or_ignore_check_and_logs_audit() {
    let dir = regia_test_utils::unique_temp_dir("ed-write-check-block-play");
    std::fs::create_dir_all(dir.join("config")).expect("mkdir");
    std::fs::write(
        dir.join("config/validation.ron"),
        "(format_version: 2, write_check: (mode: Block, block_play_on: Error))\n",
    )
    .expect("write validation.ron");

    let mut client = EditorClient::new(&dir);
    let key = client.app.world_mut().spawn(Name::new("Key")).id();
    let mut doors = Vec::new();
    for i in 0..12 {
        doors.push(
            client
                .app
                .world_mut()
                .spawn((Name::new(format!("Door{i}")), Door { key_item: key }))
                .id(),
        );
    }

    // Break all 12 doors by despawning the key.
    let write_res = client.call(
        "scene.apply_edits",
        json!({ "edits": [{ "op": "despawn", "entity": key.to_bits() }] }),
    );
    assert_eq!(write_res["check"]["errors"], json!(12), "{write_res}");

    // Problems panel received all 12 findings.
    let problem_count = client.app.world().resource::<AssetPanels>().problems.rows.len();
    assert_eq!(problem_count, 12);

    // `editor.play` refuses with `play_check_failed` and caps error data at 10 findings.
    let err = client
        .raw_call("editor.play", json!({}))
        .expect_err("play must be held");
    let data = err.data.expect("error data");
    assert_eq!(data["code"], json!(PLAY_CHECK_FAILED), "{data}");
    assert_eq!(data["total"], json!(12), "{data}");
    assert_eq!(
        data["findings"].as_array().map(Vec::len),
        Some(10),
        "play_check_failed carries the first 10 findings: {data}"
    );
    assert_eq!(data["findings"][0]["code"], json!(MISSING_REFERENCE_CODE));

    // `ignore_check: true` without `edit_scene` permission is refused.
    {
        let mut perms = client.app.world_mut().resource_mut::<AgentPermissions>();
        perms.config.permissions = ["read".into(), "play".into()].into_iter().collect();
    }
    let denied = client
        .raw_call("editor.play", json!({ "ignore_check": true }))
        .expect_err("needs edit_scene");
    assert_eq!(denied.code, PERMISSION_DENIED, "{denied:?}");

    // Restore `edit_scene`: `ignore_check: true` starts play and logs in `audit.jsonl`.
    {
        let mut perms = client.app.world_mut().resource_mut::<AgentPermissions>();
        perms.config.permissions = ["read".into(), "edit_scene".into(), "play".into()]
            .into_iter()
            .collect();
    }
    let bypassed = client.call("editor.play", json!({ "ignore_check": true }));
    assert_eq!(bypassed["queued"], json!(true), "{bypassed}");

    let audit_text = std::fs::read_to_string(&client.audit_path).expect("audit.jsonl");
    assert!(
        audit_text
            .lines()
            .any(|line| line.contains("\"method\":\"editor.play\"") && line.contains("\"ignore_check\":true")),
        "audit log must record ignore_check: true:\n{audit_text}"
    );

    // Fix all 12 doors -> `editor.play` starts cleanly without `ignore_check`.
    let new_key = client.app.world_mut().spawn(Name::new("NewKey")).id();
    let edits: Vec<Value> = doors
        .iter()
        .map(|door| {
            json!({
                "op": "set_property",
                "entity": door.to_bits(),
                "component": "Door",
                "path": "key_item",
                "value": new_key.to_bits(),
            })
        })
        .collect();
    let fixed = client.call("scene.apply_edits", json!({ "edits": edits }));
    assert_eq!(fixed["check"]["errors"], json!(0), "{fixed}");

    let started = client.call("editor.play", json!({}));
    assert_eq!(started["queued"], json!(true), "{started}");
}

/// Under a v1 `config/validation.ron` (no `write_check` field), policy defaults to `Report`:
/// an asset write violating a rule returns the finding inline AND `editor.play` is NOT held.
#[test]
fn v1_validation_ron_defaults_to_report_and_material_write_returns_asset_finding_inline() {
    let dir = regia_test_utils::unique_temp_dir("ed-write-check-v1-material");
    std::fs::create_dir_all(dir.join("config")).expect("mkdir config");
    std::fs::create_dir_all(dir.join("assets/materials")).expect("mkdir materials");
    std::fs::write(
        dir.join("config/validation.ron"),
        r#"(
            format_version: 1,
            rules: [
                PathStyle(id: "lower", glob: "assets/**", style: LowerAscii, severity: Error),
            ],
        )"#,
    )
    .expect("write v1 validation.ron");

    let mut client = EditorClient::new(&dir);
    client.call(
        "editor.create_asset",
        json!({
            "kind": "material",
            "path": "assets/materials/BadName.material.ron",
        }),
    );
    let mat_res = client.call(
        "editor.edit_material",
        json!({
            "path": "assets/materials/BadName.material.ron",
            "metallic": 0.5,
        }),
    );
    assert_eq!(mat_res["check"]["ran"], json!(true), "{mat_res}");
    assert_eq!(mat_res["check"]["errors"], json!(1), "{mat_res}");
    assert_eq!(
        mat_res["check"]["findings"][0]["code"],
        json!("validate_name_style"),
        "{mat_res}"
    );
    assert_eq!(
        mat_res["check"]["findings"][0]["path"],
        json!("assets/materials/BadName.material.ron"),
        "{mat_res}"
    );

    // Under default `Report` mode (from v1 file), `editor.play` is NOT held.
    let play = client.call("editor.play", json!({}));
    assert_eq!(play["queued"], json!(true), "{play}");
}

/// Problems panel receives ALL findings even when more than 50 findings truncate the inline `check`.
#[test]
fn problems_panel_shows_all_findings_past_50_inline_cap() {
    let dir = regia_test_utils::unique_temp_dir("ed-write-check-problems-all");
    let mut client = EditorClient::new(&dir);
    let key = client.app.world_mut().spawn(Name::new("Key")).id();
    for i in 0..55 {
        client
            .app
            .world_mut()
            .spawn((Name::new(format!("Door{i}")), Door { key_item: key }));
    }
    let res = client.call(
        "scene.apply_edits",
        json!({ "edits": [{ "op": "despawn", "entity": key.to_bits() }] }),
    );
    assert_eq!(res["check"]["errors"], json!(55), "{res}");
    assert_eq!(res["check"]["truncated"], json!(true), "{res}");
    assert_eq!(res["check"]["findings"].as_array().map(Vec::len), Some(50));

    let rows = &client.app.world().resource::<AssetPanels>().problems.rows;
    assert_eq!(rows.len(), 55, "Problems panel must show all findings");
}
