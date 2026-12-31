// SPDX-License-Identifier: MPL-2.0
//! `editor.bvh_inspect`: the BVH motion-capture importer on the agent protocol
//! (`book/agents/bvh-import.md`, ADR-2532).
//!
//! Parses a `.bvh` file (by `path`) or inline text (`text`) with the importer's settings and returns what a
//! cook would produce: joints, frames, duration, tracks, keys before and after reduction, the effective
//! settings. Read-only: nothing is written and nothing in the world changes.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::bvh_import::{
    BvhImport, BvhImportSettings, FIXTURE_BVH, SolverChoice, bake_with_solver, convert_bvh,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport_agent::{Handler, str_param};

/// Largest inline `text` an agent call may send (bytes).
const MAX_TEXT_BYTES: usize = 16 << 20;

/// An `invalid_params` error carrying `data.bvh_error = code`.
fn bvh_error(message: impl Into<String>, code: &str) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(data) = error.data.as_mut() {
        data["bvh_error"] = json!(code);
    }
    error
}

/// The `solver`, `foot_plant` and `compare` options: the bake the settings' `retarget` would give
/// and both solvers' quality on it. `None` when no option asks for it.
fn retarget_report(
    world: &World,
    params: &Value,
    settings: &BvhImportSettings,
    import: &BvhImport,
) -> Result<Option<Value>, RpcError> {
    let refuse = |why: &str| bvh_error(why, "bvh_bad_params");
    let given = |key: &str| params.get(key).filter(|v| !v.is_null());
    let flag = |key: &str| {
        given(key)
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| refuse(&format!("`{key}` must be true or false")))
            })
            .transpose()
    };
    let choice = SolverChoice {
        solver: given("solver")
            .map(|v| {
                crate::anim::retarget_panel::solver::parse_solver(v)
                    .map_err(|_| refuse("`solver` must be Transfer or WholeBody"))
            })
            .transpose()?,
        foot_plant: flag("foot_plant")?,
    };
    if choice == SolverChoice::default() && flag("compare")? != Some(true) {
        return Ok(None);
    }
    let retarget = settings
        .retarget
        .as_ref()
        .ok_or_else(|| refuse("`solver`, `foot_plant` and `compare` need a `retarget` in `settings`"))?;
    let root = crate::agent_ext::project_root(world)?;
    let bake =
        bake_with_solver(&root, import, retarget, choice).map_err(|e| bvh_error(e.to_string(), e.code()))?;
    Ok(Some(json!({
        "solver": crate::anim::retarget_panel::solver::solver_name(bake.solver),
        "foot_plant": bake.foot_plant,
        "tracks": bake.clip.tracks.len(),
        "duration_seconds": bake.clip.duration,
        "comparison": bake.comparison,
    })))
}

