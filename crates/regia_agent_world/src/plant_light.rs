// SPDX-License-Identifier: MPL-2.0
//! `foliage.leaf_shade`: sky visibility and two-sided leaf light for a mesh the caller passes in
//! (ADR-16503, `book/agents/plant-light.md`).
//!
//! The bake is the plant-export crown light. The light terms are the same CPU mirror the leaf
//! shader uses. Nothing is written to the world.

use regia_procgen::botanic::{bake_crown_light, foliage_light, puff, through_face};
use regia_procgen::plant::{PlantMesh, SlotKind};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

const MAX_POSITIONS: usize = 4096;
const MAX_INDICES: usize = 12288;

fn bad(param: &str, expected: &str) -> RpcError {
    RpcError::wrong_type(param, expected)
}

fn bad_mesh(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "foliage_bad_mesh",
        message,
        "positions is at most 4096 finite [x, y, z] points; indices, when set, are a multiple of 3 and name those points",
    )
}

fn object(params: &Value) -> Result<&Map<String, Value>, RpcError> {
    match params {
        Value::Object(map) => Ok(map),
        Value::Null => {
            static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
            Ok(EMPTY.get_or_init(Map::new))
        }
        _ => Err(RpcError::invalid_params("params must be an object")),
    }
}

fn number(map: &Map<String, Value>, key: &str, min: f64, max: f64, default: f64) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default as f32),
        Some(v) => match v.as_f64() {
            Some(x) if x.is_finite() && x >= min && x <= max => Ok(x as f32),
            _ => Err(bad(key, &format!("a number in {min}..={max}"))),
        },
    }
}

fn vec3(map: &Map<String, Value>, key: &str, fallback: [f32; 3]) -> Result<[f32; 3], RpcError> {
    let Some(v) = map.get(key).filter(|v| !v.is_null()) else {
        return Ok(fallback);
    };
    let expected = "an array of 3 finite numbers within ±1e6";
    let arr = v
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad(key, expected))?;
    let mut out = [0.0f32; 3];
    for (slot, item) in out.iter_mut().zip(arr) {
        match item.as_f64() {
            Some(x) if x.is_finite() && x.abs() <= 1.0e6 => *slot = x as f32,
            _ => return Err(bad(key, expected)),
        }
    }
    Ok(out)
}

fn positions_of(value: &Value) -> Result<Vec<[f32; 3]>, RpcError> {
    let expected = "an array of [x, y, z] (finite, within ±1e6)";
    let arr = value.as_array().ok_or_else(|| bad("positions", expected))?;
    if arr.len() > MAX_POSITIONS {
        return Err(bad_mesh(format!(
            "positions holds {} vertices; at most {MAX_POSITIONS}",
            arr.len()
        )));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let xyz = item
            .as_array()
            .filter(|a| a.len() == 3)
            .ok_or_else(|| bad("positions", expected))?;
        let mut p = [0.0f32; 3];
        for (slot, coord) in p.iter_mut().zip(xyz) {
            match coord.as_f64() {
                Some(x) if x.is_finite() && x.abs() <= 1.0e6 => *slot = x as f32,
                _ => return Err(bad("positions", expected)),
            }
        }
        out.push(p);
    }
    Ok(out)
}

