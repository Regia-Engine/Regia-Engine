// SPDX-License-Identifier: MPL-2.0
//! `regia foliage` (spec 141 § 9.1, § 11.2, ADR-10995): the foliage dynamics tools.
//!
//! - `regia foliage adopt <mesh>`: the adopt migrator. Auto-rigs a static `.glb` / `.gltf` plant,
//!   picks the preset that matches the sway (`--stiffness` and `--height`, the two `FoliageSway`
//!   values; default 0.03 m per m/s over 2 m) or uses `--preset`, and writes `<stem>.plantdyn.ron`
//!   and `<stem>.plantdyn.bin` beside the mesh (or in `--out-dir`), each as a temporary file and
//!   then a rename. The material is not touched here: a project keeps its swaying material until
//!   it drops the sway stage itself (the agent's `foliage.adopt` does that for an entity after the
//!   write).
//! - `regia foliage auto-rig <mesh>`: the auto-rig alone; prints the skeleton report and writes
//!   nothing.
//!
//! `--json` prints a summary for tools. Exit code 1 on any failure, with the error code in the
//! message (`foliage_not_a_plant`, `foliage_no_rig`, `foliage_unknown_preset`,
//! `plantdyn_cook_write`).

use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use clap::{Args, Subcommand};
use regia_asset_pipeline::plant_dynamics::{
    AdoptOptions, AutoRigOptions, AutoRigReport, PlantDynCookError, SwayParams, WindHints, adopt_paths,
    adopt_plant_files, auto_rig_mesh, load_plant_mesh,
};

/// `regia foliage` subcommands.
#[derive(Debug, Subcommand)]
pub enum FoliageCommand {
    /// Convert a swaying plant into a dynamics plant: auto-rig the mesh, pick the preset that
    /// matches the sway, write `<stem>.plantdyn.ron` and `<stem>.plantdyn.bin`.
    Adopt(AdoptArgs),
    /// Print the skeleton the auto-rig finds in a static plant mesh (writes nothing).
    AutoRig(AutoRigArgs),
}

