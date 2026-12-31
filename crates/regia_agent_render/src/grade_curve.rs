// SPDX-License-Identifier: MPL-2.0
//! `render.get_curve`: sample a photographic grade curve (ADR-15276, `book/agents/grade-tools.md`).
//!
//! A pure function of the arguments. Omitted knots are the identity line. It does not read an entity.

use regia_render::{GradeCurve, PhotographicGrade, sample_curve};
use serde_json::{Value, json};

use crate::post_volumes::{check_fields, invalid, object};
use crate::protocol::RpcError;

const FIELDS: &[&str] = &[
    "curve",
    "x",
    "points",
    "shadows",
    "darks",
    "lights",
    "highlights",
    "split_shadows",
    "split_darks",
    "split_lights",
];

/// `render.get_curve { curve, x, points?, shadows?, darks?, lights?, highlights?, split_*? }`.
///
/// `curve` is `master`, `red`, `green`, `blue` or `parametric`. `x` is 0..1. `points` is eight Y
/// values for a point curve. The parametric amounts are −100..100 and the splits are 0..100.
#[doc(hidden)]
pub fn get_curve(params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, FIELDS)?;
    let name = map.get("curve").and_then(Value::as_str).ok_or_else(|| {
        invalid(
            "unknown_curve",
            "`curve` must be master, red, green, blue or parametric",
        )
    })?;
    let curve = GradeCurve::parse(name).ok_or_else(|| {
        invalid(
            "unknown_curve",
            "`curve` must be master, red, green, blue or parametric",
        )
    })?;
    let x = match map.get("x") {
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
            .ok_or_else(|| invalid("invalid_sample", "`x` must be a finite number from 0 to 1"))?
            as f32,
        None => {
            return Err(invalid(
                "invalid_sample",
                "`x` must be a finite number from 0 to 1",
            ));
        }
    };
    let mut photo = PhotographicGrade::default();
    if let Some(points) = optional_points(map.get("points"))? {
        match curve {
            GradeCurve::Master => photo.curve_master = points,
            GradeCurve::Red => photo.curve_red = points,
            GradeCurve::Green => photo.curve_green = points,
            GradeCurve::Blue => photo.curve_blue = points,
            GradeCurve::Parametric => {}
        }
    }
    let amount = |key: &str| optional_amount(map.get(key), key, -100.0, 100.0);
    let split = |key: &str| optional_amount(map.get(key), key, 0.0, 100.0);
    if let Some(v) = amount("shadows")? {
        photo.curve_shadows = v;
    }
    if let Some(v) = amount("darks")? {
        photo.curve_darks = v;
    }
    if let Some(v) = amount("lights")? {
        photo.curve_lights = v;
    }
    if let Some(v) = amount("highlights")? {
        photo.curve_highlights = v;
    }
    if let Some(v) = split("split_shadows")? {
        photo.split_shadows = v;
    }
    if let Some(v) = split("split_darks")? {
        photo.split_darks = v;
    }
    if let Some(v) = split("split_lights")? {
        photo.split_lights = v;
    }
    Ok(json!({ "y": sample_curve(&photo, curve, x) }))
}

fn optional_points(value: Option<&Value>) -> Result<Option<[f32; 8]>, RpcError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(array) = value.as_array().filter(|a| a.len() == 8) else {
        return Err(invalid(
            "invalid_sample",
            "`points` must be 8 numbers from 0 to 1",
        ));
    };
    let mut out = [0.0f32; 8];
    for (slot, item) in out.iter_mut().zip(array) {
        let Some(n) = item.as_f64().filter(|n| n.is_finite() && (0.0..=1.0).contains(n)) else {
            return Err(invalid(
                "invalid_sample",
                "`points` must be 8 numbers from 0 to 1",
            ));
        };
        *slot = n as f32;
    }
    Ok(Some(out))
}

fn optional_amount(value: Option<&Value>, key: &str, lo: f64, hi: f64) -> Result<Option<f32>, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite() && (lo..=hi).contains(n))
            .map(|n| Some(n as f32))
            .ok_or_else(|| {
                invalid(
                    "invalid_sample",
                    format!("`{key}` must be a number from {lo} to {hi}"),
                )
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn identity_master_is_the_line() {
        let value = get_curve(&json!({ "curve": "master", "x": 0.5 })).expect("sample");
        let y = value["y"].as_f64().expect("y");
        assert!((y - 0.5).abs() < 1.0e-3, "{y}");
    }

    #[test]
    fn master_knots_pass_through_the_sample() {
        let knots = [0.0, 0.05, 0.2, 0.45, 0.7, 0.85, 0.95, 1.0];
        let value = get_curve(&json!({
            "curve": "master",
            "x": 3.0 / 7.0,
            "points": knots,
        }))
        .expect("sample");
        let y = value["y"].as_f64().expect("y");
        assert!((y - 0.45).abs() < 1.0e-3, "{y}");
    }

    #[test]
    fn unknown_curve_and_a_bad_sample_are_refused() {
        let err = get_curve(&json!({ "curve": "hsl", "x": 0.2 })).expect_err("name");
        assert_eq!(reason(&err), "unknown_curve");
        let err = get_curve(&json!({ "curve": "master", "x": 1.5 })).expect_err("x");
        assert_eq!(reason(&err), "invalid_sample");
    }
}