fn indices_of(value: &Value, verts: usize) -> Result<Vec<u32>, RpcError> {
    let arr = value
        .as_array()
        .ok_or_else(|| bad("indices", "an array of triangle indices"))?;
    if arr.len() > MAX_INDICES {
        return Err(bad_mesh(format!(
            "indices holds {} values; at most {MAX_INDICES}",
            arr.len()
        )));
    }
    if !arr.len().is_multiple_of(3) {
        return Err(bad_mesh("indices length is not a multiple of 3"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(i) = item.as_u64() else {
            return Err(bad_mesh("an index is not a non-negative integer"));
        };
        if i > u64::from(u32::MAX) || i as usize >= verts {
            return Err(bad_mesh(format!("index {i} is outside the {verts} positions")));
        }
        out.push(i as u32);
    }
    Ok(out)
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn length(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}

fn unit(v: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let len = length(v);
    if len > 1.0e-8 && len.is_finite() {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        fallback
    }
}

fn face_normal(positions: &[[f32; 3]], indices: &[u32]) -> [f32; 3] {
    if indices.len() < 3 {
        return [0.0, 1.0, 0.0];
    }
    let (i0, i1, i2) = (indices[0] as usize, indices[1] as usize, indices[2] as usize);
    if i0 >= positions.len() || i1 >= positions.len() || i2 >= positions.len() {
        return [0.0, 1.0, 0.0];
    }
    let ab = sub(positions[i1], positions[i0]);
    let ac = sub(positions[i2], positions[i0]);
    unit(cross(ab, ac), [0.0, 1.0, 0.0])
}

fn sky_range(positions: &[[f32; 3]], indices: &[u32], ao: f32, blend: f32) -> (f32, f32) {
    if positions.is_empty() || indices.is_empty() {
        return (1.0, 1.0);
    }
    let mut mesh = PlantMesh::default();
    {
        let slot = mesh.slot_mut("leaf", SlotKind::Leaf);
        slot.positions = positions.to_vec();
        slot.indices = indices.to_vec();
        slot.normals = vec![[0.0, 1.0, 0.0]; positions.len()];
    }
    bake_crown_light(&mut mesh, ao, blend);
    let Some(colors) = mesh.slots.first().map(|s| &s.colors) else {
        return (1.0, 1.0);
    };
    if colors.is_empty() {
        return (1.0, 1.0);
    }
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    for c in colors {
        let a = if c[3].is_finite() { c[3] } else { 1.0 };
        lo = lo.min(a);
        hi = hi.max(a);
    }
    (lo, hi)
}

fn pair(parts: [f32; 2]) -> Value {
    json!({ "reflected": parts[0], "through": parts[1] })
}

/// `foliage.leaf_shade { positions, indices?, light?, view?, puff?, ao_strength?, normal_blend? }`
/// → `{ sky_min, sky_max, front, back, puff_delta }`.
///
/// An empty `positions` array is a unit-card probe: sky is 1 and the light is taken on the +Y
/// face. Missing `positions`, a non-object, or a value of the wrong type is `F0002`. A mesh that
/// is too large, or whose indices are not a triangle list into `positions`, is `foliage_bad_mesh`.
/// A zero `light` or `view` uses `[0, 1, 0]` and `[0, 0, 1]`.
#[doc(hidden)]
pub fn leaf_shade(params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    let positions = match map.get("positions") {
        Some(v) => positions_of(v)?,
        None => return Err(bad("positions", "an array of [x, y, z]")),
    };
    let indices = match map.get("indices") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => indices_of(v, positions.len())?,
    };
    let light = unit(vec3(map, "light", [0.0, 1.0, 0.0])?, [0.0, 1.0, 0.0]);
    let view = unit(vec3(map, "view", [0.0, 0.0, 1.0])?, [0.0, 0.0, 1.0]);
    let puff_amt = number(map, "puff", -4.0, 4.0, 0.0)?;
    let ao = number(map, "ao_strength", 0.0, 4.0, 0.7)?;
    let blend = number(map, "normal_blend", 0.0, 4.0, 0.55)?;
    let (sky_min, sky_max) = sky_range(&positions, &indices, ao, blend);
    let normal = if indices.is_empty() {
        [0.0, 1.0, 0.0]
    } else {
        face_normal(&positions, &indices)
    };
    let vol = dot(view, light);
    let front_through = through_face(normal, light);
    let back_n = [-normal[0], -normal[1], -normal[2]];
    let back_through = through_face(back_n, light);
    let front = foliage_light(dot(normal, light), front_through, vol);
    let back = foliage_light(dot(back_n, light), back_through, vol);
    let dp = [1.0, 0.0, 0.0];
    let sheared = puff(dp, normal, view, puff_amt);
    let delta = length(sub(sheared, dp));
    Ok(json!({
        "sky_min": sky_min,
        "sky_max": sky_max,
        "front": pair(front),
        "back": pair(back),
        "puff_delta": delta,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d["code"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn a_missing_mesh_is_a_param_error_and_an_empty_one_is_a_full_sky() {
        for params in [json!({}), Value::Null, json!("nope"), json!([1])] {
            let err = leaf_shade(&params).expect_err("bad params");
            assert_eq!(code(&err), "F0002", "{params}");
        }
        let probe = leaf_shade(&json!({ "positions": [] })).expect("probe");
        crate::contract::assert_result_named("foliage.leaf_shade", &probe);
        assert_eq!(probe["sky_min"], 1.0);
        assert_eq!(probe["sky_max"], 1.0);
        assert!(probe["puff_delta"].as_f64().unwrap_or(1.0) < 1.0e-5);
    }

    #[test]
    fn a_lit_face_reflects_and_the_far_face_transmits() {
        let out = leaf_shade(&json!({
            "positions": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            "indices": [0, 1, 2],
            "light": [0.0, 0.0, 1.0],
            "view": [0.0, 0.0, 1.0],
        }))
        .expect("shade");
        let front_r = out["front"]["reflected"].as_f64().unwrap_or(0.0);
        let back_r = out["back"]["reflected"].as_f64().unwrap_or(0.0);
        let front_t = out["front"]["through"].as_f64().unwrap_or(0.0);
        let back_t = out["back"]["through"].as_f64().unwrap_or(0.0);
        assert!(front_r > back_r, "front {front_r} back {back_r}");
        assert!(back_t > front_t, "through front {front_t} back {back_t}");
        assert!(out["sky_min"].as_f64().unwrap_or(0.0) > 0.5);
        assert!(out["sky_max"].as_f64().unwrap_or(2.0) <= 1.0 + 1.0e-4);
    }

    #[test]
    fn puff_moves_the_sample_only_when_it_is_on() {
        let still = leaf_shade(&json!({
            "positions": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            "indices": [0, 1, 2],
            "view": [0.6, 0.0, 0.8],
            "puff": 0.0,
        }))
        .expect("still");
        assert!(still["puff_delta"].as_f64().unwrap_or(1.0) < 1.0e-5);
        let moved = leaf_shade(&json!({
            "positions": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            "indices": [0, 1, 2],
            "view": [0.6, 0.0, 0.8],
            "puff": 0.45,
        }))
        .expect("moved");
        assert!(moved["puff_delta"].as_f64().unwrap_or(0.0) > 1.0e-3);
    }

    #[test]
    fn a_broken_index_list_is_foliage_bad_mesh() {
        crate::contract::assert_listed("foliage.leaf_shade", "foliage_bad_mesh");
        let positions = json!([[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]);
        for params in [
            json!({ "positions": positions.clone(), "indices": [0, 1] }),
            json!({ "positions": positions.clone(), "indices": [0, 1, 9] }),
            json!({ "positions": positions, "indices": [0, 1, "a"] }),
        ] {
            let err = leaf_shade(&params).expect_err("mesh");
            assert_eq!(code(&err), "foliage_bad_mesh", "{params}");
        }
        let mut many = Vec::new();
        for _ in 0..4097 {
            many.push(json!([0.0, 0.0, 0.0]));
        }
        let err = leaf_shade(&json!({ "positions": many })).expect_err("cap");
        assert_eq!(code(&err), "foliage_bad_mesh");
    }
}
