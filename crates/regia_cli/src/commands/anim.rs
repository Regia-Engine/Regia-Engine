// SPDX-License-Identifier: MPL-2.0
//! `regia anim synth`: compose a clip from a project's motion database (ADR-10991,
//! `book/agents/motion-synthesis.md`).
//!
//! The database is rebuilt from its `.motiondb.ron` source with the skeleton and clips from the
//! project's cooked cache (the same inputs `regia cook` uses, so cook the glTF files first), the
//! request is the JSON `anim.synthesize_preview` takes, and the clip is written as a cooked clip
//! file (temporary file, then rename). Exit 0 on success; any failure exits non-zero with the
//! reason code in brackets (`[synth_infeasible]`, `[motiondb_unknown_clip]`, ...).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use clap::{Args, Subcommand};
use regia_animation::AnimationClip;
use regia_animation::motion_matching::MotionDatabaseSource;
use regia_animation::motion_synthesis::{SynthSource, encode_clip_file, synthesize};
use regia_animation::skeleton::Skeleton;
use regia_asset::{AssetId, cooked_cache_dir};
use regia_asset_pipeline::host_platform;
use regia_asset_pipeline::motiondb_cook::{MotionDbInputs, ProjectInputs, cook_motiondb_source};

/// `regia anim` subcommands.
#[derive(Debug, Subcommand)]
pub enum AnimCommand {
    /// Compose a clip from the motion database that follows a root path and reaches key poses.
    Synth(SynthArgs),
}

/// `regia anim synth` arguments.
#[derive(Debug, Args)]
pub struct SynthArgs {
    /// Project directory (the directory that holds `Regia.toml`).
    pub project: PathBuf,
    /// The motion database source, project relative (`anim/hero.motiondb.ron`, `assets/` optional).
    #[arg(long)]
    pub database: String,
    /// The request: a JSON file with `path` (or `path_track`), `poses`, `seed`, `settings`, `name`.
    #[arg(long)]
    pub request: PathBuf,
    /// Output clip, project relative (default `anim/synth/<name>.cooked`).
    #[arg(long)]
    pub out: Option<String>,
    /// Report only; write nothing.
    #[arg(long, default_value_t = false)]
    pub preview: bool,
    /// Print the report as JSON.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// Records the skeleton and the clips the cook reads, so the synthesis gets the same data.
struct Capture {
    inner: ProjectInputs,
    skeleton: Option<Skeleton>,
    clips: BTreeMap<String, AnimationClip>,
}

impl MotionDbInputs for Capture {
    fn skeleton(&mut self, path: &str) -> Result<(AssetId, Skeleton), String> {
        let (id, skeleton) = self.inner.skeleton(path)?;
        self.skeleton = Some(skeleton.clone());
        Ok((id, skeleton))
    }

