// SPDX-License-Identifier: MPL-2.0
//! `foliage.dynamics` and `foliage.set_dynamics` (spec 141 § 12, ADR-10994,
//! `book/agents/foliage-dynamics.md`): the foliage dynamics run time's tier, budgets and counters,
//! and the edit of the tier and its budgets.
//!
//! - `foliage.dynamics` → `{ tier, device_tier, budgets, counts, gpu_ms, shadow, settings }`.
//!   `F0003` when the app has no `FoliageDynamicsState` (the hint says what to add).
//! - `foliage.set_dynamics { tier?, budgets?, t1_distance_m?, t0_modes? }` → `{ before, after,
//!   inserted }`: `tier` forces a tier by name (`null` returns to the device's); `budgets` replaces
//!   fields of the tier in effect (the project row of that name is written). Inserts the state
//!   when missing. Errors: `F0002` names the parameter; `foliage_unknown_tier` for a tier name
//!   that is neither a default row nor a project row.
//! - `foliage.break { entity, bone }` (play, spec 141 § 10.3, ADR-11116) breaks a joint of a
//!   plant now: its subtree is hidden and queued as a `FoliageWeatherEvent::Break` for the debris
//!   body. → `{ entity, bone, tick, bones, mass_kg, centroid }`. Errors: `F0002` names the
//!   parameter; `F0003` without the foliage run time; `foliage_not_a_plant`;
//!   `foliage_unknown_bone` (no such bone, or already broken off).

use regia_app::prelude::*;
use regia_render::foliage_dynamics::FoliageDynamicsState;
use regia_render::foliage_dynamics::config::{DEFAULT_TIERS, FoliageTierBudget};
use regia_render::foliage_dynamics::system::{FoliageClock, FoliageDynamicsRuntime};
use regia_render::foliage_dynamics::t0::T0_MAX_MODES;
use regia_scene::GlobalTransform;
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

fn no_state() -> RpcError {
    RpcError::not_found(
        "no FoliageDynamicsState resource in this app",
        "call foliage.set_dynamics (it inserts the state), or insert \
         regia_render::foliage_dynamics::FoliageDynamicsState (book/agents/foliage-dynamics.md)",
    )
}

fn bad(param: &str, expected: &str) -> RpcError {
    RpcError::wrong_type(param, expected)
}

fn object<'a>(params: &'a Value, empty: &'a Map<String, Value>) -> Result<&'a Map<String, Value>, RpcError> {
    match params {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(empty),
        _ => Err(RpcError::invalid_params("params must be an object")),
    }
}

fn budget_json(b: &FoliageTierBudget) -> Value {
    json!({
        "name": b.name,
        "t1_plants": b.t1_plants,
        "t1_modes": b.t1_modes,
        "bones": b.bones,
        "t2_plants": b.t2_plants,
        "pushers": b.pushers,
        "grass_blades": b.grass_blades,
        "trample_texels": b.trample_texels,
        "trample_texel_m": b.trample_texel_m,
        "wind_volume": b.wind_volume,
        "wind_cell_m": b.wind_cell_m,
        "wind_every_second_tick": b.wind_every_second_tick,
        "gpu_ms": b.gpu_ms,
    })
}

fn settings_json(s: &FoliageDynamicsState) -> Value {
    json!({
        "tier": s.tier(),
        "forced_tier": s.config.tier,
        "budgets": budget_json(&s.budget()),
        "t1_distance_m": s.config.t1_distance_m,
        "t0_modes": s.config.t0_modes,
        "field_drives_sway": s.config.field_drives_sway,
    })
}

