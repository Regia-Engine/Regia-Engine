// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of the deterministic articulated mount (ADR-14257, `book/agents/phys-mount.md`).
//!
//! `detsim.mount_step` steps one yaw-and-pitch mount (`regia_phys_core::mount`) on a parent that moves
//! with a constant velocity and spin, toward one held aim, for a number of fixed ticks, and answers the
//! state, the last step's report (muzzle, reaction torque, drive accelerations, stop flags), the state
//! hash and an optional per-tick trace. Stateless: nothing is stored. It runs the same step a
//! lockstep game calls, so the same parameters answer the same bits on every host for one provider.
//!
//! A run longer than [`MAX_MOUNT_STEPS`] ticks, or one with a trace, is split into calls: the answered
//! `state` (all eight fields, `frame_rotation` and `frame_valid` included) and the answered `parent`
//! `position` and `rotation` go into the next call with the same `velocity` and `angular_velocity`,
//! and the split run answers the bits of one continuous run.
//!
//! Error codes: `mount_bad_params` (a field is unknown, missing, of the wrong shape, not a finite
//! number, or a setting fails `MountSettings::validate`; a step input fails the mount's finite-input
//! contract, a hook answer is not finite, or the step's arithmetic overflows; `data.field` names it)
//! and `mount_steps_limit` (`steps` outside 1 to [`MAX_MOUNT_STEPS`], or a trace longer than
//! [`MAX_TRACE`]).

use regia_phys_core::float::det_max;
use regia_phys_core::linalg::{Quaternion, Transform, Vec3, sqrt};
use regia_phys_core::mount::{
    Aim, AngleLimit, AngleWrap, AxisSettings, JointOrder, LeadRule, MountSettings, MountState, NoHooks,
    ParentPoses, ParentSample, Stabilization, TargetRule, TargetState, Tracking,
};
use regia_phys_core::{DetMath, Mode, PinnedLibm, PortableTrig, StateHash};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most ticks one `detsim.mount_step` call steps.
pub const MAX_MOUNT_STEPS: u64 = 100_000;
/// Most trace rows one call answers.
pub const MAX_TRACE: u64 = 4_096;

const GUIDE: &str = "see book/agents/phys-mount.md for the fields and their valid ranges";

fn bad(field: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(INVALID_PARAMS, "mount_bad_params", message, GUIDE);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("field".into(), Value::String(field.into()));
    }
    error
}

fn steps_limit(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "mount_steps_limit",
        message,
        "step 1 to 100000 ticks, and at most 4096 with trace: true; see book/agents/phys-mount.md",
    )
}

fn object<'a>(value: &'a Value, field: &str) -> Result<&'a Map<String, Value>, RpcError> {
    value
        .as_object()
        .ok_or_else(|| bad(field, format!("`{field}` must be an object")))
}

/// Refuse keys outside `allowed` so a misspelled field is not silently a default.
fn known(map: &Map<String, Value>, field: &str, allowed: &[&str]) -> Result<(), RpcError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            let path = if field.is_empty() {
                key.clone()
            } else {
                format!("{field}.{key}")
            };
            return Err(bad(
                &path,
                format!("unknown field `{path}`; known: {}", allowed.join(", ")),
            ));
        }
    }
    Ok(())
}

fn path(field: &str, key: &str) -> String {
    if field.is_empty() {
        key.to_string()
    } else {
        format!("{field}.{key}")
    }
}

fn finite(value: &Value, field: &str) -> Result<f32, RpcError> {
    let x = value
        .as_f64()
        .ok_or_else(|| bad(field, format!("`{field}` must be a number")))?;
    let f = x as f32;
    if !f.is_finite() {
        return Err(bad(field, format!("`{field}` must be a finite f32")));
    }
    Ok(f)
}

fn num(map: &Map<String, Value>, field: &str, key: &str, default: f32) -> Result<f32, RpcError> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => finite(v, &path(field, key)),
    }
}

fn opt_num(
    map: &Map<String, Value>,
    field: &str,
    key: &str,
    default: Option<f32>,
) -> Result<Option<f32>, RpcError> {
    match map.get(key) {
        None => Ok(default),
        Some(Value::Null) => Ok(None),
        Some(v) => finite(v, &path(field, key)).map(Some),
    }
}

