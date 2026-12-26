// SPDX-License-Identifier: MPL-2.0
//! Headless sequence and render-queue runner for `regia render --sequence` and
//! `regia render --queue` (SEQ-10, ADR-14896, `book/agents/render-queue.md`).
//!
//! Runs enabled jobs in list order inside an in-process headless `App` (`RenderPlugin { headless:
//! true }`, no editor and no window), using [`regia_agent::render_queue::resolve_entry_job`] and
//! `regia_agent::render_out_host::out_job` so frames and frame hashes match the editor's Render
//! Queue panel and `render.out_job`.
//!
//! Internal: this app has no `MeshSource` resolver, so it does not draw a level's authored meshes.
//! The supported path-shot host is `regia editor --headless --render-job` (ADR-16650).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use regia::prelude::*;
use regia_agent::render_job::{JobBinding, is_valid_date};
use regia_agent::render_out_host;
use regia_agent::render_queue::{
    EntryResolveContext, RenderQueue, RenderQueueEntry, RenderQueueOverrides, RenderQueueSource,
    resolve_entry_job, stem_name,
};
use regia_framework::sequencer::Sequence;
use regia_render::{
    AntiAliasing, Camera, ClearMode, CpuMaterial, CpuMesh, LabVertex, MeshRenderer, PostSettings,
    RenderPlugin, RenderProfilePreset, RenderSettings,
};
use regia_scene::components::{EntityGuid, Name};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

use crate::commands::render::{
    EXIT_CANCELLED, EXIT_DONE, EXIT_ERROR, EXIT_FAILED, EXIT_REFUSED, RenderArgs, today_utc,
};

/// Upper bound on headless app frames per job (hang guard, not a wall-clock budget).
const HANG_GUARD_FRAMES: usize = 200_000;

/// Runs `regia render --queue` or `regia render --sequence` headless, returning the CLI exit code.
#[must_use]
pub fn run_headless_batch(args: &RenderArgs) -> ExitCode {
    match run_inner(args) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(EXIT_ERROR)
        }
    }
}

fn run_inner(args: &RenderArgs) -> Result<u8> {
    let date = args.date.clone().unwrap_or_else(today_utc);
    if !is_valid_date(&date) {
        eprintln!("error: --date {date:?} is not YYYY-MM-DD");
        return Ok(EXIT_REFUSED);
    }
    let project_dir = anyhow::Context::with_context(args.project.canonicalize(), || {
        format!("project directory {} not found", args.project.display())
    })?;

    let queue = match build_queue(args, &project_dir) {
        Ok(q) => q,
        Err(msg) => {
            eprintln!("error: {msg}");
            return Ok(EXIT_REFUSED);
        }
    };

    if queue.enabled_count() == 0 {
        eprintln!("error: render_queue_empty: no enabled jobs in queue");
        return Ok(EXIT_REFUSED);
    }

    let conflicts = queue.detect_output_conflicts(Some(&project_dir));
    if !conflicts.is_empty() {
        eprintln!("error: render_queue_output_conflict: refusing queue before rendering:");
        for conflict in &conflicts {
            eprintln!("  - {conflict}");
        }
        return Ok(EXIT_REFUSED);
    }

    if args.dry_run {
        let plan = json!({
            "queue": queue.name,
            "enabled_jobs": queue.enabled_count(),
            "conflicts": [],
            "entries": queue.entries.iter().enumerate().map(|(i, e)| json!({
                "index": i,
                "name": e.display_name(),
                "enabled": e.enabled,
                "source_kind": e.source.kind_name(),
                "source": e.source.path(),
                "out": e.overrides.out,
                "path": e.overrides.path,
                "format": e.overrides.format,
            })).collect::<Vec<_>>(),
        });
        println!(
            "{}",
            anyhow::Context::context(serde_json::to_string_pretty(&plan), "serialize dry-run plan")?
        );
        return Ok(EXIT_DONE);
    }

    let default_level = args.level.clone().or_else(|| project_default_level(&project_dir));

    let mut done_count = 0usize;
    let mut failed_count = 0usize;
    let mut cancelled_count = 0usize;
    let mut disabled_count = 0usize;

    for (idx, entry) in queue.entries.iter().enumerate() {
        let label = entry.display_name();
        if !entry.enabled {
            disabled_count += 1;
            println!("job {} ({label}): disabled", idx + 1);
            continue;
        }
        println!("job {} ({label}): queued", idx + 1);
        let level_rel = entry.level.as_deref().or(default_level.as_deref());
        match execute_single_headless_job(&project_dir, entry, level_rel, &date, args.job_timeout_s) {
            JobOutcome::Done {
                out,
                frames,
                first_hash,
                manifest,
            } => {
                done_count += 1;
                println!(
                    "job {} ({label}): done out={out} frames={frames} first_hash={} manifest={}",
                    idx + 1,
                    first_hash.as_deref().unwrap_or("-"),
                    manifest.as_deref().unwrap_or("-"),
                );
            }
            JobOutcome::Failed { code, message } => {
                failed_count += 1;
                println!("job {} ({label}): failed ({code}: {message})", idx + 1);
                // Failure does not stop the queue: continue to the next job.
            }
            JobOutcome::Cancelled { frames } => {
                cancelled_count += 1;
                println!("job {} ({label}): cancelled frames={frames}", idx + 1);
                // Cancel marks remaining enabled jobs cancelled too.
                for (rem_idx, rem) in queue.entries.iter().enumerate().skip(idx + 1) {
                    if rem.enabled {
                        cancelled_count += 1;
                        println!("job {} ({}): cancelled", rem_idx + 1, rem.display_name());
                    } else {
                        disabled_count += 1;
                        println!("job {} ({}): disabled", rem_idx + 1, rem.display_name());
                    }
                }
                break;
            }
        }
    }

    println!(
        "queue summary: done={done_count} failed={failed_count} cancelled={cancelled_count} disabled={disabled_count}"
    );
    if failed_count > 0 {
        Ok(EXIT_FAILED)
    } else if cancelled_count > 0 {
        Ok(EXIT_CANCELLED)
    } else {
        Ok(EXIT_DONE)
    }
}

