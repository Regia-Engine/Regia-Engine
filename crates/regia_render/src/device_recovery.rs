// SPDX-License-Identifier: MPL-2.0
//! Recovery from a lost GPU device (ADR-11031): recreate the device and the window
//! surfaces instead of ending the app.
//!
//! Off by default: a lost device ends the app with a crash report and exit code 3, as before
//! (`crate::gpu_health`). A game opts in with [`DeviceRecovery::max_attempts`]. Then each loss,
//! while attempts remain, runs this instead of the exit:
//!
//! 1. [`DeviceEvent::Lost`] is sent.
//! 2. The dead device is quietened (its error and loss callbacks become no-ops: work still in
//!    flight on it fails as expected) and everything of the renderer's that holds its objects is
//!    dropped: the window surfaces and swapchains (destroyed, so each window takes the new
//!    device's swapchain; ADR-12288), frame generation's images and passes, the frame renderer (a
//!    fresh [`crate::RuntimeRenderer`]), the pipeline warm queue (shut down and replaced), the
//!    parked warm renderers, the boot splash, the upload queue, the counted-asset uploaders and
//!    the screenshot buffers. Then the loss flag clears.
//! 3. The [`DeviceRecoveryHooks`] run, in order: each drops another plugin's GPU state so it is
//!    built again on the new device (the engine's VFX and water register theirs).
//! 4. A new device and the window surfaces are created as at start-up (a windowless app gets a
//!    headless device), and the pipeline warm starts again.
//! 5. [`DeviceEvent::Recovered`] is sent, or [`DeviceEvent::Failed`] and the old exit runs when
//!    no device could be made.
//!
//! What comes back by itself: meshes and materials whose CPU data is in the world
//! (`MeshRenderer`'s `Arc<CpuMesh>`/`Arc<CpuMaterial>`, `SharedImage` with its bytes kept or a
//! reload source) upload again on their next draw. What does not: counted assets whose CPU copy
//! the asset server dropped after upload (reload them: `AssetServer::reload_id`; listed in
//! `DeviceEvent::Recovered::needs_reload`), GPU objects a game made itself (rebuild them on
//! `Recovered`), settings a host applied to the old [`crate::RuntimeRenderer`], and state a plugin
//! installed into it once without a recovery hook: re-install those on `Recovered`. The engine's
//! own once-installed renderer state has hooks (ADR-11089): local reflection captures are placed
//! again, the level's baked-GI volume and lightmap warm request are re-installed, and the
//! meshlet bridge inserts its meshlets again.
//!
//! A loss after the last attempt sends [`DeviceEvent::Failed`] and ends the app as before.

use regia_app::prelude::*;

/// How many times a lost device is recreated before the app ends with the device-lost exit.
/// Insert it before the first frame; `0` (the default) keeps the exit on the first loss.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceRecovery {
    /// Recreations allowed per run; 1 allows one recovery.
    pub max_attempts: u32,
}

/// What the device recovery did, for the game (read with a `MessageReader<DeviceEvent>`).
#[derive(Message, Clone, Debug, PartialEq, Eq)]
pub enum DeviceEvent {
    /// The device was lost and a recreation starts in this frame.
    Lost {
        /// `unknown` (the driver lost it), `destroyed` or `surface_unavailable`
        /// ([`crate::DeviceLostInfo::reason`]).
        reason: &'static str,
        /// wgpu's or the engine's message.
        message: String,
        /// Which attempt this is (1 for the first).
        attempt: u32,
    },
    /// A new device and surfaces are up; frames draw again from the next one. Rebuild the game's
    /// own GPU objects now.
    Recovered {
        /// The attempt that succeeded.
        attempt: u32,
        /// The new device's identity ([`crate::RenderDevice::device_id`]).
        device_id: u64,
        /// The [`DeviceRecoveryHooks`] that ran, in order.
        reset: Vec<&'static str>,
        /// GPU data the engine could not upload again by itself: `counted_assets` (loaded asset
        /// meshes and textures whose CPU copy is gone; reload them).
        needs_reload: Vec<&'static str>,
    },
    /// No recovery: attempts are used up (`attempts_exhausted`), a plugin cannot follow a new
    /// device (`not_recoverable: <names>`, [`DeviceRecoveryHooks::block`]) or no device could be
    /// created (`device_create_failed: <error>`). The app ends with the device-lost exit after
    /// this.
    Failed {
        /// Why.
        reason: String,
    },
}

/// A function that drops one plugin's GPU state after a device loss, so the plugin builds it
/// again on the new device (typically `world.remove_resource::<ItsGpuState>()` when the plugin
/// creates that resource lazily).
pub type DeviceRecoveryHook = fn(&mut World);

