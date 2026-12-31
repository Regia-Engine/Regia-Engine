// SPDX-License-Identifier: MPL-2.0
//! `terrain.build_report` and `terrain.estimate` (ADR-15252).
//!
//! `terrain.bake_report` is the cook report and is not this module.
//!
//! The budget passed into the terrain crate is `regia_procgen::RunLimits::memory_bytes` for the
//! named platform class, or for this build when `platform` is omitted. The terrain crate's own
//! constants are the same two classes; a unit test checks they match.

use regia_app::prelude::*;
use regia_procgen::RunLimits;
use regia_terrain::{
    BakeError, BakePlan, BakeReport, BakeStep, ErosionParams, PlatformClass, bake, estimate_peak_bytes,
};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn limit_bytes(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

pub(crate) fn platform_of(params: &Value) -> Result<(PlatformClass, u64, &'static str), RpcError> {
    match crate::params::opt_str(params, "platform")? {
        None => {
            let class = PlatformClass::host();
            let budget = limit_bytes(RunLimits::for_platform().memory_bytes);
            Ok((class, budget, platform_name(class)))
        }
        Some("desktop") => Ok((
            PlatformClass::Desktop,
            limit_bytes(RunLimits::DESKTOP.memory_bytes),
            "desktop",
        )),
        Some("android") => Ok((
            PlatformClass::Android,
            limit_bytes(RunLimits::ANDROID.memory_bytes),
            "android",
        )),
        Some(_) => Err(RpcError::invalid_params(
            "`platform` must be \"desktop\" or \"android\"",
        )),
    }
}

fn platform_name(class: PlatformClass) -> &'static str {
    match class {
        PlatformClass::Desktop => "desktop",
        PlatformClass::Android => "android",
    }
}