fn vec3_of(value: &Value, field: &str) -> Result<Vec3, RpcError> {
    let a = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad(field, format!("`{field}` must be [x, y, z]")))?;
    Ok(Vec3::new(
        finite(&a[0], field)?,
        finite(&a[1], field)?,
        finite(&a[2], field)?,
    ))
}

fn vec3(map: &Map<String, Value>, field: &str, key: &str, default: Vec3) -> Result<Vec3, RpcError> {
    match map.get(key) {
        None => Ok(default),
        Some(v) => vec3_of(v, &path(field, key)),
    }
}

fn quat_parts(value: &Value, p: &str) -> Result<Quaternion, RpcError> {
    let a = value
        .as_array()
        .filter(|a| a.len() == 4)
        .ok_or_else(|| bad(p, format!("`{p}` must be [x, y, z, w]")))?;
    Ok(Quaternion::new(
        Vec3::new(finite(&a[0], p)?, finite(&a[1], p)?, finite(&a[2], p)?),
        finite(&a[3], p)?,
    ))
}

/// `q` scaled to unit length, or `None` for the zero quaternion. The components are scaled by the
/// largest one first, so the squared length is in `[1, 4]` for every finite input and cannot overflow
/// or underflow (a plain squared length overflows for `[1e30, 0, 0, 1e30]` and would scale the
/// quaternion to zero).
fn normalized(q: Quaternion) -> Option<Quaternion> {
    let m = det_max(det_max(q.v.x.abs(), q.v.y.abs()), det_max(q.v.z.abs(), q.s.abs()));
    if m == 0.0 {
        return None;
    }
    let s = q.v.scale(1.0 / m);
    let w = q.s * (1.0 / m);
    let k = 1.0 / sqrt(s.length_squared() + w * w);
    Some(Quaternion::new(s.scale(k), w * k))
}

/// A quaternion `[x, y, z, w]` as written: finite and not all zero. The parent's rotation and the
/// state's frame rotation are read this way, so a continuation passes an answered value back with
/// its bits.
fn quat_raw(map: &Map<String, Value>, field: &str, key: &str) -> Result<Quaternion, RpcError> {
    let p = path(field, key);
    let q = match map.get(key) {
        None => return Ok(Quaternion::IDENTITY),
        Some(v) => quat_parts(v, &p)?,
    };
    if q.v == Vec3::ZERO && q.s == 0.0 {
        return Err(bad(&p, format!("`{p}` must not be the zero quaternion")));
    }
    Ok(q)
}

/// A quaternion `[x, y, z, w]` of any finite size, normalized; the zero quaternion is refused.
fn quat(map: &Map<String, Value>, field: &str, key: &str) -> Result<Quaternion, RpcError> {
    let p = path(field, key);
    normalized(quat_raw(map, field, key)?)
        .ok_or_else(|| bad(&p, format!("`{p}` must not be the zero quaternion")))
}

fn word<'a>(value: &'a Value, field: &str, allowed: &[&str]) -> Result<&'a str, RpcError> {
    match value.as_str() {
        Some(s) if allowed.contains(&s) => Ok(s),
        _ => Err(bad(
            field,
            format!("`{field}` must be one of: {}", allowed.join(", ")),
        )),
    }
}