/// Plugins' [`DeviceRecoveryHook`]s, run in registration order during a recovery, and the
/// plugins that cannot follow a new device yet ([`Self::block`]).
#[derive(Resource, Default)]
pub struct DeviceRecoveryHooks {
    hooks: Vec<(&'static str, DeviceRecoveryHook)>,
    blockers: Vec<(&'static str, DeviceRecoveryBlocker)>,
}

/// Whether a plugin's GPU objects would block a recovery now ([`DeviceRecoveryHooks::block_when`]):
/// read before anything is dropped.
pub type DeviceRecoveryBlocker = fn(&World) -> bool;

fn always(_: &World) -> bool {
    true
}

impl std::fmt::Debug for DeviceRecoveryHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceRecoveryHooks")
            .field("hooks", &self.names())
            .field("blockers", &self.blockers())
            .finish()
    }
}

impl DeviceRecoveryHooks {
    /// Registers `hook` under `name` (a second registration of a name replaces the first).
    pub fn add(&mut self, name: &'static str, hook: DeviceRecoveryHook) {
        self.hooks.retain(|(n, _)| *n != name);
        self.hooks.push((name, hook));
    }

    /// The registered names, in run order.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.hooks.iter().map(|(n, _)| *n).collect()
    }

    /// The hook registered under `name` (a host's or a test's way to drive one plugin's reset).
    #[must_use]
    pub fn hook(&self, name: &str) -> Option<DeviceRecoveryHook> {
        self.hooks.iter().find(|(n, _)| *n == name).map(|(_, h)| *h)
    }

    /// Declares that the plugin `name` keeps GPU objects it cannot rebuild on a new device: while
    /// any is declared, a loss is not recovered (the app ends with the device-lost exit, after
    /// [`DeviceEvent::Failed`] with reason `not_recoverable: <names>`), which is never worse than
    /// a new device meeting the old one's objects (a wgpu validation error, fatal in the engine).
    pub fn block(&mut self, name: &'static str) {
        self.block_when(name, always);
    }

    /// [`Self::block`] only while `blocks(world)` is true at the loss (a plugin whose GPU state
    /// exists only after its first draw). A second declaration of `name` replaces the first.
    pub fn block_when(&mut self, name: &'static str, blocks: DeviceRecoveryBlocker) {
        self.blockers.retain(|(n, _)| *n != name);
        self.blockers.push((name, blocks));
    }

    /// Removes a [`Self::block`] (the plugin got a hook, or the host knows its objects are gone).
    pub fn unblock(&mut self, name: &'static str) {
        self.blockers.retain(|(n, _)| *n != name);
    }

    /// The declared blockers, in declaration order (whether or not they block now).
    #[must_use]
    pub fn blockers(&self) -> Vec<&'static str> {
        self.blockers.iter().map(|(n, _)| *n).collect()
    }

    /// The blockers that block a recovery in `world` now.
    #[must_use]
    pub fn blocking(&self, world: &World) -> Vec<&'static str> {
        self.blockers
            .iter()
            .filter(|(_, blocks)| blocks(world))
            .map(|(n, _)| *n)
            .collect()
    }
}

/// [`DeviceRecoveryHooks::block`] on `app` (creating the resource when needed). For plugins: call
/// it from `Plugin::build`.
pub fn block_device_recovery(app: &mut App, name: &'static str) {
    app.world_mut()
        .get_resource_or_insert_with(DeviceRecoveryHooks::default)
        .block(name);
}

/// [`DeviceRecoveryHooks::block_when`] on `app`.
pub fn block_device_recovery_when(app: &mut App, name: &'static str, blocks: DeviceRecoveryBlocker) {
    app.world_mut()
        .get_resource_or_insert_with(DeviceRecoveryHooks::default)
        .block_when(name, blocks);
}

/// Registers a recovery hook on `app` (creating [`DeviceRecoveryHooks`] when needed). For
/// plugins: call it from `Plugin::build`.
pub fn add_device_recovery_hook(app: &mut App, name: &'static str, hook: DeviceRecoveryHook) {
    app.world_mut()
        .get_resource_or_insert_with(DeviceRecoveryHooks::default)
        .add(name, hook);
}

/// The recovery's record (agent `render.device_recovery`).
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct DeviceRecoveryStatus {
    /// Recreations started.
    pub attempts: u32,
    /// Recreations that produced a device.
    pub recovered: u32,
    /// Whether the last loss ended in [`DeviceEvent::Failed`].
    pub failed: bool,
    /// The reason of the last loss (`unknown`, `destroyed`, `surface_unavailable`).
    pub last_reason: Option<String>,
    /// The last failure's reason.
    pub last_failure: Option<String>,
    /// The device identity before the last recreation and after it.
    pub last_device_ids: Option<(u64, u64)>,
    /// Hooks that ran in the last recreation.
    pub last_reset: Vec<String>,
    /// What the last recreation could not upload again.
    pub last_needs_reload: Vec<String>,
}