pub(crate) fn required_u32(params: &Value, name: &str) -> Result<u32, RpcError> {
    let value = crate::params::opt_u64(params, name)?
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` is required")))?;
    u32::try_from(value).map_err(|_| RpcError::invalid_params(format!("`{name}` is out of range")))
}

#[doc(hidden)]
pub fn opt_u32(params: &Value, name: &str) -> Result<Option<u32>, RpcError> {
    match crate::params::opt_u64(params, name)? {
        None => Ok(None),
        Some(value) => u32::try_from(value)
            .map(Some)
            .map_err(|_| RpcError::invalid_params(format!("`{name}` is out of range"))),
    }
}

#[doc(hidden)]
pub fn opt_f32(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    Ok(crate::params::opt_f64(params, name)?.map(|value| value as f32))
}

fn steps_of(params: &Value) -> Result<Vec<BakeStep>, RpcError> {
    let list = crate::params::opt_array(params, "steps")?
        .ok_or_else(|| RpcError::invalid_params("`steps` is required"))?;
    if list.is_empty() {
        return Err(RpcError::invalid_params("`steps` must name at least one step"));
    }
    let mut steps = Vec::with_capacity(list.len());
    for value in list {
        let id = value
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("`steps` entries must be strings"))?;
        let step = BakeStep::parse(id).ok_or_else(|| unknown_step(id))?;
        steps.push(step);
    }
    Ok(steps)
}

fn unknown_step(id: &str) -> RpcError {
    let mut err = RpcError::new(
        crate::protocol::INVALID_PARAMS,
        "unknown_step",
        format!("unknown bake step `{id}`"),
        "steps are \"mountains\", \"droplet\" and \"thermal\"; see book/agents/terrain-bake-report.md",
    );
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("step".into(), json!(id));
    }
    err
}

#[doc(hidden)]
pub fn limit_exceeded(estimate: u64, budget: u64) -> RpcError {
    let mut err = RpcError::new(
        crate::protocol::INVALID_PARAMS,
        "limit_exceeded",
        format!("bake estimate {estimate} bytes exceeds memory_bytes budget {budget}"),
        "lower the resolution or drop a step; desktop is 1 GiB and Android is 256 MiB",
    );
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("limit".into(), json!("memory_bytes"));
        data.insert("estimate".into(), json!(estimate));
        data.insert("budget".into(), json!(budget));
    }
    err
}

pub(crate) fn map_bake(error: BakeError) -> RpcError {
    match error {
        BakeError::InvalidParams { param, message } => {
            RpcError::invalid_params(format!("`{param}`: {message}"))
        }
        BakeError::LimitExceeded { estimate, budget, .. } => limit_exceeded(estimate, budget),
    }
}

fn plan_of(params: &Value) -> Result<BakePlan, RpcError> {
    let resolution = required_u32(params, "resolution")?;
    let steps = steps_of(params)?;
    let seed = crate::params::opt_u64(params, "seed")?.unwrap_or(1);
    let world_width = opt_f32(params, "world_width")?.unwrap_or(1_000.0);
    let height_scale = opt_f32(params, "height_scale")?.unwrap_or(100.0);
    let droplets = opt_u32(params, "droplets")?.unwrap_or(1);
    let max_steps = opt_u32(params, "max_steps")?.unwrap_or(8);
    let erosion = ErosionParams {
        droplets,
        max_steps,
        ..ErosionParams::default()
    };
    let talus = opt_f32(params, "talus")?.unwrap_or(1.0e9);
    let amount = opt_f32(params, "amount")?.unwrap_or(0.5);
    let thermal_iterations = opt_u32(params, "thermal_iterations")?.unwrap_or(0);
    Ok(BakePlan {
        resolution,
        seed,
        world_width,
        height_scale,
        steps,
        erosion,
        talus,
        amount,
        thermal_iterations,
    })
}

fn step_estimates(plan: &BakePlan) -> Vec<Value> {
    let mut have_grid = false;
    let mut height_bytes = 0u64;
    let mut out = Vec::with_capacity(plan.steps.len());
    for step in &plan.steps {
        let peak = match step {
            BakeStep::Mountains => {
                let peak = height_bytes + u64::from(plan.resolution) * u64::from(plan.resolution) * 4;
                height_bytes = u64::from(plan.resolution) * u64::from(plan.resolution) * 4;
                have_grid = true;
                peak
            }
            BakeStep::Droplet | BakeStep::Thermal => {
                let min_n = if *step == BakeStep::Droplet { 4 } else { 3 };
                if !have_grid || plan.resolution < min_n {
                    0
                } else {
                    height_bytes + u64::from(plan.resolution) * u64::from(plan.resolution) * 8
                }
            }
        };
        out.push(json!({ "id": step.id(), "peak_bytes": peak }));
    }
    out
}

#[doc(hidden)]
pub fn report_json(report: &BakeReport, platform: &str, budget: u64) -> Value {
    let steps: Vec<Value> = report
        .steps
        .iter()
        .map(|step| {
            json!({
                "id": step.id,
                "ms": step.ms,
                "peak_bytes": step.peak_bytes,
                "warnings": step.warnings.iter().map(|warning| json!({
                    "reason": warning.reason,
                    "message": warning.message,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "seed": report.seed,
        "resolution": report.resolution,
        "platform": platform,
        "budget_bytes": budget,
        "steps": steps,
        "totals": {
            "steps": report.totals.steps,
            "ms": report.totals.ms,
            "peak_bytes": report.totals.peak_bytes,
            "warnings": report.totals.warnings,
        },
    })
}

/// `terrain.estimate`: the budget and the estimated peak. Allocates no heightfield.
#[doc(hidden)]
pub fn estimate(_world: &World, params: &Value) -> Result<Value, RpcError> {
    let (_class, budget, platform) = platform_of(params)?;
    let plan = plan_of(params)?;
    let estimate = estimate_peak_bytes(&plan).map_err(map_bake)?;
    Ok(json!({
        "resolution": plan.resolution,
        "platform": platform,
        "budget_bytes": budget,
        "estimate_bytes": estimate,
        "over_budget": estimate > budget,
        "steps": step_estimates(&plan),
    }))
}

/// `terrain.build_report`: runs the bake, or refuses with `limit_exceeded` before it allocates.
#[doc(hidden)]
pub fn bake_report(_world: &World, params: &Value) -> Result<Value, RpcError> {
    let (_class, budget, platform) = platform_of(params)?;
    let plan = plan_of(params)?;
    let report = bake(&plan, budget).map_err(map_bake)?;
    Ok(report_json(&report, platform, budget))
}

#[cfg(test)]
mod tests {
    // A wrong fixture panics; the assertions are the check.
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn code(err: &RpcError) -> Option<&str> {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
    }

    #[test]
    fn terrain_classes_match_run_limits() {
        assert_eq!(
            PlatformClass::Desktop.memory_budget(),
            limit_bytes(RunLimits::DESKTOP.memory_bytes)
        );
        assert_eq!(
            PlatformClass::Android.memory_budget(),
            limit_bytes(RunLimits::ANDROID.memory_bytes)
        );
        assert_eq!(
            limit_bytes(RunLimits::for_platform().memory_bytes),
            PlatformClass::host().memory_budget()
        );
    }

    #[test]
    fn estimate_on_a_small_grid_is_under_the_desktop_budget() {
        let world = World::new();
        let value = estimate(
            &world,
            &json!({
                "resolution": 8,
                "steps": ["mountains", "droplet", "thermal"],
                "platform": "desktop",
                "seed": 3
            }),
        )
        .expect("estimate");
        assert_eq!(value["platform"], "desktop");
        assert_eq!(value["budget_bytes"], json!(RunLimits::DESKTOP.memory_bytes));
        assert_eq!(value["over_budget"], false);
        assert_eq!(value["estimate_bytes"], 8 * 8 * 12);
        assert_eq!(value["steps"][0]["id"], "mountains");
        assert_eq!(value["steps"][1]["peak_bytes"], 8 * 8 * 12);
    }

    #[test]
    fn estimate_marks_an_android_bake_over_budget() {
        let world = World::new();
        let value = estimate(
            &world,
            &json!({ "resolution": 8193, "steps": ["mountains"], "platform": "android" }),
        )
        .expect("estimate still answers");
        assert_eq!(value["over_budget"], true);
        assert_eq!(value["budget_bytes"], json!(RunLimits::ANDROID.memory_bytes));
        let estimate_bytes = value["estimate_bytes"].as_u64().expect("bytes");
        assert!(estimate_bytes > RunLimits::ANDROID.memory_bytes as u64);
    }

    #[test]
    fn bake_report_records_the_seed_on_a_small_grid() {
        let world = World::new();
        let value = bake_report(
            &world,
            &json!({
                "resolution": 8,
                "steps": ["mountains", "droplet"],
                "seed": 11,
                "platform": "desktop",
                "droplets": 1,
                "thermal_iterations": 0
            }),
        )
        .expect("bake");
        assert_eq!(value["seed"], 11);
        assert_eq!(value["steps"][0]["id"], "mountains");
        assert_eq!(value["steps"][1]["id"], "droplet");
        assert_eq!(value["steps"][0]["warnings"], json!([]));
        assert_eq!(value["totals"]["steps"], 2);
        assert_eq!(value["totals"]["peak_bytes"], value["steps"][1]["peak_bytes"]);
    }

    #[test]
    fn bake_report_refuses_android_8193_with_limit_exceeded() {
        let world = World::new();
        let err = bake_report(
            &world,
            &json!({ "resolution": 8193, "steps": ["mountains"], "platform": "android" }),
        )
        .expect_err("over budget");
        assert_eq!(code(&err), Some("limit_exceeded"));
        let data = err.data.expect("data");
        assert_eq!(data["limit"], "memory_bytes");
        let estimate = data["estimate"].as_u64().expect("estimate");
        let budget = data["budget"].as_u64().expect("budget");
        assert!(estimate > budget);
    }

    #[test]
    fn an_unknown_step_is_refused_before_a_bake() {
        let world = World::new();
        let err = estimate(
            &world,
            &json!({ "resolution": 8, "steps": ["mountains", "rivers"] }),
        )
        .expect_err("unknown");
        assert_eq!(code(&err), Some("unknown_step"));
    }

    #[test]
    fn a_missing_resolution_is_invalid_params() {
        let world = World::new();
        let err = bake_report(&world, &json!({})).expect_err("missing");
        assert_eq!(code(&err), Some("F0002"));
    }
}
