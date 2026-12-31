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
    HoverClass, HoverClassRange, HoverGround, HoverInput, HoverNonFinite, HoverParams, HoverPolicy,
    HoverRules, HoverState, VectorHoverParams, VectorHoverState, ZeroTie, step_hover,
};
use regia_phys_core::linalg::{Transform, Vec3};
use regia_phys_core::query::floor::{FloorBodyPolicy, FloorUnderParams, FloorUnderRule, SurfaceTag};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::query::unified::BruteForceBodyBackend;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use serde_json::{Map, Value, json};

use super::{bad_input, bad_params, f32_of};
use crate::protocol::RpcError;

/// Most ticks one call steps.
pub(crate) const MAX_LAYERED_STEPS: u64 = 240;

const GUIDE_PAGE: &str = "book/agents/hover-layered.md";
const KNOWN: &[&str] = &[
    "kind",
    "steps",
    "mode",
    "dt",
    "law",
    "zero_tie",
    "class_range",
    "non_finite",
    "class",
    "forward",
];
const PLATFORM_VY: f32 = 2.0;
const LAWS: [(&str, HoverRules); 2] = [
    ("axis_spring", HoverRules::AxisSpringLaw),
    ("vector_thrust", HoverRules::VectorThrustLaw),
];
const ZERO_TIES: [(&str, ZeroTie); 2] = [
    ("positive", ZeroTie::Positive),
    ("second_operand", ZeroTie::SecondOperand),
];
const CLASS_RANGES: [(&str, HoverClassRange); 2] = [
    ("non_negative", HoverClassRange::NonNegative),
    ("any_finite", HoverClassRange::AnyFinite),
];
const NON_FINITES: [(&str, HoverNonFinite); 2] = [
    ("recover", HoverNonFinite::Recover),
    ("pass_through", HoverNonFinite::PassThrough),
];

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

/// The run settings every scene shares.
#[derive(Clone, Copy)]
struct Rules {
    mode: Mode,
    dt: Option<f32>,
    law: HoverRules,
    policy: HoverPolicy,
    class: HoverClass,
    forward: f32,
}

impl Rules {
    fn tuning(self, jump_impulse: f32) -> HoverParams {
        let mut params = HoverParams {
            mode: self.mode,
            jump_impulse,
            policy: self.policy,
            ..HoverParams::default()
        };
        if let Some(dt) = self.dt {
            params.tick_hz = 1.0 / dt;
        }
        params
    }

    fn vector_tuning(self) -> VectorHoverParams {
        let mut params = VectorHoverParams {
            mode: self.mode,
            class_range: self.policy.class_range,
            ..VectorHoverParams::default()
        };
        if let Some(dt) = self.dt {
            params.tick_hz = 1.0 / dt;
        }
        params
    }

    fn input(self, jump: bool) -> HoverInput {
        HoverInput {
            throttle: self.forward,
            jump,
            ..HoverInput::default()
        }
    }
}

/// The scene craft under the law the call selects.
enum Craft {
    Axis(Box<HoverState>),
    Vector(Box<VectorHoverState>),
}

impl Craft {
    fn new(rules: Rules, start: Vec3, jump: bool) -> Self {
        let mut class = rules.class;
        if jump && class.accel_jump == 0.0 {
            class.accel_jump = 8.0;
        }
        if rules.law == HoverRules::VectorThrustLaw {
            // The shared default class has no attitude acceleration, which this law needs to lean.
            class.alpha_track = VectorHoverState::neutral_class().alpha_track;
            return Self::Vector(Box::new(VectorHoverState::new(class, start)));
        }
        let mut state = HoverState::new(class);
        state.pose.position = start;
        Self::Axis(Box::new(state))
    }

    /// Step one tick and return the surface tag from its start.
    fn step(
        &mut self,
        rules: Rules,
        input: &HoverInput,
        ground: &impl HoverGround,
        jump_impulse: f32,
    ) -> Result<SurfaceTag, RpcError> {
        match self {
            Self::Axis(state) => step_hover(
                state.as_mut(),
                input,
                ground,
                &rules.tuning(jump_impulse),
                rules.law,
            ),
            Self::Vector(state) => {
                step_hover(state.as_mut(), input, ground, &rules.vector_tuning(), rules.law)
            }
        }
        .map(|outcome| outcome.surface)
        .map_err(|err| RpcError::internal(err.to_string()))
    }

    fn position(&self) -> Vec3 {
        match self {
            Self::Axis(state) => state.pose.position,
            Self::Vector(state) => state.position,
        }
    }

    fn velocity(&self) -> Vec3 {
        match self {
            Self::Axis(state) => state.velocity,
            Self::Vector(state) => state.velocity,
        }
    }