/// Runs one recovery when [`DeviceRecovery`] allows it. `true`: the device was recreated and the
/// frame systems run again from the next frame. `false`: the caller runs the device-lost exit
/// ([`DeviceEvent::Failed`] was sent when recovery was on).
pub(crate) fn try_recover(world: &mut World) -> bool {
    let max = world
        .get_resource::<DeviceRecovery>()
        .map_or(0, |r| r.max_attempts);
    if max == 0 {
        return false;
    }
    let info = crate::gpu_health::device_lost_info().unwrap_or(crate::DeviceLostInfo {
        reason: "unknown",
        message: String::new(),
    });
    let mut status = world
        .remove_resource::<DeviceRecoveryStatus>()
        .unwrap_or_default();
    status.last_reason = Some(info.reason.to_owned());
    if status.attempts >= max {
        let reason = "attempts_exhausted".to_owned();
        tracing::error!(target: "regia_render", attempts = status.attempts, "GPU device lost again; no recovery attempt left");
        status.failed = true;
        status.last_failure = Some(reason.clone());
        world.insert_resource(status);
        world.write_message(DeviceEvent::Failed { reason });
        return false;
    }
    let blockers = world
        .get_resource::<DeviceRecoveryHooks>()
        .map(|hooks| hooks.blocking(world))
        .unwrap_or_default();
    if !blockers.is_empty() {
        let reason = format!("not_recoverable: {}", blockers.join(", "));
        tracing::error!(target: "regia_render", "GPU device lost; recovery is blocked by {}", blockers.join(", "));
        status.failed = true;
        status.last_failure = Some(reason.clone());
        world.insert_resource(status);
        world.write_message(DeviceEvent::Failed { reason });
        return false;
    }
    status.attempts += 1;
    let attempt = status.attempts;
    tracing::warn!(
        target: "regia_render",
        reason = info.reason,
        attempt,
        "GPU device lost ({}); recreating the device and surfaces",
        info.message
    );
    world.write_message(DeviceEvent::Lost {
        reason: info.reason,
        message: info.message.clone(),
        attempt,
    });
    let old_id = world
        .get_resource::<crate::RenderDevice>()
        .map(crate::RenderDevice::device_id);
    let needs_reload = drop_device_state(world);
    crate::gpu_health::clear_device_lost_for_recovery();
    let reset = run_hooks(world);
    match recreate(world) {
        Ok(new_id) => {
            tracing::info!(target: "regia_render", attempt, device = new_id, "GPU device recreated");
            status.recovered += 1;
            status.failed = false;
            status.last_device_ids = Some((old_id.unwrap_or(0), new_id));
            status.last_reset = reset.iter().map(|s| (*s).to_owned()).collect();
            status.last_needs_reload = needs_reload.iter().map(|s| (*s).to_owned()).collect();
            world.insert_resource(status);
            world.write_message(DeviceEvent::Recovered {
                attempt,
                device_id: new_id,
                reset,
                needs_reload,
            });
            true
        }
        Err(error) => {
            let reason = format!("device_create_failed: {error}");
            tracing::error!(target: "regia_render", "GPU device recreation failed: {error}");
            // The exit path reads the loss info: mark it again (the flag was cleared above).
            crate::gpu_health::mark_device_lost(
                info.reason,
                &format!("{}; recreation failed: {error}", info.message),
            );
            status.failed = true;
            status.last_failure = Some(reason.clone());
            world.insert_resource(status);
            world.write_message(DeviceEvent::Failed { reason });
            false
        }
    }
}

