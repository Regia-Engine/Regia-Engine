// SPDX-License-Identifier: MPL-2.0
//! The play session's runtime renderer, warmed off the UI thread for the first play frame.
//!
//! Every play session draws through its own [`RuntimeRenderer`] (`crate::pie`). With one player in
//! a level without a camera, and in Simulate, the viewport looks through the editor camera: the
//! editor look, an LDR forward pass with no post stack, the backdrop sky and proxy cubes.
//! Split-screen players (PIE's stand-in cameras) and a level's own camera are game cameras: the
//! game's post stack over an HDR forward pass, a second forward pipeline set. A fresh renderer
//! compiled the set its first frame met on the UI thread: about 20 pipelines for the editor look,
//! and `menu:Play/Players/2 players` took 18.6-23.8 s on an RTX 5080 in `editor-smoke` for the
//! game camera's set.
//!
//! Now, once the edit world has a render device and no play session runs, [`tick`] extracts the
//! edit world's frame and builds the two pictures a play pane draws first: through a stand-in game
//! camera (the editor camera's eye, the post a plain game camera gets, the viewport's quality
//! preset) and through the editor camera with the pane's editor look
//! (`crate::render::editor_look_frame`). It warms a [`RuntimeRenderer`] with both on a
//! registered GPU worker thread (`regia-play-warm`): the whole-pane and the split-screen draws a
//! possessed pane makes and the editor-look pane draw, nothing else. The next play session adopts
//! that renderer ([`take`]) instead of a fresh one, so its first frame creates no forward set on
//! the UI thread whichever camera it looks through; the warm after it is armed when the session
//! ends. While the warm runs it also fills the driver's pipeline cache, so a session that starts
//! before it ends compiles less on its first frame. A session that starts before the warm is done
//! takes a fresh renderer, exactly as before. The same warm builds the decal receiver's pipelines,
//! which every renderer on the device shares, so the first frame that draws a new decal (Create ▸
//! Decal, in the edit world or in play) compiles none of them. Nothing here changes what a frame
//! draws.

use std::sync::{Condvar, Mutex};
use std::time::Instant;

use regia_ecs::prelude::*;
use regia_render::{ExtractedFrame, PostSettings, RenderDevice, RuntimeRenderer};

use crate::render::EditorLookFrame;
use crate::views::{ViewCamera, ViewKind, ViewportLayout};

/// The colour format the viewport's play pictures are drawn in (`render_pane_core`'s offscreen
/// targets and the split-screen composite).
const WARM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// What the warm is doing ([`PlayWarmStatus::state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayWarmState {
    /// No warm has started (no render device yet, or a session runs).
    #[default]
    Idle,
    /// A renderer is being warmed on the `regia-play-warm` thread.
    Warming,
    /// A warmed renderer waits for the next play session.
    Ready,
}

impl PlayWarmState {
    /// The protocol name: `idle`, `warming` or `ready`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Warming => "warming",
            Self::Ready => "ready",
        }
    }
}

/// The warm's counters, for the agent surface (`editor.play_state` `play_renderer`) and tests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlayWarmStatus {
    /// What the warm is doing now.
    pub state: PlayWarmState,
    /// Warms started since the editor started.
    pub warms: u64,
    /// Play sessions that adopted a warmed renderer.
    pub adopted: u64,
    /// Play sessions that started with a fresh renderer (no warmed one was ready).
    pub fresh: u64,
    /// The last finished warm's wall time on its thread, milliseconds.
    pub last_ms: Option<f32>,
    /// Pipelines the last finished warm created.
    pub last_pipelines: Option<u64>,
    /// The last warm's error, if it failed (the next session then takes a fresh renderer).
    pub last_error: Option<String>,
}

/// Status of the edit world's background main-viewport pipeline warm (KIF-1153, KIF-1154).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MainViewportWarmStatus {
    /// What the main-viewport warm is doing now.
    pub state: PlayWarmState,
    /// Main-viewport warms started since the editor started.
    pub warms: u64,
    /// Edit worlds that adopted a warmed main-viewport renderer.
    pub adopted: u64,
    /// Wall time of the last finished main-viewport warm, milliseconds.
    pub last_ms: Option<f32>,
    /// Pipelines compiled by the last finished main-viewport warm.
    pub last_pipelines: Option<u64>,
    /// Error from the last main-viewport warm, if any.
    pub last_error: Option<String>,
}

/// Per-world marker recording that this world's [`RuntimeRenderer`] has already adopted (or
/// fallen back after a failed) main-viewport warm for `(device_id, shader_epoch)`.
#[derive(Resource, Clone, Copy, PartialEq, Eq)]
struct MainViewportAdopted {
    device_id: u64,
    shader_epoch: u64,
}

/// Per-world record of which render device and VFX context have already started background decal
/// pipeline warming (ADR-13683).
#[derive(Resource, Default)]
struct DecalWarmState {
    device: Option<u64>,
    vfx_warmed: bool,
}

