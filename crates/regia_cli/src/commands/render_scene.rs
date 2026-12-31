// SPDX-License-Identifier: MPL-2.0
//! `regia render --camera`, `--request` and `--serve`: a scene, a camera move and output settings in,
//! frames or a video out, with no editor and no window (ADR-16819, `book/agents/scene-render.md`).
//!
//! `--camera` and `--request` render once. `--serve` answers the same requests on a local URL
//! ([`regia_agent::render_http`]) and renders them one at a time on this thread. Every render gets
//! an app of its own, so one cannot leave state behind for the next.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result};
use clap::Args;
use regia::prelude::App;
use regia_agent::render_http::{ADVERT_FILE, RenderHttpConfig, RenderHttpServer, TOKEN_FILE};
use regia_agent::render_out_host;
use regia_agent::scene_render::{
    DEFAULT_NAME, PreparedRender, RenderOutcome, SceneRenderRefusal, SceneRenderRequest, rendered_files,
};
use regia_scene::level::{LevelManager, LevelState, LoadMode};
use serde_json::{Value, json};

use crate::commands::render::{EXIT_CANCELLED, EXIT_DONE, EXIT_ERROR, EXIT_FAILED, EXIT_REFUSED, RenderArgs};
use crate::commands::render_queue::{
    JobOutcome, drive_job, ensure_camera, headless_base_app, project_default_level,
};

/// App updates a level may take to become active. A level whose files are read is active at once;
/// this only bounds one that never is.
const LEVEL_UPDATES: usize = 600;

/// The scene-render options of `regia render`.
#[derive(Debug, Clone, Default, Args)]
pub struct SceneRenderArgs {
    /// Render a camera move headless: a project-relative `.shots.ron`, through `--level` or the
    /// project's default level.
    #[arg(long, value_name = "SHOTS", conflicts_with_all = ["request", "serve", "job", "queue", "sequence"])]
    pub camera: Option<String>,
    /// Render a scene render request headless: a JSON file with `scene`, `camera`, `out`, `output`.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["serve", "job", "queue", "sequence"])]
    pub request: Option<PathBuf>,
    /// Answer scene render requests on a local URL (default 127.0.0.1, any free port).
    #[arg(long, value_name = "ADDR", num_args = 0..=1, default_missing_value = "127.0.0.1:0",
          conflicts_with_all = ["job", "queue", "sequence"])]
    pub serve: Option<SocketAddr>,
    /// Let `--serve` listen on an address that is not loopback.
    #[arg(long, requires = "serve")]
    pub allow_remote: bool,
    /// Bearer token file for `--serve`, readable by its owner only (default: a fresh token per launch).
    #[arg(long, value_name = "FILE", requires = "serve")]
    pub token_file: Option<PathBuf>,
    /// Most bytes of one request body for `--serve` (default 1048576).
    #[arg(long, value_name = "BYTES", requires = "serve")]
    pub max_body: Option<usize>,
    /// Browser origin allowed to call `--serve`, beside loopback ones; repeatable.
    #[arg(long, value_name = "ORIGIN", requires = "serve")]
    pub allow_origin: Vec<String>,
}

impl SceneRenderArgs {
    /// Whether the command line asks for a scene render.
    #[must_use]
    pub fn is_asked(&self) -> bool {
        self.camera.is_some() || self.request.is_some() || self.serve.is_some()
    }
}

/// Runs `regia render --camera`, `--request` or `--serve`: exit 0 done, 2 refused, 3 failed,
/// 4 cancelled, 1 any other error.
#[must_use]
pub fn run(args: &RenderArgs) -> ExitCode {
    let result = match args.scene_render.serve {
        Some(addr) => serve(args, addr),
        None => render_once(args),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(EXIT_ERROR)
        }
    }
}

fn project_root(args: &RenderArgs) -> Result<PathBuf> {
    args.project
        .canonicalize()
        .with_context(|| format!("project directory {} not found", args.project.display()))
}

/// Checks a request against the project as it is now: its files and its output roots.
fn prepare(root: &Path, request: &SceneRenderRequest) -> Result<PreparedRender, SceneRenderRefusal> {
    if request.scene.is_none() {
        return Err(SceneRenderRefusal::new(
            "scene_render_invalid",
            "no scene: name a level, or set the project's default level",
        ));
    }
    let output_roots = regia_agent::AgentPermissions::load(root).config.output_roots;
    request.prepare(root, &output_roots)
}