/// Step 2: quietens the dead device and drops the renderer state holding its objects. Returns
/// what will not come back without a reload.
fn drop_device_state(world: &mut World) -> Vec<&'static str> {
    if let Some(old) = world.get_resource::<crate::RenderDevice>() {
        // Calls still in flight on the dead device fail; that is expected now, and its own
        // (or the telemetry plugin's) handlers must not panic or mark the new device lost.
        old.device
            .on_uncaptured_error(std::sync::Arc::new(|error: wgpu::Error| {
                tracing::debug!(target: "regia_render", "wgpu error on the replaced device: {error}");
            }));
        old.device.set_device_lost_callback(|_, _| {});
    }
    #[cfg(feature = "frame-gen")]
    if let Some(mut presenter) = world.get_resource_mut::<crate::frame_gen::present::FrameGenPresenter>() {
        presenter.drop_device_objects();
        crate::scene_ready::note_present_flush();
    }
    crate::surface::drop_surfaces_for_recovery(world);
    crate::screenshot::release_screenshot_buffers();
    let fresh = world.get_resource::<crate::PipelineWarmQueue>().map_or_else(
        crate::PipelineWarmQueue::default,
        |queue| {
            queue.shutdown();
            queue.for_replacement_device()
        },
    );
    world.insert_resource(fresh);
    // The parked warm renderers hold the dead device's objects; the host's settings stay.
    let mut warm = crate::GameFrameWarm::default();
    let mut unfinished_prepare = None;
    let mut presented_prepare = None;
    if let Some(old) = world.remove_resource::<crate::GameFrameWarm>() {
        warm.on_splash_finish = old.on_splash_finish;
        warm.timeout = old.timeout;
        warm.progress_grace = old.progress_grace;
        warm.max_timeout = old.max_timeout;
        warm.request_grace = old.request_grace;
        warm.on_new_scene = old.on_new_scene;
        warm.new_scene_min_bytes = old.new_scene_min_bytes;
        warm.new_scene_min_meshes = old.new_scene_min_meshes;
        warm.frame_thread_fallback = old.frame_thread_fallback;
        warm.warm_every_new_scene_on_dx12 = old.warm_every_new_scene_on_dx12;
        if let Some(prepare) = old.prepare {
            if prepare.phase == crate::scene_ready::PreparePhase::Presented {
                presented_prepare = Some((prepare.seq, prepare.future_state()));
            } else {
                unfinished_prepare = Some((prepare.seq, prepare.map_id, prepare.options));
            }
        }
    }
    world.insert_resource(warm);
    // A presented prepare is not queued again, and its background tier (waiting, or queued on the
    // old queue) will never run: settle it so `render.scene_ready` stops reporting it pending.
    if let Some((seq, future)) = presented_prepare
        && let Some(mut readiness) = world.get_resource_mut::<crate::SceneReadiness>()
    {
        readiness.settle_future_after_device_loss(seq, future);
    }
    if let Some((seq, map_id, options)) = unfinished_prepare
        && let Some(mut readiness) = world.get_resource_mut::<crate::SceneReadiness>()
    {
        readiness.requeue_after_device_loss(seq, map_id, options);
    }
    world.insert_resource(crate::UploadQueue::default());
    world.insert_resource(crate::RuntimeRenderer::default());
    world.remove_resource::<crate::BootSplash>();
    let mut needs_reload = Vec::new();
    if world.remove_resource::<crate::CountedAssetUploads>().is_some() {
        needs_reload.push("counted_assets");
    }
    world.remove_resource::<crate::RenderDevice>();
    needs_reload
}

/// Step 3.
fn run_hooks(world: &mut World) -> Vec<&'static str> {
    let Some(hooks) = world.remove_resource::<DeviceRecoveryHooks>() else {
        return Vec::new();
    };
    for (name, hook) in &hooks.hooks {
        let _span = tracing::info_span!("device_recovery_hook", hook = name).entered();
        hook(world);
    }
    let names = hooks.names();
    world.insert_resource(hooks);
    names
}

