// SPDX-License-Identifier: MPL-2.0
//! The grass field on the agent protocol (ADR-1400, `book/agents/terrain-grass.md`):
//! `terrain.grass` reads the [`TerrainGrassHandle`] (the request in effect and the last frame's
//! report), `terrain.set_grass` patches the request (enabled, tier, density, range, shadows,
//! grounding, sway, debug view) and can queue a density edit (`clear`: a burnt patch or a crater).
//! `terrain.load_grass_set` replaces the grass classes with a `.grass.ron` document and
//! `terrain.grass_set` reads back the classes in effect. The bound `regia_terrain::GrassLayer`
//! applies every change on its next frame. `terrain.grass_at` reads the CPU [`GrassCoverMap`] at a
//! point (ADR-16717); `clear` edits that map too.

use regia_app::prelude::*;
use regia_scene::grass_cover::GrassCoverMap;
use regia_terrain::grass::GrassMultipliers;
use regia_terrain::{GrassError, GrassQuality, GrassRequest, GrassSet, GrassSetLoad, TerrainGrassHandle};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn handle(world: &World) -> Result<TerrainGrassHandle, RpcError> {
    let handle = world.get_resource::<TerrainGrassHandle>().cloned().ok_or_else(|| {
        RpcError::not_found(
            "no TerrainGrassHandle resource in this app",
            "bind a regia_terrain::GrassLayer to the terrain draw (TerrainSharedDraw::set_grass) and insert its handle() as a resource",
        )
    })?;
    if !handle.is_linked() {
        return Err(RpcError::not_found(
            "the TerrainGrassHandle resource is not linked to a grass layer",
            "insert GrassLayer::handle() (or TerrainSharedDraw::grass_handle()) as the resource",
        ));
    }
    Ok(handle)
}

fn state(handle: &TerrainGrassHandle) -> Result<Value, RpcError> {
    let to_json = |v: Result<Value, serde_json::Error>| {
        v.map_err(|e| RpcError::internal(format!("grass report serialization failed: {e}")))
    };
    Ok(json!({
        "request": to_json(serde_json::to_value(handle.request()))?,
        "report": to_json(serde_json::to_value(handle.report()))?,
    }))
}

/// `terrain.grass`: the request in effect and the last frame's report (tier, classes, patches
/// per level, candidates, range, shadow distance and cascades, mask size and generation).
pub fn grass(world: &mut World) -> Result<Value, RpcError> {
    state(&handle(world)?)
}