enum JobOutcome {
    Done {
        out: String,
        frames: u64,
        first_hash: Option<String>,
        manifest: Option<String>,
    },
    Failed {
        code: String,
        message: String,
    },
    Cancelled {
        frames: u64,
    },
}

fn build_queue(args: &RenderArgs, project_dir: &Path) -> Result<RenderQueue, String> {
    if let Some(queue_path) = &args.queue {
        let resolved = if queue_path.is_absolute() || queue_path.exists() {
            queue_path.clone()
        } else {
            project_dir.join(queue_path)
        };
        let text = std::fs::read_to_string(&resolved)
            .map_err(|e| format!("cannot read {}: {e}", resolved.display()))?;
        return RenderQueue::from_ron(&text)
            .map_err(|e| format!("{}: {e} ({})", resolved.display(), e.code()));
    }
    let Some(seq) = &args.sequence else {
        return Err("expected --queue or --sequence".to_string());
    };
    let out = args
        .out_dir
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            let s = args.out.to_string_lossy();
            (s != "render.png").then(|| s.into_owned())
        })
        .unwrap_or_else(|| format!("renders/{}", stem_name(seq)));
    let entry = RenderQueueEntry {
        name: stem_name(seq),
        enabled: true,
        source: RenderQueueSource::Sequence(seq.clone()),
        level: args.level.clone(),
        overrides: RenderQueueOverrides {
            out: Some(out),
            path: args.pattern.clone(),
            format: Some(args.format.clone()),
            start: Some(args.start),
            end: args.end,
            width: Some(args.width),
            height: Some(args.height),
            fps: Some(args.fps),
            bindings: BTreeMap::new(),
        },
    };
    let queue = RenderQueue {
        version: regia_agent::render_queue::RENDER_QUEUE_FORMAT_VERSION,
        name: stem_name(seq),
        entries: vec![entry],
    };
    queue.validate().map_err(|e| format!("{e} ({})", e.code()))?;
    Ok(queue)
}

fn project_default_level(project_dir: &Path) -> Option<String> {
    let manifest_path = project_dir.join("Regia.toml");
    let text = std::fs::read_to_string(&manifest_path)
        .or_else(|_| std::fs::read_to_string(project_dir.join("regia.toml")))
        .ok()?;
    let value: toml::Value = text.parse().ok()?;
    value
        .get("project")
        .and_then(|p| p.get("default_level"))
        .and_then(toml::Value::as_str)
        .map(str::to_string)
}

