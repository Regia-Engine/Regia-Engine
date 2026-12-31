// SPDX-License-Identifier: MPL-2.0
//! Permission-class proof through the public dispatcher (spec 23 § 5).
//! No subprocesses, GPU, sleeps or wall-clock assertions.

use std::sync::{Arc, Mutex};

use regia_agent::extension::{AgentExtension, DeferredReply};
use regia_agent::protocol::{self, Request, RpcError};
use regia_agent::schema::{METHODS, MethodSchema, Permission};
use regia_agent::scope::{AgentCaller, ScopedInbound, ToolScope};
use regia_agent::{
    AgentConfig, AgentPermissions, AgentPlugin, AgentSettings, AuditLog, LocalReply, call_local,
    process_hosted_request,
};
use regia_app::prelude::*;
use regia_test_utils::{unique_temp_dir, write_atomic};
use serde_json::{Value, json};

const CLASSES: [Permission; 7] = [
    Permission::Read,
    Permission::EditScene,
    Permission::Play,
    Permission::Assets,
    Permission::Tools,
    Permission::Build,
    Permission::Review,
];

#[test]
fn safety_guide_names_every_permission_class_and_explains_explicit_read_denial() {
    let mut world = world(Permission::Read, false);
    world.insert_resource(profile([Permission::Read], false));
    let guide = call(&mut world, "agent.guide", json!({ "topic": "safety" })).expect("safety guide");
    let text = guide["text"].as_str().expect("guide text");
    for permission in CLASSES {
        assert!(
            text.contains(permission.name()),
            "guide omits {}",
            permission.name()
        );
    }
    assert!(text.contains("omitting read denies queries"), "{text}");
}

#[derive(Resource, Default)]
struct Calls(usize);

fn profile(grants: impl IntoIterator<Item = Permission>, read_only: bool) -> AgentPermissions {
    AgentPermissions {
        config: AgentConfig {
            permissions: grants.into_iter().map(|p| p.name().to_owned()).collect(),
            read_only,
            ..AgentConfig::default()
        },
        source: None,
    }
}

fn probe(world: &mut World, _: &Value) -> Result<Value, RpcError> {
    world.resource_mut::<Calls>().0 += 1;
    Ok(json!({ "called": true }))
}

fn deferred_probe(world: &mut World, params: &Value, reply: DeferredReply) -> Result<(), RpcError> {
    assert!(reply.send(probe(world, params)));
    Ok(())
}

fn world(permission: Permission, deferred: bool) -> World {
    world_with_mutating(permission, permission != Permission::Read, deferred)
}

fn world_with_mutating(permission: Permission, mutating: bool, deferred: bool) -> World {
    let mut world = World::new();
    world.insert_resource(Time::default());
    world.insert_resource(Calls::default());
    let mut extension = AgentExtension::new();
    let schema = MethodSchema {
        name: "permission.probe",
        tool: "",
        description: "Test-only permission probe.",
        params: &[],
        result: "{ called }",
        mutating,
        permission,
    };
    if deferred {
        extension.register_deferred(schema, deferred_probe);
    } else {
        extension.register(schema, probe);
    }
    world.insert_resource(extension);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("permission-proof")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(replies) => {
            // The deferred probe replies deterministically; never wait on a clock.
            let response = replies.try_recv().expect("deferred handler replied");
            match (response.result, response.error) {
                (Some(value), None) => Ok(value),
                (None, Some(error)) => Err(error),
                _ => panic!("invalid deferred response"),
            }
        }
    }
}

fn assert_denied(result: Result<Value, RpcError>, code: &str, permission: Permission) -> String {
    let error = result.expect_err("permission must be denied before the handler");
    assert_eq!(error.code, protocol::PERMISSION_DENIED);
    let data = error.data.as_ref().expect("structured denial");
    assert_eq!(data["code"], code);
    assert!(error.message.contains(permission.name()), "{error:?}");
    data["hint"].as_str().unwrap_or("").to_owned()
}

