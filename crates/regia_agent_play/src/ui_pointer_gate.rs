// SPDX-License-Identifier: MPL-2.0
//! `ui.pointer_gate {}`: what the runtime UI keeps from gameplay this frame (book `agents/ui-input.md`,
//! `docs/specs/18` § 4 input routing, ADR-7070, ADR-9450): whether gameplay mouse bindings are hidden,
//! which contexts are exempt, the fingers the UI took, and the node under the pointer.

use regia_ecs::prelude::*;
use regia_input::{Touches, UiPointerGate};
use regia_ui::UiPointer;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// `ui.pointer_gate`: the gate, the pointer's hovered and pressed nodes, and every finger down with
/// whether the UI owns it. `installed` is false without the input plugin's gate.
#[doc(hidden)]
pub fn pointer_gate(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !params.is_null() && params.as_object().is_none_or(|o| !o.is_empty()) {
        let sent = params
            .as_object()
            .and_then(|o| o.keys().next())
            .map_or_else(String::new, |key| format!(", not `{key}`"));
        return Err(RpcError::new(
            INVALID_PARAMS,
            "ui_pointer_gate_bad_params",
            format!("bad `ui.pointer_gate` parameters: it takes none{sent}"),
            "pass {}",
        ));
    }
    let pointer = world.get_resource::<UiPointer>();
    let node = |e: Option<Entity>| e.map_or(Value::Null, |e| json!(e.to_bits()));
    let hovered = node(pointer.and_then(|p| p.hovered));
    let pressed = node(pointer.and_then(|p| p.pressed));
    let fingers: Vec<Value> = world.get_resource::<Touches>().map_or_else(Vec::new, |t| {
        t.iter()
            .map(|p| json!({ "id": p.id, "phase": format!("{:?}", p.phase), "ui_owned": t.ui_owned(p.id) }))
            .collect()
    });
    let Some(gate) = world.get_resource::<UiPointerGate>() else {
        return Ok(json!({
            "installed": false,
            "hovered": hovered,
            "pressed": pressed,
            "fingers": fingers,
        }));
    };
    Ok(json!({
        "installed": true,
        "ui_consumed": gate.ui_consumed,
        "exempt_contexts": gate.exempt_contexts,
        "ui_touches": gate.ui_touches,
        "hovered": hovered,
        "pressed": pressed,
        "fingers": fingers,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.init_resource::<UiPointer>();
        world.init_resource::<Touches>();
        world
    }

    #[test]
    fn reports_absent_and_installed_gates() {
        let mut world = world();
        let out = pointer_gate(&mut world, &json!({})).expect("absent");
        assert_eq!(out["installed"], json!(false));
        assert_eq!(out["hovered"], Value::Null);

        let mut gate = UiPointerGate {
            ui_consumed: true,
            ..Default::default()
        };
        gate.ui_touches.push(4);
        world.insert_resource(gate);
        let button = world.spawn_empty().id();
        world.resource_mut::<UiPointer>().hovered = Some(button);
        let out = pointer_gate(&mut world, &Value::Null).expect("installed");
        assert_eq!(out["installed"], json!(true));
        assert_eq!(out["ui_consumed"], json!(true));
        assert_eq!(out["ui_touches"], json!([4]));
        assert_eq!(out["exempt_contexts"], json!(["Menu"]));
        assert_eq!(out["hovered"], json!(button.to_bits()));
    }

    #[test]
    fn errors_name_their_codes() {
        let mut world = world();
        for bad in [json!({ "x": 1 }), json!([1]), json!("gate")] {
            let err = pointer_gate(&mut world, &bad).expect_err("error");
            assert_eq!(
                err.data.expect("data")["code"],
                json!("ui_pointer_gate_bad_params"),
                "{bad}"
            );
        }
    }

    #[test]
    fn ui_pointer_gate_answers_through_the_dispatcher() {
        let mut world = world();
        world.insert_resource(crate::safety::AgentPermissions {
            config: crate::safety::AgentConfig::fail_closed(),
            source: None,
        });
        world.insert_resource(UiPointerGate::default());
        let out = crate::dispatch::call_in_process(&mut world, "ui.pointer_gate", json!({}))
            .expect("synchronous method")
            .expect("gate");
        assert_eq!(out["installed"], json!(true));
        assert_eq!(out["ui_consumed"], json!(false));
        let err = crate::dispatch::call_in_process(&mut world, "ui.pointer_gate", json!({ "x": 1 }))
            .expect("synchronous method")
            .expect_err("bad params");
        assert_eq!(
            err.data.expect("data")["code"],
            json!("ui_pointer_gate_bad_params")
        );
    }
}