/// Options shared by both subcommands.
#[derive(Debug, Args)]
pub struct RigArgs {
    /// The plant mesh (`.glb` or `.gltf`).
    pub mesh: PathBuf,
    /// Most bones (1..=256).
    #[arg(long, default_value_t = 64)]
    pub bone_budget: u32,
    /// Ground point `X,Y,Z` in mesh space (default: the lowest vertex cluster).
    #[arg(long, value_name = "X,Y,Z")]
    pub root: Option<String>,
    /// Print a JSON summary on stdout.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// `regia foliage adopt` arguments.
#[derive(Debug, Args)]
pub struct AdoptArgs {
    /// The mesh and rig options.
    #[command(flatten)]
    pub rig: RigArgs,
    /// Use this preset instead of matching the sway.
    #[arg(long)]
    pub preset: Option<String>,
    /// The sway's bend per m/s of wind, meters (`FoliageSway::stiffness`).
    #[arg(long, default_value_t = 0.03)]
    pub stiffness: f32,
    /// The sway's height of full bend, meters (`FoliageSway::height_m`).
    #[arg(long, default_value_t = 2.0)]
    pub height: f32,
    /// Folder for the two files (default: the mesh's folder).
    #[arg(long)]
    pub out_dir: Option<PathBuf>,
    /// The mesh path written into the document (default: the path as given).
    #[arg(long)]
    pub mesh_name: Option<String>,
}

/// `regia foliage auto-rig` arguments.
#[derive(Debug, Args)]
pub struct AutoRigArgs {
    /// The mesh and rig options.
    #[command(flatten)]
    pub rig: RigArgs,
}

/// Parses `X,Y,Z`.
fn parse_root(text: &str) -> Result<[f32; 3]> {
    let parts: Vec<&str> = text.split(',').map(str::trim).collect();
    if parts.len() != 3 {
        return Err(anyhow!("--root takes X,Y,Z, got {text:?}"));
    }
    let mut out = [0.0f32; 3];
    for (slot, p) in out.iter_mut().zip(parts) {
        let v: f32 = p
            .parse()
            .with_context(|| format!("--root: {p:?} is not a number"))?;
        if !v.is_finite() {
            return Err(anyhow!("--root: {p:?} is not finite"));
        }
        *slot = v;
    }
    Ok(out)
}

fn coded(e: PlantDynCookError) -> anyhow::Error {
    anyhow!("{}: {e}", e.code())
}

fn report_json(r: &AutoRigReport) -> serde_json::Value {
    serde_json::json!({
        "bones": r.bones,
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
        "height_m": r.height_m,
        "hints": r.hints,
    })
}

fn print_report(r: &AutoRigReport) {
    println!(
        "auto-rig: {} bones in {} branches ({} longer than 1 m), {} leaf clusters ({} vertices), {} woody parts, \
         {} floating, {} unbound vertices, height {:.2} m{}",
        r.bones,
        r.branches,
        r.long_branches,
        r.leaf_clusters,
        r.leaf_vertices,
        r.woody_components,
        r.floating_components,
        r.unbound_vertices,
        r.height_m,
        if r.hints { ", plant-export wind hints" } else { "" }
    );
}

/// Runs a `regia foliage` subcommand.
///
/// # Errors
///
/// The mesh does not load or rig, a preset is unknown, or a file cannot be written.
pub fn run(command: &FoliageCommand) -> Result<()> {
    match command {
        FoliageCommand::AutoRig(args) => {
            let a = &args.rig;
            let file = load_plant_mesh(&a.mesh).map_err(coded)?;
            let hints = match (&file.wind, &file.wind_pivot) {
                (Some(wind), Some(wind_pivot)) => Some(WindHints { wind, wind_pivot }),
                _ => None,
            };
            let options = AutoRigOptions {
                root: a.root.as_deref().map(parse_root).transpose()?,
                bone_budget: a.bone_budget,
                hints,
            };
            let rig = auto_rig_mesh(&file.mesh, &options).map_err(coded)?;
            if a.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "mesh": a.mesh,
                        "vertices": file.mesh.positions.len(),
                        "report": report_json(&rig.report),
                    }))
                    .context("summary json")?
                );
            } else {
                print_report(&rig.report);
            }
            Ok(())
        }
        FoliageCommand::Adopt(args) => {
            let a = &args.rig;
            let file = load_plant_mesh(&a.mesh).map_err(coded)?;
            let hints = match (&file.wind, &file.wind_pivot) {
                (Some(wind), Some(wind_pivot)) => Some(WindHints { wind, wind_pivot }),
                _ => None,
            };
            let valid = args.height > 0.0
                && args.height.is_finite()
                && args.stiffness.is_finite()
                && args.stiffness >= 0.0;
            if !valid {
                return Err(anyhow!("--height must be above 0 and --stiffness at least 0"));
            }
            let name = args
                .mesh_name
                .clone()
                .unwrap_or_else(|| a.mesh.to_string_lossy().replace('\\', "/"));
            let mut options = AdoptOptions::new(name);
            options.preset = args.preset.clone();
            options.sway = Some(SwayParams {
                stiffness: args.stiffness,
                height_m: args.height,
            });
            options.root = a.root.as_deref().map(parse_root).transpose()?;
            options.bone_budget = a.bone_budget;
            options.hints = hints;
            let (ron, bin) = adopt_paths(&a.mesh, args.out_dir.as_deref());
            let outcome = adopt_plant_files(&file.mesh, &options, &ron, &bin).map_err(coded)?;
            let report = &outcome.cook.report;
            if a.json {
                let candidates: Vec<serde_json::Value> = outcome
                    .candidates
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "preset": c.preset,
                            "tip_deflection_m": c.tip_deflection_m,
                            "sway_offset_m": c.sway_offset_m,
                            "score": c.score,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "source": ron,
                        "cooked": bin,
                        "preset": outcome.source.preset,
                        "candidates": candidates,
                        "bones": report.bones,
                        "first_mode_hz": report.first_mode_hz,
                        "band_warning": report.band_warning,
                        "report": report_json(&outcome.auto_rig),
                    }))
                    .context("summary json")?
                );
            } else {
                print_report(&outcome.auto_rig);
                println!(
                    "preset {} ({}), first mode {:.2} Hz",
                    outcome.source.preset,
                    if outcome.candidates.is_empty() {
                        "given"
                    } else {
                        "matched to the sway"
                    },
                    report.first_mode_hz
                );
                if let Some(w) = &report.band_warning {
                    println!("warning: {w}");
                }
                println!("wrote {}", ron.display());
                println!("wrote {}", bin.display());
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_root;

    #[test]
    fn root_parses_three_numbers() {
        assert_eq!(parse_root("0, 0.5,-1").expect("parses"), [0.0, 0.5, -1.0]);
        assert!(parse_root("1,2").is_err());
        assert!(parse_root("1,2,x").is_err());
        assert!(parse_root("1,2,inf").is_err());
    }
}