/// The process's warm: the ready renderer (with its device id) and the counters.
#[derive(Default)]
struct Slot {
    /// The device id the running or ready warm belongs to.
    device: Option<u64>,
    running: bool,
    /// Active background decal-and-VFX warm workers (waited for by [`wait_idle`]).
    decal_running: usize,
    /// Play and viewport warm threads that have not ended, the ones a newer warm replaced included:
    /// they still use their device.
    threads: usize,
    ready: Option<(RuntimeRenderer, Option<regia_vfx::runtime::PrewarmedVfxRuntime>)>,
    /// The last warm for [`Self::device`] was used up (a session took or missed it) or failed
    /// before a session asked: a failed warm is not retried until the next session start.
    spent: bool,
    status: PlayWarmStatus,
    /// Main-viewport warm key: `(device_id, shader_epoch)`.
    viewport_key: Option<(u64, u64)>,
    viewport_running: bool,
    viewport_ready: Option<regia_render::FrameRenderer>,
    viewport_failed: bool,
    viewport_status: MainViewportWarmStatus,
}

fn slot() -> &'static (Mutex<Slot>, Condvar) {
    static SLOT: std::sync::OnceLock<(Mutex<Slot>, Condvar)> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| (Mutex::new(Slot::default()), Condvar::new()))
}

fn lock() -> std::sync::MutexGuard<'static, Slot> {
    slot().0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Ensures `world` holds a started [`regia_render::PipelineWarmQueue`] matching `device` and
/// registers the editor's pane colour format (`Rgba8Unorm`) so `VfxRuntimePlugin` and render-core
/// warm jobs build off the UI thread instead of blocking the first frame (KIF-1153).
pub fn ensure_warm_queue(world: &mut World, device: &RenderDevice) -> regia_render::PipelineWarmQueue {
    regia_render::pipeline_warm::register_warm_target(WARM_FORMAT, 1);
    if let Some(existing) = world
        .get_resource::<regia_render::PipelineWarmQueue>()
        .filter(|q| {
            q.is_started()
                && !q.is_shutting_down()
                && q.live_workers() > 0
                && q.device_id() == Some(device.device_id())
        })
        .cloned()
    {
        return existing;
    }
    let threads = regia_render::boot_threads().clamp(1, 4);
    let queue = regia_render::PipelineWarmQueue::new(threads);
    queue.start(device);
    world.insert_resource(queue.clone());
    queue
}

/// `PreUpdate` system: installs a started [`regia_render::PipelineWarmQueue`] whenever a
/// [`RenderDevice`] is present so `VfxRuntimePlugin` in `Update` always builds its VFX context
/// off the UI thread.
pub fn ensure_warm_queue_system(world: &mut World) {
    if let Some(device) = world.get_resource::<RenderDevice>().cloned() {
        let _ = ensure_warm_queue(world, &device);
    }
}

/// Adopts a finished background main-viewport warm into `world`'s [`RuntimeRenderer`], or starts
/// one on `regia-viewport-warm` when none has run for `(device, shader_epoch)` yet (KIF-1154).
///
/// Returns `true` when the edit viewport is ready to draw without compiling pipelines on the UI
/// thread, or `false` while the background warm is still running (the viewport shows a
/// placeholder and requests a repaint).
pub fn prepare_main_viewport(world: &mut World, device: &RenderDevice) -> bool {
    if !world.contains_resource::<RuntimeRenderer>() {
        return true;
    }
    let _ = ensure_warm_queue(world, device);
    let id = device.device_id();
    let epoch = regia_render::shader_reload::shader_epoch();
    if world
        .get_resource::<MainViewportAdopted>()
        .is_some_and(|adopted| adopted.device_id == id && adopted.shader_epoch == epoch)
    {
        return true;
    }
    let action = {
        let mut slot = lock();
        let same = slot.viewport_key == Some((id, epoch));
        if same && let Some(warmed) = slot.viewport_ready.take() {
            slot.viewport_status.state = PlayWarmState::Idle;
            slot.viewport_status.adopted += 1;
            // Re-keep a ready copy? Once adopted into the edit world's RuntimeRenderer,
            // MainViewportAdopted marks this world ready; another world on the same device can
            // warm again quickly from the driver cache.
            slot.viewport_key = None;
            MainViewportAction::Adopt(Box::new(warmed))
        } else if same && slot.viewport_running {
            MainViewportAction::Warming
        } else if same && slot.viewport_failed {
            MainViewportAction::Fallback
        } else {
            slot.viewport_ready = None;
            slot.viewport_key = Some((id, epoch));
            slot.viewport_running = true;
            slot.threads += 1;
            slot.viewport_failed = false;
            slot.viewport_status.state = PlayWarmState::Warming;
            slot.viewport_status.warms += 1;
            MainViewportAction::Start
        }
    };
    match action {
        MainViewportAction::Adopt(mut warmed) => {
            if let Some(mut runtime) = world.get_resource_mut::<RuntimeRenderer>() {
                let _ = runtime.0.adopt_warm_pipelines(&mut warmed);
            }
            drop(warmed);
            world.insert_resource(MainViewportAdopted {
                device_id: id,
                shader_epoch: epoch,
            });
            true
        }
        MainViewportAction::Warming => false,
        MainViewportAction::Fallback => {
            world.insert_resource(MainViewportAdopted {
                device_id: id,
                shader_epoch: epoch,
            });
            true
        }
        MainViewportAction::Start => {
            let _span = tracing::info_span!(target: "regia_editor", "viewport_warm_extract").entered();
            let (_, look) = warm_frames(world);
            let device = device.clone();
            let spawned = regia_platform::GpuWorkerBuilder::new("regia-viewport-warm")
                .spawn(move |_| run_main_viewport(&device, epoch, &look));
            if let Err(err) = spawned {
                tracing::warn!(target: "regia_editor", "the main viewport warm did not start: {err}");
                finish_main_viewport(id, epoch, None, Some(err.to_string()), 0.0, 0);
                world.insert_resource(MainViewportAdopted {
                    device_id: id,
                    shader_epoch: epoch,
                });
                return true;
            }
            false
        }
    }
}

