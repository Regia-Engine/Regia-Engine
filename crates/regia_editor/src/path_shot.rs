// SPDX-License-Identifier: MPL-2.0
//! The path-shot host (ADR-16650, `book/agents/path-shot-host.md`): `regia editor --headless
//! --render-job FILE [--level LEVEL]` opens a level of the project, renders one `.render_job.ron`
//! over it and exits with a code that says how it went.
//!
//! The editor is the host because it is the process that turns a level's authored
//! [`MeshSource`](regia_render::MeshSource)s into drawn meshes. This module holds the parts the
//! headless loop ([`crate::headless::run`]) calls: the request, starting the job, the outcome, and
//! [`install`], the systems that keep the edit world's extracted frame current while any render-out
//! job runs (Sequence ▸ Render movie uses the same job in the windowed editor).

use std::path::Path;

use serde_json::{Value, json};

use regia_agent::protocol::{self, RpcError};
use regia_agent::render_job::RenderJob;
use regia_agent::render_out_host;
use regia_app::prelude::*;

/// Every shot of the job was written.
pub const EXIT_DONE: i32 = 0;
/// The project, the level or the job was refused; nothing was rendered.
pub const EXIT_BAD_INPUT: i32 = 2;
/// The job started and failed, or its output could not be created.
pub const EXIT_RENDER_FAILED: i32 = 3;
/// The job was stopped (`render.out_cancel`, `agent.shutdown`, a signal); written frames stay.
pub const EXIT_CANCELLED: i32 = 4;
/// No GPU adapter, or the device was lost while rendering.
pub const EXIT_NO_GPU: i32 = 5;

/// What the host renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderJobRequest {
    /// The `.render_job.ron` file, relative to the project (`--render-job`).
    pub file: String,
    /// The level to open first (`--level`); `None` renders over the project's startup level.
    pub level: Option<String>,
}

/// How a one-shot render ended: the `render` block of the exit line and the exit status.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderOutcome {
    /// The process exit status.
    pub status: i32,
    /// The `render` block of the exit line.
    pub report: Value,
}

impl RenderOutcome {
    fn new(request: &RenderJobRequest, status: i32, name: &str) -> Self {
        Self {
            status,
            report: json!({
                "file": request.file,
                "level": request.level,
                "job": null,
                "status": name,
                "code": null,
                "message": null,
                "hint": null,
                "frames": 0,
                "written": 0,
                "manifest": null,
            }),
        }
    }

    /// The outcome of a job that was refused with `error` before its first frame.
    #[must_use]
    pub fn refused(request: &RenderJobRequest, error: &RpcError) -> Self {
        let data = |key: &str| error.data.as_ref().and_then(|d| d.get(key)).cloned();
        let code = data("code").unwrap_or(Value::Null);
        let status = if code == crate::headless::EDITOR_HEADLESS || regia_render::gpu_health::device_lost() {
            EXIT_NO_GPU
        } else if error.code == protocol::INTERNAL_ERROR {
            EXIT_RENDER_FAILED
        } else {
            EXIT_BAD_INPUT
        };
        let name = if status == EXIT_BAD_INPUT {
            "refused"
        } else {
            "failed"
        };
        let mut out = Self::new(request, status, name);
        out.report["code"] = code;
        out.report["message"] = json!(error.message);
        out.report["hint"] = data("hint").unwrap_or(Value::Null);
        out
    }

    /// The outcome told by `progress`, the last `render.out_progress` answer of the job.
    #[must_use]
    pub fn finished(request: &RenderJobRequest, progress: &Value) -> Self {
        Self::ended(request, progress, regia_render::gpu_health::device_lost())
    }

    /// The outcome of a job that a lost device stopped, from its last `progress` answer if any.
    #[must_use]
    pub fn device_lost(request: &RenderJobRequest, progress: Option<&Value>, message: &str) -> Self {
        let mut progress = progress.cloned().unwrap_or_else(|| json!({ "frames": 0 }));
        progress["status"] = json!("failed");
        progress["error"] = json!(message);
        Self::ended(request, &progress, true)
    }

    fn ended(request: &RenderJobRequest, progress: &Value, device_lost: bool) -> Self {
        let name = progress["status"].as_str().unwrap_or("failed");
        let (status, code) = match name {
            "done" => (EXIT_DONE, Value::Null),
            "cancelled" => (EXIT_CANCELLED, json!("render_cancelled")),
            _ if device_lost => (EXIT_NO_GPU, json!("device_lost")),
            _ => (EXIT_RENDER_FAILED, json!("render_failed")),
        };
        let mut out = Self::new(request, status, name);
        let written: u64 = progress["takes"]
            .as_array()
            .map(|takes| takes.iter().filter_map(|take| take["written"].as_u64()).sum())
            .unwrap_or_default();
        out.report["job"] = progress["job"].clone();
        out.report["code"] = code;
        out.report["message"] = progress["error"].clone();
        out.report["frames"] = progress["frames"].clone();
        out.report["written"] = json!(written);
        out.report["manifest"] = progress["manifest"].clone();
        out
    }
}

/// Starts `request`'s job on `world` (the level is open) and returns the job id.
///
/// # Errors
/// The refusal of `render.out_job`, or `render_job_no_camera` when the job drives an authored
/// camera and the level has none.
pub(crate) fn start(world: &mut World, root: &Path, request: &RenderJobRequest) -> Result<u64, RpcError> {
    ensure_camera(world, root, request)?;
    render_out_host::out_job(world, &json!({ "file": request.file }))?["job"]
        .as_u64()
        .ok_or_else(|| RpcError::internal("render.out_job answered no job id"))
}

