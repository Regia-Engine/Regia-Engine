// SPDX-License-Identifier: MPL-2.0
//! `detsim.projectile_hull_cast`: a swept sphere against convex hull parts (ADR-15628).
//!
//! The default solid is each part's face planes. `solid` `"bounds"` uses the part's bounding
//! sphere instead, which is the stand-in a hull without planes used to answer. `rewind` reads
//! the pose from `regia_phys_core::history::HitHistory` and accepts planes only. An equal
//! fraction keeps the earlier hull in the request, then the earlier part, for both sources.
//!
//! Errors: `projectile_hull_bad_input` (`data.field` names the field) and `projectile_hull_limit`.

use regia_detsim::projectile::{HullScanHits, SegmentQuery};
use regia_phys_core::history::{HitHistory, HitHistorySettings, HitPart, HitSample, HitTime, HitVolume};
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

const MAX_HULLS: usize = 32;
const MAX_PARTS: usize = 16;
const MAX_PLANES: usize = 64;
const DEFAULT_RADIUS: f32 = 0.05;
const MAX_ABS: f32 = 1.0e9;
/// Squared length of a unit quaternion or plane normal may differ from 1 by at most this.
const UNIT_TOL_SQ: f32 = 1.0e-4;

struct ParsedPart {
    planes: Vec<[f32; 4]>,
    bound_centre: Vec3,
    bound_radius: f32,
    sphere_centre: Vec3,
    sphere_radius: f32,
}

struct ParsedHull {
    body: u32,
    pos: Vec3,
    rotation: Quaternion,
    next_pos: Option<Vec3>,
    parts: Vec<ParsedPart>,
}

struct Request {
    from: Vec3,
    to: Vec3,
    radius: f32,
    ignore_body: Option<u32>,
    hulls: Vec<ParsedHull>,
    bounds: bool,
    frac: Option<f32>,
}

fn bad(field: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(
        INVALID_PARAMS,
        "projectile_hull_bad_input",
        message,
        "see book/agents/projectile-hulls.md",
    );
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("field".into(), Value::String(field.into()));
    }
    error
}

fn limit(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "projectile_hull_limit",
        message,
        "at most 32 hulls, 16 parts each, 64 planes each; see book/agents/projectile-hulls.md",
    )
}

fn object<'a>(value: &'a Value, field: &str) -> Result<&'a Map<String, Value>, RpcError> {
    value
        .as_object()
        .ok_or_else(|| bad(field, format!("`{field}` must be an object")))
}

fn unknown(map: &Map<String, Value>, allowed: &[&str], field: &str) -> Result<(), RpcError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(bad(field, format!("`{field}` has unknown field `{key}`")));
        }
    }
    Ok(())
}

fn finite_f32(value: &Value, field: &str) -> Result<f32, RpcError> {
    let n = value
        .as_f64()
        .map(|n| n as f32)
        .filter(|n| n.is_finite())
        .ok_or_else(|| bad(field, format!("`{field}` must be a finite number")))?;
    Ok(n)
}

fn vec3_of(value: &Value, field: &str) -> Result<Vec3, RpcError> {
    let items = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad(field, format!("`{field}` must be [x, y, z]")))?;
    let mut c = [0.0f32; 3];
    for (slot, item) in c.iter_mut().zip(items) {
        *slot = finite_f32(item, field)?;
    }
    let out = Vec3::new(c[0], c[1], c[2]);
    if out.x.abs() > MAX_ABS || out.y.abs() > MAX_ABS || out.z.abs() > MAX_ABS {
        return Err(bad(field, format!("`{field}` must stay within 1e9")));
    }
    Ok(out)
}

fn opt_vec3(map: &Map<String, Value>, key: &str, field: &str) -> Result<Option<Vec3>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(vec3_of(value, field)?)),
    }
}

fn u32_of(value: &Value, field: &str) -> Result<u32, RpcError> {
    let n = value
        .as_u64()
        .ok_or_else(|| bad(field, format!("`{field}` must be an integer from 0")))?;
    u32::try_from(n).map_err(|_| bad(field, format!("`{field}` does not fit in u32")))
}