enum MainViewportAction {
    Adopt(Box<regia_render::FrameRenderer>),
    Warming,
    Fallback,
    Start,
}

fn run_main_viewport(device: &RenderDevice, epoch: u64, look: &EditorLookFrame) {
    let _span = tracing::info_span!(target: "regia_editor", "viewport_warm").entered();
    let started = Instant::now();
    let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let mut renderer = regia_render::FrameRenderer::new();
    let result = (|| -> Result<(), regia_render::RenderError> {
        let _blocking = regia_render::pipeline_warm::blocking_scope();
        regia_render::pipeline_warm::warm_decal_receiver(device)?;
        crate::picking::prewarm(device);
        for _ in 0..2 {
            crate::render::draw_editor_look(device, &mut renderer, look, WARM_SIZE[0], WARM_SIZE[1])?;
        }
        renderer.prewarm_decals(device)?;
        renderer.settle_material_graphs();
        renderer.camera_cut();
        device.wait_idle()
    })();
    let ms = started.elapsed().as_secs_f32() * 1000.0;
    let pipelines = regia_render::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before);
    match result {
        Ok(()) => {
            tracing::info!(
                target: "regia_editor",
                "main viewport warmed off the UI thread: {pipelines} pipelines in {ms:.0} ms"
            );
            finish_main_viewport(device.device_id(), epoch, Some(renderer), None, ms, pipelines);
        }
        Err(err) => {
            tracing::warn!(target: "regia_editor", "the main viewport warm failed: {err}");
            finish_main_viewport(
                device.device_id(),
                epoch,
                None,
                Some(err.to_string()),
                ms,
                pipelines,
            );
        }
    }
}

fn finish_main_viewport(
    device: u64,
    epoch: u64,
    renderer: Option<regia_render::FrameRenderer>,
    error: Option<String>,
    ms: f32,
    pipelines: u64,
) {
    let (mutex, changed) = slot();
    let mut slot = mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    slot.threads = slot.threads.saturating_sub(1);
    // A warm that a newer shader epoch or another device replaced says nothing about the current one.
    if slot.viewport_key == Some((device, epoch)) {
        slot.viewport_running = false;
        slot.viewport_status.state = if renderer.is_some() {
            PlayWarmState::Ready
        } else {
            PlayWarmState::Idle
        };
        slot.viewport_failed = renderer.is_none();
        slot.viewport_ready = renderer;
        slot.viewport_status.last_ms = Some(ms);
        slot.viewport_status.last_pipelines = Some(pipelines);
        slot.viewport_status.last_error = error;
    }
    drop(slot);
    changed.notify_all();
}

/// The main-viewport warm's state and counters now.
#[must_use]
pub fn main_viewport_status() -> MainViewportWarmStatus {
    lock().viewport_status.clone()
}

/// Once per edit frame (the editor's `Update`, windowed and headless): starts a warm when the edit
/// world has a render device and a [`RuntimeRenderer`] (play draws through one), no play session
/// runs, and no warm for this device is running or ready. The extraction runs here, on the
/// calling thread (a few milliseconds); the warm itself runs on `regia-play-warm`.
pub fn tick(world: &mut World) {
    if !world.contains_resource::<RuntimeRenderer>() {
        return;
    }
    let Some(device) = world.get_resource::<RenderDevice>().cloned() else {
        return;
    };
    let _ = ensure_warm_queue(world, &device);
    if world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|status| status.mode.is_some())
    {
        return;
    }
    let _ = prepare_main_viewport(world, &device);
    tick_decals(world, &device);
    let id = device.device_id();
    {
        let mut slot = lock();
        let same = slot.device == Some(id);
        // Running, waiting for a session, or failed since the last session: nothing to start.
        if same && (slot.running || slot.ready.is_some() || !slot.spent) {
            return;
        }
        // A renderer warmed on another device is no use to this one.
        slot.ready = None;
        slot.device = Some(id);
        slot.running = true;
        slot.threads += 1;
        slot.spent = false;
        slot.status.state = PlayWarmState::Warming;
        slot.status.warms += 1;
    }
    let _span = tracing::info_span!(target: "regia_editor", "play_warm_extract").entered();
    let vfx_profile = world
        .get_resource::<regia_vfx::VfxSettings>()
        .map_or_else(|| regia_vfx::VfxSettings::default().profile, |s| s.profile);
    let (frame, look) = warm_frames(world);
    let spawned = regia_platform::GpuWorkerBuilder::new("regia-play-warm")
        .spawn(move |_| run(&device, vfx_profile, &frame, &look));
    if let Err(err) = spawned {
        tracing::warn!(target: "regia_editor", "the play renderer warm did not start: {err}");
        finish(id, None, Some(err.to_string()), 0.0, 0);
    }
}

