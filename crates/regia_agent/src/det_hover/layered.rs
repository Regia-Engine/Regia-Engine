// SPDX-License-Identifier: MPL-2.0
//! `detsim.hover_layered`: one short lockstep hover scene on triangle floors, a ceiling,
//! a moving body floor, or per-triangle surface tags (ADR-15612). Stateless.
//!
//! Errors: `hover_bad_params` (`data.field`, `data.reason`: `unknown_field`, `missing`,
//! `wrong_type`, `out_of_range`), `hover_bad_input` (non-finite `dt` or `dt` outside `(0, 0.1]`),
//! and `hover_steps_limit` (`steps` outside `1..=240`).

use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::hover::{
    HoverClass, HoverGround, HoverInput, HoverParams, HoverRules, HoverState, step_hover,
};
use regia_phys_core::linalg::{Transform, Vec3};
use regia_phys_core::query::floor::{FloorBodyPolicy, FloorUnderParams, FloorUnderRule, SurfaceTag};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::query::unified::BruteForceBodyBackend;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use serde_json::{Value, json};

use super::{bad_input, bad_params, f32_of};
use crate::protocol::RpcError;

/// Most ticks one call steps.
pub(crate) const MAX_LAYERED_STEPS: u64 = 240;

const GUIDE_PAGE: &str = "book/agents/hover-layered.md";
const KNOWN: &[&str] = &["kind", "steps", "mode", "dt"];
const PLATFORM_VY: f32 = 2.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ramp,
    Tunnel,
    Platform,
    Tags,
}

struct Flat(f32);

impl TerrainHeight for Flat {
    fn height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(self.0)
    }
    fn base_height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(self.0)
    }
    fn gradient(&self, _x: f32, _z: f32) -> Option<[f32; 2]> {
        Some([0.0; 2])
    }
}

struct VoidTerrain;

impl TerrainHeight for VoidTerrain {
    fn height(&self, _x: f32, _z: f32) -> Option<f32> {
        None
    }
    fn base_height(&self, _x: f32, _z: f32) -> Option<f32> {
        None
    }
    fn gradient(&self, _x: f32, _z: f32) -> Option<[f32; 2]> {
        None
    }
}

#[derive(Clone, Copy)]
struct CraftEnd {
    name: &'static str,
    position: Vec3,
    velocity: Vec3,
    tag: SurfaceTag,
    ceiling: Option<f32>,
    rise: f32,
    max_y: f32,
    state_hash: u64,
}

struct SceneResult {
    primary: CraftEnd,
    probes: Vec<CraftEnd>,
    hash: u64,
}

fn steps_limit(v: &Value) -> RpcError {
    RpcError::new(
        crate::protocol::INVALID_PARAMS,
        "hover_steps_limit",
        format!("[hover_steps_limit] `steps` = {v} is not a whole number from 1 to {MAX_LAYERED_STEPS}"),
        format!("split a longer run into calls; see {GUIDE_PAGE}"),
    )
}

fn flat_quad(y: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[-8.0, y, -8.0], [-8.0, y, 8.0], [8.0, y, 8.0]],
        [[-8.0, y, -8.0], [8.0, y, 8.0], [8.0, y, -8.0]],
    ]
}

fn ramp_quad() -> [[[f32; 3]; 3]; 2] {
    [
        [[-4.0, 0.0, -4.0], [-4.0, 0.0, 4.0], [4.0, 4.0, 4.0]],
        [[-4.0, 0.0, -4.0], [4.0, 4.0, 4.0], [4.0, 4.0, -4.0]],
    ]
}

fn ceiling_quad(y: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[-8.0, y, -8.0], [8.0, y, 8.0], [-8.0, y, 8.0]],
        [[-8.0, y, -8.0], [8.0, y, -8.0], [8.0, y, 8.0]],
    ]
}

fn build(floors: &[[[f32; 3]; 3]], solid: &[[[f32; 3]; 3]]) -> Result<StaticTriSet, RpcError> {
    StaticTriSet::build(floors, solid, &[], LayeredGroundParams::default())
        .map_err(|err| RpcError::internal(format!("layered triangles: {err}")))
}