/// `terrain.grass_at`: the grass at world `(x, z)` from the CPU cover map: density `0..=1`, mean
/// blade height in meters and the name of the densest class. Bare ground and a point off the map
/// answer 0, 0 and `null`; `on_map` tells the two apart.
pub fn grass_at(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("params must be an object"))?;
    if let Some(unknown) = object.keys().find(|k| !["x", "z"].contains(&k.as_str())) {
        return Err(RpcError::invalid_params(format!(
            "unknown parameter `{unknown}` (known: x, z)"
        )));
    }
    let coordinate = |name: &str| {
        number(params, name)?
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` is required (world meters)")))
    };
    let (x, z) = (coordinate("x")?, coordinate("z")?);
    let map = world.get_resource::<GrassCoverMap>().ok_or_else(|| {
        RpcError::not_found(
            "no GrassCoverMap resource in this app",
            "insert GrassMask::cover_map(&set, &map) as a resource (book/agents/terrain-grass.md)",
        )
    })?;
    let sample = map.at(x, z);
    Ok(json!({
        "on_map": sample.is_some(),
        "density": sample.map_or(0.0, |s| s.density),
        "height": sample.map_or(0.0, |s| s.height),
        "class": sample.and_then(|s| s.class).and_then(|c| map.class_name(c)),
    }))
}

const KNOWN: &[&str] = &[
    "enabled",
    "quality",
    "density_scale",
    "range_scale",
    "shadows",
    "grounding",
    "sway_scale",
    "debug_view",
    "far_tint",
    "clear",
];

fn number(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    params
        .get(name)
        .map(|v| {
            v.as_f64()
                .map(|f| f as f32)
                .filter(|f| f.is_finite())
                .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a finite number")))
        })
        .transpose()
}

fn boolean(params: &Value, name: &str) -> Result<Option<bool>, RpcError> {
    params
        .get(name)
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a boolean")))
        })
        .transpose()
}

/// `terrain.set_grass`: any of `enabled`, `quality` (`off | minimal | low | medium | high |
/// ultra`, or `"auto"` to follow the render profile), `density_scale` (0..1), `range_scale`
/// (0.1..4), `shadows`, `grounding` (`true | false`, or `"auto"` to follow the render profile;
/// the low tier only, ADR-16718), `sway_scale` (0..4), `debug_view` (0 shaded, 1 LOD, 2 patch level,
/// 3 fade, 4 foliage transmission), `far_tint` (a boolean, or `"auto"` for the tier's: the ground
/// takes the field's color and cover where the blades thin out), and `clear: { at: [x, z], radius, factor }` (scale the density there; factor 0
/// clears). Returns the request before and after; applies on the next frame. `clear` edits a
/// [`GrassCoverMap`] resource in the same call, so sight and `terrain.grass_at` agree with it.
pub fn set_grass(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(object) = params.as_object() else {
        return Err(RpcError::invalid_params("params must be an object"));
    };
    if let Some(unknown) = object.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        return Err(RpcError::invalid_params(format!(
            "unknown parameter `{unknown}` (known: {})",
            KNOWN.join(", ")
        )));
    }
    if object.is_empty() {
        return Err(RpcError::invalid_params(format!(
            "pass at least one of {}",
            KNOWN.join(", ")
        )));
    }
    let quality = match params.get("quality") {
        None => None,
        Some(v) => {
            let name = v
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("`quality` must be a tier name or \"auto\""))?;
            if name == "auto" {
                Some(None)
            } else {
                let q = GrassQuality::from_name(name).ok_or_else(|| {
                    RpcError::invalid_params(format!(
                        "unknown grass quality `{name}`: auto | {}",
                        GrassQuality::ALL.map(GrassQuality::name).join(" | ")
                    ))
                })?;
                Some(Some(q))
            }
        }
    };
    let far_tint = match params.get("far_tint") {
        None => None,
        Some(Value::String(name)) if name == "auto" => Some(None),
        Some(v) => Some(Some(v.as_bool().ok_or_else(|| {
            RpcError::invalid_params("`far_tint` must be a boolean or \"auto\"")
        })?)),
    };
    let grounding = match params.get("grounding") {
        None => None,
        Some(v) if v.as_str() == Some("auto") => Some(None),
        Some(v) => Some(Some(v.as_bool().ok_or_else(|| {
            RpcError::invalid_params("`grounding` must be true, false or \"auto\"")
        })?)),
    };
    let enabled = boolean(params, "enabled")?;
    let shadows = boolean(params, "shadows")?;
    let density = number(params, "density_scale")?;
    let range = number(params, "range_scale")?;
    let sway = number(params, "sway_scale")?;
    let debug = match params.get("debug_view") {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .filter(|d| *d <= 4)
                .ok_or_else(|| RpcError::invalid_params("`debug_view` must be 0, 1, 2, 3 or 4"))?
                as u32,
        ),
    };
    let clear = match params.get("clear") {
        None => None,
        Some(v) => {
            let at = crate::params::opt_array(v, "at")?
                .filter(|a| a.len() == 2)
                .and_then(|a| -> Option<[f32; 2]> {
                    let finite = |v: &Value| v.as_f64().filter(|n| n.is_finite() && (*n as f32).is_finite());
                    Some([finite(&a[0])? as f32, finite(&a[1])? as f32])
                })
                .ok_or_else(|| RpcError::invalid_params("`clear.at` must be [x, z] in meters"))?;
            let radius = crate::params::opt_f64(v, "radius")?
                .map(|r| r as f32)
                .filter(|r| r.is_finite() && *r > 0.0 && *r <= 10_000.0)
                .ok_or_else(|| RpcError::invalid_params("`clear.radius` must be in (0, 10000] meters"))?;
            let factor = match v.get("factor") {
                None => 0.0,
                Some(f) => f
                    .as_f64()
                    .map(|f| f as f32)
                    .filter(|f| (0.0..=1.0).contains(f))
                    .ok_or_else(|| RpcError::invalid_params("`clear.factor` must be in 0..1"))?,
            };
            Some((at, radius, factor))
        }
    };
    let handle = handle(world)?;
    let before = state(&handle)?;
    let mut request: GrassRequest = handle.request();
    if let Some(on) = enabled {
        request.enabled = on;
    }
    if let Some(q) = quality {
        request.quality = q;
    }
    if let Some(v) = density {
        request.density_scale = v;
    }
    if let Some(v) = range {
        request.range_scale = v;
    }
    if let Some(on) = shadows {
        request.shadows = on;
    }
    if let Some(v) = grounding {
        request.grounding = v;
    }
    if let Some(v) = sway {
        request.sway_scale = v;
    }
    if let Some(v) = debug {
        request.debug_view = v;
    }
    if let Some(v) = far_tint {
        request.far_tint = v;
    }
    handle.set_request(request);
    if let Some((at, radius, factor)) = clear {
        handle.scale_density(at[0], at[1], radius, factor);
        if let Some(mut cover) = world.get_resource_mut::<GrassCoverMap>() {
            cover.scale_density(at[0], at[1], radius, factor);
        }
    }
    Ok(json!({ "before": before["request"], "after": state(&handle)?["request"] }))
}