/// `foliage.dynamics` → the tier, budgets, counters, GPU pass times and shadow counters.
pub(crate) fn dynamics(world: &mut World) -> Result<Value, RpcError> {
    let s = world
        .get_resource::<FoliageDynamicsState>()
        .ok_or_else(no_state)?;
    let c = &s.counts;
    let g = &s.gpu_ms;
    Ok(json!({
        "tier": s.tier(),
        "device_tier": s.device_tier,
        "budgets": budget_json(&s.budget()),
        "counts": {
            "t0": c.t0,
            "t1": c.t1,
            "t2": c.t2,
            "pushers": c.pushers,
            "contacts": c.contacts,
            "dropped_pushers": c.dropped_pushers,
            "dropped_contacts": c.dropped_contacts,
            "dropped_ticks": c.dropped_ticks,
            "pass_through": c.pass_through,
            "overflow_t1": c.overflow_t1,
            "promoted": c.promoted,
            "demoted": c.demoted,
            "fading": c.fading,
        },
        "gpu_ms": {
            "wind": g.wind,
            "pushers": g.pushers,
            "modal": g.modal,
            "bones": g.bones,
            "trample": g.trample,
            "bounds": g.bounds,
        },
        "shadow": {
            "foliage_moving": s.shadow.foliage_moving,
            "foliage_still": s.shadow.foliage_still,
            "foliage_pages": s.shadow.foliage_pages,
        },
        "settings": settings_json(s),
    }))
}

/// An optional integer in `0..=max`.
fn count(map: &Map<String, Value>, key: &str, max: u64) -> Result<Option<u32>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if n <= max => Ok(Some(n as u32)),
            _ => Err(bad(key, &format!("an integer in 0..={max}"))),
        },
    }
}

/// `foliage.set_dynamics { tier?, budgets?, t1_distance_m?, t0_modes? }`.
pub(crate) fn set_dynamics(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    let tier = match map.get("tier") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(t)) => Some(Some(t.clone())),
        Some(_) => return Err(bad("tier", "a tier name or null")),
    };
    let budgets = match map.get("budgets") {
        None | Some(Value::Null) => None,
        Some(Value::Object(b)) => Some(b),
        Some(_) => return Err(bad("budgets", "an object of tier budget fields")),
    };
    let t1_distance = match map.get("t1_distance_m") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_f64() {
            Some(x) if x.is_finite() && (0.0..=10_000.0).contains(&x) => Some(x as f32),
            _ => return Err(bad("t1_distance_m", "a number in 0..=10000")),
        },
    };
    let t0_modes = count(map, "t0_modes", T0_MAX_MODES as u64)?;
    let inserted = !world.contains_resource::<FoliageDynamicsState>();
    if inserted {
        world.insert_resource(FoliageDynamicsState::default());
    }
    let mut s = world.resource_mut::<FoliageDynamicsState>();
    let before = settings_json(&s);
    let mut next = s.config.clone();
    if let Some(t) = tier {
        if let Some(name) = &t {
            let known =
                DEFAULT_TIERS.iter().any(|d| d.name == name) || next.tiers.iter().any(|r| &r.name == name);
            if !known {
                return Err(RpcError::new(
                    protocol::INVALID_PARAMS,
                    "foliage_unknown_tier",
                    format!("foliage.set_dynamics: no tier named `{name}`"),
                    "use desktop_high, desktop_low, macos, steam_deck, ios, android or no_compute, or add the row \
                     with budgets first",
                ));
            }
        }
        next.tier = t;
    }
    if let Some(t) = t1_distance {
        next.t1_distance_m = t;
    }
    if let Some(m) = t0_modes {
        next.t0_modes = m;
    }
    if let Some(b) = budgets {
        let name = next.effective_tier(&s.device_tier).to_owned();
        let mut row = next.budget(&name).unwrap_or_else(|| DEFAULT_TIERS[0].budget());
        row.name.clone_from(&name);
        let fields: [(&str, u64, &mut u32); 7] = [
            ("t1_plants", 1 << 22, &mut row.t1_plants),
            ("t1_modes", 16, &mut row.t1_modes),
            ("bones", 1 << 24, &mut row.bones),
            ("t2_plants", 1 << 16, &mut row.t2_plants),
            ("pushers", 1024, &mut row.pushers),
            ("grass_blades", 1 << 26, &mut row.grass_blades),
            ("trample_texels", 4096, &mut row.trample_texels),
        ];
        let known: Vec<&str> = fields.iter().map(|f| f.0).collect();
        if let Some(unknown) = b.keys().find(|k| !known.contains(&k.as_str())) {
            return Err(bad(
                &format!("budgets.{unknown}"),
                &format!("one of {}", known.join(", ")),
            ));
        }
        for (key, max, slot) in fields {
            if let Some(v) = count(b, key, max)
                .map_err(|_| bad(&format!("budgets.{key}"), &format!("an integer in 0..={max}")))?
            {
                *slot = v;
            }
        }
        next.tiers.retain(|r| r.name != name);
        next.tiers.push(row);
    }
    next.validate().map_err(|e| {
        RpcError::new(
            protocol::INVALID_PARAMS,
            "F0002",
            e.to_string(),
            "see book/agents/foliage-dynamics.md",
        )
    })?;
    s.config = next;
    Ok(json!({ "before": before, "after": settings_json(&s), "inserted": inserted }))
}