#[test]
fn each_permission_class_has_an_allow_and_a_deny_test() {
    for deferred in [false, true] {
        for required in CLASSES {
            // Every singleton grant must allow exactly its own class, including read.
            for granted in CLASSES {
                let mut world = world(required, deferred);
                world.insert_resource(profile([granted], false));
                let result = call(&mut world, "permission.probe", json!({}));
                if granted == required {
                    assert_eq!(result.expect("explicit grant"), json!({ "called": true }));
                    assert_eq!(world.resource::<Calls>().0, 1);
                } else {
                    assert_denied(result, "F0012", required);
                    assert_eq!(world.resource::<Calls>().0, 0);
                }
            }
            // Removing a grant from an otherwise fully privileged profile also denies it.
            let mut world = world(required, deferred);
            world.insert_resource(profile(CLASSES.into_iter().filter(|p| *p != required), false));
            assert_denied(call(&mut world, "permission.probe", json!({})), "F0012", required);
            assert_eq!(world.resource::<Calls>().0, 0);
        }
    }
}

#[test]
fn every_builtin_method_checks_its_permission_before_parameters() {
    for method in METHODS {
        assert!(
            CLASSES.contains(&method.permission),
            "uncovered class: {}",
            method.name
        );
        let mut world = world(method.permission, false);
        world.insert_resource(profile(
            CLASSES.into_iter().filter(|p| *p != method.permission),
            false,
        ));
        // A denied call must not reach validation, file IO, jobs or any handler.
        assert_denied(
            call(&mut world, method.name, json!([])),
            "F0012",
            method.permission,
        );
        world.insert_resource(profile([method.permission], false));
        // Conversely, the matching grant reaches validation. Invalid parameters keep this
        // exhaustive sweep from executing project code or touching the GPU/filesystem.
        let error = call(&mut world, method.name, json!([])).expect_err("parameter gate");
        assert_eq!(error.code, protocol::INVALID_PARAMS, "{}: {error:?}", method.name);
    }
    for permission in CLASSES {
        assert!(
            METHODS.iter().any(|m| m.permission == permission),
            "{} has no schema row",
            permission.name()
        );
    }
}

#[test]
fn read_only_overrides_all_mutating_grants_but_does_not_grant_read() {
    for permission in CLASSES {
        let mut world = world(permission, false);
        world.insert_resource(profile(CLASSES, true));
        let result = call(&mut world, "permission.probe", json!({}));
        if permission == Permission::Read {
            assert!(result.is_ok());
        } else {
            assert_denied(result, "F0012", permission);
            assert_eq!(world.resource::<Calls>().0, 0);
        }
    }
    let mut world = world(Permission::Read, false);
    world.insert_resource(profile([], true));
    assert_denied(
        call(&mut world, "permission.probe", json!({})),
        "F0012",
        Permission::Read,
    );
}

#[test]
fn scoped_tokens_intersect_project_grants_and_cannot_self_grant_privileged_classes() {
    for permission in CLASSES {
        let mut world = world(permission, false);
        // Even directly populated public fields must not bypass the privileged-class ban.
        let scope = ToolScope {
            id: 1,
            tool: "permission-proof".into(),
            permissions: CLASSES.into_iter().map(|p| p.name().to_owned()).collect(),
            methods: vec!["*".into()],
        };
        world.insert_resource(AgentCaller(Arc::new(scope)));
        world.insert_resource(profile(CLASSES, false));
        let result = call(&mut world, "permission.probe", json!({}));
        if matches!(
            permission,
            Permission::Tools | Permission::Build | Permission::Review
        ) {
            assert_denied(result, "tool_scope_denied", permission);
            assert_eq!(world.resource::<Calls>().0, 0);
        } else {
            assert!(result.is_ok(), "{permission:?}: {result:?}");
            world.insert_resource(profile([], false));
            assert_denied(
                call(&mut world, "permission.probe", json!({})),
                "F0012",
                permission,
            );
            assert_eq!(world.resource::<Calls>().0, 1);
            world.insert_resource(profile(CLASSES, false));
            world.insert_resource(AgentCaller(Arc::new(ToolScope::new(
                "permission-proof",
                [],
                vec!["*".into()],
            ))));
            assert_denied(
                call(&mut world, "permission.probe", json!({})),
                "tool_scope_denied",
                permission,
            );
        }
    }
}