fn axis(map: &Map<String, Value>, key: &str) -> Result<AxisSettings, RpcError> {
    let Some(value) = map.get(key) else {
        return Ok(AxisSettings::default());
    };
    let field = format!("settings.{key}");
    let m = object(value, &field)?;
    known(
        m,
        &field,
        &["limit", "max_rate", "max_accel", "wrap", "target_rule", "inertia"],
    )?;
    let limit_field = path(&field, "limit");
    let limit = match m.get("limit") {
        None | Some(Value::Null) => AngleLimit::Unlimited,
        Some(Value::String(s)) if s == "unlimited" => AngleLimit::Unlimited,
        Some(Value::Object(l)) => {
            known(l, &limit_field, &["half_range", "min", "max"])?;
            match (l.get("half_range"), l.get("min"), l.get("max")) {
                (Some(h), None, None) => AngleLimit::Symmetric {
                    half_range: finite(h, &path(&limit_field, "half_range"))?,
                },
                (None, Some(lo), Some(hi)) => AngleLimit::Asymmetric {
                    min: finite(lo, &path(&limit_field, "min"))?,
                    max: finite(hi, &path(&limit_field, "max"))?,
                },
                _ => {
                    return Err(bad(
                        &limit_field,
                        format!("`{limit_field}` must be \"unlimited\", {{ half_range }} or {{ min, max }}"),
                    ));
                }
            }
        }
        Some(_) => {
            return Err(bad(
                &limit_field,
                format!(
                    "`{limit_field}` must be \"unlimited\", {{ half_range }} or {{ min, max }} (hooks are Rust-only)"
                ),
            ));
        }
    };
    let wrap = match m.get("wrap") {
        None => AngleWrap::Wrap,
        Some(v) => match word(v, &path(&field, "wrap"), &["wrap", "accumulate"])? {
            "accumulate" => AngleWrap::Accumulate,
            _ => AngleWrap::Wrap,
        },
    };
    let target_rule = match m.get("target_rule") {
        None => TargetRule::Nearest,
        Some(v) => match word(v, &path(&field, "target_rule"), &["nearest", "direct"])? {
            "direct" => TargetRule::Direct,
            _ => TargetRule::Nearest,
        },
    };
    Ok(AxisSettings {
        limit,
        max_rate: opt_num(m, &field, "max_rate", None)?,
        max_accel: opt_num(m, &field, "max_accel", None)?,
        wrap,
        target_rule,
        inertia: num(m, &field, "inertia", 0.0)?,
    })
}

fn settings(params: &Map<String, Value>) -> Result<MountSettings, RpcError> {
    let Some(value) = params.get("settings") else {
        return Ok(MountSettings::default());
    };
    let m = object(value, "settings")?;
    known(
        m,
        "settings",
        &[
            "order",
            "yaw",
            "pitch",
            "tracking",
            "stabilization",
            "parent_sample",
            "lead",
            "base",
            "inner_offset",
            "muzzle_offset",
            "gimbal_epsilon",
            "aim_degenerate_sq",
        ],
    )?;
    let d = MountSettings::default();
    let order = match m.get("order") {
        None => d.order,
        Some(v) => match word(v, "settings.order", &["yaw_then_pitch", "pitch_then_yaw"])? {
            "pitch_then_yaw" => JointOrder::PitchThenYaw,
            _ => JointOrder::YawThenPitch,
        },
    };
    let tracking = match m.get("tracking") {
        None => d.tracking,
        Some(Value::Object(pd)) => {
            known(pd, "settings.tracking", &["kp", "kd"])?;
            Tracking::Pd {
                kp: num(pd, "settings.tracking", "kp", 0.0)?,
                kd: num(pd, "settings.tracking", "kd", 0.0)?,
            }
        }
        Some(v) => match word(v, "settings.tracking", &["snap", "rate_limited"])? {
            "snap" => Tracking::Snap,
            _ => Tracking::RateLimited,
        },
    };
    let stabilization = match m.get("stabilization") {
        None => d.stabilization,
        Some(v) => match word(v, "settings.stabilization", &["parent", "world"])? {
            "world" => Stabilization::World,
            _ => Stabilization::Parent,
        },
    };
    let parent_sample = match m.get("parent_sample") {
        None => d.parent_sample,
        Some(v) => match word(v, "settings.parent_sample", &["before_step", "after_step"])? {
            "after_step" => ParentSample::AfterStep,
            _ => ParentSample::BeforeStep,
        },
    };
    let lead = match m.get("lead") {
        None => d.lead,
        Some(Value::Object(l)) => {
            known(l, "settings.lead", &["projectile_speed", "iterations"])?;
            let iterations = match l.get("iterations") {
                None => 4,
                Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
                    bad(
                        "settings.lead.iterations",
                        "`settings.lead.iterations` must be a whole number",
                    )
                })?,
            };
            let speed = l.get("projectile_speed").ok_or_else(|| {
                bad(
                    "settings.lead.projectile_speed",
                    "`settings.lead.projectile_speed` is required",
                )
            })?;
            LeadRule::Linear {
                projectile_speed: finite(speed, "settings.lead.projectile_speed")?,
                iterations,
            }
        }
        Some(v) => {
            word(v, "settings.lead", &["direct"])?;
            LeadRule::Direct
        }
    };
    let base = match m.get("base") {
        None => d.base,
        Some(v) => pose(v, "settings.base")?,
    };
    let s = MountSettings {
        order,
        yaw: axis(m, "yaw")?,
        pitch: axis(m, "pitch")?,
        tracking,
        stabilization,
        parent_sample,
        lead,
        base,
        inner_offset: vec3(m, "settings", "inner_offset", d.inner_offset)?,
        muzzle_offset: vec3(m, "settings", "muzzle_offset", d.muzzle_offset)?,
        gimbal_epsilon: num(m, "settings", "gimbal_epsilon", d.gimbal_epsilon)?,
        aim_degenerate_sq: num(m, "settings", "aim_degenerate_sq", d.aim_degenerate_sq)?,
    };
    s.validate().map_err(|e| {
        let field = format!("settings.{}", e.field);
        bad(&field, format!("`{field}` {}", e.problem))
    })?;
    Ok(s)
}