    fn state_hash(&self) -> u64 {
        match self {
            Self::Axis(state) => state.state_hash(),
            Self::Vector(state) => state.state_hash(),
        }
    }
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
    rules: Rules,
    start: Vec3,
    steps: u32,
    jump: bool,
    name: &'static str,
) -> Result<CraftEnd, RpcError> {
    let mut craft = Craft::new(rules, start, jump);
    let jump_impulse = if jump { 15.0 } else { 0.0 };
    let mut max_y = start.y;
    let mut tag = SurfaceTag::Ground(0);
    let mut ceiling = None;
    let mut rise = 0.0;
    for i in 0..steps {
        let input = rules.input(jump && i == 0);
        let surface = craft.step(rules, &input, ground, jump_impulse)?;
        if i == 0 {
            tag = surface;
            if let Some(sample) = ground.hover_sample(start) {
                ceiling = sample.ceiling;
                rise = sample.rise;
            }
        }
        if craft.position().y > max_y {
            max_y = craft.position().y;
        }
    }
    Ok(CraftEnd {
        name,
        position: craft.position(),
        velocity: craft.velocity(),
        tag,
        ceiling,
        rise,
        max_y,
        state_hash: craft.state_hash(),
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

fn run_ramp(rules: Rules, steps: u32) -> Result<SceneResult, RpcError> {
    let set = build(&ramp_quad(), &[])?;
    let terrain = Flat(0.0);
    let ground =
        LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default()).with_mode(rules.mode);
    let end = drive(&ground, rules, Vec3::new(0.0, 3.0, 1.0), steps, false, "ramp")?;
    Ok(scene_from(end, vec![end]))
}

fn run_tunnel(rules: Rules, steps: u32) -> Result<SceneResult, RpcError> {
    let set = build(&[], &ceiling_quad(4.0))?;
    let terrain = Flat(0.0);
    let ground = LayeredGround::new(&terrain, Some(&set), LayeredGroundParams::default())
        .with_mode(rules.mode)
        .with_ceiling_gap(0.5);
    let end = drive(&ground, rules, Vec3::new(0.0, 1.0, 1.0), steps, true, "tunnel")?;
    Ok(scene_from(end, vec![end]))
}

fn body_rule() -> FloorUnderRule {
    FloorUnderRule::from_params(FloorUnderParams {
        body_policy: FloorBodyPolicy::include_all(0.5),
        allow_lost_depth_recovery: false,
        ..FloorUnderParams::REGIA
    })
}

fn run_platform(rules: Rules, steps: u32) -> Result<SceneResult, RpcError> {
    let mut world = World::new(WorldDef {
        mode: rules.mode,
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
    let start = Vec3::new(0.0, 3.0, 0.0);
    let mut craft = Craft::new(rules, start, false);
    let step_dt = rules.tuning(0.0).dt();
    let mut max_y = start.y;
    let mut tag = SurfaceTag::Ground(0);
    let mut ceiling = None;
    let mut rise = 0.0;
    for i in 0..steps {
        let surface = {
            let backend = BruteForceBodyBackend::new(&world);
            let terrain = Flat(0.0);
            let ground = LayeredGround::new(&terrain, None, LayeredGroundParams::default())
                .with_floor_rule(body_rule())
                .with_bodies(&backend)
                .with_mode(rules.mode);
            if i == 0
                && let Some(sample) = ground.hover_sample(start)
            {
                ceiling = sample.ceiling;
                rise = sample.rise;
            }
            craft.step(rules, &rules.input(false), &ground, 0.0)?
        };
        if i == 0 {
            tag = surface;
        }
        if craft.position().y > max_y {
            max_y = craft.position().y;
        }
        let xf = world.transform(id);
        let mut p = xf.p;
        p.y += PLATFORM_VY * step_dt;
        world.set_transform(id, Transform::new(p, xf.q));
        world.set_linear_velocity(id, Vec3::new(0.0, PLATFORM_VY, 0.0));
    }
    let end = CraftEnd {
        name: "platform",
        position: craft.position(),
        velocity: craft.velocity(),
        tag,
        ceiling,
        rise,
        max_y,
        state_hash: craft.state_hash(),
    };
    Ok(scene_from(end, vec![end]))
}

fn run_tags(rules: Rules, steps: u32) -> Result<SceneResult, RpcError> {
    let terrain = Flat(0.0);
    let deck = build(&flat_quad(2.0), &[])?;
    let ground_tags = [SurfaceTag::Ground(4), SurfaceTag::Ground(4)];
    let hazard_tags = [SurfaceTag::Hazard(7), SurfaceTag::Hazard(7)];
    let ground = LayeredGround::new(&terrain, Some(&deck), LayeredGroundParams::default())
        .with_mode(rules.mode)
        .with_surface_tags(&ground_tags);
    let hazard = LayeredGround::new(&terrain, Some(&deck), LayeredGroundParams::default())
        .with_mode(rules.mode)
        .with_surface_tags(&hazard_tags);
    let hole_set = build(&flat_quad(5.0), &[])?;
    let hole_tags = [SurfaceTag::Opening, SurfaceTag::Opening];
    let hole = LayeredGround::new(&VoidTerrain, Some(&hole_set), LayeredGroundParams::default())
        .with_mode(rules.mode)
        .with_surface_tags(&hole_tags);
    let ground_end = drive(&ground, rules, Vec3::new(0.0, 3.0, 1.0), steps, false, "ground")?;
    let hazard_end = drive(&hazard, rules, Vec3::new(0.0, 3.0, 1.0), steps, false, "hazard")?;
    let opening_end = drive(&hole, rules, Vec3::new(0.0, 6.0, 1.0), steps, false, "opening")?;
    let probes = vec![ground_end, hazard_end, opening_end];
    Ok(scene_from(hazard_end, probes))
}

fn run_scene(kind: Kind, rules: Rules, steps: u32) -> Result<SceneResult, RpcError> {
    match kind {
        Kind::Ramp => run_ramp(rules, steps),
        Kind::Tunnel => run_tunnel(rules, steps),
        Kind::Platform => run_platform(rules, steps),
        Kind::Tags => run_tags(rules, steps),
    }
}

/// An optional string option: absent is the first choice, any other text is refused.
fn choice<T: Copy>(map: &Map<String, Value>, key: &str, choices: [(&str, T); 2]) -> Result<T, RpcError> {
    match map.get(key).filter(|v| !v.is_null()) {
        None => Ok(choices[0].1),
        Some(v) => choices
            .iter()
            .find(|choice| v.as_str() == Some(choice.0))
            .map(|(_, value)| *value)
            .ok_or_else(|| {
                bad_params(
                    key,
                    "out_of_range",
                    format!("`{key}` must be \"{}\" or \"{}\"", choices[0].0, choices[1].0),
                )
            }),
    }
}

/// `class`: overrides of the class numbers whose sign [`HoverClassRange`] decides.
fn class_of(map: &Map<String, Value>, range: HoverClassRange) -> Result<HoverClass, RpcError> {
    let mut class = HoverClass::default();
    let Some(value) = map.get("class").filter(|v| !v.is_null()) else {
        return Ok(class);
    };
    let fields = value
        .as_object()
        .ok_or_else(|| bad_params("class", "wrong_type", "`class` must be an object"))?;
    for (key, value) in fields {
        let field = format!("class.{key}");
        let slot = match key.as_str() {
            "veloc_forward" => &mut class.veloc_forward,
            "veloc_reverse" => &mut class.veloc_reverse,
            "veloc_strafe" => &mut class.veloc_strafe,
            "accel_thrust" => &mut class.accel_thrust,
            "accel_brake" => &mut class.accel_brake,
            "accel_jump" => &mut class.accel_jump,
            _ => {
                return Err(bad_params(
                    &field,
                    "unknown_field",
                    format!("`{field}` is not a class number of detsim.hover_layered"),
                ));
            }
        };
        let number = f32_of(value, &field)?;
        if number < 0.0 && range == HoverClassRange::NonNegative {
            return Err(bad_params(
                &field,
                "out_of_range",
                format!("`{field}` = {number} needs `class_range`: \"any_finite\""),
            ));
        }
        *slot = number;
    }
    Ok(class)
}

fn parse(params: &Value) -> Result<(Kind, u32, Rules), RpcError> {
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
    let law = choice(map, "law", LAWS)?;
    let policy = HoverPolicy {
        zero_tie: choice(map, "zero_tie", ZERO_TIES)?,
        class_range: choice(map, "class_range", CLASS_RANGES)?,
        non_finite: choice(map, "non_finite", NON_FINITES)?,
    };
    if law == HoverRules::VectorThrustLaw {
        let defaults = HoverPolicy::default();
        for (key, set) in [
            ("zero_tie", policy.zero_tie != defaults.zero_tie),
            ("non_finite", policy.non_finite != defaults.non_finite),
        ] {
            if set {
                return Err(bad_params(
                    key,
                    "out_of_range",
                    format!("`{key}` is a policy of the axis_spring law; `law` is vector_thrust"),
                ));
            }
        }
    }
    let forward = match map.get("forward").filter(|v| !v.is_null()) {
        None => 0.0,
        Some(v) => {
            let f = f32_of(v, "forward")?;
            if !(-1.0..=1.0).contains(&f) {
                return Err(bad_params(
                    "forward",
                    "out_of_range",
                    "`forward` must be in [-1, 1]",
                ));
            }
            f
        }
    };
    let class = class_of(map, policy.class_range)?;
    Ok((
        kind,
        steps,
        Rules {
            mode,
            dt,
            law,
            policy,
            class,
            forward,
        },
    ))
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Ramp => "ramp",
        Kind::Tunnel => "tunnel",
        Kind::Platform => "platform",
        Kind::Tags => "tags",
    }
}

fn name_of<T: PartialEq>(value: T, choices: [(&'static str, T); 2]) -> &'static str {
    if value == choices[0].1 {
        choices[0].0
    } else {
        choices[1].0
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
    let (kind, steps, rules) = parse(params)?;
    let with = |mode| run_scene(kind, Rules { mode, ..rules }, steps);
    let (strict, fast) = (with(Mode::Strict)?, with(Mode::Fast)?);
    let chosen = if rules.mode == Mode::Strict {
        &strict
    } else {
        &fast
    };
    let primary = &chosen.primary;
    Ok(json!({
        "kind": kind_name(kind),
        "steps": steps,
        "dt": rules.dt.unwrap_or(1.0 / 60.0),
        "mode": mode_name(rules.mode),
        "law": name_of(rules.law, LAWS),
        "policy": {
            "zero_tie": name_of(rules.policy.zero_tie, ZERO_TIES),
            "class_range": name_of(rules.policy.class_range, CLASS_RANGES),
            "non_finite": name_of(rules.policy.non_finite, NON_FINITES),
        },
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
    fn hover_layered_policies_are_opt_in() {
        let run = |extra: Value| {
            let mut call = json!({"kind": "ramp", "steps": 30, "forward": 1.0});
            if let (Some(call), Value::Object(extra)) = (call.as_object_mut(), extra) {
                call.extend(extra);
            }
            hover_layered(&call)
        };
        let base = run(json!({})).expect("defaults");
        assert_eq!(base["policy"]["zero_tie"], "positive");
        assert_eq!(base["policy"]["class_range"], "non_negative");
        assert_eq!(base["policy"]["non_finite"], "recover");
        let named = json!({"zero_tie": "positive", "class_range": "non_negative", "non_finite": "recover"});
        assert_eq!(run(named).expect("named defaults"), base);

        let refused = run(json!({"class": {"accel_thrust": -4.0}})).expect_err("negative thrust");
        assert_eq!(regia_code(&refused), "hover_bad_params");
        let taken =
            run(json!({"class": {"accel_thrust": -4.0}, "class_range": "any_finite"})).expect("taken");
        crate::contract::assert_result_named("detsim.hover_layered", &taken);
        assert_eq!(taken["policy"]["class_range"], "any_finite");
        assert_ne!(taken["state_hash"], base["state_hash"]);
        assert_eq!(taken["strict_hash"], taken["fast_hash"]);

        for bad in [
            json!({"zero_tie": "negative"}),
            json!({"non_finite": 1}),
            json!({"class": {"altitude": 2.0}}),
            json!({"class": []}),
            json!({"forward": 1.5}),
        ] {
            let err = run(bad.clone()).expect_err("refused");
            assert_eq!(regia_code(&err), "hover_bad_params", "{bad}");
        }
    }

    #[test]
    fn hover_layered_runs_the_vector_thrust_law_in_every_scene() {
        for kind in ["ramp", "tunnel", "platform", "tags"] {
            let base = hover_layered(&json!({"kind": kind, "steps": 40})).expect("axis");
            assert_eq!(base["law"], "axis_spring");
            let out =
                hover_layered(&json!({"kind": kind, "steps": 40, "law": "vector_thrust"})).expect("vector");
            crate::contract::assert_result_named("detsim.hover_layered", &out);
            assert_eq!(out["law"], "vector_thrust");
            assert_eq!(out["strict_hash"], out["fast_hash"], "{kind}");
            assert_ne!(out["state_hash"], base["state_hash"], "{kind}");
            assert_eq!(out["tag"], base["tag"], "{kind}");
            if kind == "platform" {
                assert!(out["pose"]["y"].as_f64().unwrap_or(0.0) > 3.4, "{out}");
            }
        }
        for bad in [
            json!({"kind": "ramp", "law": "other"}),
            json!({"kind": "ramp", "law": "vector_thrust", "zero_tie": "second_operand"}),
            json!({"kind": "ramp", "law": "vector_thrust", "non_finite": "pass_through"}),
        ] {
            let err = hover_layered(&bad).expect_err("refused");
            assert_eq!(regia_code(&err), "hover_bad_params", "{bad}");
        }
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