/// The request the command line describes.
fn request_of(args: &RenderArgs, root: &Path) -> Result<SceneRenderRequest, SceneRenderRefusal> {
    let invalid = |message: String| SceneRenderRefusal::new("scene_render_invalid", message);
    let mut request = match (&args.scene_render.request, &args.scene_render.camera) {
        (Some(file), _) => {
            let shown = file.display();
            let text = std::fs::read_to_string(file).map_err(|e| {
                SceneRenderRefusal::new("scene_render_not_found", format!("cannot read {shown}: {e}"))
            })?;
            let value: Value = serde_json::from_str(&text).map_err(|e| invalid(format!("{shown}: {e}")))?;
            SceneRenderRequest::from_json(&value)?
        }
        (None, Some(camera)) => SceneRenderRequest::from_json(&camera_request(args, camera))?,
        (None, None) => return Err(invalid("give --camera or --request".to_string())),
    };
    if request.scene.is_none() {
        request.scene = args.level.clone().or_else(|| project_default_level(root));
    }
    Ok(request)
}

/// `--camera` and the options beside it as a request object.
fn camera_request(args: &RenderArgs, camera: &str) -> Value {
    let stem = Path::new(camera)
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".shots.ron"))
        .filter(|stem| regia_agent::render_job::is_valid_name(stem))
        .unwrap_or(DEFAULT_NAME);
    let mut request = json!({
        "camera": camera,
        "name": stem,
        "output": {
            "width": args.width,
            "height": args.height,
            "fps": args.fps,
            "format": args.format,
        },
    });
    if args.start > 0 {
        request["start"] = json!(args.start);
    }
    if let Some(end) = args.end {
        request["end"] = json!(end);
    }
    if let Some(out) = &args.out_dir {
        request["out"] = json!(out.display().to_string());
    }
    request
}

fn render_once(args: &RenderArgs) -> Result<u8> {
    let root = project_root(args)?;
    let checked = request_of(args, &root).and_then(|request| {
        let prepared = prepare(&root, &request)?;
        Ok((request, prepared))
    });
    let (request, prepared) = match checked {
        Ok(checked) => checked,
        Err(refusal) => {
            eprintln!("error: {refusal}");
            return Ok(EXIT_REFUSED);
        }
    };
    if args.dry_run {
        let plan = json!({
            "scene": request.scene,
            "name": request.name,
            "out": request.out,
            "frames": prepared.frames,
            "output": request.output,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&plan).context("cannot serialize the plan")?
        );
        return Ok(EXIT_DONE);
    }
    let total = prepared.frames;
    let mut reported = 0;
    let outcome = render(&root, &prepared, args.job_timeout_s, None, |frame| {
        if frame >= reported + (total / 20).max(1) {
            eprintln!("  {frame}/{total} frames");
            reported = frame;
        }
    });
    Ok(match outcome {
        RenderOutcome::Done { files, .. } => {
            // The manifest is the last file.
            match files.last() {
                Some(manifest) => println!("{}", manifest.path.display()),
                None => eprintln!("warning: the render wrote no manifest"),
            }
            EXIT_DONE
        }
        RenderOutcome::Failed { code, message } => {
            eprintln!("error: {message} ({code})");
            EXIT_FAILED
        }
        RenderOutcome::Cancelled { frames } => {
            eprintln!("error: cancelled after {frames} of {total} frames");
            EXIT_CANCELLED
        }
    })
}

fn failed(code: &str, message: impl Into<String>) -> RenderOutcome {
    RenderOutcome::Failed {
        code: code.to_string(),
        message: message.into(),
    }
}

/// Renders `prepared` in a fresh app. `on_frame` gets the frames delivered so far.
fn render(
    root: &Path,
    prepared: &PreparedRender,
    timeout_s: u64,
    cancel: Option<&AtomicBool>,
    mut on_frame: impl FnMut(u64),
) -> RenderOutcome {
    let mut app = match scene_app(root, prepared) {
        Ok(app) => app,
        Err(outcome) => return outcome,
    };
    let started = render_out_host::scene_job(app.world_mut(), prepared);
    let out = prepared.job.out.clone();
    match drive_job(&mut app, started, out, timeout_s, cancel, |frames, _| {
        on_frame(frames)
    }) {
        JobOutcome::Done { frames, manifest, .. } => RenderOutcome::Done {
            frames,
            files: manifest.map_or_else(Vec::new, |manifest| {
                rendered_files(root, &prepared.out_dir, &manifest)
            }),
        },
        JobOutcome::Failed { code, message } => RenderOutcome::Failed { code, message },
        JobOutcome::Cancelled { frames } => RenderOutcome::Cancelled { frames },
    }
}