fn execute_single_headless_job(
    project_dir: &Path,
    entry: &RenderQueueEntry,
    level_rel: Option<&str>,
    date: &str,
    timeout_s: u64,
) -> JobOutcome {
    // Check sequence or job file up front before initializing a GPU device so missing files fail
    // immediately with their exact named error even on machines without a Vulkan adapter.
    let preflight_sequence = match &entry.source {
        RenderQueueSource::Sequence(seq_path) => {
            let trimmed = seq_path.trim();
            let file = match regia_core::project_path::resolve_read(project_dir, trimmed) {
                Ok(f) => f,
                Err(e) => {
                    return JobOutcome::Failed {
                        code: "render_queue_bad_sequence".to_string(),
                        message: format!("{trimmed}: {e}"),
                    };
                }
            };
            let text = match std::fs::read_to_string(&file) {
                Ok(t) => t,
                Err(e) => {
                    return JobOutcome::Failed {
                        code: "render_queue_bad_sequence".to_string(),
                        message: format!("cannot read {trimmed}: {e}"),
                    };
                }
            };
            match Sequence::from_ron(&text) {
                Ok(s) => Some(s),
                Err(e) => {
                    return JobOutcome::Failed {
                        code: "render_queue_bad_sequence".to_string(),
                        message: format!("{trimmed}: {e}"),
                    };
                }
            }
        }
        RenderQueueSource::JobFile(job_path) => {
            let trimmed = job_path.trim();
            let file = match regia_core::project_path::resolve_read(project_dir, trimmed) {
                Ok(p) => p,
                Err(e) => {
                    return JobOutcome::Failed {
                        code: "render_queue_bad_job".to_string(),
                        message: format!("cannot read {trimmed}: {e}"),
                    };
                }
            };
            if let Err(e) = std::fs::read_to_string(&file) {
                return JobOutcome::Failed {
                    code: "render_queue_bad_job".to_string(),
                    message: format!("cannot read {trimmed}: {e}"),
                };
            }
            None
        }
    };

    let mut app = build_headless_app(project_dir, level_rel);
    if app
        .world()
        .get_resource::<regia_render::RuntimeRenderer>()
        .is_none()
    {
        return JobOutcome::Failed {
            code: "render_queue_no_gpu".to_string(),
            message: "no headless Vulkan/GPU adapter available (install Mesa lavapipe or a Vulkan driver)"
                .to_string(),
        };
    }

    let mut ctx = EntryResolveContext::default();
    if let Some(seq) = &preflight_sequence {
        ctx.host_bindings = collect_world_bindings(app.world_mut(), seq);
    }

    let job = match resolve_entry_job(entry, project_dir, &ctx) {
        Ok(j) => j,
        Err(e) => {
            return JobOutcome::Failed {
                code: e.code.to_string(),
                message: e.message,
            };
        }
    };
    let out = job.out.clone();
    let job_text = match job.to_ron() {
        Ok(t) => t,
        Err(e) => {
            return JobOutcome::Failed {
                code: e.code().to_string(),
                message: e.to_string(),
            };
        }
    };

    let started = match render_out_host::out_job(app.world_mut(), &json!({ "job": job_text, "date": date })) {
        Ok(v) => v,
        Err(e) => {
            let code = e
                .data
                .as_ref()
                .and_then(|d| d.get("code").or_else(|| d.get("reason")))
                .and_then(Value::as_str)
                .unwrap_or("render_out_refused")
                .to_string();
            return JobOutcome::Failed {
                code,
                message: e.message,
            };
        }
    };

    let Some(job_id) = started.get("job").and_then(Value::as_u64) else {
        return JobOutcome::Failed {
            code: "render_out_no_id".to_string(),
            message: "render.out_job returned no job id".to_string(),
        };
    };

    let deadline = (timeout_s > 0).then(|| Instant::now() + Duration::from_secs(timeout_s));
    let mut cancel_sent = false;
    for _ in 0..HANG_GUARD_FRAMES {
        app.update();
        let progress =
            match render_out_host::progress(app.world_mut(), &json!({ "job": job_id, "hashes": true })) {
                Ok(p) => p,
                Err(e) => {
                    return JobOutcome::Failed {
                        code: "render_out_progress_error".to_string(),
                        message: e.message,
                    };
                }
            };
        let status = progress.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "running" | "cancelling") {
            let frames = progress.get("frame").and_then(Value::as_u64).unwrap_or(0);
            let first_hash = progress
                .pointer("/hashes/hashes/0")
                .and_then(Value::as_str)
                .map(str::to_string);
            let manifest = progress
                .get("manifest")
                .and_then(Value::as_str)
                .map(str::to_string);
            return match status {
                "done" => JobOutcome::Done {
                    out,
                    frames,
                    first_hash,
                    manifest,
                },
                "cancelled" => JobOutcome::Cancelled { frames },
                _ => JobOutcome::Failed {
                    code: "render_out_failed".to_string(),
                    message: progress
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("render failed")
                        .to_string(),
                },
            };
        }
        if !cancel_sent && deadline.is_some_and(|d| Instant::now() > d) {
            let _ = render_out_host::cancel(app.world_mut(), &json!({ "job": job_id }));
            cancel_sent = true;
        }
    }

    JobOutcome::Failed {
        code: "render_queue_timeout".to_string(),
        message: format!("job exceeded {HANG_GUARD_FRAMES} headless frames"),
    }
}

