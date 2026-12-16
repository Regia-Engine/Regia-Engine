// SPDX-License-Identifier: MPL-2.0
//! Read-only material tint preview through the actual agent dispatcher.

use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use regia_render::{CpuMaterial, CpuMesh, MeshRenderer};
use serde_json::{Value, json};
use std::sync::Arc;

#[test]
fn material_tint_preview_returns_copies_and_keeps_the_source() {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentPermissions {
        config: regia_agent::AgentConfig::fail_closed(),
        source: None,
    });
    let source = Arc::new(CpuMaterial {
        base_color: [0.25; 4],
        emissive: [0.5; 3],
        emissive_intensity: 8.0,
        ..CpuMaterial::default()
    });
    let entity = world
        .spawn(MeshRenderer::new(
            Arc::new(CpuMesh {
                vertices: vec![],
                indices: vec![],
            }),
            source.clone(),
        ))
        .id();
    let params = json!({"entity": entity.to_bits(), "base_color": [0.5, 1.0, 0.0, 0.75],
        "emissive": [1.0, 0.0, 0.5], "emissive_intensity": 2.0});
    let LocalReply::Done(Ok(out)) = call_local(&mut world, "material.tint_preview", params.clone(), None)
    else {
        panic!("preview must dispatch successfully");
    };
    assert_eq!(out["source"]["base_color"], json!([0.25, 0.25, 0.25, 0.25]));
    assert_eq!(out["source"]["emissive_intensity"], 8.0);
    assert_eq!(out["tinted"]["base_color"], params["base_color"]);
    assert_eq!(out["tinted"]["emissive"], params["emissive"]);
    assert_eq!(out["tinted"]["emissive_intensity"], 2.0);
    assert_eq!(out["applied"], false);
    assert!(Arc::ptr_eq(
        &source,
        &world.get::<MeshRenderer>(entity).expect("mesh").material
    ));
    assert_eq!(source.base_color, [0.25; 4]);
    let LocalReply::Done(Ok(repeated)) =
        call_local(&mut world, "material.tint_preview", params.clone(), None)
    else {
        panic!("repeat must dispatch successfully");
    };
    assert_eq!(repeated, out);
    for (field, bad) in [
        ("base_color", json!([1.0, 0.0, 0.0])),
        ("base_color", json!([1.0, 0.0, 0.0, 1e100])),
        ("emissive", json!([1.0, null, 0.0])),
        ("emissive_intensity", Value::Null),
        ("emissive_intensity", json!(1e100)),
        ("emissive_intensity", json!("2")),
    ] {
        let mut invalid = params.clone();
        invalid[field] = bad;
        let LocalReply::Done(Err(error)) = call_local(&mut world, "material.tint_preview", invalid, None)
        else {
            panic!("invalid factors must fail");
        };
        assert_eq!(error.code, regia_agent::protocol::INVALID_PARAMS);
    }
    let mut overflow = params.clone();
    overflow["emissive"] = json!([f32::MAX, 1.0, 1.0]);
    assert!(
        matches!(call_local(&mut world, "material.tint_preview", overflow, None),
        LocalReply::Done(Err(error)) if error.code == regia_agent::protocol::INVALID_PARAMS)
    );
    let empty = world.spawn_empty().id();
    let mut missing = params.clone();
    missing["entity"] = json!(empty.to_bits());
    assert!(
        matches!(call_local(&mut world, "material.tint_preview", missing, None),
        LocalReply::Done(Err(error)) if error.code == regia_agent::protocol::NOT_FOUND)
    );
    world
        .resource_mut::<regia_agent::AgentPermissions>()
        .config
        .permissions
        .clear();
    assert!(
        matches!(call_local(&mut world, "material.tint_preview", params, None),
        LocalReply::Done(Err(error)) if error.code == regia_agent::protocol::PERMISSION_DENIED)
    );
    assert!(Arc::ptr_eq(
        &source,
        &world.get::<MeshRenderer>(entity).expect("mesh").material
    ));
}
