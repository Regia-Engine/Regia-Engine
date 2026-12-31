// SPDX-License-Identifier: MPL-2.0
//! Drops audit lines and provenance records while a staged preview is running.
//!
//! The preview uses the same dispatcher as approval, then throws the edits away.
//! The audit file and the change log must stay as they were. The outer call is
//! written after the handler returns, so the method and action are checked too.

use regia_ecs::prelude::*;
use serde_json::Value;

/// While this resource is on the world, audit lines and provenance records are not written.
#[derive(Resource, Default)]
pub struct AuditWritesSuppressed;

/// Whether an audit or provenance write for `method` should be dropped.
///
/// True when [`AuditWritesSuppressed`] is present, or when the call is
/// `editor.agent_sessions` or `agent.panel` with `action` `staged_preview`.
#[must_use]
pub fn writes_suppressed(world: &World, method: &str, params: &Value) -> bool {
    world.contains_resource::<AuditWritesSuppressed>()
        || (matches!(method, "editor.agent_sessions" | "agent.panel")
            && params.get("action").and_then(Value::as_str) == Some("staged_preview"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn staged_preview_action_suppresses_without_the_resource() {
        let world = World::new();
        assert!(writes_suppressed(
            &world,
            "editor.agent_sessions",
            &json!({"action": "staged_preview"})
        ));
        assert!(writes_suppressed(
            &world,
            "agent.panel",
            &json!({"action": "staged_preview"})
        ));
        assert!(!writes_suppressed(
            &world,
            "editor.agent_sessions",
            &json!({"action": "staged"})
        ));
        assert!(!writes_suppressed(&world, "editor.spawn", &json!({})));
    }

    #[test]
    fn the_resource_suppresses_every_method() {
        let mut world = World::new();
        world.insert_resource(AuditWritesSuppressed);
        assert!(writes_suppressed(&world, "editor.spawn", &json!({})));
    }
}