fn build_headless_app(project_dir: &Path, level_rel: Option<&str>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.add_plugins(RenderPlugin { headless: true });
    app.insert_resource(regia_agent::AgentSettings {
        project_dir: Some(project_dir.to_path_buf()),
    });
    app.add_plugins(regia_agent::AgentPlugin);
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopLow);
    settings.post = PostSettings::golden_deterministic();
    settings.profile.anti_aliasing = AntiAliasing::None;
    settings.profile.auto_exposure = false;
    settings.profile.bloom = false;
    app.insert_resource(settings);
    app.add_systems(
        PostUpdate,
        camera_global_update.after(regia_framework::sequencer::SequencerSet::Apply),
    );

    if let Some(level_rel) = level_rel {
        let level_path: PathBuf = project_dir.join(level_rel);
        if level_path.exists()
            && let Ok(report) = regia_framework::level_assets::load_level_source(app.world_mut(), &level_path)
            && let Some(id) = report.level
        {
            let _ =
                regia_scene::level::open_level(app.world_mut(), id, regia_scene::level::LoadMode::Replace);
        }
    }

    // Ensure at least one active camera exists so standalone sequences without a level still render.
    let has_camera = {
        let world = app.world_mut();
        let mut q = world.query::<&Camera>();
        q.iter(world).next().is_some()
    };
    if !has_camera {
        let camera = Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, 2.6));
        app.world_mut().spawn((
            camera,
            GlobalTransform(camera.compute_affine()),
            Name::new("CameraTrack"),
            Camera {
                exposure_ev: Some(14.0),
                clear: ClearMode::Color([0.05, 0.07, 0.12, 1.0]),
                ..Camera::default()
            },
        ));
    }

    // A frame is renderable only when extraction found a view and a mesh. A sequence-only
    // project has the camera above and nothing else, so the offscreen capture refuses it.
    let has_mesh = {
        let world = app.world_mut();
        let mut meshes = world.query::<&MeshRenderer>();
        meshes.iter(world).next().is_some()
    };
    if !has_mesh {
        let mesh = Transform::default();
        app.world_mut().spawn((
            mesh,
            GlobalTransform(mesh.compute_affine()),
            MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices: vec![
                        LabVertex::from_pos_normal_uv([-0.9, -0.7, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
                        LabVertex::from_pos_normal_uv([0.9, -0.7, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
                        LabVertex::from_pos_normal_uv([0.0, 0.9, 0.0], [0.0, 0.0, 1.0], [0.5, 1.0]),
                    ],
                    indices: vec![0, 1, 2],
                }),
                Arc::new(CpuMaterial {
                    base_color: [0.8, 0.4, 0.1, 1.0],
                    ..CpuMaterial::default()
                }),
            ),
        ));
    }

    app.finish_plugins();
    app.update();
    app
}

fn camera_global_update(mut cameras: Query<(&Transform, &mut GlobalTransform), With<Camera>>) {
    for (transform, mut global) in &mut cameras {
        global.0 = transform.compute_affine();
    }
}

fn collect_world_bindings(world: &mut World, sequence: &Sequence) -> BTreeMap<String, JobBinding> {
    let mut by_name: BTreeMap<String, JobBinding> = BTreeMap::new();
    let mut q = world.query::<(&Name, Option<&EntityGuid>)>();
    for (name, guid) in q.iter(world) {
        let entry = match guid {
            Some(g) => JobBinding::Guid(g.0.to_string()),
            None => JobBinding::Name(name.as_str().to_string()),
        };
        by_name.entry(name.as_str().to_string()).or_insert(entry);
    }
    let mut out = BTreeMap::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for track in &sequence.tracks {
        let target = track.target.trim();
        if !target.is_empty()
            && seen.insert(target.to_string())
            && let Some(bound) = by_name.get(target)
        {
            out.insert(target.to_string(), bound.clone());
        }
    }
    out
}