/// `editor.bvh_inspect`.
fn bvh_inspect_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let settings = match params.get("settings") {
        None | Some(Value::Null) => BvhImportSettings::default(),
        Some(Value::String(text)) => BvhImportSettings::try_from_meta_string(Some(text))
            .map_err(|e| bvh_error(e.to_string(), e.code()))?,
        Some(_) => {
            return Err(bvh_error(
                "`settings` must be a RON string (the `.meta` settings text)",
                "bvh_bad_params",
            ));
        }
    };
    let (bytes, name) = match (
        str_param(params, "path"),
        str_param(params, "text"),
        str_param(params, "sample"),
    ) {
        (Some(given), None, None) => {
            // ADR-7388: the editor's one document-path rule, as `editor.usd_inspect`.
            let resolved = crate::agent_ext::document_request_path(world, "path", given)?;
            let path = resolved.as_path();
            let meta = std::fs::metadata(path).map_err(|e| bvh_error(format!("{given}: {e}"), "bvh_io"))?;
            if meta.len() > settings.limits.max_file_bytes {
                return Err(bvh_error(
                    format!("{given} is {} bytes, more than the limit", meta.len()),
                    "bvh_too_large",
                ));
            }
            // A pipe or a device is refused here: reading one can block for ever.
            let bytes = regia_agent::req_path::read_file_capped(path, settings.limits.max_file_bytes)
                .map_err(|e| bvh_error(format!("{given}: {e}"), "bvh_io"))?;
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("clip")
                .to_string();
            (bytes, stem)
        }
        (None, Some(text), None) => {
            if text.len() > MAX_TEXT_BYTES {
                return Err(bvh_error(
                    format!("inline `text` is limited to {MAX_TEXT_BYTES} bytes"),
                    "bvh_bad_params",
                ));
            }
            (text.as_bytes().to_vec(), "inline".to_string())
        }
        (None, None, Some("fixture")) => (FIXTURE_BVH.as_bytes().to_vec(), "fixture".to_string()),
        _ => {
            return Err(bvh_error(
                "give exactly one of `path` (a .bvh file), `text` (inline BVH) or `sample: \"fixture\"`",
                "bvh_bad_params",
            ));
        }
    };
    let import = convert_bvh(&bytes, &name, &settings).map_err(|e| bvh_error(e.to_string(), e.code()))?;
    let bake = retarget_report(world, params, &settings, &import)?;
    let roots: Vec<&str> = import
        .skeleton
        .parents
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_none())
        .map(|(i, _)| import.skeleton.joint_names[i].as_str())
        .collect();
    Ok(json!({
        "clip": import.clip.name,
        "joints": import.skeleton.len(),
        "roots": roots,
        "joint_names": import.skeleton.joint_names,
        "duration_seconds": import.clip.duration,
        "sample_rate": import.clip.sample_rate,
        "tracks": import.clip.tracks.len(),
        "keys_before": import.keys_before,
        "keys_after": import.keys_after,
        "root_motion": import.clip.root_motion.map(|r| format!("{:?}", r.mode)),
        "meters_per_unit": settings.meters_per_unit(),
        "retarget": settings.retarget.as_ref().map(|r| r.target.clone()),
        "retarget_setup": settings.retarget.as_ref().and_then(|r| r.setup.clone()),
        "retarget_bake": bake,
    }))
}

