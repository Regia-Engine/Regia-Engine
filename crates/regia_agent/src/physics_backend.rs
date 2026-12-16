// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for the physics backend selection (ADR-14796,
//! `book/agents/physics-backend.md`).
//!
//! `physics.backend` reads which backend steps the 3D world (`phys_v2`, the default Regia solver
//! since ADR-15623, or `rapier`, the legacy rapier3d pipeline via `--no-default-features --features rapier`),
//! its determinism mode, the core version, the capabilities the backend does not support and how
//! often each was hit. Read-only.

use regia_app::prelude::*;
use regia_physics::{BackendInfo, PhysicsWorld};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

fn info_json(info: &BackendInfo, present: bool) -> Value {
    let hits: Map<String, Value> = info
        .unsupported_hits
        .iter()
        .map(|(name, count)| ((*name).to_string(), json!(count)))
        .collect();
    json!({
        "present": present,
        "name": info.name,
        "mode": info.mode,
        "core_version": info.core_version,
        "unsupported": info.unsupported,
        "unsupported_hits": hits,
    })
}

/// `physics.backend`: the world's backend, or the build's backend with `present: false` when the
/// app has no physics world.
pub fn backend(world: &World, _params: &Value) -> Result<Value, RpcError> {
    match world.get_resource::<PhysicsWorld>() {
        Some(physics) => Ok(info_json(&physics.backend_info(), true)),
        None => Ok(info_json(&PhysicsWorld::default().backend_info(), false)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_build_backend_without_a_world() {
        let world = World::new();
        let value = backend(&world, &json!({})).expect("read-only method answers");
        assert_eq!(value["present"], json!(false));
        let name = value["name"].as_str().unwrap_or_default();
        let expected = PhysicsWorld::default().backend_info().name;
        assert_eq!(name, expected, "{value}");
        assert!(name == "rapier" || name == "phys_v2", "{value}");
        assert!(value["unsupported"].is_array(), "{value}");
        assert!(value["unsupported_hits"].is_object(), "{value}");
    }
}
