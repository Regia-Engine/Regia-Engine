// SPDX-License-Identifier: MPL-2.0
//! The pipeline halves of the agent methods `foliage.auto_rig` and `foliage.adopt` (ADR-10995).
//! `regia_agent` ships in runtime builds and must not depend on the asset pipeline, so a host that
//! links both (the editor) installs these two functions as `regia_agent::FoliageRigHook`. Both take
//! plain values and answer JSON, or `(code, message)` with the stable error code.

use std::path::Path;

use serde_json::{Value, json};

use super::adopt::{AdoptOptions, SwayParams, adopt_paths, adopt_plant_files};
use super::auto_rig::{AutoRigOptions, AutoRigReport, WindHints, auto_rig_mesh};
use super::mesh_file::load_plant_mesh;
use super::{PlantDynCookError, explicit_skeleton};

/// An answer, or the stable error code and the message.
pub type HostAnswer = Result<Value, (&'static str, String)>;

fn coded(e: &PlantDynCookError) -> (&'static str, String) {
    (e.code(), e.to_string())
}

/// The auto-rig report as the agent and the CLI print it.
pub fn report_json(r: &AutoRigReport) -> Value {
    json!({
        "bone_count": r.bones,
        "branches": r.branches,
        "long_branches": r.long_branches,
        "segments_before_budget": r.segments_before_budget,
        "pruned_branches": r.pruned_branches,
        "leaf_clusters": r.leaf_clusters,
        "leaf_vertices": r.leaf_vertices,
        "woody_components": r.woody_components,
        "floating_components": r.floating_components,
        "unbound_vertices": r.unbound_vertices,
        "root": r.root,
        "level_step_m": r.level_step_m,
        "height_m": r.height_m,
        "base_radius_m": r.base_radius_m,
        "hints": r.hints,
    })
}

/// `foliage.auto_rig`'s pipeline half: `{ vertices, bones: [{ parent, branch, pivot, tip, radius_m }],
/// report }` for the mesh file at `mesh`. Writes nothing.
///
/// # Errors
///
/// `foliage_not_a_plant`, `foliage_no_rig`, `plantdyn_cook_input`.
pub fn auto_rig_answer(mesh: &Path, root: Option<[f32; 3]>, bone_budget: u32) -> HostAnswer {
    let file = load_plant_mesh(mesh).map_err(|e| coded(&e))?;
    let hints = match (&file.wind, &file.wind_pivot) {
        (Some(wind), Some(wind_pivot)) => Some(WindHints { wind, wind_pivot }),
        _ => None,
    };
    let options = AutoRigOptions {
        root,
        bone_budget,
        hints,
    };
    let rig = auto_rig_mesh(&file.mesh, &options).map_err(|e| coded(&e))?;
    let skeleton = explicit_skeleton(&rig.branches).map_err(|e| coded(&e))?;
    let bones: Vec<Value> = skeleton
        .iter()
        .map(|b| {
            json!({
                "parent": b.parent,
                "branch": b.branch,
                "pivot": b.pivot,
                "tip": b.tip,
                "radius_m": b.radius_m,
            })
        })
        .collect();
    Ok(json!({
        "vertices": file.mesh.positions.len(),
        "bones": bones,
        "report": report_json(&rig.report),
    }))
}

/// `foliage.adopt`'s pipeline half: rigs `mesh`, picks the preset (`preset`, else the match against
/// `sway` = `[stiffness, height_m]`, else the default sway), writes `<stem>.plantdyn.ron` and
/// `<stem>.plantdyn.bin` beside the mesh or in `out_dir`, and answers `{ source_file, cooked_file,
/// preset, candidates, bone_count, first_mode_hz, modes, band, band_warning, sway, report }`. `Ok`
/// means both files are in place; on an error nothing new is left.
///
/// # Errors
///
/// `foliage_not_a_plant`, `foliage_no_rig`, `foliage_unknown_preset`, `plantdyn_cook_write` and the
/// cook's codes.
pub fn adopt_answer(
    mesh: &Path,
    mesh_name: &str,
    preset: Option<&str>,
    sway: Option<[f32; 2]>,
    root: Option<[f32; 3]>,
    bone_budget: u32,
    out_dir: Option<&Path>,
) -> HostAnswer {
    let file = load_plant_mesh(mesh).map_err(|e| coded(&e))?;
    let hints = match (&file.wind, &file.wind_pivot) {
        (Some(wind), Some(wind_pivot)) => Some(WindHints { wind, wind_pivot }),
        _ => None,
    };
    let mut options = AdoptOptions::new(mesh_name);
    options.preset = preset.map(str::to_owned);
    options.sway = sway.map(|[stiffness, height_m]| SwayParams { stiffness, height_m });
    options.root = root;
    options.bone_budget = bone_budget;
    options.hints = hints;
    let (ron, bin) = adopt_paths(mesh, out_dir);
    let outcome = adopt_plant_files(&file.mesh, &options, &ron, &bin).map_err(|e| coded(&e))?;
    let model = &outcome.cook.model;
    let report = &outcome.cook.report;
    let modes: Vec<Value> = model
        .modes
        .iter()
        .enumerate()
        .map(|(k, m)| json!({ "hz": model.frequency_hz(k), "zeta": m.zeta }))
        .collect();
    let candidates: Vec<Value> = outcome
        .candidates
        .iter()
        .map(|c| {
            json!({
                "preset": c.preset,
                "tip_deflection_m": c.tip_deflection_m,
                "sway_offset_m": c.sway_offset_m,
                "score": c.score,
            })
        })
        .collect();
    Ok(json!({
        "source_file": ron,
        "cooked_file": bin,
        "preset": outcome.source.preset,
        "candidates": candidates,
        "bone_count": model.bones.len(),
        "first_mode_hz": report.first_mode_hz,
        "modes": modes,
        "band": {
            "low_hz": report.band.low_hz,
            "cantilever_hz": report.band.cantilever_hz,
            "high_hz": report.band.high_hz,
            "inside": report.band.inside(),
        },
        "band_warning": report.band_warning,
        "sway": [outcome.sway.stiffness, outcome.sway.height_m],
        "report": report_json(&outcome.auto_rig),
    }))
}