fn quat_of(value: &Value, field: &str) -> Result<Quaternion, RpcError> {
    let items = value
        .as_array()
        .filter(|a| a.len() == 4)
        .ok_or_else(|| bad(field, format!("`{field}` must be [x, y, z, w]")))?;
    let mut c = [0.0f32; 4];
    for (slot, item) in c.iter_mut().zip(items) {
        *slot = finite_f32(item, field)?;
    }
    let len2 = c[0] * c[0] + c[1] * c[1] + c[2] * c[2] + c[3] * c[3];
    if (len2 - 1.0).abs() > UNIT_TOL_SQ {
        return Err(bad(field, format!("`{field}` must be a unit quaternion")));
    }
    Ok(Quaternion::new(Vec3::new(c[0], c[1], c[2]), c[3]))
}

fn box_planes(centre: Vec3, half: Vec3) -> Vec<[f32; 4]> {
    let (cx, cy, cz) = (centre.x, centre.y, centre.z);
    let (hx, hy, hz) = (half.x, half.y, half.z);
    vec![
        [1.0, 0.0, 0.0, cx + hx],
        [-1.0, 0.0, 0.0, -cx + hx],
        [0.0, 1.0, 0.0, cy + hy],
        [0.0, -1.0, 0.0, -cy + hy],
        [0.0, 0.0, 1.0, cz + hz],
        [0.0, 0.0, -1.0, -cz + hz],
    ]
}

fn parse_planes(value: &Value, field: &str) -> Result<Vec<[f32; 4]>, RpcError> {
    let items = value
        .as_array()
        .ok_or_else(|| bad(field, format!("`{field}` must be an array of planes")))?;
    if items.is_empty() {
        return Err(bad(field, format!("`{field}` needs at least one plane")));
    }
    if items.len() > MAX_PLANES {
        return Err(limit(format!("`{field}` has more than {MAX_PLANES} planes")));
    }
    let mut planes = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let row = item
            .as_array()
            .filter(|a| a.len() == 4)
            .ok_or_else(|| bad(field, format!("`{field}[{i}]` must be [nx, ny, nz, w]")))?;
        let mut c = [0.0f32; 4];
        for (slot, n) in c.iter_mut().zip(row) {
            *slot = finite_f32(n, field)?;
        }
        let len2 = c[0] * c[0] + c[1] * c[1] + c[2] * c[2];
        if (len2 - 1.0).abs() > UNIT_TOL_SQ || c[3].abs() > MAX_ABS {
            return Err(bad(
                field,
                format!("`{field}[{i}]` needs a unit normal and a finite offset within 1e9"),
            ));
        }
        planes.push(c);
    }
    Ok(planes)
}

fn parse_part(value: &Value, field: &str, bounds: bool) -> Result<ParsedPart, RpcError> {
    let map = object(value, field)?;
    unknown(
        map,
        &["center", "half", "planes", "bound_center", "bound_radius"],
        field,
    )?;
    let has_box = map.contains_key("center") || map.contains_key("half");
    let has_planes = map.contains_key("planes");
    if has_box == has_planes {
        return Err(bad(field, "a part is either { center, half } or { planes }"));
    }
    if has_box {
        let centre = match map.get("center") {
            Some(v) => vec3_of(v, &format!("{field}.center"))?,
            None => return Err(bad(field, "a box part needs center and half")),
        };
        let half = match map.get("half") {
            Some(v) => vec3_of(v, &format!("{field}.half"))?,
            None => return Err(bad(field, "a box part needs center and half")),
        };
        if half.x < 0.0 || half.y < 0.0 || half.z < 0.0 {
            return Err(bad(field, "half extents must be zero or positive"));
        }
        let radius = half.length();
        return Ok(ParsedPart {
            planes: box_planes(centre, half),
            bound_centre: centre,
            bound_radius: radius,
            sphere_centre: centre,
            sphere_radius: radius,
        });
    }
    let planes = match map.get("planes") {
        Some(v) => parse_planes(v, &format!("{field}.planes"))?,
        None => return Err(bad(field, "a plane part needs planes")),
    };
    let bound_centre = opt_vec3(map, "bound_center", &format!("{field}.bound_center"))?.unwrap_or(Vec3::ZERO);
    let bound_radius = match map.get("bound_radius") {
        None | Some(Value::Null) => None,
        Some(v) => Some(finite_f32(v, &format!("{field}.bound_radius"))?),
    };
    if bounds {
        let radius = bound_radius
            .ok_or_else(|| bad(field, "solid \"bounds\" on a plane part needs bound_radius >= 0"))?;
        if radius < 0.0 {
            return Err(bad(field, "solid \"bounds\" needs bound_radius >= 0"));
        }
        return Ok(ParsedPart {
            planes,
            bound_centre,
            bound_radius: radius,
            sphere_centre: bound_centre,
            sphere_radius: radius,
        });
    }
    Ok(ParsedPart {
        planes,
        bound_centre,
        bound_radius: bound_radius.unwrap_or(-1.0),
        sphere_centre: bound_centre,
        sphere_radius: 0.0,
    })
}