    fn clip(&mut self, path: &str) -> Result<(AssetId, AnimationClip), String> {
        let (id, clip) = self.inner.clip(path)?;
        self.clips.insert(path.to_owned(), clip.clone());
        Ok((id, clip))
    }
}

/// The source file of `rel` (with or without `assets/`).
fn source_file(project: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.trim_start_matches("./").replace('\\', "/");
    [rel.clone(), format!("assets/{rel}")]
        .iter()
        .filter_map(|c| regia_core::project_path::resolve_write(project, c).ok())
        .find(|p| p.is_file())
}

/// Run `regia anim`.
///
/// # Errors
///
/// A usage or I/O error, a database that does not build, or a synthesis refusal (the message
/// carries the bracketed reason code).
pub fn run(command: &AnimCommand) -> Result<()> {
    match command {
        AnimCommand::Synth(args) => synth(args),
    }
}

fn synth(args: &SynthArgs) -> Result<()> {
    let project = &args.project;
    let db_file = source_file(project, &args.database)
        .ok_or_else(|| anyhow!("anim synth: {:?} is not a file of the project", args.database))?;
    let text = std::fs::read_to_string(&db_file).with_context(|| format!("read {}", db_file.display()))?;
    let source = MotionDatabaseSource::from_ron_str(&text)
        .map_err(|e| anyhow!("anim synth: {}: {e}", args.database))?;
    let cache = cooked_cache_dir(project, host_platform());
    let mut capture = Capture {
        inner: ProjectInputs::new(project, &cache),
        skeleton: None,
        clips: BTreeMap::new(),
    };
    let cooked = cook_motiondb_source(&source, &mut capture)
        .map_err(|e| anyhow!("anim synth: [{}] {}", e.code, e.message))?;
    let skeleton = capture
        .skeleton
        .ok_or_else(|| anyhow!("anim synth: the database has no skeleton"))?;
    let clips: Vec<AnimationClip> = source
        .entries
        .iter()
        .map(|entry| {
            capture
                .clips
                .get(&entry.clip)
                .cloned()
                .ok_or_else(|| anyhow!("anim synth: clip {:?} was not read", entry.clip))
        })
        .collect::<Result<_>>()?;
    let request_text =
        std::fs::read_to_string(&args.request).with_context(|| format!("read {}", args.request.display()))?;
    let mut params: serde_json::Value =
        serde_json::from_str(&request_text).with_context(|| format!("parse {}", args.request.display()))?;
    if let Some(object) = params.as_object_mut() {
        object.insert("database".into(), serde_json::json!(args.database));
    }
    let (_, request, offset) = regia_agent::anim_synth::parse_request(project, &params)
        .map_err(|e| anyhow!("anim synth: {}", e.message))?;
    let synth_source = SynthSource {
        database: &cooked.database,
        skeleton: &skeleton,
        clips: &clips,
    };
    let result = synthesize(&synth_source, &request, &mut |_| true)
        .map_err(|error| anyhow!("anim synth: [{}] {error}", error.code()))?;
    let mut written = None;
    if !args.preview {
        let rel = args
            .out
            .clone()
            .unwrap_or_else(|| format!("anim/synth/{}.cooked", request.name));
        if !rel.to_ascii_lowercase().ends_with(".cooked") {
            return Err(anyhow!("anim synth: --out must end in .cooked"));
        }
        let full = regia_core::project_path::resolve_write(project, &rel)
            .map_err(|e| anyhow!("anim synth: --out {rel:?}: {e}"))?;
        let bytes = encode_clip_file(&result.clip).map_err(|e| anyhow!("anim synth: {e}"))?;
        if let Some(dir) = full.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let tmp = full.with_extension(format!("cooked.tmp{}", std::process::id()));
        regia_agent::req_path::write_new_temp(&tmp, &bytes)
            .with_context(|| format!("write {}", tmp.display()))?;
        if let Err(error) = std::fs::rename(&tmp, &full) {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow!("anim synth: rename into {}: {error}", full.display()));
        }
        written = Some((rel, bytes.len()));
    }
    let report = &result.report;
    if args.json {
        let out = serde_json::json!({
            "database": args.database,
            "name": request.name,
            "path_offset": offset,
            "report": regia_agent::anim_synth::report_json(report),
            "output": written.as_ref().map(|w| w.0.clone()),
            "bytes": written.as_ref().map(|w| w.1),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "anim synth: {} s, {} frames, path error {:.4} m (search {:.3} m), foot slide {:.3} cm per contact, {} transitions",
            report.duration,
            report.frames,
            report.max_path_error,
            report.max_search_path_error,
            report.foot_skate_mean_cm,
            report.transitions
        );
        for key in &report.key_poses {
            println!(
                "  key pose {} at {} s: distance {:.4} (median {:.4}), reached {}",
                key.target, key.time, key.pose_distance, report.median_pose_nn, key.reached
            );
        }
        match &written {
            Some((rel, bytes)) => println!("  wrote {rel} ({bytes} bytes)"),
            None => println!("  preview: nothing written"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_database_is_a_usage_error() {
        let dir = regia_test_utils::unique_temp_dir("anim_synth_cli");
        let args = SynthArgs {
            project: dir.clone(),
            database: "anim/none.motiondb.ron".into(),
            request: dir.join("req.json"),
            out: None,
            preview: true,
            json: false,
        };
        let error = synth(&args).expect_err("no database file");
        assert!(
            error.to_string().contains("is not a file of the project"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    fn minimal_walk_glb() -> Vec<u8> {
        let keys = 31usize;
        let times: Vec<f32> = (0..keys).map(|k| k as f32 / 30.0).collect();
        let root: Vec<f32> = times.iter().flat_map(|&t| [0.0, 0.0, 1.5 * t]).collect();
        let foot = |side: f32| -> Vec<f32> {
            times
                .iter()
                .flat_map(|&t| {
                    let s = side * (std::f32::consts::TAU * t).sin();
                    [-0.1 * side, 0.05 * s.max(0.0), 0.3 * s]
                })
                .collect()
        };
        let left = foot(1.0);
        let right = foot(-1.0);
        let mut bin: Vec<u8> = [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        for i in 0u32..3 {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        bin.extend(times.iter().copied().flat_map(f32::to_le_bytes));
        bin.extend(root.into_iter().flat_map(f32::to_le_bytes));
        bin.extend(left.into_iter().flat_map(f32::to_le_bytes));
        bin.extend(right.into_iter().flat_map(f32::to_le_bytes));
        let t_len = keys * 4;
        let v_len = keys * 12;
        let doc = serde_json::json!({
            "asset": {"version": "2.0"},
            "scene": 0,
            "scenes": [{"nodes": [0, 3]}],
            "nodes": [
                {"name": "Root", "children": [1, 2]},
                {"name": "FootL", "translation": [-0.1, 0.0, 0.0]},
                {"name": "FootR", "translation": [0.1, 0.0, 0.0]},
                {"name": "Tri", "mesh": 0}
            ],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "indices": 1}]}],
            "skins": [{"joints": [0, 1, 2]}],
            "animations": [{
                "name": "walk",
                "samplers": [
                    {"input": 2, "output": 3},
                    {"input": 2, "output": 4},
                    {"input": 2, "output": 5}
                ],
                "channels": [
                    {"sampler": 0, "target": {"node": 0, "path": "translation"}},
                    {"sampler": 1, "target": {"node": 1, "path": "translation"}},
                    {"sampler": 2, "target": {"node": 2, "path": "translation"}}
                ]
            }],
            "accessors": [
                {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                 "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]},
                {"bufferView": 1, "componentType": 5125, "count": 3, "type": "SCALAR"},
                {"bufferView": 2, "componentType": 5126, "count": keys, "type": "SCALAR",
                 "min": [0.0], "max": [times[keys - 1]]},
                {"bufferView": 3, "componentType": 5126, "count": keys, "type": "VEC3"},
                {"bufferView": 4, "componentType": 5126, "count": keys, "type": "VEC3"},
                {"bufferView": 5, "componentType": 5126, "count": keys, "type": "VEC3"}
            ],
            "bufferViews": [
                {"buffer": 0, "byteOffset": 0, "byteLength": 36},
                {"buffer": 0, "byteOffset": 36, "byteLength": 12},
                {"buffer": 0, "byteOffset": 48, "byteLength": t_len},
                {"buffer": 0, "byteOffset": 48 + t_len, "byteLength": v_len},
                {"buffer": 0, "byteOffset": 48 + t_len + v_len, "byteLength": v_len},
                {"buffer": 0, "byteOffset": 48 + t_len + 2 * v_len, "byteLength": v_len}
            ],
            "buffers": [{"byteLength": bin.len()}]
        });
        let mut json_bytes = doc.to_string().into_bytes();
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut glb = b"glTF".to_vec();
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);
        glb
    }

    #[cfg(unix)]
    #[test]
    fn synth_does_not_write_through_a_planted_temp_symlink() {
        let base = regia_test_utils::unique_temp_dir("anim_synth_symlink");
        let project = base.join("project");
        let outside = base.join("outside");
        let assets = project.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(assets.join("rig.glb"), minimal_walk_glb()).expect("glb");
        let motiondb = r#"(
          format_version: 1,
          skeleton: "rig.glb#skeleton/Root",
          schema: ( root_joint: "Root", feet: ["FootL", "FootR"] ),
          tags: ["walk"],
          entries: [ ( clip: "rig.glb#clip/walk", looping: true, tags: ["walk"] ) ],
        )"#;
        std::fs::write(assets.join("loco.motiondb.ron"), motiondb).expect("motiondb");
        let cook =
            regia_asset_pipeline::cook_project(regia_asset_pipeline::CookOptions::for_host(project.clone()))
                .expect("cook");
        assert!(cook.errors.is_empty(), "{:?}", cook.errors);

        let request_path = base.join("request.json");
        let req = serde_json::json!({
            "name": "walk_out",
            "path": [
                { "t": 0.0, "position": [0.0, 0.0] },
                { "t": 1.0, "position": [0.0, 1.5] }
            ],
            "seed": 1
        });
        std::fs::write(&request_path, req.to_string()).expect("request");

        let out_file = project.join("anim/synth/walk_out.cooked");
        std::fs::create_dir_all(out_file.parent().expect("parent")).expect("out dir");
        let tmp = out_file.with_extension(format!("cooked.tmp{}", std::process::id()));
        let victim = outside.join("victim.cooked");
        std::os::unix::fs::symlink(&victim, &tmp).expect("plant symlink");

        let args = SynthArgs {
            project,
            database: "loco.motiondb.ron".into(),
            request: request_path,
            out: None,
            preview: false,
            json: true,
        };
        synth(&args).expect("synth succeeds");
        assert!(
            !victim.exists(),
            "synth followed the planted temp symlink and created a file outside the project"
        );
        assert!(
            !std::fs::symlink_metadata(&out_file)
                .expect("output")
                .file_type()
                .is_symlink(),
            "output must be a regular file"
        );
        let bytes = std::fs::read(&out_file).expect("read cooked clip");
        let (_, clip) = regia_animation::cooked::load_cooked_clip(&bytes).expect("valid cooked clip");
        assert_eq!(clip.name, "walk_out");

        // Plant a symlink pointing to an existing outside file: its bytes must stay intact.
        std::fs::write(&victim, b"keep").expect("victim");
        std::os::unix::fs::symlink(&victim, &tmp).expect("plant symlink 2");
        synth(&args).expect("synth succeeds second time");
        assert_eq!(
            std::fs::read(&victim).expect("read victim"),
            b"keep",
            "synth overwrote the target of a planted temp symlink"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
