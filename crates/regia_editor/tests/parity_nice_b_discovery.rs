// SPDX-License-Identifier: MPL-2.0
//! Protocol discovery for optional HTTP, terrain anchors and model providers.

use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use serde_json::json;

fn discover(name: &str) {
    let mut world = World::new();
    regia_editor::agent_ext::install(&mut world);
    let extension = world.resource::<AgentExtension>().clone();
    let (schema, handler) = extension
        .method(name)
        .unwrap_or_else(|| panic!("missing parity method {name}"));
    assert!(!schema.description.is_empty());
    assert!(!schema.result.is_empty());
    let result = handler(&mut world, &json!({}));
    if name == "editor.terrain_georeference" {
        assert!(result.is_err());
    } else {
        assert!(result.is_ok());
    }
    assert!(
        regia_agent::guide_mentions(name),
        "{name} must be named by a bundled agent.guide topic"
    );
}

#[test]
fn p354_http_endpoint_is_discoverable() {
    discover("editor.extension_http");
}

#[test]
fn p250_georeference_is_discoverable() {
    discover("editor.terrain_georeference");
}

#[test]
fn p372_model_provider_workflow_is_discoverable() {
    discover("editor.generative_asset");
}