fn parse_hull(value: &Value, index: usize, rewind: bool, bounds: bool) -> Result<ParsedHull, RpcError> {
    let field = format!("hulls[{index}]");
    let map = object(value, &field)?;
    unknown(map, &["body", "pos", "rotation", "next_pos", "parts"], &field)?;
    let body = match map.get("body") {
        Some(v) => u32_of(v, &format!("{field}.body"))?,
        None => return Err(bad(&field, "a hull needs body")),
    };
    let pos = opt_vec3(map, "pos", &format!("{field}.pos"))?.unwrap_or(Vec3::ZERO);
    let rotation = match map.get("rotation") {
        None | Some(Value::Null) => Quaternion::IDENTITY,
        Some(v) => quat_of(v, &format!("{field}.rotation"))?,
    };
    let next_pos = opt_vec3(map, "next_pos", &format!("{field}.next_pos"))?;
    if rewind && next_pos.is_none() {
        return Err(bad(&field, "rewind requires next_pos"));
    }
    if !rewind && next_pos.is_some() {
        return Err(bad(&field, "next_pos is only used with rewind"));
    }
    let parts_v = map
        .get("parts")
        .ok_or_else(|| bad(&field, "a hull needs parts"))?;
    let parts_a = parts_v
        .as_array()
        .ok_or_else(|| bad(&format!("{field}.parts"), "parts must be an array"))?;
    if parts_a.is_empty() {
        return Err(bad(&format!("{field}.parts"), "a hull needs at least one part"));
    }
    if parts_a.len() > MAX_PARTS {
        return Err(limit(format!("{field} has more than {MAX_PARTS} parts")));
    }
    let mut parts = Vec::with_capacity(parts_a.len());
    for (i, part) in parts_a.iter().enumerate() {
        parts.push(parse_part(part, &format!("{field}.parts[{i}]"), bounds)?);
    }
    Ok(ParsedHull {
        body,
        pos,
        rotation,
        next_pos,
        parts,
    })
}

fn parse(params: &Value) -> Result<Request, RpcError> {
    let map = object(params, "params")?;
    unknown(
        map,
        &["from", "to", "radius", "ignore_body", "hulls", "solid", "rewind"],
        "params",
    )?;
    let from = match map.get("from") {
        Some(v) => vec3_of(v, "from")?,
        None => return Err(bad("from", "`from` is required")),
    };
    let to = match map.get("to") {
        Some(v) => vec3_of(v, "to")?,
        None => return Err(bad("to", "`to` is required")),
    };
    let radius = match map.get("radius") {
        None | Some(Value::Null) => DEFAULT_RADIUS,
        Some(v) => finite_f32(v, "radius")?,
    };
    if radius < 0.0 {
        return Err(bad("radius", "`radius` must be zero or positive"));
    }
    let ignore_body = match map.get("ignore_body") {
        None | Some(Value::Null) => None,
        Some(v) => Some(u32_of(v, "ignore_body")?),
    };
    let solid = match map.get("solid") {
        None | Some(Value::Null) => "planes",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(bad("solid", "`solid` must be \"planes\" or \"bounds\"")),
    };
    let bounds = match solid {
        "planes" => false,
        "bounds" => true,
        _ => return Err(bad("solid", "`solid` must be \"planes\" or \"bounds\"")),
    };
    let frac = match map.get("rewind") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let rewind = object(v, "rewind")?;
            unknown(rewind, &["frac"], "rewind")?;
            let f = match rewind.get("frac") {
                Some(n) => finite_f32(n, "rewind.frac")?,
                None => return Err(bad("rewind.frac", "`rewind.frac` is required")),
            };
            if !(0.0..1.0).contains(&f) {
                return Err(bad("rewind.frac", "`rewind.frac` must be in [0, 1)"));
            }
            Some(f)
        }
    };
    if bounds && frac.is_some() {
        return Err(bad(
            "solid",
            "rewind answers from the plane slab; solid \"bounds\" is not rewound",
        ));
    }
    let hulls_v = map
        .get("hulls")
        .ok_or_else(|| bad("hulls", "`hulls` is required"))?;
    let hulls_a = hulls_v
        .as_array()
        .ok_or_else(|| bad("hulls", "`hulls` must be an array"))?;
    if hulls_a.is_empty() {
        return Err(bad("hulls", "`hulls` needs at least one hull"));
    }
    if hulls_a.len() > MAX_HULLS {
        return Err(limit(format!("at most {MAX_HULLS} hulls")));
    }
    let mut hulls = Vec::with_capacity(hulls_a.len());
    for (i, hull) in hulls_a.iter().enumerate() {
        hulls.push(parse_hull(hull, i, frac.is_some(), bounds)?);
    }
    let mut seen = Vec::with_capacity(hulls.len());
    for hull in &hulls {
        if seen.contains(&hull.body) {
            return Err(bad("hulls", format!("body {} is listed twice", hull.body)));
        }
        seen.push(hull.body);
    }
    Ok(Request {
        from,
        to,
        radius,
        ignore_body,
        hulls,
        bounds,
        frac,
    })
}

