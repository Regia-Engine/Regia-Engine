// SPDX-License-Identifier: MPL-2.0
//! The per-object motion blur limit through the entity component methods
//! (`book/agents/object-motion-blur.md`, ADR-16999).

#![cfg(test)]

use regia_app::prelude::*;
use regia_render::{MotionBlurScope, ObjectMotionBlur};
use serde_json::json;

#[test]
fn component_methods_add_set_read_and_remove_a_limit() {
    let mut app = App::new();
    regia_render::register_render_types(&mut app);
    let world = app.world_mut();
    let entity = world.spawn_empty().id();
    let bits = entity.to_bits();
    crate::scene::add_component(
        world,
        &json!({
            "entity": bits,
            "component": "ObjectMotionBlur",
            "value": { "scale": 0.0, "scope": "OwnMotion", "keep_spin": 1.0 }
        }),
    )
    .expect("add");
    assert_eq!(
        world.get::<ObjectMotionBlur>(entity),
        Some(&ObjectMotionBlur {
            scale: 0.0,
            scope: MotionBlurScope::OwnMotion,
            keep_spin: 1.0,
        })
    );
    let set = crate::scene::set_property(
        world,
        &json!({ "entity": bits, "component": "ObjectMotionBlur", "path": "scale", "value": 0.5 }),
    )
    .expect("set the scale");
    assert_eq!((&set["before"], &set["after"]), (&json!(0.0), &json!(0.5)));
    crate::scene::set_property(
        world,
        &json!({
            "entity": bits, "component": "ObjectMotionBlur", "path": "scope", "value": "WholeMotion"
        }),
    )
    .expect("set the scope");
    let got = crate::scene::get_entity(world, &json!({ "entity": bits })).expect("get");
    assert_eq!(
        got["components"]["ObjectMotionBlur"]["value"],
        json!({ "scale": 0.5, "scope": "WholeMotion", "keep_spin": 1.0 })
    );
    crate::scene::remove_component(world, &json!({ "entity": bits, "component": "ObjectMotionBlur" }))
        .expect("remove");
    assert!(world.get::<ObjectMotionBlur>(entity).is_none());
}