/// An app with the scene of `prepared` open, its meshes resolved and a camera to drive. What the
/// scene names and cannot be loaded ends the render: a picture with a hole in it is worse than an
/// error.
fn scene_app(root: &Path, prepared: &PreparedRender) -> Result<App, RenderOutcome> {
    let Some(scene) = &prepared.scene else {
        return Err(failed("scene_render_invalid", "the request names no scene"));
    };
    let mut app = headless_base_app(root);
    app.finish_plugins();
    app.update();
    if app
        .world()
        .get_resource::<regia_render::runtime::RuntimeRenderer>()
        .is_none()
    {
        return Err(failed(
            "render_no_gpu",
            "no graphics adapter: a scene render needs a GPU or a software Vulkan driver",
        ));
    }
    let world = app.world_mut();
    let report = regia_framework::level_assets::load_level_source(world, scene)
        .map_err(|e| failed("scene_load_failed", e.to_string()))?;
    if !report.missing.is_empty() {
        return Err(failed(
            "scene_missing_assets",
            format!(
                "the scene names what the project does not have: {}",
                report.missing.join(", ")
            ),
        ));
    }
    let level = report
        .level
        .ok_or_else(|| failed("scene_load_failed", "the scene file holds no level"))?;
    regia_scene::level::open_level(world, level, LoadMode::Replace)
        .map_err(|e| failed("scene_load_failed", e.to_string()))?;
    ensure_camera(world);
    // One update more than the level needs, so what it places is spawned before meshes resolve.
    let mut active = false;
    for _ in 0..LEVEL_UPDATES {
        app.update();
        if active {
            break;
        }
        active = app
            .world()
            .get_resource::<LevelManager>()
            .is_some_and(|levels| levels.state(level) == Some(LevelState::Active));
    }
    if !active {
        return Err(failed("scene_load_failed", "the scene did not finish loading"));
    }
    crate::commands::scene_meshes::resolve(app.world_mut(), root).map_err(|e| failed(e.code, e.message))?;
    app.update();
    Ok(app)
}

fn serve(args: &RenderArgs, addr: SocketAddr) -> Result<u8> {
    let options = &args.scene_render;
    // Refused before the token file is written, so a refused launch leaves nothing behind.
    if !addr.ip().is_loopback() && !options.allow_remote {
        eprintln!(
            "error: {}",
            regia_agent::render_http::RenderHttpError::NotLoopback(addr)
        );
        return Ok(EXIT_REFUSED);
    }
    let root = project_root(args)?;
    let agent_dir = regia_agent::endpoint::agent_dir(&root);
    let (token, token_path) =
        crate::commands::mcp_http::launch_token(&agent_dir, TOKEN_FILE, options.token_file.as_deref())?;
    let mut config = RenderHttpConfig::new(root.clone(), token);
    config.addr = addr;
    config.allow_remote = options.allow_remote;
    config.allowed_origins = options
        .allow_origin
        .iter()
        .map(|origin| origin.trim_end_matches('/').to_ascii_lowercase())
        .collect();
    if let Some(max_body) = options.max_body {
        config.max_body = max_body;
    }
    let server = RenderHttpServer::bind(config)?;
    let loopback = server.addr().ip().is_loopback();
    let advert = json!({
        "url": server.url(),
        "token_file": token_path.display().to_string(),
        "pid": std::process::id(),
        "loopback": loopback,
    });
    std::fs::create_dir_all(&agent_dir).with_context(|| format!("cannot create {}", agent_dir.display()))?;
    let advert_path = agent_dir.join(ADVERT_FILE);
    regia_agent::endpoint::write_owner_only(
        &agent_dir,
        ADVERT_FILE,
        serde_json::to_string_pretty(&advert)?.as_bytes(),
    )
    .with_context(|| format!("cannot write {}", advert_path.display()))?;
    if !loopback {
        eprintln!(
            "warning: {} is reachable from the network; only the token guards it",
            server.addr()
        );
    }
    eprintln!(
        "regia render: scene renders on {} (token: {}; advertised in {})",
        server.url(),
        token_path.display(),
        advert_path.display()
    );
    while let Some(queued) = server.board().next() {
        // The project can have changed since the request was accepted.
        let outcome = match prepare(&root, queued.request()) {
            Ok(prepared) => render(
                &root,
                &prepared,
                args.job_timeout_s,
                Some(queued.cancel_flag()),
                |frame| queued.progress(frame),
            ),
            Err(refusal) => failed(refusal.code, refusal.message),
        };
        match &outcome {
            RenderOutcome::Done { frames, .. } => eprintln!("render {}: {frames} frames", queued.id()),
            RenderOutcome::Failed { code, message } => {
                eprintln!("render {}: failed: {message} ({code})", queued.id());
            }
            RenderOutcome::Cancelled { frames } => {
                eprintln!("render {}: cancelled after {frames} frames", queued.id());
            }
        }
        queued.finish(outcome);
    }
    Ok(EXIT_DONE)
}