fn hit_value(t: f32, point: [f32; 3], normal: [f32; 3], body: u32, part: u32, plane: u32) -> Value {
    json!({
        "t": t,
        "point": point,
        "normal": normal,
        "body": body,
        "part": part,
        "plane": plane,
    })
}

fn answer(hit: Option<Value>, source: &str) -> Value {
    json!({ "hit": hit.unwrap_or(Value::Null), "source": source })
}

fn cast_scan(req: &Request) -> Result<Value, RpcError> {
    let mut scan = HullScanHits::new();
    for hull in &req.hulls {
        let pose = Transform::new(hull.pos, hull.rotation);
        for (i, part) in hull.parts.iter().enumerate() {
            let part_i = u32::try_from(i).map_err(|_| bad("hulls", "part index does not fit"))?;
            if req.bounds {
                scan.push_sphere(hull.body, part_i, pose, part.sphere_centre, part.sphere_radius);
            } else {
                scan.push_planes(
                    hull.body,
                    part_i,
                    pose,
                    part.planes.clone(),
                    part.bound_centre,
                    part.bound_radius,
                );
            }
        }
    }
    let query = SegmentQuery {
        from: [req.from.x, req.from.y, req.from.z],
        to: [req.to.x, req.to.y, req.to.z],
        radius_m: req.radius,
        ignore_body: req.ignore_body,
    };
    let hit = scan
        .cast(&query)
        .map(|c| hit_value(c.t, c.point, c.normal, c.body, c.part, c.plane));
    Ok(answer(hit, "scan"))
}

fn cast_rewind(req: &Request) -> Result<Value, RpcError> {
    let frac = req.frac.ok_or_else(|| bad("rewind", "`rewind` is required"))?;
    let mut history = HitHistory::new(HitHistorySettings::default())
        .map_err(|_| bad("rewind", "hit history refused its settings"))?;
    let dummy = [HitPart::new(HitVolume::Sphere { radius: 0.25 }, 0)];
    let start: Vec<HitSample<'_>> = req
        .hulls
        .iter()
        .map(|hull| HitSample {
            id: u64::from(hull.body),
            pose: Transform::new(hull.pos, hull.rotation),
            parts: &dummy,
        })
        .collect();
    let mut next = Vec::with_capacity(req.hulls.len());
    for hull in &req.hulls {
        let Some(next_pos) = hull.next_pos else {
            return Err(bad("hulls", "rewind requires next_pos"));
        };
        next.push(HitSample {
            id: u64::from(hull.body),
            pose: Transform::new(next_pos, hull.rotation),
            parts: &dummy,
        });
    }
    history
        .record(0, &start)
        .map_err(|_| bad("hulls", "tick 0 pose is not a valid hit-history sample"))?;
    history
        .record(1, &next)
        .map_err(|_| bad("hulls", "next_pos is not a valid hit-history sample"))?;
    let time = HitTime::new(0, frac).ok_or_else(|| bad("rewind.frac", "`rewind.frac` must be in [0, 1)"))?;
    // Poses come from the recorded blend. The slab walks the request, so an equal
    // fraction keeps the earlier hull and then the earlier part.
    let window = history
        .window_for(time)
        .map_err(|_| bad("rewind", "the rewind time is not in the recorded window"))?;
    let mut scan = HullScanHits::new();
    for hull in &req.hulls {
        let pose = window
            .entity(u64::from(hull.body))
            .map(|(pose, _)| pose)
            .ok_or_else(|| bad("rewind", "the hit entity has no recorded pose"))?;
        for (i, part) in hull.parts.iter().enumerate() {
            let part_i = u32::try_from(i).map_err(|_| bad("hulls", "part index does not fit"))?;
            scan.push_planes(
                hull.body,
                part_i,
                pose,
                part.planes.clone(),
                part.bound_centre,
                part.bound_radius,
            );
        }
    }
    let query = SegmentQuery {
        from: [req.from.x, req.from.y, req.from.z],
        to: [req.to.x, req.to.y, req.to.z],
        radius_m: req.radius,
        ignore_body: req.ignore_body,
    };
    let hit = scan
        .cast(&query)
        .map(|c| hit_value(c.t, c.point, c.normal, c.body, c.part, c.plane));
    Ok(answer(hit, "history"))
}