/// A level usually has no camera entity (its game spawns one), and a camera path needs one to
/// drive: a job with `shots` gets a camera that is in no document. A job that animates the level's
/// own camera through `sequence` is refused without one, since it would render from the origin.
fn ensure_camera(world: &mut World, root: &Path, request: &RenderJobRequest) -> Result<(), RpcError> {
    if world
        .query::<&regia_render::Camera>()
        .iter(world)
        .next()
        .is_some()
    {
        return Ok(());
    }
    // An unreadable file is left to `render.out_job`, which names what is wrong with it.
    let Some(job) = regia_agent::req_path::project_path_in(root, "file", &request.file)
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| RenderJob::from_ron(&text).ok())
    else {
        return Ok(());
    };
    // A job that names its camera takes it from the level or its setup calls; `render.out_job` refuses
    // it when neither has one.
    if job.product.is_some() || job.camera.is_some() {
        return Ok(());
    }
    if job.shots.is_none() {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            "render_job_no_camera",
            "the job has no `shots` and the level has no Camera to render from",
            "add a Camera entity to the level, or give the job a `shots` camera path",
        ));
    }
    world.spawn((
        regia_scene::prelude::Transform::default(),
        regia_render::Camera::default(),
    ));
    Ok(())
}

/// Adds the systems that extract the edit world for a running render-out job. A game extracts in
/// `Render` every frame; the edit world has no renderer plugin and extracts per viewport pane, so
/// without these a job would draw whichever frame a pane extracted last, or none.
///
/// The extraction replaces the frame, so procedural instances and particle lights are added after it.
pub fn install(app: &mut App) {
    app.init_resource::<regia_render::ExtractedRenderOverrides>()
        .init_resource::<regia_render::ExtractedScalarOverlays>()
        .init_resource::<regia_render::ExtractedMaterialShading>()
        .init_resource::<regia_render::ExtractedSkinning>()
        .add_systems(
            Render,
            (
                extract_for_render_out.before(regia_procgen::draw::extract_proc_instances),
                regia_render::extract_glass,
                regia_render::extract_mesh_occluders,
                regia_render::extract_character_capsules,
                regia_render::extract_render_overrides,
                regia_render::extract_scalar_overlays,
                regia_render::extract_material_shading,
                regia_render::extract_skinning,
            )
                .chain()
                .before(regia_vfx::push_particle_lights)
                .run_if(render_out_host::job_running),
        );
}

/// Resolves the level's meshes and extracts the frame the job renders in `Last`, after the shot
/// player and the sequencer moved the camera in `PostUpdate`.
fn extract_for_render_out(world: &mut World) {
    let _span = tracing::info_span!(target: "regia_editor", "render_out_extract").entered();
    regia_scene::prelude::propagate_transforms(world);
    crate::mesh_source::resolve_mesh_sources(world);
    crate::render::extract_for_render_out(world);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> RenderJobRequest {
        RenderJobRequest {
            file: "a.render_job.ron".into(),
            level: Some("b.level.ron".into()),
        }
    }

    #[test]
    fn each_ending_has_its_own_exit_code() {
        let ended = |status: &str, lost: bool| {
            RenderOutcome::ended(&request(), &json!({ "job": 1, "status": status }), lost)
        };
        for (status, lost, exit, code) in [
            ("done", false, EXIT_DONE, Value::Null),
            ("cancelled", false, EXIT_CANCELLED, json!("render_cancelled")),
            ("failed", false, EXIT_RENDER_FAILED, json!("render_failed")),
            ("failed", true, EXIT_NO_GPU, json!("device_lost")),
        ] {
            let outcome = ended(status, lost);
            assert_eq!(outcome.status, exit, "{status} {lost}");
            assert_eq!(outcome.report["status"], status);
            assert_eq!(outcome.report["code"], code);
        }
    }

    #[test]
    fn a_refusal_is_bad_input_unless_the_host_is_at_fault() {
        for (kind, code, exit, status) in [
            (protocol::INVALID_PARAMS, "bad_source", EXIT_BAD_INPUT, "refused"),
            (
                protocol::INVALID_REQUEST,
                crate::headless::EDITOR_HEADLESS,
                EXIT_NO_GPU,
                "failed",
            ),
            (protocol::INTERNAL_ERROR, "F0009", EXIT_RENDER_FAILED, "failed"),
        ] {
            let outcome = RenderOutcome::refused(&request(), &RpcError::new(kind, code, "why", "what to do"));
            assert_eq!(outcome.status, exit, "{code}");
            assert_eq!(outcome.report["status"], status);
            assert_eq!(outcome.report["code"], code);
            assert_eq!(outcome.report["message"], "why");
            assert_eq!(outcome.report["hint"], "what to do");
            assert_eq!(outcome.report["written"], 0);
        }
    }

    #[test]
    fn the_report_counts_the_frames_of_every_take() {
        let progress = json!({
            "job": 3, "status": "done", "frames": 12, "manifest": "renders/m.json",
            "takes": [{ "written": 8 }, { "written": 4 }],
        });
        let report = RenderOutcome::ended(&request(), &progress, false).report;
        assert_eq!(report["written"], 12);
        assert_eq!(report["job"], 3);
        assert_eq!(report["manifest"], "renders/m.json");
        assert_eq!(report["file"], "a.render_job.ron");
        assert_eq!(report["level"], "b.level.ron");
    }
}