fn tuning(mode: Mode, dt: Option<f32>, jump_impulse: f32) -> HoverParams {
    let mut params = HoverParams {
        mode,
        jump_impulse,
        ..HoverParams::default()
    };
    if let Some(dt) = dt {
        params.tick_hz = 1.0 / dt;
    }
    params
}

fn tag_json(tag: SurfaceTag) -> Value {
    match tag {
        SurfaceTag::Ground(id) => json!({ "class": "ground", "kind": id }),
        SurfaceTag::Hazard(id) => json!({ "class": "hazard", "kind": id }),
        SurfaceTag::Opening => json!({ "class": "opening" }),
    }
}

fn ceiling_json(ceiling: Option<f32>) -> Value {
    match ceiling {
        Some(y) => json!(y),
        None => Value::Null,
    }
}

fn mix_end(mix: &mut Mix, end: &CraftEnd) {
    mix.u64(end.state_hash);
    end.tag.hash_into(mix);
    match end.ceiling {
        None => mix.u64(0),
        Some(y) => {
            mix.u64(1);
            y.hash_into(mix);
        }
    }
    end.rise.hash_into(mix);
    end.max_y.hash_into(mix);
    end.position.hash_into(mix);
    end.velocity.hash_into(mix);
}

fn craft_json(end: &CraftEnd) -> Value {
    json!({
        "name": end.name,
        "pose": { "x": end.position.x, "y": end.position.y, "z": end.position.z },
        "velocity": [end.velocity.x, end.velocity.y, end.velocity.z],
        "tag": tag_json(end.tag),
        "ceiling": ceiling_json(end.ceiling),
        "rise": end.rise,
        "max_y": end.max_y,
    })
}

fn drive(
    ground: &impl HoverGround,
    mode: Mode,
    dt: Option<f32>,
    start: Vec3,
    steps: u32,
    jump: bool,
    name: &'static str,
) -> Result<CraftEnd, RpcError> {
    let mut state = HoverState::new(HoverClass::default());
    state.pose.position = start;
    if jump {
        state.params.accel_jump = 8.0;
    }
    let tuning = tuning(mode, dt, if jump { 15.0 } else { 0.0 });
    let mut max_y = start.y;
    let mut tag = SurfaceTag::Ground(0);
    let mut ceiling = None;
    let mut rise = 0.0;
    for i in 0..steps {
        let input = HoverInput {
            jump: jump && i == 0,
            ..HoverInput::default()
        };
        let outcome = step_hover(&mut state, &input, ground, &tuning, HoverRules::AxisSpringLaw)
            .map_err(|err| RpcError::internal(err.to_string()))?;
        if i == 0 {
            tag = outcome.surface;
            if let Some(sample) = ground.hover_sample(start) {
                ceiling = sample.ceiling;
                rise = sample.rise;
            }
        }
        if state.pose.position.y > max_y {
            max_y = state.pose.position.y;
        }
    }
    Ok(CraftEnd {
        name,
        position: state.pose.position,
        velocity: state.velocity,
        tag,
        ceiling,
        rise,
        max_y,
        state_hash: state.state_hash(),
    })
}

fn scene_from(primary: CraftEnd, probes: Vec<CraftEnd>) -> SceneResult {
    let mut mix = Mix::new(0x484F_564C);
    for probe in &probes {
        mix_end(&mut mix, probe);
    }
    SceneResult {
        hash: mix.finish(),
        primary,
        probes,
    }
}

fn run_ramp(mode: Mode, dt: Option<f32>, steps: u32) -> Result<SceneResult, RpcError> {
    let set = build(&ramp_quad(), &[])?;
    let terrain = Flat(0.0);
    let ground = LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default()).with_mode(mode);
    let end = drive(&ground, mode, dt, Vec3::new(0.0, 3.0, 1.0), steps, false, "ramp")?;
    Ok(scene_from(end, vec![end]))
}

fn run_tunnel(mode: Mode, dt: Option<f32>, steps: u32) -> Result<SceneResult, RpcError> {
    let set = build(&[], &ceiling_quad(4.0))?;
    let terrain = Flat(0.0);
    let ground = LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default())
        .with_mode(mode)
        .with_ceiling_gap(0.5);
    let end = drive(&ground, mode, dt, Vec3::new(0.0, 1.0, 1.0), steps, true, "tunnel")?;
    Ok(scene_from(end, vec![end]))
}

