// SPDX-License-Identifier: MPL-2.0
//! Agent-side launch planning for the external OS-input play backend (ADR-12145).
//! The target player does not need an agent; orchestration executes the returned literal argv.
use crate::protocol::RpcError;
use regia_app::prelude::*;
use serde_json::{Value, json};

/// Build a confined literal CLI invocation for physical play. Does not launch processes.
pub fn plan(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let required = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params(format!("{key} is required")))
    };
    let executable = crate::req_path::project_file(world, "executable", required("executable")?)?;
    let track = crate::req_path::project_file(world, "track", required("track")?)?;
    if !executable.is_file() || !track.is_file() {
        return Err(RpcError::invalid_params(
            "executable and track must be regular files",
        ));
    }
    let out = crate::req_path::project_path(world, "out", required("out")?)?;
    if out
        .try_exists()
        .map_err(|e| RpcError::invalid_params(e.to_string()))?
    {
        return Err(RpcError::invalid_params("out must be a new directory"));
    }
    let max_millis = match params.get("max_millis") {
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=3_600_000).contains(n))
            .ok_or_else(|| RpcError::invalid_params("max_millis must be 1..3600000"))?,
        None => 300_000,
    };
    let mut argv = vec![
        "regia".to_owned(),
        "play-gate".into(),
        "physical".into(),
        executable.display().to_string(),
        track.display().to_string(),
        "--out".into(),
        out.display().to_string(),
        "--max-millis".into(),
        max_millis.to_string(),
    ];
    if let Some(pattern) = crate::params::opt_str(params, "until")? {
        argv.extend(["--until".into(), pattern.into()]);
    }
    if let Some(goal) = params.get("walkto") {
        let goal: [f64; 2] = serde_json::from_value(goal.clone())
            .map_err(|_| RpcError::invalid_params("walkto must be [X,Z]"))?;
        if !goal.iter().all(|v| v.is_finite()) {
            return Err(RpcError::invalid_params("walkto must be finite"));
        }
        argv.extend(["--walkto".into(), goal[0].to_string(), goal[1].to_string()]);
    }
    Ok(
        json!({"argv":argv,"platform":"linux","tools":["sway","wlrctl","grim"],"target_agent_required":false,"executed":false}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plans_literal_confined_paths_without_launching_or_creating_output() {
        let dir = regia_test_utils::unique_temp_dir("physical-play-plan");
        std::fs::write(dir.join("player"), b"not executed").expect("player");
        std::fs::write(dir.join("input.track.ron"), b"(format_version:1,steps:[])").expect("track");
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.clone()),
        });
        let out = plan(
            &mut world,
            &json!({"executable":"player","track":"input.track.ron","out":"proof","walkto":[-1,2]}),
        )
        .expect("plan");
        assert_eq!(out["target_agent_required"], false);
        assert_eq!(out["executed"], false);
        assert_eq!(out["argv"][1], "play-gate");
        assert!(!dir.join("proof").exists());
        assert!(
            plan(
                &mut world,
                &json!({"executable":"../escape","track":"input.track.ron","out":"proof"})
            )
            .is_err()
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