/// Step 4: a device and surfaces as at start-up. Returns the new device's identity.
fn recreate(world: &mut World) -> Result<u64, String> {
    let windows = world
        .get_resource::<regia_platform::WindowHandles>()
        .is_some_and(|h| h.iter().next().is_some());
    if windows {
        crate::surface::recreate_surfaces_for_recovery(world);
    }
    if world.get_resource::<crate::RenderDevice>().is_none() {
        // A windowless app (a headless host, a test), or windows that gave no surface.
        let device = crate::RenderDevice::headless().map_err(|e| e.to_string())?;
        crate::gpu_health::install_device_hooks(&device.device);
        world
            .get_resource_or_init::<crate::RenderNotices>()
            .set_active(device.notices().to_vec());
        world.insert_resource(device);
    }
    if crate::gpu_health::device_lost() {
        return Err(crate::gpu_health::device_lost_info().map_or_else(
            || "lost again while recreating".to_owned(),
            |i| format!("{}: {}", i.reason, i.message),
        ));
    }
    let id = world.resource::<crate::RenderDevice>().device_id();
    crate::surface::restart_pipeline_warm_for_recovery(world);
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(world: &mut World) {
        world.insert_resource(Marker(1));
    }

    fn b(world: &mut World) {
        if let Some(mut m) = world.get_resource_mut::<Marker>() {
            m.0 += 10;
        }
    }

    #[derive(Resource)]
    struct Marker(u32);

    #[test]
    fn hooks_run_in_order_and_a_name_registers_once() {
        let mut app = App::new();
        add_device_recovery_hook(&mut app, "a", a);
        add_device_recovery_hook(&mut app, "b", b);
        add_device_recovery_hook(&mut app, "a", a);
        assert_eq!(app.world().resource::<DeviceRecoveryHooks>().names(), ["b", "a"]);
        let ran = run_hooks(app.world_mut());
        assert_eq!(ran, ["b", "a"]);
        // `b` ran before `a` inserted the marker.
        assert_eq!(app.world().resource::<Marker>().0, 1);
        assert!(
            app.world().contains_resource::<DeviceRecoveryHooks>(),
            "kept for the next loss"
        );
        let hooks = app.world().resource::<DeviceRecoveryHooks>();
        assert!(hooks.hook("b").is_some());
        assert!(hooks.hook("missing").is_none());
    }

    /// ADR-11089: the render plugin's own once-installed state (local captures, lightmap receiver
    /// clusters) has hooks: the capture hook marks every capture changed, the cluster hook sets its
    /// resync flag.
    #[test]
    fn the_render_plugin_hooks_set_their_resync_flags() {
        let mut app = App::new();
        crate::local_capture::add_recovery_hook(&mut app);
        crate::lightmap::add_recovery_hook(&mut app);
        assert_eq!(
            app.world().resource::<DeviceRecoveryHooks>().names(),
            [
                crate::local_capture::RECOVERY_HOOK,
                crate::lightmap::RECOVERY_HOOK
            ]
        );
        let capture = app
            .world_mut()
            .spawn(crate::local_capture::LocalCapture::default())
            .id();
        let before = app.world().read_change_tick();
        app.world_mut().increment_change_tick();
        let changed = |app: &App| {
            app.world()
                .entity(capture)
                .get_change_ticks::<crate::local_capture::LocalCapture>()
                .expect("a capture")
                .is_changed(before, app.world().read_change_tick())
        };
        assert!(!changed(&app), "control: unchanged since the spawn");
        run_hooks(app.world_mut());
        assert!(changed(&app), "the capture hook marks every capture changed");
        assert!(app.world().resource::<crate::lightmap::LightmapClusterResync>().0);
    }

    #[test]
    fn a_blocking_plugin_turns_the_loss_into_failed() {
        let mut app = App::new();
        app.add_message::<DeviceEvent>();
        app.insert_resource(DeviceRecovery { max_attempts: 1 });
        block_device_recovery(&mut app, "test.overlay");
        block_device_recovery(&mut app, "test.overlay");
        assert_eq!(
            app.world().resource::<DeviceRecoveryHooks>().blockers(),
            ["test.overlay"]
        );
        assert!(!try_recover(app.world_mut()));
        let status = app.world().resource::<DeviceRecoveryStatus>().clone();
        assert_eq!(status.attempts, 0, "no attempt was spent");
        assert_eq!(
            status.last_failure.as_deref(),
            Some("not_recoverable: test.overlay")
        );
        let events: Vec<DeviceEvent> = app
            .world_mut()
            .resource_mut::<Messages<DeviceEvent>>()
            .drain()
            .collect();
        assert_eq!(
            events,
            [DeviceEvent::Failed {
                reason: "not_recoverable: test.overlay".to_owned()
            }]
        );
        app.world_mut()
            .resource_mut::<DeviceRecoveryHooks>()
            .unblock("test.overlay");
        assert!(
            app.world()
                .resource::<DeviceRecoveryHooks>()
                .blockers()
                .is_empty()
        );
        // A conditional blocker counts only while its condition holds.
        fn drawn(world: &World) -> bool {
            world.contains_resource::<Marker>()
        }
        block_device_recovery_when(&mut app, "test.lazy", drawn);
        let hooks = app.world().resource::<DeviceRecoveryHooks>();
        assert!(hooks.blocking(app.world()).is_empty());
        app.world_mut().insert_resource(Marker(0));
        let hooks = app.world().resource::<DeviceRecoveryHooks>();
        assert_eq!(hooks.blocking(app.world()), ["test.lazy"]);
    }

    #[test]
    fn headless_recovery_refreshes_render_notices_from_new_device() {
        let device = match crate::RenderDevice::headless() {
            Ok(d) => d,
            Err(err) => panic!("no GPU: {err}"),
        };
        let mut world = World::new();
        world.insert_resource(device.clone());
        world.insert_resource(DeviceRecovery { max_attempts: 1 });
        world.insert_resource(crate::RenderNotices::from_selection(
            wgpu::Backend::Dx12,
            Some(crate::backend_policy::Dx12ShaderCompiler::Fxc),
            true,
            false,
        ));
        world.init_resource::<crate::surface::WindowSurfaces>();
        world.init_resource::<Messages<DeviceEvent>>();
        device.device.destroy();
        let _ = device.wait_idle();
        drop(device);
        assert!(try_recover(&mut world), "recovery must recreate headless device");
        world
            .resource::<crate::RenderDevice>()
            .device
            .set_device_lost_callback(|_, _| {});
        assert_eq!(
            world.resource::<crate::RenderNotices>().active(),
            world.resource::<crate::RenderDevice>().notices(),
            "RenderNotices must be refreshed to the recovered device's notices"
        );
    }

    #[test]
    fn recovery_is_off_by_default() {
        let mut world = World::new();
        assert!(!try_recover(&mut world));
        assert!(!world.contains_resource::<DeviceRecoveryStatus>());
        world.insert_resource(DeviceRecovery { max_attempts: 0 });
        assert!(!try_recover(&mut world));
    }

    /// ADR-11760: a device loss while a scene prepare is open (already taken from
    /// `SceneReadiness` into `GameFrameWarm.prepare`, not yet `Presented`) must re-queue
    /// `(seq, map_id)` without bumping the sequence so recovery opens a fresh `Waiting` prepare on
    /// the new warm and `SceneReady` fires once the scene warms and submits.
    #[test]
    fn device_loss_during_scene_prepare_still_sends_scene_ready() {
        use std::time::Duration;

        // A device of its own: the test destroys it, and `crate::device::test_device()` is the
        // one device every other renderer test in this binary shares. `headless()` installs no
        // global device-lost hook, so destroying it leaves `gpu_health::device_lost()` alone for
        // sibling tests.
        let device = match crate::RenderDevice::headless() {
            Ok(d) => d,
            Err(err) => panic!("no GPU: {err}"),
        };
        let queue = crate::PipelineWarmQueue::new(1);
        queue.set_engine_jobs(false);
        queue.start(&device);

        let mut world = World::new();
        world.insert_resource(device.clone());
        world.insert_resource(queue);
        world.insert_resource(crate::RuntimeRenderer::default());
        let mut gw = crate::GameFrameWarm::default();
        gw.timeout = Duration::from_secs(600);
        gw.request_grace = Duration::from_secs(600);
        world.insert_resource(gw);
        world.insert_resource(DeviceRecovery { max_attempts: 1 });
        world.init_resource::<crate::surface::WindowSurfaces>();
        world.init_resource::<crate::SceneReadiness>();
        world.init_resource::<Messages<DeviceEvent>>();
        world.init_resource::<Messages<crate::SceneReady>>();

        let mut frame = crate::pipeline_warm::canonical_frame();
        frame.views[0].target = crate::runtime::ExtractedTarget::Texture { asset_id: 0x11607 };
        world.insert_resource(frame);

        let mut take_only = Schedule::default();
        take_only.add_systems(crate::scene_ready::take_scene_prepare);

        let mut render = Schedule::default();
        render.add_systems(
            (
                crate::scene_ready::take_scene_prepare,
                crate::runtime::render_texture_views,
                crate::scene_ready::advance_headless_scene_ready,
                crate::scene_ready::publish_scene_ready,
            )
                .chain(),
        );

        let seq = world
            .resource_mut::<crate::SceneReadiness>()
            .prepare("recovery_map");
        assert_eq!(seq, 1);

        // Take the prepare into GameFrameWarm (the usual loss window: request is now None).
        take_only.run(&mut world);
        assert!(world.resource::<crate::GameFrameWarm>().holds_scene());
        assert!(!world.resource::<crate::SceneReadiness>().is_ready());

        // Force a device loss and run recovery.
        device.device.destroy();
        let _ = device.wait_idle();
        drop(device);
        assert!(try_recover(&mut world), "recovery must recreate the device");
        let queue = world.resource::<crate::PipelineWarmQueue>();
        queue.note_scene_frame();
        assert_eq!(queue.threads(), 1, "the replacement queue keeps the host count");
        // Keep the recreated device's callback quiet at test exit so process-global device_lost
        // stays clear for sibling tests.
        world
            .resource::<crate::RenderDevice>()
            .device
            .set_device_lost_callback(|_, _| {});
        assert_eq!(
            world.resource::<crate::SceneReadiness>().status().prepare,
            seq,
            "recovery must not bump the prepare sequence"
        );

        // Take the re-queued prepare on the new warm and verify the scene is held until warmed.
        take_only.run(&mut world);
        assert!(
            world.resource::<crate::GameFrameWarm>().holds_scene(),
            "the new warm must hold the scene for the recovered prepare"
        );

        // Drive the headless render schedule until SceneReady fires.
        for _ in 0..32 {
            render.run(&mut world);
            if world.resource::<crate::SceneReadiness>().is_ready() {
                break;
            }
            if world.resource::<crate::GameFrameWarm>().is_warming() {
                assert!(
                    world
                        .resource::<crate::PipelineWarmQueue>()
                        .wait_tier(crate::WarmTier::Map, Duration::from_secs(300)),
                    "recovered warm round did not finish"
                );
            }
        }

        let readiness = world.resource::<crate::SceneReadiness>();
        assert!(
            readiness.is_ready(),
            "SceneReady never fired after device loss during prepare: {:?}",
            readiness.status()
        );
        let ready: Vec<crate::SceneReady> = world
            .resource_mut::<Messages<crate::SceneReady>>()
            .drain()
            .collect();
        assert_eq!(ready.len(), 1, "expected exactly one SceneReady: {ready:?}");
        assert_eq!(ready[0].prepare, seq);
        assert_eq!(ready[0].map_id, "recovery_map");
        assert!(!ready[0].timed_out);
        assert!(ready[0].warms >= 1, "{ready:?}");

        world.resource::<crate::PipelineWarmQueue>().shutdown();
    }

    /// ADR-11760 edge cases: `drop_device_state` must NOT re-queue a prepare that
    /// already reached `Presented`, must NOT overwrite a newer pending request with an older open
    /// prepare, and MUST re-queue a `Resident` (not yet `Presented`) prepare back to `Preparing`.
    #[test]
    fn drop_device_state_requeues_only_current_unpresented_prepare() {
        use std::time::Instant;

        // `publish` reads the warm while it writes the readiness: lift the warm out meanwhile.
        fn publish_now(world: &mut World) -> Option<crate::SceneReady> {
            let warm = world.remove_resource::<crate::GameFrameWarm>().expect("a warm");
            let ready =
                crate::scene_ready::publish(&mut world.resource_mut::<crate::SceneReadiness>(), &warm);
            world.insert_resource(warm);
            ready
        }

        // Case 1: Resident (not yet Presented) prepare is re-queued back to Preparing.
        let mut world = World::new();
        world.insert_resource(crate::GameFrameWarm::default());
        world.init_resource::<crate::SceneReadiness>();
        let seq = world.resource_mut::<crate::SceneReadiness>().prepare("map_a");
        let (taken_seq, taken_id, _options) = world
            .resource_mut::<crate::SceneReadiness>()
            .take_request()
            .expect("queued");
        {
            let mut gw = world.resource_mut::<crate::GameFrameWarm>();
            gw.open_prepare(taken_seq, taken_id, Instant::now());
            gw.prepare.as_mut().expect("open").resident();
        }
        let _ = publish_now(&mut world);
        assert_eq!(
            world.resource::<crate::SceneReadiness>().state(),
            crate::SceneReadyState::Resident
        );
        let _ = drop_device_state(&mut world);
        assert_eq!(
            world.resource::<crate::SceneReadiness>().state(),
            crate::SceneReadyState::Preparing
        );
        assert_eq!(
            world.resource_mut::<crate::SceneReadiness>().take_request(),
            Some((seq, "map_a".to_owned(), crate::ScenePrepareOptions::default()))
        );

        // Case 2: Already Presented prepare is NOT re-queued.
        let mut world = World::new();
        world.insert_resource(crate::GameFrameWarm::default());
        world.init_resource::<crate::SceneReadiness>();
        let _ = world.resource_mut::<crate::SceneReadiness>().prepare("done_map");
        let (taken_seq, taken_id, _options) = world
            .resource_mut::<crate::SceneReadiness>()
            .take_request()
            .expect("queued");
        {
            let mut gw = world.resource_mut::<crate::GameFrameWarm>();
            gw.open_prepare(taken_seq, taken_id, Instant::now());
            gw.prepare
                .as_mut()
                .expect("open")
                .presented(1, false, Instant::now());
        }
        assert!(publish_now(&mut world).is_some());
        let _ = drop_device_state(&mut world);
        assert!(
            world
                .resource_mut::<crate::SceneReadiness>()
                .take_request()
                .is_none()
        );

        // Case 3: A newer pending request is NOT overwritten by an older open prepare.
        let mut world = World::new();
        world.insert_resource(crate::GameFrameWarm::default());
        world.init_resource::<crate::SceneReadiness>();
        let _ = world.resource_mut::<crate::SceneReadiness>().prepare("old_map");
        let (old_seq, old_id, _options) = world
            .resource_mut::<crate::SceneReadiness>()
            .take_request()
            .expect("queued");
        world
            .resource_mut::<crate::GameFrameWarm>()
            .open_prepare(old_seq, old_id, Instant::now());
        let new_seq = world.resource_mut::<crate::SceneReadiness>().prepare("new_map");
        assert_eq!(new_seq, 2);
        let _ = drop_device_state(&mut world);
        assert_eq!(
            world.resource_mut::<crate::SceneReadiness>().take_request(),
            Some((
                new_seq,
                "new_map".to_owned(),
                crate::ScenePrepareOptions::default()
            ))
        );
    }
}