fn body_rule() -> FloorUnderRule {
    FloorUnderRule::from_params(FloorUnderParams {
        body_policy: FloorBodyPolicy::include_all(0.5),
        allow_lost_depth_recovery: false,
        ..FloorUnderParams::REGIA
    })
}

fn run_platform(mode: Mode, dt: Option<f32>, steps: u32) -> Result<SceneResult, RpcError> {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut def = BodyDef::new(
        BodyType::Kinematic,
        Vec3::new(0.0, 1.75, 0.0),
        ShapeDef::new(Shape::cuboid(3.0, 0.25, 3.0)),
    );
    def.linear_velocity = Vec3::new(0.0, PLATFORM_VY, 0.0);
    let id = world
        .create_body(&def)
        .map_err(|err| RpcError::internal(format!("platform body: {err}")))?;
    world.set_linear_velocity(id, Vec3::new(0.0, PLATFORM_VY, 0.0));
    let mut state = HoverState::new(HoverClass::default());
    let start = Vec3::new(0.0, 3.0, 0.0);
    state.pose.position = start;
    let tuning = tuning(mode, dt, 0.0);
    let step_dt = tuning.dt();
    let mut max_y = start.y;
    let mut tag = SurfaceTag::Ground(0);
    let mut ceiling = None;
    let mut rise = 0.0;
    for i in 0..steps {
        let outcome = {
            let backend = BruteForceBodyBackend::new(&world);
            let terrain = Flat(0.0);
            let ground = LayeredGround::new(&terrain, None, LayeredGroundParams::default())
                .with_floor_rule(body_rule())
                .with_bodies(&backend)
                .with_mode(mode);
            if i == 0
                && let Some(sample) = ground.hover_sample(start)
            {
                ceiling = sample.ceiling;
                rise = sample.rise;
            }
            step_hover(
                &mut state,
                &HoverInput::default(),
                &ground,
                &tuning,
                HoverRules::AxisSpringLaw,
            )
            .map_err(|err| RpcError::internal(err.to_string()))?
        };
        if i == 0 {
            tag = outcome.surface;
        }
        if state.pose.position.y > max_y {
            max_y = state.pose.position.y;
        }
        let xf = world.transform(id);
        let mut p = xf.p;
        p.y += PLATFORM_VY * step_dt;
        world.set_transform(id, Transform::new(p, xf.q));
        world.set_linear_velocity(id, Vec3::new(0.0, PLATFORM_VY, 0.0));
    }
    let end = CraftEnd {
        name: "platform",
        position: state.pose.position,
        velocity: state.velocity,
        tag,
        ceiling,
        rise,
        max_y,
        state_hash: state.state_hash(),
    };
    Ok(scene_from(end, vec![end]))
}

fn run_tags(mode: Mode, dt: Option<f32>, steps: u32) -> Result<SceneResult, RpcError> {
    let terrain = Flat(0.0);
    let deck = build(&flat_quad(2.0), &[])?;
    let ground_tags = [SurfaceTag::Ground(4), SurfaceTag::Ground(4)];
    let hazard_tags = [SurfaceTag::Hazard(7), SurfaceTag::Hazard(7)];
    let ground = LayeredGround::new(&terrain, Some(&deck), LayeredGroundParams::default())
        .with_mode(mode)
        .with_surface_tags(&ground_tags);
    let hazard = LayeredGround::new(&terrain, Some(&deck), LayeredGroundParams::default())
        .with_mode(mode)
        .with_surface_tags(&hazard_tags);
    let hole_set = build(&flat_quad(5.0), &[])?;
    let hole_tags = [SurfaceTag::Opening, SurfaceTag::Opening];
    let hole = LayeredGround::new(&VoidTerrain, Some(&hole_set), LayeredGroundParams::default())
        .with_mode(mode)
        .with_surface_tags(&hole_tags);
    let ground_end = drive(
        &ground,
        mode,
        dt,
        Vec3::new(0.0, 3.0, 1.0),
        steps,
        false,
        "ground",
    )?;
    let hazard_end = drive(
        &hazard,
        mode,
        dt,
        Vec3::new(0.0, 3.0, 1.0),
        steps,
        false,
        "hazard",
    )?;
    let opening_end = drive(&hole, mode, dt, Vec3::new(0.0, 6.0, 1.0), steps, false, "opening")?;
    let probes = vec![ground_end, hazard_end, opening_end];
    Ok(scene_from(hazard_end, probes))
}