/// Largest `.grass.ron` text `terrain.load_grass_set` parses, bytes (eight classes with every field
/// written take about 10 KiB; the rest is exclusion zones).
pub const MAX_GRASS_RON_BYTES: usize = 256 * 1024;

/// Most exclusion points, and most layer rules, over the classes of a loaded set. The bake tests
/// each at every mask texel inside one frame, so the text cap alone would let one call stall it.
pub const MAX_GRASS_BAKE_ITEMS: usize = 4096;

/// Most errors one result lists; `error_count` holds the total.
const MAX_LISTED_ERRORS: usize = 256;

fn error_json(error: &GrassError) -> Value {
    let message = error.to_string();
    match error {
        GrassError::Ron(_) => json!({ "reason": "grass_ron", "message": message }),
        GrassError::BadVersion { .. } => json!({ "reason": "grass_version", "message": message }),
        GrassError::BadParameter { class, field, value } => json!({
            "reason": "grass_parameter",
            "class": class,
            "field": field,
            "value": value,
            "message": message,
        }),
        GrassError::Asset { path, .. } => {
            json!({ "reason": "grass_density_map", "path": path, "message": message })
        }
        GrassError::Invalid(_) => json!({ "reason": "grass_invalid", "message": message }),
    }
}

/// Parses a `.grass.ron` text as `terrain.load_grass_set` does: the size cap, the document, every
/// rule it breaks and the bake limits. `layer_count` is the drawn terrain's material layer count.
///
/// # Errors
///
/// Every problem found (one for a text over [`MAX_GRASS_RON_BYTES`] or one that does not parse).
pub fn parse_grass_set(text: &str, layer_count: Option<usize>) -> Result<GrassSet, Vec<GrassError>> {
    if text.len() > MAX_GRASS_RON_BYTES {
        return Err(vec![GrassError::Invalid(format!(
            "the text is {} bytes, at most {MAX_GRASS_RON_BYTES}",
            text.len()
        ))]);
    }
    let set = GrassSet::from_ron_all(text, layer_count)?;
    let points: usize = set
        .classes
        .iter()
        .flat_map(|c| &c.exclusions)
        .map(|zone| zone.points.len().max(1))
        .sum();
    let rules: usize = set.classes.iter().map(|c| c.layers.len()).sum();
    let mut errors = Vec::new();
    for (what, count) in [("exclusion points", points), ("layer rules", rules)] {
        if count > MAX_GRASS_BAKE_ITEMS {
            errors.push(GrassError::Invalid(format!(
                "{count} {what} over every class, at most {MAX_GRASS_BAKE_ITEMS}"
            )));
        }
    }
    if errors.is_empty() { Ok(set) } else { Err(errors) }
}