/// The BVH importer's agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.bvh_inspect",
            tool: "bvh_inspect",
            description: "Run the BVH motion-capture importer (pure Rust, ADR-2532) on a .bvh file or inline BVH \
            text with the given importer settings and report what a cook would produce: joints, roots, frames' \
            duration, tracks, keys before and after reduction, the effective unit scale and root motion mode. \
            Read-only; writes nothing.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "The .bvh file.",
                },
                ParamSchema {
                    name: "text",
                    kind: "string",
                    required: false,
                    description: "Inline BVH text instead of a file (at most 16 MiB).",
                },
                ParamSchema {
                    name: "sample",
                    kind: "string",
                    required: false,
                    description: "\"fixture\": the built-in two-joint file (a smoke check).",
                },
                ParamSchema {
                    name: "settings",
                    kind: "string",
                    required: false,
                    description: "The `.meta` importer settings as RON, e.g. `(unit: Centimeters, root_motion: XZ)`.",
                },
                ParamSchema {
                    name: "solver",
                    kind: "string",
                    required: false,
                    description: "Transfer or WholeBody: bake the settings' `retarget` with this solver (over its \
                    setup's) and return `retarget_bake`.",
                },
                ParamSchema {
                    name: "foot_plant",
                    kind: "boolean",
                    required: false,
                    description: "Hold planted feet in that bake (over the setup's value).",
                },
                ParamSchema {
                    name: "compare",
                    kind: "boolean",
                    required: false,
                    description: "Return `retarget_bake` with the setup's own solver.",
                },
            ],
            result: "{ clip, joints, roots, joint_names, duration_seconds, sample_rate, tracks, keys_before, \
            keys_after, root_motion, meters_per_unit, retarget, \
            retarget_setup, retarget_bake: null | { solver, foot_plant, tracks, duration_seconds, \
            comparison: { transfer, whole_body } } }",
            mutating: false,
            permission: Permission::Read,
        },
        bvh_inspect_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError) -> Option<String> {
        error
            .data
            .as_ref()
            .and_then(|d| d.get("bvh_error"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    #[test]
    fn the_fixture_reports_and_settings_apply() {
        let mut world = World::new();
        let ok = bvh_inspect_method(&mut world, &json!({ "sample": "fixture" })).expect("fixture");
        assert_eq!(ok["joints"], 2);
        assert_eq!(ok["roots"], json!(["Hips"]));
        let ok = bvh_inspect_method(
            &mut world,
            &json!({ "sample": "fixture", "settings": "(unit: Centimeters, root_motion: XZ)" }),
        )
        .expect("settings");
        assert_eq!(ok["root_motion"], "XZ");
        assert!((ok["meters_per_unit"].as_f64().unwrap_or(0.0) - 0.01).abs() < 1e-9);
    }

    #[test]
    fn kib_bvh_retarget_cook_inspect_reports_the_setup() {
        let mut world = World::new();
        for (settings, setup) in [
            ("(retarget: Some((target: \"a.glb\")))", Value::Null),
            (
                "(retarget: Some((target: \"a.glb\", setup: Some(\"assets/a.retarget.ron\"))))",
                json!("assets/a.retarget.ron"),
            ),
        ] {
            let ok = bvh_inspect_method(&mut world, &json!({ "sample": "fixture", "settings": settings }))
                .expect("fixture");
            assert_eq!(ok["retarget"], "a.glb");
            assert_eq!(ok.get("retarget_setup"), Some(&setup), "{settings}");
        }
    }

    #[test]
    fn errors_carry_documented_codes() {
        let mut world = World::new();
        let cases = [
            (json!({}), "bvh_bad_params"),
            (json!({ "sample": "fixture", "text": "x" }), "bvh_bad_params"),
            (json!({ "sample": "fixture", "settings": 3 }), "bvh_bad_params"),
            (
                json!({ "sample": "fixture", "solver": "Magic" }),
                "bvh_bad_params",
            ),
            (json!({ "sample": "fixture", "foot_plant": 1 }), "bvh_bad_params"),
            (json!({ "sample": "fixture", "compare": true }), "bvh_bad_params"),
            (
                json!({ "sample": "fixture", "settings": "(unit_scale: 0.0)" }),
                "bvh_bad_settings",
            ),
            (json!({ "path": "absent-regia-doc-path.bvh" }), "bvh_io"),
            (
                json!({ "text": "HIERARCHY\nROOT A\n{\nOFFSET 0 0\n" }),
                "bvh_syntax",
            ),
            (
                json!({ "text": "HIERARCHY\nROOT A\n{\nOFFSET 0 0 0\nCHANNELS 2 Xposition Xposition\n}\nMOTION\n" }),
                "bvh_channels",
            ),
        ];
        for (params, expected) in cases {
            let error = bvh_inspect_method(&mut world, &params).expect_err("must fail");
            assert_eq!(code(&error).as_deref(), Some(expected), "{params}");
        }
    }

    #[test]
    fn the_schema_row_is_read_only() {
        let rows = methods();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.name, "editor.bvh_inspect");
        assert!(!rows[0].0.mutating);
    }

    /// Reading a pipe would wait for a writer that never comes.
    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_a_regular_file_is_refused() {
        let dir = regia_test_utils::unique_temp_dir("bvh-pipe");
        let pipe = dir.join("pipe.bvh");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .expect("mkfifo");
        assert!(made.success());
        let (done, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = bvh_inspect_method(&mut World::new(), &json!({ "path": pipe }));
            let _ = done.send(result.err().and_then(|e| code(&e)));
        });
        let got = answer.recv_timeout(std::time::Duration::from_secs(20));
        assert_eq!(got, Ok(Some("bvh_io".to_string())));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