fn run_scene(kind: Kind, mode: Mode, dt: Option<f32>, steps: u32) -> Result<SceneResult, RpcError> {
    match kind {
        Kind::Ramp => run_ramp(mode, dt, steps),
        Kind::Tunnel => run_tunnel(mode, dt, steps),
        Kind::Platform => run_platform(mode, dt, steps),
        Kind::Tags => run_tags(mode, dt, steps),
    }
}

fn parse(params: &Value) -> Result<(Kind, u32, Mode, Option<f32>), RpcError> {
    let map = params
        .as_object()
        .ok_or_else(|| bad_params("params", "wrong_type", "`params` must be an object"))?;
    for key in map.keys() {
        if !KNOWN.contains(&key.as_str()) {
            return Err(bad_params(
                key,
                "unknown_field",
                format!("`{key}` is not a parameter of detsim.hover_layered"),
            ));
        }
    }
    let kind = match map.get("kind") {
        None | Some(Value::Null) => {
            return Err(bad_params("kind", "missing", "`kind` is required"));
        }
        Some(Value::String(s)) if s == "ramp" => Kind::Ramp,
        Some(Value::String(s)) if s == "tunnel" => Kind::Tunnel,
        Some(Value::String(s)) if s == "platform" => Kind::Platform,
        Some(Value::String(s)) if s == "tags" => Kind::Tags,
        Some(_) => {
            return Err(bad_params(
                "kind",
                "out_of_range",
                "`kind` must be \"ramp\", \"tunnel\", \"platform\" or \"tags\"",
            ));
        }
    };
    let steps = match map.get("steps").filter(|v| !v.is_null()) {
        None => 60u32,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_LAYERED_STEPS).contains(&n) => match u32::try_from(n) {
                Ok(n) => n,
                Err(_) => return Err(steps_limit(v)),
            },
            _ => return Err(steps_limit(v)),
        },
    };
    let mode = match map.get("mode").filter(|v| !v.is_null()) {
        None => Mode::Strict,
        Some(Value::String(s)) if s == "strict" => Mode::Strict,
        Some(Value::String(s)) if s == "fast" => Mode::Fast,
        Some(_) => {
            return Err(bad_params(
                "mode",
                "out_of_range",
                "`mode` must be \"strict\" or \"fast\"",
            ));
        }
    };
    let dt = match map.get("dt").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let d = f32_of(v, "dt")?;
            if !(d > 0.0 && d <= 0.1) {
                return Err(bad_input(format!("`dt` = {d} must be in (0, 0.1]")));
            }
            Some(d)
        }
    };
    Ok((kind, steps, mode, dt))
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Ramp => "ramp",
        Kind::Tunnel => "tunnel",
        Kind::Platform => "platform",
        Kind::Tags => "tags",
    }
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Strict => "strict",
        Mode::Fast => "fast",
    }
}

/// `detsim.hover_layered`: step one built-in hover scene on layered trimesh ground.
pub(crate) fn hover_layered(params: &Value) -> Result<Value, RpcError> {
    hover_layered_inner(params).map_err(|mut error| {
        if let Some(Value::String(hint)) = error.data.as_mut().and_then(|data| data.get_mut("hint")) {
            *hint = hint.replace("book/agents/det-hover.md", GUIDE_PAGE);
        }
        error
    })
}