fn names(set: &GrassSet) -> Vec<&str> {
    set.classes.iter().map(|c| c.name.as_str()).collect()
}

/// `terrain.load_grass_set { ron, dry_run? }`: draws the classes of a `.grass.ron` document in place
/// of the ones in effect. The layer bakes the mask from the drawn terrain and applies the set on
/// its next frame; the request (`terrain.set_grass`) stays. An invalid document returns `ok: false`
/// with every error and changes nothing; `dry_run` checks without loading.
///
/// # Errors
///
/// F0002 for a bad parameter, F0003 without a grass layer.
pub fn load_grass_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const KNOWN: &[&str] = &["ron", "dry_run"];
    let Some(object) = params.as_object() else {
        return Err(RpcError::invalid_params("params must be an object"));
    };
    if let Some(unknown) = object.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        return Err(RpcError::invalid_params(format!(
            "unknown parameter `{unknown}` (known: {})",
            KNOWN.join(", ")
        )));
    }
    let text = params
        .get("ron")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`ron` must be the text of a .grass.ron document"))?;
    let dry_run = boolean(params, "dry_run")?.unwrap_or(false);
    let handle = handle(world)?;

    let mut density_maps = regia_terrain::DensityMaps::new();
    let parsed = parse_grass_set(text, handle.terrain_layers()).and_then(|set| {
        let supplied = world.get_resource::<regia_procgen::biome::ecs::GrassRebake>();
        let mut errors = Vec::new();
        for path in set.classes.iter().filter_map(|c| c.density_map.as_ref()) {
            match supplied.and_then(|host| host.density_maps.get(path)) {
                Some(map) => {
                    density_maps.insert(path.clone(), map.clone());
                }
                None => errors.push(GrassError::Asset {
                    path: path.clone(),
                    reason: "not among the density maps the host loaded (GrassRebake::density_maps)".into(),
                }),
            }
        }
        if errors.is_empty() { Ok(set) } else { Err(errors) }
    });
    let set = match parsed {
        Ok(set) => set,
        Err(errors) => {
            return Ok(json!({
                "ok": false,
                "dry_run": dry_run,
                "queued": false,
                "error_count": errors.len(),
                "errors": errors.iter().take(MAX_LISTED_ERRORS).map(error_json).collect::<Vec<_>>(),
            }));
        }
    };
    let result = json!({
        "ok": true,
        "dry_run": dry_run,
        "queued": !dry_run,
        "classes": names(&set),
        "error_count": 0,
        "errors": [],
    });
    if !dry_run {
        handle.load_set(GrassSetLoad {
            set,
            density_maps,
            multipliers: world.get_resource::<GrassMultipliers>().cloned(),
        });
    }
    Ok(result)
}