#[test]
fn project_profiles_load_each_grant_and_fail_closed() -> Result<(), Box<dyn std::error::Error>> {
    let root = unique_temp_dir("permission-profiles");
    let state = regia_core::brand::project_state_dir(&root);
    std::fs::create_dir_all(&state)?;
    let path = state.join("agent.toml");
    let default = AgentPermissions::load(&root);
    for permission in CLASSES {
        assert_eq!(
            default.allows(permission),
            matches!(
                permission,
                Permission::Read | Permission::EditScene | Permission::Play | Permission::Assets
            )
        );
    }
    for granted in CLASSES {
        write_atomic(
            &path,
            format!("permissions = [\"{}\"]\n", granted.name()).as_bytes(),
        )?;
        let loaded = AgentPermissions::load(&root);
        for required in CLASSES {
            assert_eq!(loaded.allows(required), required == granted);
        }
    }
    write_atomic(
        &path,
        b"permissions = [\"edit_assets\", \"cook\", \"package\", \"delete\", \"bless\", \"READ\", \"*\"]\n",
    )?;
    let unknown = AgentPermissions::load(&root);
    for permission in CLASSES {
        assert!(!unknown.allows(permission));
    }
    for malformed in ["permissions = [", "permissions = true"] {
        write_atomic(&path, malformed.as_bytes())?;
        let closed = AgentPermissions::load(&root);
        for permission in CLASSES {
            assert_eq!(closed.allows(permission), permission == Permission::Read);
        }
    }
    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?; // Deterministic unreadable-as-file case, including root users.
    let unreadable = AgentPermissions::load(&root);
    for permission in CLASSES {
        assert_eq!(unreadable.allows(permission), permission == Permission::Read);
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn hosted_sessions_cannot_widen_project_or_session_permissions() {
    // The drive seat, so the permission profiles alone decide.
    let project = regia_test_utils::unique_drive_project("hosted-permissions");
    for permission in CLASSES {
        for (project_grants, session_grants, allowed) in [
            (vec![permission], vec![permission], true),
            (vec![permission], vec![], false),
            (vec![], vec![permission], false),
        ] {
            let mut world = world(permission, false);
            world.insert_resource(AgentSettings {
                project_dir: Some(project.clone()),
            });
            let original = profile(project_grants, false);
            world.insert_resource(original.clone());
            let (reply, replies) = crossbeam_channel::unbounded();
            process_hosted_request(
                &mut world,
                ScopedInbound {
                    request: Request {
                        jsonrpc: "2.0".into(),
                        id: Some(json!(1)),
                        method: "permission.probe".into(),
                        params: json!({}),
                    },
                    reply,
                    scope: Arc::new(ToolScope::new("hosted-proof", CLASSES, vec!["*".into()])),
                },
                Some(&session_grants),
                |_| Ok(()),
            );
            let response = replies.try_recv().expect("hosted request answered");
            if allowed {
                assert_eq!(response.result, Some(json!({ "called": true })));
                assert!(response.error.is_none());
                assert_eq!(world.resource::<Calls>().0, 1);
            } else {
                assert_denied(Err(response.error.expect("hosted denial")), "F0012", permission);
                assert_eq!(world.resource::<Calls>().0, 0);
            }
            assert_eq!(world.resource::<AgentPermissions>().config, original.config);
            assert!(world.get_resource::<AgentCaller>().is_none());
        }
    }
    let _ = std::fs::remove_dir_all(project);
}

#[test]
fn every_permission_class_records_allowed_and_denied_calls_in_the_audit()
-> Result<(), Box<dyn std::error::Error>> {
    let root = unique_temp_dir("permission-audit");
    for permission in CLASSES {
        let path = root.join(format!("{}.jsonl", permission.name()));
        let mut world = world(permission, false);
        world.insert_resource(AuditLog::open(path.clone()));
        world.insert_resource(profile([permission], false));
        assert!(call(&mut world, "permission.probe", json!({})).is_ok());
        world.insert_resource(profile([], false));
        assert_denied(
            call(&mut world, "permission.probe", json!({})),
            "F0012",
            permission,
        );
        drop(world);
        let rows = std::fs::read_to_string(path)?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["outcome"], "ok");
        assert_eq!(rows[1]["outcome"], "error");
        assert_eq!(rows[1]["error_code"], "F0012");
        for row in rows {
            assert_eq!(row["method"], "permission.probe");
            assert_eq!(row["client"], "permission-proof");
        }
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn read_only_denies_non_mutating_non_read_classes_and_explains_class_rule() {
    // Non-mutating methods in non-Read classes (notably `assets` and `tools`) are still denied
    // under `read_only = true` even with a full grant list, and the denial hint states the class
    // rule rather than claiming only "read-only methods" are allowed.
    for deferred in [false, true] {
        for permission in [Permission::Assets, Permission::Tools] {
            let mut world = world_with_mutating(permission, false, deferred);
            world.insert_resource(profile(CLASSES, true));
            let hint = assert_denied(
                call(&mut world, "permission.probe", json!({})),
                "F0012",
                permission,
            );
            assert_eq!(world.resource::<Calls>().0, 0);
            assert!(
                hint.contains("read_only")
                    && hint.contains("\"read\"")
                    && !hint.contains("only read-only methods"),
                "read_only denial hint should state the class rule: {hint}"
            );
        }
    }

    // Real built-in schema rows with `mutating: false` and `permission != Read` must also be
    // denied with `F0012` under `read_only = true` plus a full grant list.
    let non_mutating_non_read: Vec<_> = METHODS
        .iter()
        .filter(|m| !m.mutating && m.permission != Permission::Read)
        .collect();
    for expected in [
        "demo.inspect",
        "demo.seek_plan",
        "world.hlod_proxy",
        "assets.pak_diff",
    ] {
        assert!(
            non_mutating_non_read.iter().any(|m| m.name == expected),
            "expected built-in non-mutating non-read method {expected}"
        );
    }
    for method in non_mutating_non_read {
        let mut world = world_with_mutating(method.permission, false, false);
        world.insert_resource(profile(CLASSES, true));
        let hint = assert_denied(
            call(&mut world, method.name, json!([])),
            "F0012",
            method.permission,
        );
        assert!(
            hint.contains("read_only")
                && hint.contains("\"read\"")
                && !hint.contains("only read-only methods"),
            "{}: read_only denial hint should state the class rule: {hint}",
            method.name
        );
    }

    // When `read_only = true` and `permissions` omits `read`, a `Read` call is denied because the
    // `read` grant is missing, not because `read_only = true` blocked it.
    let mut world = world_with_mutating(Permission::Read, false, false);
    world.insert_resource(profile([], true));
    let hint = assert_denied(
        call(&mut world, "permission.probe", json!({})),
        "F0012",
        Permission::Read,
    );
    assert_eq!(world.resource::<Calls>().0, 0);
    assert!(
        hint.contains("\"read\"") && hint.contains("permissions") && !hint.contains("read_only = true"),
        "missing read grant under read_only should direct caller to permissions: {hint}"
    );
}

#[test]
fn read_only_startup_log_states_class_rule() -> Result<(), Box<dyn std::error::Error>> {
    use tracing_subscriber::layer::SubscriberExt;

    struct CaptureInfo(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureInfo {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "message" {
                        self.0 = value.to_owned();
                    }
                }

                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            if event.metadata().target() != "regia_agent" || *event.metadata().level() != tracing::Level::INFO
            {
                return;
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0.lock().unwrap_or_else(|e| e.into_inner()).push(message.0);
        }
    }

    let root = unique_temp_dir("permission-readonly-log");
    let state = regia_core::brand::project_state_dir(&root);
    std::fs::create_dir_all(&state)?;
    write_atomic(&state.join("agent.toml"), b"read_only = true\n")?;

    let messages = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(CaptureInfo(messages.clone()));
    tracing::subscriber::with_default(subscriber, || {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(AgentSettings {
                project_dir: Some(root.clone()),
            })
            .add_plugins(AgentPlugin);
        app.finish_plugins();
    });
    std::fs::remove_dir_all(&root)?;

    let logged = messages.lock().unwrap_or_else(|e| e.into_inner());
    let read_only_log = logged
        .iter()
        .find(|line| line.contains("read_only mode"))
        .unwrap_or_else(|| panic!("expected read_only startup log, got: {logged:?}"));
    assert!(
        read_only_log.contains("\"read\"") && !read_only_log.contains("mutating calls will be denied"),
        "startup log should state the class rule instead of mutating calls: {read_only_log}"
    );
    Ok(())
}

#[test]
fn ui_read_methods_require_the_read_grant() {
    for (method, params) in [
        ("ui.query", json!({})),
        ("ui.state", json!({})),
        ("ui.resolve", json!({ "key": "menu-start" })),
        ("ui.targets", json!({})),
    ] {
        for grants in [
            vec![],
            CLASSES.into_iter().filter(|p| *p != Permission::Read).collect(),
        ] {
            let mut world = world(Permission::Read, false);
            world.insert_resource(profile(grants, false));
            assert_denied(
                call(&mut world, method, params.clone()),
                "F0012",
                Permission::Read,
            );
        }
    }
}

/// The report calls of the `ui.*` methods whose schema permission is `edit_scene` for every action.
const UI_EDIT_SCENE_REPORTS: [(&str, &str); 5] = [
    ("ui.layers", "{}"),
    ("ui.accessibility", "{}"),
    ("ui.os_accessibility", "{}"),
    ("ui.tween", r#"{"action":"query"}"#),
    ("ui.list", r#"{"entity":1,"action":"info"}"#),
];

#[test]
fn ui_report_actions_of_edit_scene_methods_are_denied_under_read_only() {
    for (method, params) in UI_EDIT_SCENE_REPORTS {
        let params: Value = serde_json::from_str(params).expect("report params");
        let schema = METHODS
            .iter()
            .find(|m| m.name == method)
            .unwrap_or_else(|| panic!("{method} has no schema row"));
        assert_eq!(schema.permission, Permission::EditScene, "{method}");
        // `read_only = true` with every class granted: denied before the handler reads `action`.
        let mut world = world(Permission::Read, false);
        world.insert_resource(profile(CLASSES, true));
        assert_denied(
            call(&mut world, method, params.clone()),
            "F0012",
            Permission::EditScene,
        );
        assert_eq!(world.resource::<Calls>().0, 0, "{method}");
        // The same call without `read_only` passes the permission check and reaches the handler.
        world.insert_resource(profile(CLASSES, false));
        if let Err(error) = call(&mut world, method, params) {
            assert_ne!(
                error.code,
                protocol::PERMISSION_DENIED,
                "{method} is denied with a full grant list: {error:?}"
            );
        }
    }
}

#[test]
fn ui_a11y_platform_tree_needs_the_read_grant_not_edit_scene() {
    let schema = METHODS
        .iter()
        .find(|m| m.name == "ui.a11y_platform_tree")
        .expect("ui.a11y_platform_tree schema row");
    assert_eq!(schema.permission, Permission::Read);
    // A profile that grants `edit_scene` and every other class but omits `read` is denied.
    let mut world = world(Permission::Read, false);
    world.insert_resource(profile(
        CLASSES.into_iter().filter(|p| *p != Permission::Read),
        false,
    ));
    assert_denied(
        call(&mut world, "ui.a11y_platform_tree", json!({})),
        "F0012",
        Permission::Read,
    );
    // `read_only = true` keeps `read`, so the call passes the permission check.
    world.insert_resource(profile(CLASSES, true));
    if let Err(error) = call(&mut world, "ui.a11y_platform_tree", json!({})) {
        assert_ne!(error.code, protocol::PERMISSION_DENIED, "{error:?}");
    }
}

/// The backticked method names (`ui.query`, `editor.theme_panel_state`) of a table row's first cell. Action
/// names in the same cell (`list`, `query`) have no dot and are skipped.
fn row_methods(row: &str) -> Vec<&str> {
    let cell = row.split('|').nth(1).unwrap_or("");
    cell.split('`')
        .skip(1)
        .step_by(2)
        .filter(|t| t.contains('.'))
        .collect()
}

/// The `(permission <class>)` note of a table row, if any.
fn row_permission_note(row: &str) -> Option<&str> {
    let start = row.find("(permission ")? + "(permission ".len();
    let rest = &row[start..];
    let end = rest.find(')')?;
    Some(rest[..end].trim_matches('`'))
}

#[test]
fn the_ui_map_page_lists_each_method_under_its_schema_permission() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../book/agents/ui-map.md");
    let page = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let section = |heading: &str| -> &str {
        let start = page
            .find(heading)
            .unwrap_or_else(|| panic!("ui-map.md has no `{heading}` section"));
        let rest = &page[start + heading.len()..];
        &rest[..rest.find("\n## ").unwrap_or(rest.len())]
    };
    let mut checked = 0;
    for (heading, default) in [
        ("## Reads", Permission::Read),
        ("## Writes", Permission::EditScene),
    ] {
        for row in section(heading).lines().filter(|l| l.starts_with("| `")) {
            let expected = row_permission_note(row).unwrap_or(default.name());
            // Methods another crate registers (the editor's theme panel) are not in `METHODS`.
            for name in row_methods(row) {
                let Some(schema) = METHODS.iter().find(|m| m.name == name) else {
                    continue;
                };
                assert_eq!(
                    schema.permission.name(),
                    expected,
                    "ui-map.md lists {name} under `{heading}` as permission {expected}, but its schema \
                     permission is {}: {row}",
                    schema.permission.name()
                );
                checked += 1;
            }
        }
    }
    assert!(
        checked > 50,
        "only {checked} ui-map rows were checked against the schema"
    );
}
