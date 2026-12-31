// SPDX-License-Identifier: MPL-2.0
//! `render.view_model` (ADR-16445): read or replace the view-model camera.
//!
//! An empty parameter object, a non-object, or an object with none of `fov`, `near` and
//! `enabled_layers` reads the resource (the defaults when it is absent). Any of those keys
//! writes only the keys that are present, after every present key has been checked.
//! `ui.view_models` is a different feature.

use regia_app::prelude::*;
use regia_render::ViewModelSettings;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

const CODE_FOV: &str = "view_model_fov";
const CODE_NEAR: &str = "view_model_near";
const CODE_LAYERS: &str = "view_model_layers";

fn fail(code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn snapshot(settings: ViewModelSettings) -> Value {
    json!({
        "fov": settings.fov_y,
        "near": settings.near,
        "enabled_layers": settings.enabled_layers,
    })
}

fn current(world: &World) -> ViewModelSettings {
    world
        .get_resource::<ViewModelSettings>()
        .copied()
        .unwrap_or_default()
}

fn parse_fov(value: &Value) -> Result<f32, RpcError> {
    let Some(n) = value.as_f64() else {
        return Err(fail(
            CODE_FOV,
            "`fov` must be a number of radians",
            "fov is a finite number in (0, pi)",
        ));
    };
    if n.is_finite() && n > 0.0 && n < std::f64::consts::PI {
        Ok(n as f32)
    } else {
        Err(fail(
            CODE_FOV,
            format!("`fov` must be in (0, pi) radians (got {n})"),
            "fov is a finite number in (0, pi)",
        ))
    }
}

fn parse_near(value: &Value) -> Result<f32, RpcError> {
    let Some(n) = value.as_f64() else {
        return Err(fail(
            CODE_NEAR,
            "`near` must be a number of meters",
            "near is finite and greater than 0",
        ));
    };
    if n.is_finite() && n > 0.0 {
        let stored = n as f32;
        Ok(if stored.is_finite() { stored } else { f32::MAX })
    } else {
        Err(fail(
            CODE_NEAR,
            format!("`near` must be finite and greater than 0 (got {n})"),
            "near is finite and greater than 0",
        ))
    }
}

fn parse_layers(value: &Value) -> Result<u32, RpcError> {
    let hint = "enabled_layers is an integer from 0 to 1024; 0 draws none";
    let Some(number) = value.as_number() else {
        return Err(fail(CODE_LAYERS, "`enabled_layers` must be an integer", hint));
    };
    if let Some(n) = number.as_u64() {
        if n <= 1024 {
            return Ok(n as u32);
        }
    } else if let Some(n) = number.as_f64()
        && n.is_finite()
        && (0.0..=1024.0).contains(&n)
        && n.fract() == 0.0
    {
        return Ok(n as u32);
    }
    Err(fail(
        CODE_LAYERS,
        "`enabled_layers` must be an integer from 0 to 1024",
        hint,
    ))
}

/// `render.view_model`: get the camera, or set the fields that are present.
#[doc(hidden)]
pub fn view_model(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Value::Object(obj) = params else {
        return Ok(snapshot(current(world)));
    };
    if !obj.contains_key("fov") && !obj.contains_key("near") && !obj.contains_key("enabled_layers") {
        return Ok(snapshot(current(world)));
    }
    let fov = obj.get("fov").map(parse_fov).transpose()?;
    let near = obj.get("near").map(parse_near).transpose()?;
    let layers = obj.get("enabled_layers").map(parse_layers).transpose()?;
    let before_settings = current(world);
    let mut settings = before_settings;
    if let Some(fov) = fov {
        settings.fov_y = fov;
    }
    if let Some(near) = near {
        settings.near = near;
    }
    if let Some(layers) = layers {
        settings.enabled_layers = layers;
    }
    world.insert_resource(settings);
    Ok(json!({
        "before": snapshot(before_settings),
        "after": snapshot(settings),
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn code(error: &RpcError) -> String {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn get_uses_defaults_and_a_partial_set_keeps_the_other_fields() {
        let mut world = World::new();
        let got = view_model(&mut world, &json!({})).expect("get");
        let fov = got["fov"].as_f64().expect("fov");
        assert!((fov - f64::from(std::f32::consts::FRAC_PI_4)).abs() < 1.0e-5);
        assert!((got["near"].as_f64().expect("near") - 0.05).abs() < 1.0e-6);
        assert_eq!(got["enabled_layers"], 1);
        let set = view_model(&mut world, &json!({ "near": 0.02 })).expect("set");
        assert!((set["before"]["near"].as_f64().expect("before") - 0.05).abs() < 1.0e-6);
        assert!((set["after"]["near"].as_f64().expect("after") - 0.02).abs() < 1.0e-6);
        assert!((set["after"]["fov"].as_f64().expect("fov") - fov).abs() < 1.0e-5);
        assert!(view_model(&mut world, &Value::Null).is_ok());
    }

    #[test]
    fn fov_near_and_layers_reject_bad_values_without_writing() {
        let mut world = World::new();
        world.insert_resource(ViewModelSettings {
            fov_y: 1.0,
            near: 0.2,
            enabled_layers: 2,
        });
        assert_eq!(
            code(&view_model(&mut world, &json!({ "fov": 0.0 })).unwrap_err()),
            CODE_FOV
        );
        assert_eq!(
            code(&view_model(&mut world, &json!({ "fov": "x" })).unwrap_err()),
            CODE_FOV
        );
        assert_eq!(
            code(&view_model(&mut world, &json!({ "near": -1.0 })).unwrap_err()),
            CODE_NEAR
        );
        assert_eq!(
            code(&view_model(&mut world, &json!({ "enabled_layers": 1.5 })).unwrap_err()),
            CODE_LAYERS
        );
        assert_eq!(
            code(&view_model(&mut world, &json!({ "enabled_layers": null })).unwrap_err()),
            CODE_LAYERS
        );
        let kept = world.resource::<ViewModelSettings>();
        assert_eq!(kept.fov_y, 1.0);
        assert_eq!(kept.near, 0.2);
        assert_eq!(kept.enabled_layers, 2);
    }

    #[test]
    fn a_huge_finite_near_is_stored_as_f32_max() {
        let mut world = World::new();
        let set = view_model(&mut world, &json!({ "near": 1e308 })).expect("near");
        assert_eq!(set["after"]["near"].as_f64().expect("near"), f64::from(f32::MAX));
        assert!(view_model(&mut world, &json!({ "fov": 1.5 })).is_ok());
        assert!(view_model(&mut world, &json!({ "enabled_layers": 0 })).is_ok());
        assert_eq!(world.resource::<ViewModelSettings>().enabled_layers, 0);
    }

    #[test]
    fn an_invalid_field_does_not_apply_a_valid_sibling() {
        let mut world = World::new();
        let error = view_model(&mut world, &json!({ "fov": 1.0, "near": 0.0 })).unwrap_err();
        assert_eq!(code(&error), CODE_NEAR);
        assert!(world.get_resource::<ViewModelSettings>().is_none());
    }

    #[test]
    fn get_entity_reports_view_model_membership_and_fields() {
        let mut app = App::new();
        regia_render::register_render_types(&mut app);
        let entity = app
            .world_mut()
            .spawn(regia_render::ViewModel {
                layer: 2,
                cast_shadows: true,
            })
            .id();
        let got = crate::scene::get_entity(app.world_mut(), &json!({ "entity": entity.to_bits() }))
            .expect("get_entity");
        let vm = &got["components"]["ViewModel"]["value"];
        assert_eq!(vm["layer"], 2);
        assert_eq!(vm["cast_shadows"], true);
    }
}