fn pose(value: &Value, field: &str) -> Result<Transform, RpcError> {
    let m = object(value, field)?;
    known(m, field, &["position", "rotation"])?;
    Ok(Transform::new(
        vec3(m, field, "position", Vec3::ZERO)?,
        quat(m, field, "rotation")?,
    ))
}

fn state(params: &Map<String, Value>) -> Result<MountState, RpcError> {
    let Some(value) = params.get("state") else {
        return Ok(MountState::default());
    };
    let m = object(value, "state")?;
    known(
        m,
        "state",
        &[
            "yaw",
            "pitch",
            "yaw_rate",
            "pitch_rate",
            "target_yaw",
            "target_pitch",
            "frame_rotation",
            "frame_valid",
        ],
    )?;
    let yaw = num(m, "state", "yaw", 0.0)?;
    let pitch = num(m, "state", "pitch", 0.0)?;
    let frame_valid = match m.get("frame_valid") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad("state.frame_valid", "`state.frame_valid` must be true or false"))?,
    };
    Ok(MountState {
        yaw,
        pitch,
        yaw_rate: num(m, "state", "yaw_rate", 0.0)?,
        pitch_rate: num(m, "state", "pitch_rate", 0.0)?,
        target_yaw: num(m, "state", "target_yaw", yaw)?,
        target_pitch: num(m, "state", "target_pitch", pitch)?,
        last_frame_q: quat_raw(m, "state", "frame_rotation")?,
        frame_valid,
    })
}

/// The parent's start pose and its constant linear and angular velocity (world frame).
struct ParentMotion {
    pose: Transform,
    velocity: Vec3,
    spin: Vec3,
}

fn parent(params: &Map<String, Value>) -> Result<ParentMotion, RpcError> {
    let Some(value) = params.get("parent") else {
        return Ok(ParentMotion {
            pose: Transform::IDENTITY,
            velocity: Vec3::ZERO,
            spin: Vec3::ZERO,
        });
    };
    let m = object(value, "parent")?;
    known(
        m,
        "parent",
        &["position", "rotation", "velocity", "angular_velocity"],
    )?;
    Ok(ParentMotion {
        pose: Transform::new(
            vec3(m, "parent", "position", Vec3::ZERO)?,
            quat_raw(m, "parent", "rotation")?,
        ),
        velocity: vec3(m, "parent", "velocity", Vec3::ZERO)?,
        spin: vec3(m, "parent", "angular_velocity", Vec3::ZERO)?,
    })
}

fn aim(params: &Map<String, Value>) -> Result<Aim, RpcError> {
    match params.get("aim") {
        None => Ok(Aim::Hold),
        Some(Value::String(s)) if s == "hold" => Ok(Aim::Hold),
        Some(Value::Object(m)) => {
            if m.contains_key("point") {
                known(m, "aim", &["point", "velocity", "acceleration"])?;
                let point = m
                    .get("point")
                    .map(|v| vec3_of(v, "aim.point"))
                    .transpose()?
                    .unwrap_or_default();
                Ok(Aim::Point(TargetState {
                    position: point,
                    velocity: vec3(m, "aim", "velocity", Vec3::ZERO)?,
                    acceleration: vec3(m, "aim", "acceleration", Vec3::ZERO)?,
                }))
            } else {
                known(m, "aim", &["yaw", "pitch"])?;
                Ok(Aim::Angles {
                    yaw: num(m, "aim", "yaw", 0.0)?,
                    pitch: num(m, "aim", "pitch", 0.0)?,
                })
            }
        }
        Some(_) => Err(bad(
            "aim",
            "`aim` must be \"hold\", { point, velocity?, acceleration? } or { yaw, pitch }",
        )),
    }
}