fn hover_layered_inner(params: &Value) -> Result<Value, RpcError> {
    let (kind, steps, mode, dt) = parse(params)?;
    let strict = run_scene(kind, Mode::Strict, dt, steps)?;
    let fast = run_scene(kind, Mode::Fast, dt, steps)?;
    let chosen = if mode == Mode::Strict { &strict } else { &fast };
    let primary = &chosen.primary;
    Ok(json!({
        "kind": kind_name(kind),
        "steps": steps,
        "dt": dt.unwrap_or(1.0 / 60.0),
        "mode": mode_name(mode),
        "pose": { "x": primary.position.x, "y": primary.position.y, "z": primary.position.z },
        "velocity": [primary.velocity.x, primary.velocity.y, primary.velocity.z],
        "tag": tag_json(primary.tag),
        "ceiling": ceiling_json(primary.ceiling),
        "rise": primary.rise,
        "max_y": primary.max_y,
        "state_hash": format!("{:016x}", chosen.hash),
        "strict_hash": format!("{:016x}", strict.hash),
        "fast_hash": format!("{:016x}", fast.hash),
        "probes": chosen.probes.iter().map(craft_json).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn regia_code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn hover_layered_refuses_bad_inputs_with_documented_codes() {
        let missing = hover_layered(&json!({})).expect_err("missing kind");
        assert_eq!(regia_code(&missing), "hover_bad_params");
        let unknown = hover_layered(&json!({"kind": "ramp", "extra": 1})).expect_err("unknown");
        assert_eq!(regia_code(&unknown), "hover_bad_params");
        let bad_kind = hover_layered(&json!({"kind": "boat"})).expect_err("kind");
        assert_eq!(regia_code(&bad_kind), "hover_bad_params");
        let bad_steps = hover_layered(&json!({"kind": "ramp", "steps": 0})).expect_err("steps");
        assert_eq!(regia_code(&bad_steps), "hover_steps_limit");
        let bad_dt = hover_layered(&json!({"kind": "ramp", "dt": 1.0})).expect_err("dt");
        assert_eq!(regia_code(&bad_dt), "hover_bad_input");
        let hint = bad_kind
            .data
            .as_ref()
            .and_then(|data| data.get("hint"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(hint.contains(GUIDE_PAGE), "hint must name the guide: {hint}");
    }

    #[test]
    fn hover_layered_scenes_match_strict_and_fast() {
        let ramp = hover_layered(&json!({"kind": "ramp", "steps": 30})).expect("ramp");
        crate::contract::assert_result_named("detsim.hover_layered", &ramp);
        assert_eq!(ramp["strict_hash"], ramp["fast_hash"]);
        assert!(ramp["pose"]["y"].as_f64().unwrap_or(0.0) > 2.2, "ramp y: {ramp}");

        let tunnel = hover_layered(&json!({"kind": "tunnel", "steps": 40})).expect("tunnel");
        assert_eq!(tunnel["strict_hash"], tunnel["fast_hash"]);
        let max_y = tunnel["max_y"].as_f64().unwrap_or(99.0);
        assert!(
            max_y > 2.0,
            "tunnel jump should lift before the ceiling, max_y {max_y}"
        );
        assert!(max_y <= 3.5 + 1.0e-4, "tunnel max_y {max_y}");
        assert_eq!(tunnel["tag"]["class"], "ground");

        let platform = hover_layered(&json!({"kind": "platform", "steps": 60})).expect("platform");
        assert_eq!(platform["strict_hash"], platform["fast_hash"]);
        assert!(
            (platform["rise"].as_f64().unwrap_or(0.0) - 2.0).abs() < 1.0e-5,
            "rise: {platform}"
        );
        assert!(
            platform["pose"]["y"].as_f64().unwrap_or(0.0) > 4.0,
            "platform y: {platform}"
        );

        let tags = hover_layered(&json!({"kind": "tags", "steps": 12})).expect("tags");
        assert_eq!(tags["strict_hash"], tags["fast_hash"]);
        assert_eq!(tags["tag"]["class"], "hazard");
        assert_eq!(tags["tag"]["kind"], 7);
        assert_eq!(tags["probes"][0]["tag"]["class"], "ground");
        assert_eq!(tags["probes"][0]["tag"]["kind"], 4);
        assert_eq!(tags["probes"][2]["tag"]["class"], "opening");
        assert!(
            tags["probes"][2]["pose"]["y"].as_f64().unwrap_or(9.0) < 5.9,
            "opening fell: {tags}"
        );
    }
}