/// `terrain.grass_set`: the set the layer draws, as `.grass.ron` text and class names, whether a
/// loaded one is still queued, and what became of the loaded ones.
///
/// # Errors
///
/// F0003 without a grass layer.
pub fn grass_set(world: &mut World) -> Result<Value, RpcError> {
    let handle = handle(world)?;
    let set = handle.set();
    let ron = set
        .as_deref()
        .map(GrassSet::to_ron)
        .transpose()
        .map_err(|e| RpcError::internal(format!("grass set serialization failed: {e}")))?;
    Ok(json!({
        "ron": ron,
        "classes": set.as_deref().map(names).unwrap_or_default(),
        "terrain_layers": handle.terrain_layers(),
        "pending": handle.pending_set().as_ref().map(names),
        "sets_loaded": handle.sets_loaded(),
        "sets_refused": handle.sets_refused(),
        "last_error": handle.set_error(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(err: &RpcError) -> &str {
        err.data.as_ref().and_then(|d| d["code"].as_str()).unwrap_or("")
    }

    /// A 32 m terrain centered on `origin`, its baked mask and the mask's cover map.
    fn baked(origin: [f32; 2]) -> (regia_terrain::GrassMask, GrassCoverMap, regia_terrain::GrassSet) {
        let heights = (0..33 * 33).map(|i| (i % 33) as f32 * 0.4).collect();
        let map = regia_terrain::TerrainMap::from_heights(33, 33, heights, 32.0, 1.0, 0.0)
            .and_then(|m| m.with_grid_origin(origin))
            .expect("map");
        let set = regia_terrain::GrassSet::summer();
        let inputs = regia_terrain::GrassMaskInputs {
            texel_m: 1.0,
            ..regia_terrain::GrassMaskInputs::new(&map)
        };
        let mask = regia_terrain::GrassMask::build(&set, &inputs).expect("mask");
        let cover = mask.cover_map(&set, &map).expect("cover map");
        (mask, cover, set)
    }

    #[test]
    fn grass_at_matches_the_mask() {
        let origin = [64.0, 64.0];
        let (mut mask, cover, set) = baked(origin);
        let mut world = World::new();
        world.insert_resource(cover);
        world.insert_resource(TerrainGrassHandle::new_linked());
        let blade = set.classes[0].blade_height;
        let check = |world: &mut World, mask: &regia_terrain::GrassMask| {
            let mut grown = 0;
            for (x, z) in [
                (0.5, 0.5),
                (-12.25, 3.0),
                (7.0, -9.75),
                (-3.0, -3.0),
                (15.9, 15.9),
            ] {
                let side = mask.side() as usize;
                let index = |v: f32| ((v + 16.0) / 32.0 * side as f32) as usize;
                let texel = &mask.image(0).expect("class 0")[(index(z) * side + index(x)) * 4..][..4];
                let got = grass_at(world, &json!({ "x": x + origin[0], "z": z + origin[1] })).expect("read");
                let near = |key: &str, want: f32| {
                    let got = got[key].as_f64().expect("number") as f32;
                    assert!(
                        (got - want).abs() < 1e-5,
                        "{key} at {x} {z}: {got}, the mask has {want}"
                    );
                };
                near("density", f32::from(texel[0]) / 255.0);
                assert_eq!(got["on_map"], json!(true));
                if texel[0] > 0 {
                    grown += 1;
                    near(
                        "height",
                        (blade[0] + blade[1]) * 0.5 * f32::from(texel[2]) / 255.0 * 2.0,
                    );
                    assert_eq!(got["class"], json!(set.classes[0].name), "{got}");
                } else {
                    assert_eq!((&got["height"], &got["class"]), (&json!(0.0), &Value::Null));
                }
            }
            grown
        };
        assert_eq!(check(&mut world, &mask), 5, "every point starts grown");

        // A cleared disc reaches the answer in the same call.
        set_grass(
            &mut world,
            &json!({ "clear": { "at": [origin[0] - 3.0, origin[1] - 3.0], "radius": 2.0 } }),
        )
        .expect("clear");
        mask.clear_disc(-3.0, -3.0, 2.0, 32.0);
        assert_eq!(check(&mut world, &mask), 4, "one point is cleared");

        let off = grass_at(&mut world, &json!({ "x": 0.0, "z": 0.0 })).expect("off the map");
        assert_eq!(
            off,
            json!({ "on_map": false, "density": 0.0, "height": 0.0, "class": null })
        );
    }

    #[test]
    fn grass_at_refuses_bad_points_and_a_missing_map() {
        let mut world = World::new();
        for params in [
            json!({}),
            json!({ "x": 1.0 }),
            json!({ "x": 1.0, "z": "north" }),
            json!({ "x": 1.0e308, "z": 0.0 }),
            json!({ "x": 1.0, "z": 0.0, "y": 0.0 }),
            json!([1.0, 0.0]),
        ] {
            let err = grass_at(&mut world, &params).expect_err("refused");
            assert_eq!(code(&err), "F0002", "{params}: {err:?}");
        }
        let err = grass_at(&mut world, &json!({ "x": 1.0, "z": 0.0 })).expect_err("no map");
        assert_eq!(code(&err), "F0003");
    }

    #[test]
    fn missing_or_unlinked_handles_are_not_found() {
        let mut world = World::new();
        let err = grass(&mut world).expect_err("no resource");
        assert_eq!(code(&err), "F0003");
        world.insert_resource(TerrainGrassHandle::default());
        let err = grass(&mut world).expect_err("unlinked");
        assert_eq!(code(&err), "F0003");
        let err = set_grass(&mut world, &json!({ "enabled": false })).expect_err("unlinked");
        assert_eq!(code(&err), "F0003");
    }

    #[test]
    fn bad_params_are_refused_before_the_handle_is_read() {
        let mut world = World::new();
        for params in [
            json!({}),
            json!({ "bogus": 1 }),
            json!({ "quality": "extreme" }),
            json!({ "quality": 3 }),
            json!({ "density_scale": "a lot" }),
            json!({ "debug_view": 7 }),
            json!({ "far_tint": 1 }),
            json!({ "far_tint": "on" }),
            json!({ "grounding": "always" }),
            json!({ "grounding": 1 }),
            json!({ "clear": { "at": [1.0], "radius": 2.0 } }),
            json!({ "clear": { "at": [1.0, 2.0], "radius": -2.0 } }),
            json!({ "clear": { "at": [1.0, 2.0], "radius": 2.0, "factor": 3.0 } }),
        ] {
            let err = set_grass(&mut world, &params).expect_err("refused");
            assert_eq!(code(&err), "F0002", "{params}: {err:?}");
        }
    }

    #[test]
    fn far_tint_is_a_choice_or_the_tiers() {
        let mut world = World::new();
        let handle = TerrainGrassHandle::new_linked();
        world.insert_resource(handle.clone());
        let out = set_grass(&mut world, &json!({ "far_tint": true })).expect("on");
        assert_eq!(out["before"]["far_tint"], Value::Null);
        assert_eq!(out["after"]["far_tint"], json!(true));
        assert_eq!(handle.request().far_tint, Some(true));
        // Another setting leaves the choice alone.
        set_grass(&mut world, &json!({ "shadows": false })).expect("shadows");
        assert_eq!(handle.request().far_tint, Some(true));
        set_grass(&mut world, &json!({ "far_tint": "auto" })).expect("auto");
        assert_eq!(handle.request().far_tint, None);
        let report = grass(&mut world).expect("state")["report"].clone();
        assert_eq!(report["far_tint"], json!(false));
        assert_eq!(report["far_tint_supported"], json!(false), "no frame yet");
    }

    #[test]
    fn set_grass_patches_the_request() {
        let mut world = World::new();
        let handle = TerrainGrassHandle::new_linked();
        world.insert_resource(handle.clone());
        let out = set_grass(
            &mut world,
            &json!({ "quality": "low", "shadows": false, "density_scale": 0.5, "clear": { "at": [1.0, 2.0], "radius": 3.0 } }),
        )
        .expect("set");
        assert_eq!(out["before"]["quality"], Value::Null, "{out}");
        assert_eq!(out["after"]["quality"], json!("low"), "{out}");
        assert_eq!(out["after"]["shadows"], json!(false), "{out}");
        let request = handle.request();
        assert_eq!(request.quality, Some(GrassQuality::Low));
        assert_eq!(request.density_scale, 0.5);
        let out = set_grass(&mut world, &json!({ "quality": "auto" })).expect("auto");
        assert_eq!(out["after"]["quality"], Value::Null, "{out}");
        let read = grass(&mut world).expect("read");
        assert_eq!(read["report"]["installed"], json!(false), "{read}");
        assert_eq!(read["report"]["grounding"], json!(false), "{read}");
    }

    /// `grounding` takes a switch or `"auto"`, which goes back to the render profile's.
    #[test]
    fn set_grass_patches_the_grounding() {
        let mut world = World::new();
        let handle = TerrainGrassHandle::new_linked();
        world.insert_resource(handle.clone());
        assert_eq!(handle.request().grounding, None);
        let out = set_grass(&mut world, &json!({ "grounding": true })).expect("on");
        assert_eq!(out["before"]["grounding"], Value::Null, "{out}");
        assert_eq!(out["after"]["grounding"], json!(true), "{out}");
        assert_eq!(handle.request().grounding, Some(true));
        set_grass(&mut world, &json!({ "sway_scale": 0.5 })).expect("other key");
        assert_eq!(handle.request().grounding, Some(true));
        let out = set_grass(&mut world, &json!({ "grounding": "auto" })).expect("auto");
        assert_eq!(out["after"]["grounding"], Value::Null, "{out}");
        assert_eq!(handle.request().grounding, None);
    }

    /// `clear.at` of a finite f64 that overflows f32 is refused before any edit. The density
    /// scale in the same call stays at the previous value.
    #[test]
    fn clear_at_rejects_non_finite_without_editing() {
        let mut world = World::new();
        let handle = TerrainGrassHandle::new_linked();
        world.insert_resource(handle.clone());
        set_grass(&mut world, &json!({ "density_scale": 0.5 })).expect("baseline");
        let err = set_grass(
            &mut world,
            &json!({
                "density_scale": 0.25,
                "clear": { "at": [1.0e308, 0.0], "radius": 3.0 }
            }),
        )
        .expect_err("overflow");
        assert_eq!(code(&err), "F0002", "{err:?}");
        assert_eq!(handle.request().density_scale, 0.5);
    }

    const TWO: &str = r#"GrassSet(version: 1, seed: 3, classes: [
        GrassClass(name: "reed", density: 4.0), GrassClass(name: "moss", density: 20.0, range: 60.0)])"#;

    fn linked_world() -> (World, TerrainGrassHandle) {
        let mut world = World::new();
        let handle = TerrainGrassHandle::new_linked();
        world.insert_resource(handle.clone());
        (world, handle)
    }

    #[test]
    fn a_valid_set_is_queued_and_a_dry_run_queues_nothing() {
        let (mut world, handle) = linked_world();
        let dry = load_grass_set(&mut world, &json!({ "ron": TWO, "dry_run": true })).expect("dry run");
        assert_eq!((&dry["ok"], &dry["queued"]), (&json!(true), &json!(false)));
        assert_eq!(dry["classes"], json!(["reed", "moss"]));
        assert!(handle.pending_set().is_none());

        let done = load_grass_set(&mut world, &json!({ "ron": TWO })).expect("load");
        assert_eq!((&done["ok"], &done["queued"]), (&json!(true), &json!(true)));
        let pending = handle.pending_set().expect("queued");
        assert_eq!(pending, GrassSet::from_ron(TWO, None).expect("set"));
        let read = grass_set(&mut world).expect("read");
        assert_eq!(read["pending"], json!(["reed", "moss"]));
        assert_eq!(read["sets_loaded"], 0);
    }

    #[test]
    fn an_invalid_set_lists_every_error_and_queues_nothing() {
        let (mut world, handle) = linked_world();
        let bad = r#"GrassSet(version: 1, classes: [
            GrassClass(name: "a", density: 900.0, blades: 40),
            GrassClass(name: "a", roughness: 3.0)])"#;
        let out = load_grass_set(&mut world, &json!({ "ron": bad })).expect("a result, not an RPC error");
        assert_eq!((&out["ok"], &out["queued"]), (&json!(false), &json!(false)));
        assert_eq!(out["error_count"], 4, "{out}");
        let errors = out["errors"].as_array().expect("errors");
        let fields: Vec<&Value> = errors.iter().map(|e| &e["field"]).collect();
        assert_eq!(
            fields,
            [
                &json!("density"),
                &json!("blades"),
                &json!("roughness"),
                &Value::Null
            ]
        );
        assert_eq!(errors[3]["reason"], "grass_invalid");
        assert!(handle.pending_set().is_none());

        let out = load_grass_set(&mut world, &json!({ "ron": "GrassSet(" })).expect("result");
        assert_eq!(out["errors"][0]["reason"], "grass_ron");
        assert!(handle.pending_set().is_none());
    }

    #[test]
    fn oversized_sets_and_unsupplied_density_maps_are_refused() {
        let (mut world, handle) = linked_world();
        let long = format!("{TWO}{}", " ".repeat(MAX_GRASS_RON_BYTES));
        let out = load_grass_set(&mut world, &json!({ "ron": long })).expect("result");
        assert!(
            out["errors"][0]["message"]
                .as_str()
                .is_some_and(|m| m.contains("at most 262144"))
        );

        let points = "(1.0,1.0),".repeat(MAX_GRASS_BAKE_ITEMS + 1);
        let zones = format!(
            "GrassSet(version: 1, classes: [GrassClass(exclusions: [ScatterExclusion(points: [{points}], radius: 1.0)])])"
        );
        let out = load_grass_set(&mut world, &json!({ "ron": zones })).expect("result");
        assert!(
            out["errors"][0]["message"]
                .as_str()
                .is_some_and(|m| m.contains("exclusion points")),
            "{out}"
        );

        let mapped = r#"GrassSet(version: 1, classes: [
            GrassClass(name: "a", density_map: Some("maps/a.png")),
            GrassClass(name: "b", density_map: Some("maps/b.png"))])"#;
        let out = load_grass_set(&mut world, &json!({ "ron": mapped })).expect("result");
        assert_eq!(out["error_count"], 2);
        assert_eq!(out["errors"][1]["reason"], "grass_density_map");
        assert_eq!(out["errors"][1]["path"], "maps/b.png");
        assert!(handle.pending_set().is_none());

        let mut host = regia_procgen::biome::ecs::GrassRebake::new(GrassSet::winter(), handle.clone());
        for path in ["maps/a.png", "maps/b.png"] {
            let map = regia_terrain::DensityMap::new(2, 2, vec![1.0; 4]).expect("map");
            host.density_maps.insert(path.into(), map);
        }
        world.insert_resource(host);
        let out = load_grass_set(&mut world, &json!({ "ron": mapped })).expect("result");
        assert_eq!(out["ok"], true, "{out}");
        assert!(handle.pending_set().is_some());
    }

    #[test]
    fn load_parameters_are_checked_before_the_layer() {
        let mut world = World::new();
        for params in [json!({}), json!({ "ron": 4 }), json!({ "ron": TWO, "path": "x" })] {
            assert_eq!(
                code(&load_grass_set(&mut world, &params).expect_err("refused")),
                "F0002"
            );
        }
        let missing = load_grass_set(&mut world, &json!({ "ron": TWO })).expect_err("no layer");
        assert_eq!(code(&missing), "F0003");
        assert_eq!(code(&grass_set(&mut world).expect_err("no layer")), "F0003");
    }
}