fn v3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn pose_json(t: Transform) -> Value {
    json!({
        "position": v3(t.p),
        "rotation": [t.q.v.x, t.q.v.y, t.q.v.z, t.q.s],
        "forward": v3(t.q.rotate(Vec3::new(0.0, 0.0, -1.0))),
    })
}

fn state_json(s: &MountState) -> Value {
    json!({
        "yaw": s.yaw,
        "pitch": s.pitch,
        "yaw_rate": s.yaw_rate,
        "pitch_rate": s.pitch_rate,
        "target_yaw": s.target_yaw,
        "target_pitch": s.target_pitch,
        "frame_rotation": [s.last_frame_q.v.x, s.last_frame_q.v.y, s.last_frame_q.v.z, s.last_frame_q.s],
        "frame_valid": s.frame_valid,
    })
}

/// `detsim.mount_step`: step one mount `steps` fixed ticks with one held aim on a moving parent.
pub fn mount_step(params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let p = match params {
        Value::Null => &empty,
        v => object(v, "params")?,
    };
    known(
        p,
        "",
        &[
            "settings", "state", "parent", "aim", "dt", "steps", "provider", "mode", "trace",
        ],
    )?;
    let settings = settings(p)?;
    let mut st = state(p)?;
    let motion = parent(p)?;
    let aim = aim(p)?;
    let dt = num(p, "", "dt", 1.0 / 60.0)?;
    if dt <= 0.0 || dt > 1.0 {
        return Err(bad("dt", "`dt` must be in (0, 1] seconds"));
    }
    let steps = match p.get("steps") {
        None => 1,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| steps_limit("`steps` must be a whole number from 1 to 100000"))?,
    };
    if steps == 0 || steps > MAX_MOUNT_STEPS {
        return Err(steps_limit(format!(
            "`steps` = {steps} is not from 1 to {MAX_MOUNT_STEPS}"
        )));
    }
    let trace = match p.get("trace") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad("trace", "`trace` must be true or false"))?,
    };
    if trace && steps > MAX_TRACE {
        return Err(steps_limit(format!(
            "a trace of {steps} rows is over {MAX_TRACE}"
        )));
    }
    let mode = match p.get("mode") {
        None => Mode::Strict,
        Some(v) => match word(v, "mode", &["strict", "fast"])? {
            "fast" => Mode::Fast,
            _ => Mode::Strict,
        },
    };
    let provider = match p.get("provider") {
        None => "pinned_libm",
        Some(v) => word(v, "provider", &["pinned_libm", "portable_trig"])?,
    };
    let run = Run {
        settings,
        motion,
        aim,
        dt,
        steps,
        trace,
        mode,
    };
    let out = if provider == "portable_trig" {
        run.go(&PortableTrig, &mut st)
    } else {
        run.go(&PinnedLibm, &mut st)
    }?;
    Ok(out)
}

struct Run {
    settings: MountSettings,
    motion: ParentMotion,
    aim: Aim,
    dt: f32,
    steps: u64,
    trace: bool,
    mode: Mode,
}