/// `foliage.break { entity, bone }` (play, spec 141 § 12).
pub(crate) fn break_bone(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    let bad_entity = || bad("entity", "an entity id");
    let entity = crate::params::opt_u64(map, "entity")
        .map_err(|_| bad_entity())?
        .and_then(Entity::try_from_bits)
        .ok_or_else(bad_entity)?;
    let bad_bone = || bad("bone", "a bone index in 0..=255");
    let bone = crate::params::opt_u64(map, "bone")
        .map_err(|_| bad_bone())?
        .filter(|b| *b < 256)
        .ok_or_else(bad_bone)? as u16;
    let pose = world
        .get::<GlobalTransform>(entity)
        .map_or(([0.0; 3], [0.0, 0.0, 0.0, 1.0]), |gt| {
            let (_, r, t) = gt.0.to_scale_rotation_translation();
            (t.to_array(), r.to_array())
        });
    let tick = world.get_resource::<FoliageClock>().map_or(0, |c| c.tick);
    let Some(mut rt) = world.get_resource_mut::<FoliageDynamicsRuntime>() else {
        return Err(RpcError::not_found(
            "no FoliageDynamicsRuntime resource in this app",
            "add regia_render::foliage_dynamics::FoliageDynamicsPlugin (book/agents/foliage-dynamics.md)",
        ));
    };
    match rt.break_bone(entity, bone, tick, pose) {
        Ok(d) => Ok(json!({
            "entity": entity.to_bits(),
            "bone": d.bone,
            "tick": d.tick,
            "bones": d.bones,
            "mass_kg": d.mass_kg,
            "centroid": d.centroid,
        })),
        Err(code) => Err(RpcError::new(
            protocol::INVALID_PARAMS,
            code,
            match code {
                "foliage_not_a_plant" => format!(
                    "foliage.break: entity {} is not a foliage dynamics plant",
                    entity.to_bits()
                ),
                _ => format!(
                    "foliage.break: plant {} has no unbroken bone {bone}",
                    entity.to_bits()
                ),
            },
            "foliage.plant lists a plant's bones; a plant needs FoliageDynamics and a cooked model              (book/agents/foliage-dynamics.md)",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn foliage_dynamics_defaults_ranges_and_codes() {
        let mut world = World::new();
        let e = dynamics(&mut world).expect_err("no state");
        assert_eq!(code(&e), "F0003");
        crate::contract::assert_listed("foliage.dynamics", &code(&e));
        // set_dynamics inserts the state with the defaults.
        let out = set_dynamics(&mut world, &json!({})).expect("insert");
        assert_eq!(out["inserted"], true);
        assert_eq!(out["after"]["tier"], "desktop_high");
        assert_eq!(out["after"]["budgets"]["t1_plants"], 65_536);
        assert_eq!(out["after"]["t0_modes"], 4);
        let d = dynamics(&mut world).expect("read");
        for key in [
            "tier",
            "device_tier",
            "budgets",
            "counts",
            "gpu_ms",
            "shadow",
            "settings",
        ] {
            assert!(d.get(key).is_some(), "foliage.dynamics lists {key}");
        }
        for key in [
            "t0",
            "t1",
            "t2",
            "pushers",
            "contacts",
            "dropped_pushers",
            "dropped_contacts",
            "dropped_ticks",
            "pass_through",
            "fading",
        ] {
            assert_eq!(d["counts"][key], 0, "{key}");
        }
        // Force the Deck tier, then shrink its T1 budget.
        let out = set_dynamics(
            &mut world,
            &json!({ "tier": "steam_deck", "budgets": { "t1_plants": 100 } }),
        )
        .expect("deck");
        assert_eq!(out["before"]["tier"], "desktop_high");
        assert_eq!(out["after"]["tier"], "steam_deck");
        assert_eq!(out["after"]["budgets"]["t1_plants"], 100);
        assert_eq!(
            out["after"]["budgets"]["t1_modes"], 8,
            "the deck row's other fields stay"
        );
        let out = set_dynamics(&mut world, &json!({ "tier": null })).expect("unforce");
        assert_eq!(out["after"]["tier"], "desktop_high");
        // Codes.
        let e = set_dynamics(&mut world, &json!({ "tier": "toaster" })).expect_err("unknown tier");
        assert_eq!(code(&e), "foliage_unknown_tier");
        crate::contract::assert_listed("foliage.set_dynamics", &code(&e));
        for (params, param) in [
            (json!({ "tier": 3 }), "tier"),
            (json!({ "budgets": 3 }), "budgets"),
            (json!({ "budgets": { "t1_modes": 17 } }), "budgets.t1_modes"),
            (json!({ "budgets": { "warp": 1 } }), "budgets.warp"),
            (json!({ "t1_distance_m": -2.0 }), "t1_distance_m"),
            (json!({ "t0_modes": 5 }), "t0_modes"),
        ] {
            let e = set_dynamics(&mut world, &params).expect_err("range");
            assert_eq!(code(&e), "F0002", "{params}");
            crate::contract::assert_listed("foliage.set_dynamics", &code(&e));
            let named = e
                .data
                .as_ref()
                .and_then(|d| d.get("param"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            assert_eq!(named, param, "{params}");
        }
        assert_eq!(
            world.resource::<FoliageDynamicsState>().budget().t1_plants,
            65_536
        );
    }

    /// `foliage.break`: its parameter checks and codes (the break itself is
    /// `regia_render/tests/foliage_weather.rs::agent_break_hides_the_subtree`).
    #[test]
    fn foliage_break_codes() {
        let mut world = World::new();
        let e = break_bone(&mut world, &json!({ "entity": 4_294_967_297u64, "bone": 1 }))
            .expect_err("no run time");
        assert_eq!(code(&e), "F0003");
        crate::contract::assert_listed("foliage.break", &code(&e));
        for params in [
            json!({}),
            json!({ "entity": 4_294_967_297u64 }),
            json!({ "entity": 4_294_967_297u64, "bone": 999 }),
        ] {
            let e = break_bone(&mut world, &params).expect_err("bad params");
            assert_eq!(code(&e), "F0002", "{params}");
            crate::contract::assert_listed("foliage.break", &code(&e));
        }
        world.insert_resource(FoliageDynamicsRuntime::default());
        let plant = world.spawn_empty().id();
        let e = break_bone(&mut world, &json!({ "entity": plant.to_bits(), "bone": 1 }))
            .expect_err("not a plant");
        assert_eq!(code(&e), "foliage_not_a_plant");
        crate::contract::assert_listed("foliage.break", &code(&e));
        crate::contract::assert_listed("foliage.break", "foliage_unknown_bone");
    }

    #[test]
    fn foliage_break_rejects_wrong_types_and_out_of_range_bones() {
        let mut world = World::new();
        for key in ["entity", "bone"] {
            for value in [Value::Null, json!(true), json!("1"), json!(-1), json!(1.5)] {
                let mut params = json!({"entity": 4_294_967_297u64, "bone": 0});
                params[key] = value;
                let error = break_bone(&mut world, &params).expect_err("invalid type");
                assert_eq!(code(&error), "F0002");
                assert_eq!(error.data.as_ref().expect("data")["param"], key);
            }
        }
        for bone in [256, u64::MAX] {
            let error = break_bone(&mut world, &json!({"entity": 4_294_967_297u64, "bone": bone}))
                .expect_err("out of range");
            assert_eq!(error.data.as_ref().expect("data")["param"], "bone");
        }
        for bone in [0, 255] {
            let error = break_bone(&mut world, &json!({"entity": 4_294_967_297u64, "bone": bone}))
                .expect_err("no runtime");
            assert_eq!(code(&error), "F0003");
        }
    }
}