/// Regression checks for the state a device recovery should carry over or settle.
#[cfg(test)]
mod pregate_review_a_tests {
    use std::time::Instant;

    use regia_app::prelude::*;

    use super::drop_device_state;

    /// The host's `GameFrameWarm` settings survive a recovery ("the host's settings stay"):
    /// `frame_thread_fallback` (a loading screen's "continue anyway") and
    /// `warm_every_new_scene_on_dx12` are host settings like `timeout`, but the copy leaves them
    /// out, so the fresh warm takes them from `Default` (the environment).
    #[test]
    fn pregate_review_a_recovery_keeps_every_host_warm_setting() {
        let mut world = World::new();
        let mut warm = crate::GameFrameWarm::default();
        warm.frame_thread_fallback = !warm.frame_thread_fallback;
        warm.warm_every_new_scene_on_dx12 = !warm.warm_every_new_scene_on_dx12;
        let want = (warm.frame_thread_fallback, warm.warm_every_new_scene_on_dx12);
        world.insert_resource(warm);
        let _ = drop_device_state(&mut world);
        let warm = world.resource::<crate::GameFrameWarm>();
        assert_eq!(
            (warm.frame_thread_fallback, warm.warm_every_new_scene_on_dx12),
            want,
            "(frame_thread_fallback, warm_every_new_scene_on_dx12) after a recovery"
        );
    }