impl Run {
    /// The run; a refused step (a non-finite input, a hook answer or an overflow, see
    /// [`MountSettings::step`]) is a `mount_bad_params` error that names the value.
    fn go<M: DetMath>(&self, math: &M, st: &mut MountState) -> Result<Value, RpcError> {
        let _fp = self.mode.enter_step();
        let mut pose = self.motion.pose;
        let mut rows = Vec::new();
        let mut report = None;
        for tick in 1..=self.steps {
            // Every tick uses the parent's rotation at unit length, so a rotation of any scale turns
            // the mount the same way, and a run that continues on the answered rotation (as written)
            // takes the same bits as one continuous run.
            let used = Transform::new(
                pose.p,
                normalized(pose.q).ok_or_else(|| {
                    bad(
                        "parent.rotation",
                        "`parent.rotation` must not be the zero quaternion",
                    )
                })?,
            );
            let after = Transform::new(
                used.p + self.motion.velocity.scale(self.dt),
                used.q.integrate(self.motion.spin.scale(self.dt)),
            );
            let r = self
                .settings
                .step(
                    st,
                    math,
                    &mut NoHooks,
                    ParentPoses { before: used, after },
                    &self.aim,
                    self.dt,
                )
                .map_err(|e| bad(e.field, format!("`{}` {}", e.field, e.problem)))?;
            pose = after;
            if self.trace {
                rows.push(json!({
                    "tick": tick,
                    "yaw": st.yaw,
                    "pitch": st.pitch,
                    "yaw_rate": st.yaw_rate,
                    "pitch_rate": st.pitch_rate,
                    "forward": v3(r.muzzle.q.rotate(Vec3::new(0.0, 0.0, -1.0))),
                }));
            }
            report = Some(r);
        }
        let report = report.map(|r| {
            json!({
                "muzzle": pose_json(r.muzzle),
                "reaction_torque": v3(r.reaction_torque),
                "yaw_accel": r.yaw_accel,
                "pitch_accel": r.pitch_accel,
                "yaw_at_limit": r.yaw_at_limit,
                "pitch_at_limit": r.pitch_at_limit,
            })
        });
        let mut out = json!({
            "state": state_json(st),
            "report": report,
            "parent": pose_json(pose),
            "state_hash": format!("{:#018x}", st.state_hash()),
            "steps": self.steps,
            "dt": self.dt,
            "provider": math.name(),
            "mode": if self.mode.is_strict() { "strict" } else { "fast" },
        });
        if self.trace
            && let Some(o) = out.as_object_mut()
        {
            o.insert("trace".into(), Value::Array(rows));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(e: &RpcError) -> String {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn steps_toward_an_angle_target_under_the_rate_cap() {
        let out = mount_step(&json!({
            "settings": { "yaw": { "max_rate": 1.0 } },
            "aim": { "yaw": 0.5, "pitch": 0.0 },
            "dt": 0.1,
            "steps": 3,
            "trace": true,
        }))
        .expect("steps");
        let yaw = out["state"]["yaw"].as_f64().unwrap_or(f64::NAN);
        assert!((yaw - 0.3).abs() < 1e-6, "{out}");
        assert_eq!(out["trace"].as_array().map(Vec::len), Some(3));
        assert_eq!(out["provider"], "pinned-libm");
    }

    #[test]
    fn same_call_same_answer_and_strict_equals_fast() {
        let call = json!({
            "settings": {
                "stabilization": "world",
                "tracking": { "kp": 80.0, "kd": 16.0 },
                "pitch": { "limit": { "min": -0.2, "max": 1.0 }, "max_rate": 1.0 },
                "lead": { "projectile_speed": 100.0, "iterations": 3 },
                "muzzle_offset": [0.0, 0.0, -2.0],
            },
            "parent": { "velocity": [1.0, 0.0, 0.0], "angular_velocity": [0.0, 0.4, 0.0] },
            "aim": { "point": [10.0, 3.0, -30.0], "velocity": [-4.0, 0.0, 0.0] },
            "steps": 200,
        });
        let a = mount_step(&call).expect("steps");
        assert_eq!(a, mount_step(&call).expect("steps"));
        let mut fast = call.clone();
        fast["mode"] = json!("fast");
        assert_eq!(a["state_hash"], mount_step(&fast).expect("steps")["state_hash"]);
    }

    #[test]
    fn refusals_name_the_field() {
        let cases = [
            (
                json!({ "settings": { "yaw": { "max_rate": 0.0 } } }),
                "settings.yaw.max_rate",
            ),
            (
                json!({ "settings": { "yaw": { "limit": "hook" } } }),
                "settings.yaw.limit",
            ),
            (json!({ "settings": { "colour": 1 } }), "settings.colour"),
            (json!({ "aim": 3 }), "aim"),
            (json!({ "dt": 0.0 }), "dt"),
            (
                json!({ "parent": { "rotation": [0.0, 0.0, 0.0, 0.0] } }),
                "parent.rotation",
            ),
        ];
        for (call, field) in cases {
            let e = mount_step(&call).expect_err("refused");
            assert_eq!(code(&e), "mount_bad_params", "{call}");
            assert_eq!(
                e.data.as_ref().and_then(|d| d.get("field")),
                Some(&json!(field)),
                "{call}"
            );
        }
        let e = mount_step(&json!({ "steps": 0 })).expect_err("refused");
        assert_eq!(code(&e), "mount_steps_limit");
        let e = mount_step(&json!({ "steps": 5000, "trace": true })).expect_err("refused");
        assert_eq!(code(&e), "mount_steps_limit");
    }

    /// A run split into calls answers the bits of one continuous run when each call gets the answered
    /// state and the answered parent pose.
    fn split_equals_continuous(base: &Value, ticks: u64, split_after: u64) {
        let mut whole = base.clone();
        whole["steps"] = json!(ticks);
        let whole = mount_step(&whole).expect("whole run");
        let mut first = base.clone();
        first["steps"] = json!(split_after);
        let mut first = mount_step(&first).expect("first call");
        for _ in split_after..ticks {
            let mut next = base.clone();
            next["steps"] = json!(1);
            next["state"] = first["state"].clone();
            next["parent"]["position"] = first["parent"]["position"].clone();
            next["parent"]["rotation"] = first["parent"]["rotation"].clone();
            first = mount_step(&next).expect("next call");
        }
        assert_eq!(first["state_hash"], whole["state_hash"], "{first}");
        assert_eq!(first["state"], whole["state"], "{first}");
        assert_eq!(first["report"], whole["report"], "{first}");
        assert_eq!(first["parent"]["position"], whole["parent"]["position"]);
        assert_eq!(first["parent"]["rotation"], whole["parent"]["rotation"]);
    }

    #[test]
    fn a_split_run_resumes_world_stabilization_to_the_same_bits() {
        // World stabilization read after the body step, a yawing and pitching parent, a held aim: the
        // second tick carries the frame change the first tick stored.
        let base = json!({
            "settings": {
                "stabilization": "world",
                "parent_sample": "after_step",
                "yaw": { "max_rate": 3.0 },
                "pitch": { "limit": { "min": -0.5, "max": 0.5 }, "max_rate": 2.0 },
            },
            "parent": {
                "velocity": [1.0, 0.0, -0.5],
                "angular_velocity": [0.3, 0.4, -0.1],
            },
            "aim": "hold",
            "dt": 0.02,
        });
        // The first split lands after the first tick, where the answered state first holds a frame.
        split_equals_continuous(&base, 2, 1);
        split_equals_continuous(&base, 60, 1);
        split_equals_continuous(&base, 60, 37);
        // The same with a moving point aim and linear lead.
        let mut aim = base.clone();
        aim["settings"]["lead"] = json!({ "projectile_speed": 100.0, "iterations": 3 });
        aim["aim"] = json!({ "point": [20.0, 5.0, -40.0], "velocity": [-4.0, 0.0, 1.0] });
        split_equals_continuous(&aim, 90, 1);
        split_equals_continuous(&aim, 90, 50);
        for provider in ["pinned_libm", "portable_trig"] {
            let mut p = aim.clone();
            p["provider"] = json!(provider);
            split_equals_continuous(&p, 40, 17);
        }
    }

    #[test]
    fn a_quaternion_of_any_finite_size_is_normalized() {
        // (rotation as written, its unit form, where it sends a forward of `-Z`).
        let h = core::f64::consts::FRAC_1_SQRT_2;
        let x_quarter = [h, 0.0, 0.0, h];
        let cases = [
            (
                json!([1.0e30, 0.0, 0.0, 1.0e30]),
                x_quarter,
                vec3_json(0.0, 1.0, 0.0),
            ),
            (
                json!([1.0e-30, 0.0, 0.0, 1.0e-30]),
                x_quarter,
                vec3_json(0.0, 1.0, 0.0),
            ),
            (
                json!([0.0, 0.0, 1.0e20, 1.0e20]),
                [0.0, 0.0, h, h],
                vec3_json(0.0, 0.0, -1.0),
            ),
            // A half turn about `+X` sends `-Z` to `+Z`.
            (
                json!([1.0e30, 0.0, 0.0, 0.0]),
                [1.0, 0.0, 0.0, 0.0],
                vec3_json(0.0, 0.0, 1.0),
            ),
            (
                json!([0.0, 0.0, 0.0, 1.0e-30]),
                [0.0, 0.0, 0.0, 1.0],
                vec3_json(0.0, 0.0, -1.0),
            ),
        ];
        for (q, unit, forward) in cases {
            // The parent's rotation at rest: the answer echoes it at unit length, and it turns the
            // parent's forward.
            let out = mount_step(&json!({
                "parent": { "rotation": q, "angular_velocity": [0.0, 0.0, 0.0] },
                "steps": 2,
            }))
            .expect("steps");
            let got = out["parent"]["rotation"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_f64()).collect::<Vec<_>>())
                .expect("rotation");
            for (g, w) in got.iter().zip(unit) {
                assert!((g - w).abs() < 1.0e-6, "{q} normalized to {got:?}");
            }
            assert!(
                near_v(out["parent"]["forward"].clone(), forward.clone(), 1.0e-6),
                "{q}: {:?}",
                out["parent"]["forward"]
            );
            // The base rotation turns the muzzle the same way.
            let out = mount_step(&json!({
                "settings": { "base": { "rotation": q }, "muzzle_offset": [0.0, 0.0, -1.0] },
                "steps": 1,
            }))
            .expect("steps");
            let muzzle_forward = out["report"]["muzzle"]["forward"].clone();
            assert!(
                near_v(muzzle_forward.clone(), forward, 1.0e-6),
                "{q}: {muzzle_forward}"
            );
        }
        // The zero quaternion is refused wherever a rotation is read.
        for call in [
            json!({ "parent": { "rotation": [0.0, 0.0, 0.0, 0.0] } }),
            json!({ "settings": { "base": { "rotation": [0.0, 0.0, 0.0, 0.0] } } }),
            json!({ "state": { "frame_rotation": [0.0, 0.0, 0.0, 0.0] } }),
        ] {
            let e = mount_step(&call).expect_err("refused");
            assert_eq!(code(&e), "mount_bad_params", "{call}");
        }
    }

    fn vec3_json(x: f64, y: f64, z: f64) -> Value {
        json!([x, y, z])
    }

    fn near_v(a: Value, b: Value, tol: f64) -> bool {
        let nums = |v: Value| -> Vec<f64> {
            v.as_array()
                .map(|a| a.iter().filter_map(|x| x.as_f64()).collect())
                .unwrap_or_default()
        };
        let (a, b) = (nums(a), nums(b));
        a.len() == 3 && b.len() == 3 && a.iter().zip(&b).all(|(x, y)| (x - y).abs() <= tol)
    }

    #[test]
    fn a_refused_step_names_the_value() {
        // The nearest-turn rule reduces the `1e30` rad target to at most half a turn, so the snap
        // rate `e / dt` over `1e-30` s stays finite, but the drive acceleration `ω / dt` overflows
        // `f32`. The state and the muzzle are finite; the first non-finite output is the reaction
        // torque.
        let e = mount_step(&json!({
            "settings": { "tracking": "snap" },
            "aim": { "yaw": 1.0e30, "pitch": 0.0 },
            "dt": 1.0e-30,
        }))
        .expect_err("refused");
        assert_eq!(code(&e), "mount_bad_params");
        assert_eq!(
            e.data.as_ref().and_then(|d| d.get("field")),
            Some(&json!("reaction_torque"))
        );
        // The same target with a step length that keeps the arithmetic finite is stepped, and the
        // angle ends inside the half-open range.
        let out = mount_step(&json!({
            "settings": { "tracking": "snap" },
            "aim": { "yaw": 1.0e30, "pitch": -1.0e30 },
            "dt": 1.0,
        }))
        .expect("steps");
        let yaw = out["state"]["yaw"].as_f64().expect("yaw");
        let pitch = out["state"]["pitch"].as_f64().expect("pitch");
        assert!(
            (-core::f64::consts::PI..core::f64::consts::PI).contains(&yaw),
            "{out}"
        );
        assert!(
            (-core::f64::consts::PI..core::f64::consts::PI).contains(&pitch),
            "{out}"
        );
        // The degenerate-aim threshold is a setting, validated like the others.
        assert!(mount_step(&json!({ "settings": { "aim_degenerate_sq": 0.0 } })).is_ok());
        let e = mount_step(&json!({ "settings": { "aim_degenerate_sq": -1.0 } })).expect_err("refused");
        assert_eq!(code(&e), "mount_bad_params");
        assert_eq!(
            e.data.as_ref().and_then(|d| d.get("field")),
            Some(&json!("settings.aim_degenerate_sq"))
        );
        let e = mount_step(&json!({ "state": { "frame_valid": 1 } })).expect_err("refused");
        assert_eq!(
            e.data.as_ref().and_then(|d| d.get("field")),
            Some(&json!("state.frame_valid"))
        );
    }
}
