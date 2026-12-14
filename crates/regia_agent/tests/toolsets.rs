// SPDX-License-Identifier: MPL-2.0
//! Schema-wide registry acceptance.
use regia_agent::{schema, toolsets};
#[test]
fn every_method_is_in_a_toolset() {
    for method in schema::METHODS {
        assert!(!toolsets::memberships(method.name).is_empty(), "{}", method.name);
    }
}
#[test]
fn find_methods_ranks_exact_namespace_first() {
    let found = toolsets::find_methods(&schema::schema_json(), "shadow", 20);
    let names: Vec<_> = found.iter().map(|v| v["name"].as_str().expect("name")).collect();
    assert!(!names.is_empty());
    assert!(
        names[0].starts_with("render.") && names[0].contains("shadow"),
        "{names:?}"
    );
}

#[test]
fn namespace_memberships_match_the_registry_and_profiles_are_populated() {
    let schema = schema::schema_json();
    let names = toolsets::names(&schema);
    assert_eq!(toolsets::NAMESPACE_MEMBERSHIPS.len(), schema::METHODS.len());
    for (method, namespace) in schema::METHODS.iter().zip(toolsets::NAMESPACE_MEMBERSHIPS) {
        assert!(names.contains(namespace));
        assert!(toolsets::memberships(method.name).iter().any(|g| g == namespace));
    }
    for profile in [
        "core",
        "level-design",
        "rendering",
        "animation",
        "audio",
        "debug",
        "build",
    ] {
        assert!(names.contains(profile));
        assert!(
            schema::METHODS
                .iter()
                .any(|m| toolsets::memberships(m.name).iter().any(|g| g == profile)),
            "empty profile {profile}"
        );
    }
}

#[test]
fn unknown_toolset_is_atomic_and_repeated_enable_is_unchanged() {
    let schema = schema::schema_json();
    let mut selected = toolsets::Selection {
        enabled: Some(["core".to_string()].into()),
    };
    let before = selected.enabled.clone();
    let error = selected
        .apply(
            &serde_json::json!({"action":"enable","names":["rendering","misspelled"]}),
            &schema,
        )
        .expect_err("unknown");
    assert_eq!(error.data.expect("code")["code"], "unknown_toolset");
    assert_eq!(selected.enabled, before);
    assert!(
        selected
            .apply(
                &serde_json::json!({"action":"enable","names":["rendering"]}),
                &schema
            )
            .expect("enable")
            .1
    );
    assert!(
        !selected
            .apply(
                &serde_json::json!({"action":"enable","names":["rendering"]}),
                &schema
            )
            .expect("again")
            .1
    );
    selected
        .apply(&serde_json::json!({"action":"disable","names":["core"]}), &schema)
        .expect("core stays");
    assert!(selected.allows("agent.toolsets"));
}

#[test]
fn optional_settings_preserve_defaults_and_parse_independently_of_permissions() {
    let root = regia_test_utils::unique_temp_dir("toolsets-settings");
    assert!(
        toolsets::McpSettings::load(&root)
            .expect("missing defaults")
            .enabled
            .is_none()
    );
    std::fs::create_dir_all(root.join(".regia")).expect("state");
    let settings = root.join(".regia/agent.toml");
    std::fs::write(settings.with_extension("tmp"), "permissions = [\"read\"]\n[toolsets]\nenabled = [\"core\"]\n[mcp]\ntool_prefix = \"game_\"\nmax_protocol_version = \"2025-06-18\"\n").expect("write");
    std::fs::rename(settings.with_extension("tmp"), &settings).expect("atomic install");
    let config = toolsets::McpSettings::load(&root).expect("settings");
    assert_eq!(config.enabled.expect("explicit"), ["core".to_string()].into());
    assert_eq!(config.tool_prefix, "game_");
    assert_eq!(config.max_protocol_version.as_deref(), Some("2025-06-18"));
    assert!(
        !regia_agent::AgentConfig::load(&root)
            .permissions
            .contains("edit_scene")
    );
    std::fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn default_all_mode_stays_dynamic_after_noop_switches() {
    let table = schema::schema_json();
    let mut selected = toolsets::Selection::default();
    for params in [
        serde_json::json!({"action":"enable","names":["rendering"]}),
        serde_json::json!({"action":"disable","names":["core"]}),
        serde_json::json!({"action":"disable","names":[]}),
    ] {
        assert!(!selected.apply(&params, &table).expect("no-op").1);
        assert!(selected.enabled.is_none());
        assert!(selected.allows("live_extension.registered_later"));
    }
}

/// `agent.find_methods` answers through the dispatcher's `route` (not only the library helper), and
/// refuses a blank query with invalid params instead of returning every method.
#[test]
fn find_methods_answers_through_route_and_refuses_a_blank_query() {
    use regia_agent::{LocalReply, call_local, protocol};
    use regia_app::prelude::World;
    use serde_json::json;

    let mut world = World::new();
    let found = match call_local(
        &mut world,
        "agent.find_methods",
        json!({"query":"shadow","limit":3}),
        None,
    ) {
        LocalReply::Done(Ok(value)) => value,
        LocalReply::Done(Err(error)) => panic!("agent.find_methods failed: {error:?}"),
        LocalReply::Pending(_) => panic!("agent.find_methods must answer in the same call"),
    };
    let methods = found["methods"].as_array().expect("methods array");
    assert!(!methods.is_empty() && methods.len() <= 3, "{found}");
    assert!(
        methods
            .iter()
            .all(|m| m["name"].as_str().is_some_and(|n| n.contains('.'))),
        "{found}"
    );

    match call_local(&mut world, "agent.find_methods", json!({"query":"   "}), None) {
        LocalReply::Done(Err(error)) => assert_eq!(error.code, protocol::INVALID_PARAMS, "{error:?}"),
        LocalReply::Done(Ok(value)) => panic!("a blank query must be refused, got {value}"),
        LocalReply::Pending(_) => panic!("agent.find_methods must answer in the same call"),
    }

    match call_local(&mut world, "agent.toolsets", json!({"action":"list"}), None) {
        LocalReply::Done(Ok(value)) => assert!(value["toolsets"].is_array(), "{value}"),
        LocalReply::Done(Err(error)) => panic!("agent.toolsets failed: {error:?}"),
        LocalReply::Pending(_) => panic!("agent.toolsets must answer in the same call"),
    }
}
