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
    ready: Option<(RuntimeRenderer, Option<regia_vfx::runtime::PrewarmedVfxRuntime>)>,
    /// The last warm for [`Self::device`] was used up (a session took or missed it) or failed
    /// before a session asked: a failed warm is not retried until the next session start.
    spent: bool,
    status: PlayWarmStatus,
}

fn slot() -> &'static (Mutex<Slot>, Condvar) {
    static SLOT: std::sync::OnceLock<(Mutex<Slot>, Condvar)> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| (Mutex::new(Slot::default()), Condvar::new()))
}

fn lock() -> std::sync::MutexGuard<'static, Slot> {
    slot().0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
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
    if world
        .get_resource::<crate::pie::PieStatus>()
        .is_some_and(|status| status.mode.is_some())
    {
        return;
    }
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
    slot.running = false;
    if slot.device == Some(device) {
        slot.status.state = if ready.is_some() {
            PlayWarmState::Ready
        } else {
            PlayWarmState::Idle
        };
        slot.ready = ready;
    }
    slot.status.last_ms = Some(ms);
    slot.status.last_pipelines = Some(pipelines);
    slot.status.last_error = error;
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

/// Blocks until no warm runs (for the agent's waits and tests; never call it from a UI frame).
pub fn wait_idle() {
    let (mutex, changed) = slot();
    let mut slot = mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    while slot.running || slot.decal_running > 0 {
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
    use super::warm_components;
    use std::cell::Cell;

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
}
