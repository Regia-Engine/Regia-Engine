// SPDX-License-Identifier: MPL-2.0
//! Material anisotropic filtering on the agent protocol (`book/agents/material-samplers.md`,
//! ADR-14590): `render.set_anisotropy` switches the runtime renderer's material samplers
//! ([`regia_render::FrameRenderer::set_material_anisotropy`]) while the app runs.

use regia_app::prelude::*;
use regia_render::{MaterialAnisotropy, RenderDevice, RuntimeRenderer};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// The accepted `anisotropy` values, in menu order.
fn accepted() -> String {
    MaterialAnisotropy::ALL
        .iter()
        .map(|a| format!("\"{}\"", a.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reads `anisotropy` as a string (`"off"`, `"8"`, `"x8"`) or a whole number (`8`).
fn parse(params: &Value) -> Result<MaterialAnisotropy, RpcError> {
    let raw = params
        .get("anisotropy")
        .ok_or_else(|| RpcError::invalid_params(format!("pass `anisotropy` (one of {})", accepted())))?;
    let text = match raw {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    MaterialAnisotropy::parse(&text)
        .ok_or_else(|| RpcError::invalid_params(format!("`anisotropy` must be one of {}", accepted())))
}

fn setting_json(renderer: &regia_render::FrameRenderer) -> Value {
    let setting = renderer.material_anisotropy_setting();
    json!({
        "anisotropy": setting.as_str(),
        "clamp": setting.clamp(),
    })
}

/// `render.set_anisotropy {anisotropy}`: sets the material samplers' anisotropic filtering
/// (`"off"`, `"1"`, `"2"`, `"4"`, `"8"` or `"16"`). Returns the setting and sampler clamp
/// before and after; the next frame draws with the new samplers.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let anisotropy = parse(params)?;
    let device = world.get_resource::<RenderDevice>().cloned().ok_or_else(|| {
        RpcError::not_found(
            "no RenderDevice resource in this app",
            "add regia_render::RenderPlugin (a host driving FrameRenderer itself calls \
                 FrameRenderer::set_material_anisotropy)",
        )
    })?;
    let mut renderer = world.get_resource_mut::<RuntimeRenderer>().ok_or_else(|| {
        RpcError::not_found(
            "no RuntimeRenderer resource in this app",
            "add regia_render::RenderPlugin (a host driving FrameRenderer itself calls \
                 FrameRenderer::set_material_anisotropy)",
        )
    })?;
    let before = setting_json(&renderer.0);
    renderer.0.set_material_anisotropy(&device, anisotropy);
    let after = setting_json(&renderer.0);
    Ok(json!({ "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::FrameRenderer;

    #[test]
    fn reads_every_menu_value_and_refuses_the_rest() {
        for a in MaterialAnisotropy::ALL {
            assert_eq!(
                parse(&json!({ "anisotropy": a.as_str() })).expect("menu value"),
                a
            );
        }
        assert_eq!(
            parse(&json!({ "anisotropy": 4 })).expect("number"),
            MaterialAnisotropy::X4
        );
        assert_eq!(
            parse(&json!({ "anisotropy": "x2" })).expect("x prefix"),
            MaterialAnisotropy::X2
        );
        assert!(parse(&json!({})).is_err());
        assert!(parse(&json!({ "anisotropy": "3" })).is_err());
        assert!(parse(&json!({ "anisotropy": true })).is_err());
    }

    #[test]
    fn needs_a_device_and_a_renderer() {
        let mut world = World::new();
        world.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        let err = set(&mut world, &json!({ "anisotropy": "4" })).expect_err("no device");
        assert!(format!("{err:?}").contains("RenderDevice"));
        assert!(set(&mut world, &json!({ "anisotropy": "3" })).is_err());
    }
}