/// The warm itself, on the `regia-play-warm` thread.
fn run(
    device: &RenderDevice,
    vfx_profile: regia_vfx::VfxProfile,
    frame: &ExtractedFrame,
    look: &EditorLookFrame,
) {
    let _span = tracing::info_span!(target: "regia_editor", "play_warm").entered();
    let started = Instant::now();
    let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
    let mut renderer = RuntimeRenderer::default();
    // Pre-warm the play world's VFX, precipitation, and ambient-life pipelines off the UI thread
    // so `start_play_with` and the first play frame compile none on the UI thread.
    let vfx_formats = regia_vfx::VfxGpu::warm_formats(WARM_FORMAT);
    let prewarmed_vfx = match regia_vfx::runtime::prewarm_runtime(device, vfx_profile, &vfx_formats) {
        Ok(vfx) => vfx,
        Err(err) => {
            tracing::warn!(target: "regia_editor", "play VFX warm failed: {err}");
            None
        }
    };
    // The decal receiver's pipelines are device-wide: Create ▸ Decal's first edit or play frame
    // then finds them built. A cached failure keeps this warm from reporting ready.
    let result = warm_components(
        || regia_render::pipeline_warm::warm_decal_receiver(device),
        || warm_views(device, &mut renderer.0, frame, look),
    );
    let ms = started.elapsed().as_secs_f32() * 1000.0;
    let pipelines = regia_render::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before);
    match result {
        Ok(()) => {
            tracing::info!(
                target: "regia_editor",
                "play renderer warmed for the game and editor cameras: {pipelines} pipelines in {ms:.0} ms"
            );
            finish(
                device.device_id(),
                Some((renderer, prewarmed_vfx)),
                None,
                ms,
                pipelines,
            );
        }
        Err(err) => {
            // The next session takes a fresh renderer and builds what it draws, as before.
            tracing::warn!(target: "regia_editor", "the play renderer warm failed: {err}");
            finish(device.device_id(), None, Some(err.to_string()), ms, pipelines);
        }
    }
}

fn warm_components<E>(
    receiver: impl FnOnce() -> Result<(), E>,
    views: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    receiver()?;
    views()
}

/// The warm's picture size: pipelines do not depend on it, and the play frame allocates its own
/// targets at the pane's size (cheap next to a compile).
const WARM_SIZE: [u32; 2] = [256, 144];

/// Draws `frame`'s game camera the two ways a possessed pane draws a play world
/// (`crate::render`): the whole pane (one player, a level's or game's camera) and two side-by-side
/// split-screen views composited into one target, then `look`, the editor-camera pane, each twice
/// (the passes that need a temporal history are built by the second), with the renderer state the
/// pane installs. Only what those frames draw is built, nothing a full game warm adds for later
/// (`FrameRenderer::warm_extracted` also builds probe captures, mid-play effects and level graphs:
/// 43 s instead of the frames' own pipelines on an RTX 5080 in `editor-smoke`).
fn warm_views(
    device: &RenderDevice,
    renderer: &mut regia_render::FrameRenderer,
    frame: &ExtractedFrame,
    look: &EditorLookFrame,
) -> Result<(), regia_render::RenderError> {
    // Deferred variants the frames meet are built here, not left for the play frame.
    let _blocking = regia_render::pipeline_warm::blocking_scope();
    renderer.set_outdoor(frame.outdoor.clone());
    renderer.set_interior_scene(frame.enclosure.clone());
    renderer.set_morph_instances(&frame.morphs);
    renderer.set_lights_views(&frame.lights_views);
    renderer.set_mask_decals(&frame.mask_decals);
    renderer.set_weathering(&frame.weathering);
    let mut split = frame.clone();
    let [width, height] = WARM_SIZE;
    let Some(view) = frame.views.first() else {
        return Ok(());
    };
    let halves = [[0.0, 0.0, 0.5, 1.0], [0.5, 0.0, 0.5, 1.0]];
    split.views = [(0, halves[0]), (1, halves[1])]
        .into_iter()
        .map(|(order, viewport)| regia_render::ExtractedView {
            viewport,
            order,
            clear: order == 0,
            ..view.clone()
        })
        .collect();
    for _ in 0..2 {
        let scene = frame.frame_scene(0, width, height);
        renderer.begin_offscreen_live(device, &scene, WARM_FORMAT)?;
        crate::render::render_split_views(device, renderer, &split, &halves, width, height)?;
    }
    for _ in 0..2 {
        crate::render::draw_editor_look(device, renderer, look, width, height)?;
    }
    crate::picking::prewarm(device);
    renderer.prewarm_decals(device)?;
    renderer.settle_material_graphs();
    // The first play frame starts without the warm frames' history, like a fresh renderer's.
    renderer.camera_cut();
    device.wait_idle()
}