/// `detsim.projectile_hull_cast`.
#[doc(hidden)]
pub fn projectile_hull_cast(params: &Value) -> Result<Value, RpcError> {
    let req = parse(params)?;
    if req.frac.is_some() {
        cast_rewind(&req)
    } else {
        cast_scan(&req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err_code(e: &RpcError) -> Option<&str> {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
    }

    fn err_field(e: &RpcError) -> Option<&str> {
        e.data
            .as_ref()
            .and_then(|d| d.get("field"))
            .and_then(Value::as_str)
    }

    /// Two unit boxes on the same pose. `next_pos` is present only for a rewind.
    fn coincident_boxes(first: u32, second: u32, rewind: bool) -> Value {
        let one = |body: u32| {
            if rewind {
                json!({
                    "body": body,
                    "pos": [0.0, 0.0, 0.0],
                    "next_pos": [0.0, 0.0, 0.0],
                    "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }]
                })
            } else {
                json!({
                    "body": body,
                    "pos": [0.0, 0.0, 0.0],
                    "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }]
                })
            }
        };
        if rewind {
            json!({
                "from": [0.0, 0.0, 5.0],
                "to": [0.0, 0.0, -5.0],
                "radius": 0.0,
                "rewind": { "frac": 0.5 },
                "hulls": [one(first), one(second)]
            })
        } else {
            json!({
                "from": [0.0, 0.0, 5.0],
                "to": [0.0, 0.0, -5.0],
                "radius": 0.0,
                "hulls": [one(first), one(second)]
            })
        }
    }

    fn bits(value: &Value) -> u64 {
        f64::from(value.as_f64().expect("number") as f32).to_bits()
    }

    #[test]
    fn projectile_hull_cast_hits_a_box_and_misses_a_notch() {
        let method = "detsim.projectile_hull_cast";
        assert_eq!(method, "detsim.projectile_hull_cast");
        let box_shot = projectile_hull_cast(&json!({
            "from": [0.0, 0.0, 5.0],
            "to": [0.0, 0.0, -5.0],
            "radius": 0.05,
            "hulls": [{ "body": 1, "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }] }]
        }))
        .expect("box");
        assert_eq!(box_shot["source"], "scan");
        let radius = 0.05f32;
        let dist = 5.0f32 - (1.0 + radius);
        let t = dist / 10.0;
        let z = 5.0 + (-10.0) * t;
        let hit = &box_shot["hit"];
        assert_eq!(bits(&hit["t"]), f64::from(t).to_bits());
        assert_eq!(bits(&hit["point"][2]), f64::from(z).to_bits());
        assert_eq!(bits(&hit["normal"][2]), f64::from(1.0f32).to_bits());
        assert_eq!(hit["plane"], 4);
        assert_eq!(hit["part"], 0);
        assert_eq!(hit["body"], 1);

        let same = projectile_hull_cast(&json!({
            "from": [0.0, 0.0, 5.0],
            "to": [0.0, 0.0, -5.0],
            "hulls": [{ "body": 1, "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }] }]
        }))
        .expect("default radius");
        assert_eq!(same["hit"]["t"], hit["t"]);

        let ignored = projectile_hull_cast(&json!({
            "from": [0.0, 0.0, 5.0],
            "to": [0.0, 0.0, -5.0],
            "radius": 0.0,
            "ignore_body": 1,
            "hulls": [{ "body": 1, "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }] }]
        }))
        .expect("ignore");
        assert!(ignored["hit"].is_null());

        let hulls = json!([{
            "body": 8,
            "parts": [
                { "center": [0.0, -0.15, 0.0], "half": [2.0, 0.35, 2.0] },
                { "center": [0.0, 1.2, 0.0], "half": [0.4, 1.0, 0.5] },
                { "center": [-1.8, 1.1, 0.0], "half": [0.2, 0.9, 0.5] }
            ]
        }]);
        let notch = projectile_hull_cast(&json!({
            "from": [1.3, 1.4, 5.0],
            "to": [1.3, 1.4, -5.0],
            "radius": 0.0,
            "hulls": hulls
        }))
        .expect("notch planes");
        assert!(notch["hit"].is_null(), "{notch}");
        let stand_in = projectile_hull_cast(&json!({
            "from": [1.3, 1.4, 5.0],
            "to": [1.3, 1.4, -5.0],
            "radius": 0.0,
            "solid": "bounds",
            "hulls": hulls
        }))
        .expect("notch bounds");
        assert_eq!(stand_in["source"], "scan");
        assert_eq!(stand_in["hit"]["body"], 8);
        assert_eq!(stand_in["hit"]["part"], 0);

        let turret = projectile_hull_cast(&json!({
            "from": [0.0, 1.2, 5.0],
            "to": [0.0, 1.2, -5.0],
            "radius": 0.0,
            "hulls": hulls
        }))
        .expect("turret");
        assert_eq!(turret["hit"]["part"], 1);
        assert_eq!(bits(&turret["hit"]["t"]), f64::from(4.5f32 / 10.0).to_bits());
        assert_eq!(bits(&turret["hit"]["normal"][2]), f64::from(1.0f32).to_bits());
    }

    #[test]
    fn projectile_hull_cast_rewind_matches_the_blended_pose() {
        let mut history = HitHistory::new(HitHistorySettings::default()).expect("history");
        let dummy = [HitPart::new(HitVolume::Sphere { radius: 0.25 }, 0)];
        history
            .record(
                0,
                &[HitSample {
                    id: 1,
                    pose: Transform::IDENTITY,
                    parts: &dummy,
                }],
            )
            .expect("tick 0");
        history
            .record(
                1,
                &[HitSample {
                    id: 1,
                    pose: Transform::from_translation(Vec3::new(4.0, 0.0, 0.0)),
                    parts: &dummy,
                }],
            )
            .expect("tick 1");
        let time = HitTime::new(0, 0.5).expect("time");
        let (pose, _) = history
            .window_for(time)
            .expect("window")
            .entity(1)
            .expect("entity");
        let x = pose.p.x;
        let answered = projectile_hull_cast(&json!({
            "from": [x, 0.0, 5.0],
            "to": [x, 0.0, -5.0],
            "radius": 0.0,
            "rewind": { "frac": 0.5 },
            "hulls": [{
                "body": 1,
                "pos": [0.0, 0.0, 0.0],
                "next_pos": [4.0, 0.0, 0.0],
                "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }]
            }]
        }))
        .expect("rewind");
        assert_eq!(answered["source"], "history");
        let mut scan = HullScanHits::new();
        scan.push_planes(
            1,
            0,
            pose,
            box_planes(Vec3::ZERO, Vec3::new(1.0, 1.0, 1.0)),
            Vec3::ZERO,
            Vec3::new(1.0, 1.0, 1.0).length(),
        );
        let direct = scan
            .cast(&SegmentQuery {
                from: [x, 0.0, 5.0],
                to: [x, 0.0, -5.0],
                radius_m: 0.0,
                ignore_body: None,
            })
            .expect("direct");
        let hit = &answered["hit"];
        assert_eq!(bits(&hit["t"]), f64::from(direct.t).to_bits());
        assert_eq!(bits(&hit["point"][0]), f64::from(direct.point[0]).to_bits());
        assert_eq!(bits(&hit["point"][1]), f64::from(direct.point[1]).to_bits());
        assert_eq!(bits(&hit["point"][2]), f64::from(direct.point[2]).to_bits());
        assert_eq!(bits(&hit["normal"][0]), f64::from(direct.normal[0]).to_bits());
        assert_eq!(bits(&hit["normal"][1]), f64::from(direct.normal[1]).to_bits());
        assert_eq!(bits(&hit["normal"][2]), f64::from(direct.normal[2]).to_bits());
        assert_eq!(hit["plane"], direct.plane);
        assert_eq!(hit["body"], direct.body);

        let missed = projectile_hull_cast(&json!({
            "from": [0.0, 0.0, 5.0],
            "to": [0.0, 0.0, -5.0],
            "radius": 0.0,
            "rewind": { "frac": 0.5 },
            "hulls": [{
                "body": 1,
                "pos": [0.0, 0.0, 0.0],
                "next_pos": [4.0, 0.0, 0.0],
                "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }]
            }]
        }))
        .expect("off the blended box");
        assert!(missed["hit"].is_null(), "{missed}");
    }

    #[test]
    fn projectile_hull_cast_refuses_bad_input_and_limits() {
        let missing = projectile_hull_cast(&json!({})).expect_err("missing");
        assert_eq!(err_code(&missing), Some("projectile_hull_bad_input"));
        assert_eq!(err_field(&missing), Some("from"));
        let bad_rot = projectile_hull_cast(&json!({
            "from": [0.0, 0.0, 5.0],
            "to": [0.0, 0.0, -5.0],
            "hulls": [{
                "body": 1,
                "rotation": [1.0, 0.0, 0.0, 0.5],
                "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }]
            }]
        }))
        .expect_err("rotation");
        assert_eq!(err_code(&bad_rot), Some("projectile_hull_bad_input"));
        let both = projectile_hull_cast(&json!({
            "from": [0.0, 0.0, 5.0],
            "to": [0.0, 0.0, -5.0],
            "solid": "bounds",
            "rewind": { "frac": 0.25 },
            "hulls": [{
                "body": 1,
                "next_pos": [1.0, 0.0, 0.0],
                "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }]
            }]
        }))
        .expect_err("rewind bounds");
        assert_eq!(err_code(&both), Some("projectile_hull_bad_input"));
        let mut hulls = Vec::new();
        for i in 0..33 {
            hulls.push(json!({
                "body": i,
                "parts": [{ "center": [0.0, 0.0, 0.0], "half": [1.0, 1.0, 1.0] }]
            }));
        }
        let too_many = projectile_hull_cast(&json!({
            "from": [0.0, 0.0, 5.0],
            "to": [0.0, 0.0, -5.0],
            "hulls": hulls
        }))
        .expect_err("limit");
        assert_eq!(err_code(&too_many), Some("projectile_hull_limit"));
    }

    #[test]
    fn projectile_hull_cast_equal_fraction_keeps_the_earlier_hull() {
        // Body 9 is listed first. Both boxes occupy the same volume, so the
        // fraction matches. The scan and the rewind must both name 9.
        let scan = projectile_hull_cast(&coincident_boxes(9, 2, false)).expect("scan");
        let rewound = projectile_hull_cast(&coincident_boxes(9, 2, true)).expect("rewind");
        assert_eq!(scan["source"], "scan");
        assert_eq!(rewound["source"], "history");
        assert_eq!(scan["hit"]["body"], 9);
        assert_eq!(rewound["hit"]["body"], 9);
        assert_eq!(scan["hit"]["part"], 0);
        assert_eq!(rewound["hit"]["part"], 0);
        assert_eq!(rewound["hit"]["plane"], scan["hit"]["plane"]);
        assert_eq!(bits(&rewound["hit"]["t"]), bits(&scan["hit"]["t"]));

        // The reverse list names body 2, so the winner is list order.
        let scan_low = projectile_hull_cast(&coincident_boxes(2, 9, false)).expect("scan low first");
        let rewound_low = projectile_hull_cast(&coincident_boxes(2, 9, true)).expect("rewind low first");
        assert_eq!(scan_low["hit"]["body"], 2);
        assert_eq!(rewound_low["hit"]["body"], 2);
        assert_eq!(bits(&rewound_low["hit"]["t"]), bits(&scan_low["hit"]["t"]));
    }
}