    /// Frame generation's scene images are the old device's textures: after a recovery the next
    /// frame-gen frame finds them the window's size and format (`stale` compares only those) and
    /// renders the new device's frame into them, a cross-device validation error that the
    /// recovered device's handler turns into a panic. `drop_device_state` only cancels the
    /// present worker; the images must go with the device.
    #[cfg(feature = "frame-gen")]
    #[test]
    fn pregate_review_a_recovery_drops_frame_gen_images_of_the_lost_device() {
        let device = crate::device::test_device();
        let mut world = World::new();
        world.insert_resource(crate::GameFrameWarm::default());
        world.init_resource::<crate::SceneReadiness>();
        let presenter = crate::frame_gen::present::FrameGenPresenter {
            scene: Some(crate::frame_gen::present::SceneImages::new(
                &device.device,
                (64, 48),
                wgpu::TextureFormat::Rgba8Unorm,
            )),
            ..Default::default()
        };
        world.insert_resource(presenter);
        let _ = drop_device_state(&mut world);
        let presenter = world.resource::<crate::frame_gen::present::FrameGenPresenter>();
        assert!(
            presenter.scene.is_none(),
            "frame generation keeps scene images made on the lost device"
        );
    }

    /// An active-frame prepare that was presented, with its background tier queued, meets a
    /// device loss: the old queue (and the job) is gone and the presented prepare is not
    /// re-queued, so nothing will build the later variants. `render.scene_ready` must not keep
    /// reporting `queued` for ever: the tier settles (`failed`, they build on first use).
    #[test]
    fn pregate_review_a_recovery_settles_a_queued_future_tier() {
        fn publish_now(world: &mut World) {
            let warm = world.remove_resource::<crate::GameFrameWarm>().expect("a warm");
            let _ = crate::scene_ready::publish(&mut world.resource_mut::<crate::SceneReadiness>(), &warm);
            world.insert_resource(warm);
        }
        let mut world = World::new();
        world.insert_resource(crate::GameFrameWarm::default());
        world.init_resource::<crate::SceneReadiness>();
        let _ = world
            .resource_mut::<crate::SceneReadiness>()
            .prepare_with("m", crate::ScenePrepareOptions::ACTIVE_FRAME);
        let (seq, map_id, options) = world
            .resource_mut::<crate::SceneReadiness>()
            .take_request()
            .expect("queued");
        {
            let mut warm = world.resource_mut::<crate::GameFrameWarm>();
            warm.open_prepare_with(seq, map_id, options, Instant::now());
            let prepare = warm.prepare.as_mut().expect("open");
            prepare.presented(1, false, Instant::now());
            prepare.future.store(
                crate::scene_ready::future_code(crate::FutureVariantsState::Queued),
                std::sync::atomic::Ordering::Release,
            );
        }
        publish_now(&mut world);
        assert_eq!(
            world.resource::<crate::SceneReadiness>().status().future_variants,
            crate::FutureVariantsState::Queued,
            "control: the queued tier is published"
        );
        let _ = drop_device_state(&mut world);
        publish_now(&mut world);
        assert_ne!(
            world.resource::<crate::SceneReadiness>().status().future_variants,
            crate::FutureVariantsState::Queued,
            "the job went with the old queue, but the status still says queued"
        );
    }
}