/// Whether a session started with `options` looks through a game camera in a possessed pane (else
/// through the editor camera): Play (Simulate keeps the editor camera) with split-screen players,
/// a game crate (which may spawn its own camera), or a window camera in the level. The warm covers
/// both looks; `crate::pie` reports which one a session's first frame draws.
#[must_use]
pub fn session_looks_through_game_camera(
    world: &mut World,
    options: &crate::pie::PlayOptions,
    game: bool,
) -> bool {
    if options.kind != crate::pie::PlayKind::Play {
        return false;
    }
    options.players > 1
        || game
        || world
            .query::<&regia_render::Camera>()
            .iter(world)
            .any(|camera| matches!(camera.target, regia_render::RenderTarget::Window))
}

fn finish(
    device: u64,
    ready: Option<(RuntimeRenderer, Option<regia_vfx::runtime::PrewarmedVfxRuntime>)>,
    error: Option<String>,
    ms: f32,
    pipelines: u64,
) {
    let (mutex, changed) = slot();
    let mut slot = mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    slot.threads = slot.threads.saturating_sub(1);
    // A warm of a device the editor no longer draws with says nothing about the current one.
    if slot.device == Some(device) {
        slot.running = false;
        slot.status.state = if ready.is_some() {
            PlayWarmState::Ready
        } else {
            PlayWarmState::Idle
        };
        slot.ready = ready;
        slot.status.last_ms = Some(ms);
        slot.status.last_pipelines = Some(pipelines);
        slot.status.last_error = error;
    }
    drop(slot);
    changed.notify_all();
}

/// The warmed renderer for a play session on `device`, once; `None` (counted as a fresh start)
/// while the warm runs, after it failed, or for another device.
#[must_use]
pub fn take(device: &RenderDevice) -> Option<RuntimeRenderer> {
    take_with_vfx(device).map(|(renderer, _)| renderer)
}

/// The warmed renderer and pre-warmed VFX runtime for a play session on `device`, once; `None`
/// (counted as a fresh start) while the warm runs, after it failed, or for another device.
/// `crate::pie` calls it when it builds the play world.
#[must_use]
pub(crate) fn take_with_vfx(
    device: &RenderDevice,
) -> Option<(RuntimeRenderer, Option<regia_vfx::runtime::PrewarmedVfxRuntime>)> {
    let mut slot = lock();
    let ready = if slot.device == Some(device.device_id()) {
        slot.ready.take()
    } else {
        None
    };
    // The next edit frame with no session warms again (a failed warm, too).
    slot.spent = true;
    if ready.is_some() {
        slot.status.adopted += 1;
        slot.status.state = PlayWarmState::Idle;
    } else {
        slot.status.fresh += 1;
    }
    ready
}

/// The warm's state and counters now.
#[must_use]
pub fn status() -> PlayWarmStatus {
    lock().status.clone()
}

/// Starts a short background warm for the edit viewport's decal-receiver and VFX pipelines so
/// creating the first decal in a level compiles nothing on the UI thread (ADR-13683).
fn tick_decals(world: &mut World, device: &RenderDevice) {
    let id = device.device_id();
    let has_vfx = world.contains_resource::<regia_vfx::runtime::VfxGpuHandle>();
    let (need_receiver, need_vfx) = match world.get_resource::<DecalWarmState>() {
        Some(state) if state.device == Some(id) => (false, has_vfx && !state.vfx_warmed),
        _ => (true, has_vfx),
    };
    if !need_receiver && !need_vfx {
        return;
    }
    let vfx_job = if need_vfx {
        world
            .get_resource::<regia_vfx::runtime::VfxGpuHandle>()
            .map(|handle| handle.warm_job(regia_vfx::VfxGpu::warm_formats(WARM_FORMAT)))
    } else {
        None
    };
    world.insert_resource(DecalWarmState {
        device: Some(id),
        vfx_warmed: has_vfx,
    });
    {
        let mut slot = lock();
        slot.decal_running += 1;
    }
    let device = device.clone();
    let spawned = regia_platform::GpuWorkerBuilder::new("regia-decal-warm").spawn(move |_| {
        let _span = tracing::info_span!(target: "regia_editor", "decal_warm").entered();
        if need_receiver {
            let mut renderer = regia_render::FrameRenderer::default();
            if let Err(err) = renderer.prewarm_decals(&device) {
                tracing::warn!(target: "regia_editor", "decal receiver warm failed: {err}");
            }
        }
        if let Some(job) = vfx_job
            && let Err(err) = job(&device)
        {
            tracing::warn!(target: "regia_editor", "vfx decal warm failed: {err}");
        }
        let (mutex, changed) = slot();
        let mut slot = mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.decal_running = slot.decal_running.saturating_sub(1);
        drop(slot);
        changed.notify_all();
    });
    if let Err(err) = spawned {
        tracing::warn!(target: "regia_editor", "the decal warm worker did not start: {err}");
        let (mutex, changed) = slot();
        let mut slot = mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.decal_running = slot.decal_running.saturating_sub(1);
        drop(slot);
        changed.notify_all();
    }
}

/// Blocks until no warm runs (for the agent's waits, a rehearsed device loss and tests; never call it
/// from a UI frame that goes on).
pub fn wait_idle() {
    let (mutex, changed) = slot();
    let mut slot = mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    while slot.threads > 0 || slot.decal_running > 0 {
        slot = changed
            .wait(slot)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

/// The edit world's frame drawn the two ways a play pane starts: as a possessed viewport would
/// draw it through a plain game camera at the editor camera's place (one full window view with the
/// post a game camera gets, and the quality `crate::render` gives a possessed pane), and as pane 0
/// draws it through the editor camera (`crate::render::editor_look_frame`). One extraction.
fn warm_frames(world: &mut World) -> (ExtractedFrame, EditorLookFrame) {
    let layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    let camera = world
        .get_resource::<crate::viewport::EditorCamera>()
        .cloned()
        .unwrap_or_default();
    let mut frame = crate::render::extract(world);
    let look = crate::render::editor_look_frame(world, frame.clone(), &layout, &camera);
    let view = ViewCamera::of(ViewKind::Perspective, &camera);
    frame.views = vec![regia_render::ExtractedView {
        camera: regia_render::ExtractedCamera {
            eye: view.eye.to_array(),
            target: view.target.to_array(),
            up: [0.0, 1.0, 0.0],
            fov_y: view.fov_y,
            near: view.near,
            far: view.far,
        },
        viewport: [0.0, 0.0, 1.0, 1.0],
        order: 0,
        clear: true,
        target: regia_render::ExtractedTarget::Window,
        layer_mask: u32::MAX,
        post: game_camera_post(world),
    }];
    frame.quality = crate::render::possessed_frame_quality(world, &layout, 0);
    (frame, look)
}

/// The post settings the runtime extraction gives a window camera with no lens, lens effects or
/// post volume: the project's render settings, the level's look and colour table, and the
/// profile's lens-effect gate.
fn game_camera_post(world: &World) -> PostSettings {
    let settings = world
        .get_resource::<regia_render::RenderSettings>()
        .cloned()
        .unwrap_or_default();
    let mut post = settings.resolve_post();
    if let Some(level) = world.get_resource::<regia_scene::level::LevelSettings>() {
        regia_render::apply_level_look(&mut post, &level.look);
    }
    if let Some(lut) = world
        .get_resource::<regia_render::LevelColorLut>()
        .and_then(|l| l.lut.clone())
    {
        post.lut = Some(lut);
    }
    regia_render::gate_lens_effects(&mut post, &settings.profile);
    regia_render::gate_local_tone(&mut post, &settings.profile);
    post
}

#[cfg(test)]
mod tests {
    use super::{ExtractedFrame, RenderDevice, RuntimeRenderer, ViewKind, ViewportLayout, warm_components};
    use std::cell::Cell;
    use std::sync::Mutex;

    /// Held for the whole body of the two tests that drive the process-global `play_warm` slot. Each
    /// needs a cold device of its own instead of the shared one, so no two such
    /// devices are created or dropped at the same time (ADR-1439).
    static SERIAL_GPU: Mutex<()> = Mutex::new(());

    /// A main-viewport warm that ends after its shader epoch passed touches nothing of the warm that
    /// replaced it: not its running flag (a third warm would start) and not what the status shows.
    #[test]
    fn a_stale_viewport_warm_leaves_the_newer_one_running() {
        let _guard = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (device, epoch) = (u64::MAX, 7);
        let before = std::mem::take(&mut *super::lock());
        {
            let mut slot = super::lock();
            slot.viewport_key = Some((device, epoch + 1));
            slot.viewport_running = true;
            slot.threads = 2;
            slot.viewport_status.state = super::PlayWarmState::Warming;
            slot.viewport_status.last_error = Some("newer".into());
        }
        super::finish_main_viewport(device, epoch, None, Some("old".into()), 1.0, 2);
        let stale = {
            let slot = super::lock();
            assert_eq!(slot.threads, 1, "the ended thread is not waited for");
            (
                slot.viewport_running,
                slot.viewport_failed,
                slot.viewport_status.clone(),
            )
        };
        super::finish_main_viewport(device, epoch + 1, None, Some("own".into()), 1.0, 2);
        let own = std::mem::replace(&mut *super::lock(), before);
        assert!(stale.0, "the newer warm still runs");
        assert!(!stale.1);
        assert!(matches!(stale.2.state, super::PlayWarmState::Warming));
        assert_eq!(stale.2.last_error.as_deref(), Some("newer"));
        assert_eq!(stale.2.last_ms, None);
        assert!(!own.viewport_running && own.viewport_failed && own.threads == 0);
        assert_eq!(own.viewport_status.last_error.as_deref(), Some("own"));
    }

    /// The play warm has the same rule for a warm of a device the editor no longer draws with.
    #[test]
    fn a_play_warm_of_another_device_leaves_the_current_one_running() {
        let _guard = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = std::mem::take(&mut *super::lock());
        {
            let mut slot = super::lock();
            slot.device = Some(u64::MAX);
            slot.running = true;
        }
        super::finish(u64::MAX - 1, None, Some("old".into()), 1.0, 2);
        let after = std::mem::replace(&mut *super::lock(), before);
        assert!(after.running, "the current warm still runs");
        assert_eq!(after.status.last_error, None);
    }

    #[test]
    fn receiver_warm_failure_aborts_the_camera_warm() {
        for (receiver, views, expected, expected_calls) in [
            (Err("receiver_failed"), Ok(()), Err("receiver_failed"), 0),
            (Ok(()), Err("camera_failed"), Err("camera_failed"), 1),
            (Ok(()), Ok(()), Ok(()), 1),
        ] {
            let calls = Cell::new(0);
            let result = warm_components(
                || receiver,
                || {
                    calls.set(calls.get() + 1);
                    views
                },
            );
            assert_eq!(result, expected);
            assert_eq!(calls.get(), expected_calls);
        }
    }

    fn editor_app_for_warm_test(device: RenderDevice) -> regia_app::App {
        let mut app = regia_app::App::new();
        app.add_plugins((
            regia_scene::ScenePlugin,
            regia_vfx::VfxPlugin,
            regia_vfx::VfxRuntimePlugin,
        ));
        regia_render::register_render_types(&mut app);
        crate::mesh_source::register_level_types(app.world_mut());
        app.insert_resource(device)
            .init_resource::<RuntimeRenderer>()
            .init_resource::<ExtractedFrame>()
            .init_resource::<ViewportLayout>()
            .init_resource::<crate::viewport::EditorCamera>()
            .init_resource::<crate::pie::PieStatus>()
            .init_resource::<crate::command::UndoStack>()
            .init_resource::<crate::selection::Selection>()
            .init_resource::<crate::viewport::GizmoState>()
            .init_resource::<crate::viewport::ViewportSettings>()
            .init_resource::<crate::pie::PieRequests>()
            .init_resource::<crate::prefab_edit::PrefabEditMode>()
            .insert_resource(crate::agent_ext::EditorProject { root: None })
            .add_systems(regia_app::PreUpdate, super::ensure_warm_queue_system)
            .add_systems(regia_app::Update, super::tick);
        let open = crate::level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        app
    }

    /// KIF-1153 & KIF-1154: on a fresh cold device, the editor's first UI frame (running
    /// `app.update()` + `EditorShell::ui`) must create 0 pipelines on the UI thread (no VFX
    /// context, no translucent-shadow set, no main-viewport forward pipelines), and after the
    /// background warm settles, the first live rendered viewport frame must also create 0
    /// pipelines on the UI thread.
    #[test]
    fn kib_scene_prewarm_content_kif_1153_1154_first_ui_frame_zero_pipelines() {
        let _guard = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = regia_test_utils::unique_temp_dir("kib-editor-first-ui");
        std::fs::create_dir_all(dir.join("levels")).expect("levels");
        let device = RenderDevice::headless().expect("cold headless device");
        let mut app = editor_app_for_warm_test(device.clone());
        let mut shell = crate::shell::EditorShell::new(Some(device.clone()), Some(dir.clone()));
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };

        let before_first = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        app.update();
        let mut out1 = ctx.run_ui(raw.clone(), |ui| shell.ui(ui, app.world_mut(), None));
        out1.textures_delta.clear();
        let first_frame_created =
            regia_render::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before_first);

        assert_eq!(
            first_frame_created, 0,
            "first editor UI frame compiled {first_frame_created} pipeline(s) on the UI thread"
        );

        // Wait for background warm (main viewport + play + decals + VFX queue).
        super::wait_idle();
        if let Some(queue) = app
            .world()
            .get_resource::<regia_render::PipelineWarmQueue>()
            .cloned()
        {
            assert!(
                queue.wait_tier(
                    regia_render::WarmTier::Optional,
                    std::time::Duration::from_secs(120)
                ),
                "warm queue timed out"
            );
        }

        // Next UI frame renders the live viewport: still 0 pipelines on the UI thread.
        let before_live = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        app.update();
        let mut out2 = ctx.run_ui(raw, |ui| shell.ui(ui, app.world_mut(), None));
        out2.textures_delta.clear();
        let live_frame_created =
            regia_render::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before_live);

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            live_frame_created, 0,
            "first live viewport frame after warm compiled {live_frame_created} pipeline(s) on the UI thread"
        );
    }

    /// KIF-0644: after editor warm settles, the first Play, Simulate, split-screen Play, and
    /// Create/Decal/VFX frames must compile 0 pipelines on the UI thread.
    #[test]
    fn kib_scene_prewarm_content_kif_0644_play_simulate_split_create_zero_ui_pipelines() {
        let _guard = SERIAL_GPU
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let device = RenderDevice::headless().expect("cold headless device");
        let mut app = editor_app_for_warm_test(device.clone());
        let camera = app.world().resource::<crate::viewport::EditorCamera>().clone();
        let pane_req = |ids: bool| crate::render::PaneRequest {
            pane: 0,
            kind: ViewKind::Perspective,
            camera: camera.clone(),
            width: 256,
            height: 144,
            ids,
            warm_frames: 0,
            debug_view: regia_render::DebugViewMode::Lit,
            reference: None,
        };

        let settle_warm = |app: &mut regia_app::App| {
            app.update();
            super::wait_idle();
            if let Some(queue) = app
                .world()
                .get_resource::<regia_render::PipelineWarmQueue>()
                .cloned()
            {
                assert!(
                    queue.wait_tier(
                        regia_render::WarmTier::Optional,
                        std::time::Duration::from_secs(120)
                    ),
                    "warm queue timed out"
                );
            }
            app.update();
        };

        // Warm once for the edit world and the first play session.
        settle_warm(&mut app);

        // 1. Play (1 player).
        let adopted_before = super::status().adopted;
        let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        let mut play = crate::pie::start_play_with(
            app.world_mut(),
            None,
            crate::pie::PlayOptions {
                kind: crate::pie::PlayKind::Play,
                players: 1,
                ..Default::default()
            },
        )
        .expect("start Play");
        let _ = crate::render::render_pane_gpu(&device, play.app.world_mut(), &pane_req(false))
            .expect("Play frame");
        let play_created =
            regia_render::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before);
        crate::pie::stop_play(play);
        assert_eq!(
            super::status().adopted,
            adopted_before + 1,
            "Play must adopt the warmed renderer"
        );
        assert_eq!(
            play_created, 0,
            "first Play frame compiled {play_created} pipeline(s) on the UI thread"
        );

        // Re-arm play warm for Simulate.
        settle_warm(&mut app);

        // 2. Simulate.
        let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        let mut sim = crate::pie::start_play_with(
            app.world_mut(),
            None,
            crate::pie::PlayOptions {
                kind: crate::pie::PlayKind::Simulate,
                players: 1,
                ..Default::default()
            },
        )
        .expect("start Simulate");
        let _ = crate::render::render_pane_gpu(&device, sim.app.world_mut(), &pane_req(false))
            .expect("Simulate frame");
        let sim_created =
            regia_render::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before);
        crate::pie::stop_play(sim);
        assert_eq!(
            sim_created, 0,
            "first Simulate frame compiled {sim_created} pipeline(s) on the UI thread"
        );

        // Re-arm play warm for 2-player split-screen Play.
        settle_warm(&mut app);

        // 3. Split-screen (2 players).
        let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        let mut split = crate::pie::start_play_with(
            app.world_mut(),
            None,
            crate::pie::PlayOptions {
                kind: crate::pie::PlayKind::Play,
                players: 2,
                ..Default::default()
            },
        )
        .expect("start Split-screen");
        let _ = crate::render::render_pane_gpu(&device, split.app.world_mut(), &pane_req(false))
            .expect("Split-screen frame");
        let split_created =
            regia_render::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before);
        crate::pie::stop_play(split);
        assert_eq!(
            split_created, 0,
            "first split-screen Play frame compiled {split_created} pipeline(s) on the UI thread"
        );

        // 4. Create -> Decal + Shape + VFX Emitter in edit world (with ID pass).
        settle_warm(&mut app);
        let before = regia_render::pipeline_cache::pipelines_created_on_this_thread();
        app.world_mut().spawn((
            regia_scene::prelude::Name::new("CreatedDecal"),
            regia_scene::prelude::Transform::default(),
            regia_vfx::StaticDecal::default(),
        ));
        app.world_mut().spawn((
            regia_scene::prelude::Name::new("CreatedCube"),
            regia_scene::prelude::Transform::default(),
            regia_render::MeshSource {
                mesh: "builtin:cube".into(),
                material: String::new(),
            },
        ));
        app.update();
        let _ = crate::render::render_pane_gpu(&device, app.world_mut(), &pane_req(true))
            .expect("Create/Decal/VFX frame");
        let create_created =
            regia_render::pipeline_cache::pipelines_created_on_this_thread().saturating_sub(before);
        assert_eq!(
            create_created, 0,
            "first Create/Decal/VFX draw compiled {create_created} pipeline(s) on the UI thread"
        );
    }
}
