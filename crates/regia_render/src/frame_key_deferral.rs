// SPDX-License-Identifier: MPL-2.0
//! Automatic mid-play frame-key deferral at the [`crate::RuntimeRenderer`] / owned
//! [`crate::ExtractedFrame`] boundary (KI-RN-018, ADR-14387, ADR-14739).
//!
//! Low-level [`crate::FrameRenderer::render_into`] and [`crate::FrameRenderer::adopt_warm_pipelines`]
//! stay explicit: a caller borrowing a [`crate::FrameScene`] decides when to warm and adopt.
//! Through [`FrameKeyDeferral`], a runtime host driving an owned [`crate::ExtractedFrame`] keeps
//! drawing each view with its last complete frame-level settings while a copy renderer warms newly
//! requested settings (sample count, HDR target format, forward-lite tier, sun-shadow trace,
//! many-light sampling, or target colour format) on [`crate::PipelineWarmQueue`], then adopts the
//! warmed keyed pipelines once the matching completion arrives.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use regia_app::prelude::*;

use crate::pipeline_warm::{RendererWarm, WARM_FRAME_SIZE, drop_off_thread};
use crate::{
    ExtractedFrame, FrameRenderer, FrameScene, FrameTarget, PipelineWarmQueue, RenderDevice, RuntimeRenderer,
    WarmTier,
};

/// Identifies an independent target/view tracked by [`FrameKeyDeferral`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeferredViewId {
    /// Window `window`'s extracted view at `view_index`. The surface fixes its colour format, so a
    /// format change applies on the frame it arrives; the other settings defer.
    Window {
        /// Window entity owning the swapchain surface.
        window: Entity,
        /// Index of the view inside [`ExtractedFrame::views`].
        view_index: usize,
    },
    /// Render-to-texture camera identified by `asset_id`.
    Texture {
        /// Camera texture asset id.
        asset_id: u64,
    },
    /// Host-chosen view key for offscreen or custom multi-view harnesses.
    Custom(u64),
}

impl DeferredViewId {
    /// Stable human-readable label used in diagnostics and the agent protocol.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Window { window, view_index } => format!("window:{window}:{view_index}"),
            Self::Texture { asset_id } => format!("texture:{asset_id}"),
            Self::Custom(id) => format!("custom:{id}"),
        }
    }
}

/// Frame-level pipeline settings tracked per view by [`FrameKeyDeferral`] (ADR-14739).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeferredFrameSettings {
    /// Target colour format the view renders into.
    pub format: wgpu::TextureFormat,
    /// Normalized MSAA sample count (`1` or `4`).
    pub msaa_samples: u32,
    /// Preferred linear HDR colour target format.
    pub hdr_target: crate::HdrTarget,
    /// Forward-lite shader tier.
    pub forward_lite: crate::forward_lite::ForwardLite,
    /// Ray-traced sun shadow mode (selects the `sun_rt` forward module axis).
    pub sun_shadow_trace: crate::hwrt::RtShadowRequest,
    /// Many-light reservoir sampling switch (selects the `restir_di` forward module axis).
    pub many_light_sampling: bool,
}

impl DeferredFrameSettings {
    /// Extracts the normalized frame-level pipeline settings of `frame` for `format`.
    #[must_use]
    pub fn from_extracted(frame: &ExtractedFrame, format: wgpu::TextureFormat) -> Self {
        Self {
            format,
            msaa_samples: if frame.quality.msaa_samples >= 4 { 4 } else { 1 },
            hdr_target: frame.quality.hdr_target,
            forward_lite: frame.quality.forward_lite,
            sun_shadow_trace: frame.quality.sun_shadow_trace,
            many_light_sampling: frame.quality.many_light_sampling,
        }
    }

    /// Applies these settings to a borrowed [`FrameScene`] before rendering.
    pub fn apply_to_scene(self, scene: &mut FrameScene<'_>) {
        scene.quality.msaa_samples = self.msaa_samples;
        scene.quality.hdr_target = self.hdr_target;
        scene.quality.forward_lite = self.forward_lite;
        scene.quality.sun_shadow_trace = self.sun_shadow_trace;
        scene.quality.many_light_sampling = self.many_light_sampling;
    }

    /// Applies these settings to an owned [`ExtractedFrame`] copy for background warming.
    pub fn apply_to_extracted(self, frame: &mut ExtractedFrame) {
        frame.quality.msaa_samples = self.msaa_samples;
        frame.quality.hdr_target = self.hdr_target;
        frame.quality.forward_lite = self.forward_lite;
        frame.quality.sun_shadow_trace = self.sun_shadow_trace;
        frame.quality.many_light_sampling = self.many_light_sampling;
    }
}

/// Lifecycle phase reported to an optional [`DeferredWarmHook`] on a warm worker thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredWarmPhase {
    /// Immediately before the copy renderer builds pipelines for the requested settings.
    BeforeCompile,
    /// After the copy renderer finished building pipelines and before returning to the main thread.
    AfterCompile,
}

/// Optional worker-thread callback for deterministic synchronization or fault injection in tests.
pub type DeferredWarmHook = Arc<
    dyn Fn(DeferredViewId, u64, DeferredFrameSettings, DeferredWarmPhase) -> Result<(), String> + Send + Sync,
>;

/// Observable per-view state reported by [`FrameKeyDeferral::view_status`] and `render.pipeline_warm`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeferredViewStatus {
    /// Tracked view identifier.
    pub view: DeferredViewId,
    /// Settings most recently requested for this view.
    pub requested: Option<DeferredFrameSettings>,
    /// Settings currently applied (drawn) for this view.
    pub applied: Option<DeferredFrameSettings>,
    /// Monotonic request generation for this view.
    pub generation: u64,
    /// Whether a background warm for `requested` is currently in flight.
    pub pending: bool,
    /// Last warm failure or rejection reason for this view, if any.
    pub last_error: Option<String>,
    /// Number of completed copy warms adopted for this view.
    pub adopted_count: u64,
    /// Number of stale or mismatched completions discarded for this view.
    pub discarded_count: u64,
}

struct InFlightKeyWarm {
    generation: u64,
    settings: DeferredFrameSettings,
    has_post: bool,
    device_id: u64,
    shader_epoch: u64,
    handle: RendererWarm,
}

#[derive(Default)]
struct ViewDeferralState {
    requested: Option<DeferredFrameSettings>,
    applied: Option<DeferredFrameSettings>,
    generation: u64,
    in_flight: Option<InFlightKeyWarm>,
    stale: Vec<RendererWarm>,
    last_error: Option<String>,
    failed_settings: Option<DeferredFrameSettings>,
    adopted_count: u64,
    discarded_count: u64,
}

impl ViewDeferralState {
    fn status(&self, view: DeferredViewId) -> DeferredViewStatus {
        DeferredViewStatus {
            view,
            requested: self.requested,
            applied: self.applied,
            generation: self.generation,
            pending: self.in_flight.is_some(),
            last_error: self.last_error.clone(),
            adopted_count: self.adopted_count,
            discarded_count: self.discarded_count,
        }
    }
}

/// Per-view automatic frame-key deferral resource (KI-RN-018, ADR-14739).
///
/// Registered by [`crate::RenderPlugin`] and driven by the window render path; headless hosts
/// driving [`RuntimeRenderer`] and [`ExtractedFrame`] directly can call [`Self::poll`] and
/// [`Self::resolve_view`] (or [`Self::render_view_offscreen`]).
#[derive(Resource)]
pub struct FrameKeyDeferral {
    enabled: bool,
    device_id: Option<u64>,
    shader_epoch: u64,
    known_warm: HashSet<(DeferredFrameSettings, bool)>,
    views: HashMap<DeferredViewId, ViewDeferralState>,
    hook: Option<DeferredWarmHook>,
}

impl Default for FrameKeyDeferral {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameKeyDeferral {
    /// Creates an enabled [`FrameKeyDeferral`] tracker.
    #[must_use]
    pub fn new() -> Self {
        Self {
            enabled: true,
            device_id: None,
            shader_epoch: crate::shader_reload::shader_epoch(),
            known_warm: HashSet::new(),
            views: HashMap::new(),
            hook: None,
        }
    }

    /// Enables or disables automatic deferral (`true` by default).
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Whether automatic deferral is enabled.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Installs or clears a worker-thread hook for deterministic completion control in tests.
    pub fn set_warm_hook(&mut self, hook: Option<DeferredWarmHook>) {
        self.hook = hook;
    }

    /// Clears a latched failure for `view`, allowing the next frame with the same settings to
    /// queue a fresh background warm.
    pub fn retry_view(&mut self, view: DeferredViewId) {
        if let Some(state) = self.views.get_mut(&view) {
            state.failed_settings = None;
            state.last_error = None;
        }
    }

    /// Observable state of `view`, or `None` if `view` has never been resolved.
    #[must_use]
    pub fn view_status(&self, view: DeferredViewId) -> Option<DeferredViewStatus> {
        self.views.get(&view).map(|state| state.status(view))
    }

    /// Observable state of every tracked view, sorted deterministically by view label.
    #[must_use]
    pub fn all_statuses(&self) -> Vec<DeferredViewStatus> {
        let mut out: Vec<DeferredViewStatus> = self
            .views
            .iter()
            .map(|(view, state)| state.status(*view))
            .collect();
        out.sort_by_key(|a| a.view.label());
        out
    }

    /// Whether any tracked view currently has a background frame-key warm in flight.
    #[must_use]
    pub fn is_any_pending(&self) -> bool {
        self.views.values().any(|state| state.in_flight.is_some())
    }

    /// Syncs cached warm-key knowledge with `device` and the current shader epoch.
    fn sync_context(&mut self, device: &RenderDevice) {
        let current_device = device.device_id();
        let current_epoch = crate::shader_reload::shader_epoch();
        if self.device_id != Some(current_device) {
            self.device_id = Some(current_device);
            self.shader_epoch = current_epoch;
            self.known_warm.clear();
            for state in self.views.values_mut() {
                if let Some(flight) = state.in_flight.take() {
                    state.stale.push(flight.handle);
                }
                state.applied = None;
                state.failed_settings = None;
            }
        } else if self.shader_epoch != current_epoch {
            self.shader_epoch = current_epoch;
            self.known_warm.clear();
        }
    }

    /// Polls every in-flight and superseded background warm, adopting completions whose generation,
    /// device and shader epoch still match and discarding stale or failed results off-thread.
    /// Returns how many completions were adopted into `runtime`.
    #[tracing::instrument(skip_all)]
    pub fn poll(&mut self, device: &RenderDevice, runtime: &mut RuntimeRenderer) -> usize {
        self.sync_context(device);
        let current_device = device.device_id();
        let current_epoch = crate::shader_reload::shader_epoch();
        let renderer_epoch = runtime.0.shader_epoch();
        let mut adopted = 0usize;

        for state in self.views.values_mut() {
            // Drain completed superseded warms without adopting them.
            let mut still_stale = Vec::new();
            for handle in state.stale.drain(..) {
                if let Some(done) = handle.take() {
                    state.discarded_count = state.discarded_count.saturating_add(1);
                    if let Some(renderer) = done.renderer {
                        drop_off_thread(renderer);
                    }
                } else {
                    still_stale.push(handle);
                }
            }
            state.stale = still_stale;

            let Some(done) = state.in_flight.as_ref().and_then(|f| f.handle.take()) else {
                continue;
            };
            let Some(flight) = state.in_flight.take() else {
                continue;
            };

            if flight.generation != state.generation || state.requested != Some(flight.settings) {
                state.discarded_count = state.discarded_count.saturating_add(1);
                if let Some(renderer) = done.renderer {
                    drop_off_thread(renderer);
                }
                continue;
            }

            if flight.device_id != current_device {
                state.discarded_count = state.discarded_count.saturating_add(1);
                state.last_error = Some("device changed while warming frame key".into());
                state.failed_settings = Some(flight.settings);
                if let Some(renderer) = done.renderer {
                    drop_off_thread(renderer);
                }
                continue;
            }

            // A shader reload is not a failure of these settings: the completion is unusable, but the
            // request stays open so the next resolve warms it again under the new epoch.
            if flight.shader_epoch != current_epoch || flight.shader_epoch != renderer_epoch {
                state.discarded_count = state.discarded_count.saturating_add(1);
                state.last_error = Some("shader epoch changed while warming frame key".into());
                if let Some(renderer) = done.renderer {
                    drop_off_thread(renderer);
                }
                continue;
            }

            if let Some(err) = done.error {
                state.last_error = Some(err);
                state.failed_settings = Some(flight.settings);
                if let Some(renderer) = done.renderer {
                    drop_off_thread(renderer);
                }
                continue;
            }

            let Some(mut warmed) = done.renderer else {
                state.last_error = Some("warm worker returned no renderer".into());
                state.failed_settings = Some(flight.settings);
                continue;
            };

            let _ = runtime.0.adopt_warm_pipelines(&mut warmed);
            drop_off_thread(warmed);
            state.applied = Some(flight.settings);
            state.last_error = None;
            state.failed_settings = None;
            state.adopted_count = state.adopted_count.saturating_add(1);
            self.known_warm.insert((flight.settings, flight.has_post));
            adopted += 1;
        }
        adopted
    }

    /// Resolves the settings `view_id` should render with on this frame.
    ///
    /// - First draw of a view seeds its applied settings directly (no prior settings to fall back to).
    /// - Subsequent frame-level setting changes queue a copy-renderer warm on `queue` and return
    ///   the view's last applied settings until the matching completion is adopted by [`Self::poll`].
    /// - After a worker failure or queue shutdown, keeps returning the last applied settings and
    ///   never falls back to synchronous compilation; retries only when a different settings
    ///   request arrives or [`Self::retry_view`] is called. A shader reload while warming is not
    ///   a failure: the old-epoch completion is discarded and the next resolve warms the request again.
    /// - A [`DeferredViewId::Window`] view whose `format` changes applies the new settings directly:
    ///   the swapchain texture already has the new format.
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(skip_all)]
    pub fn resolve_view(
        &mut self,
        device: &RenderDevice,
        queue: Option<&PipelineWarmQueue>,
        runtime: &RuntimeRenderer,
        view_id: DeferredViewId,
        frame: &ExtractedFrame,
        view_index: usize,
        format: wgpu::TextureFormat,
    ) -> DeferredFrameSettings {
        self.sync_context(device);
        let mut requested = DeferredFrameSettings::from_extracted(frame, format);
        requested.forward_lite =
            crate::forward_lite::frame_tier(requested.forward_lite, runtime.0.forward_lite_override());
        let has_post = frame.views.get(view_index).is_some();
        let current_epoch = crate::shader_reload::shader_epoch();
        let current_device = device.device_id();

        if !self.enabled {
            let state = self.views.entry(view_id).or_default();
            state.requested = Some(requested);
            state.applied = Some(requested);
            state.last_error = None;
            state.failed_settings = None;
            if let Some(flight) = state.in_flight.take() {
                if let Some(q) = queue {
                    flight.handle.stop(q);
                }
                state.stale.push(flight.handle);
            }
            self.known_warm.insert((requested, has_post));
            return requested;
        }

        let state = self.views.entry(view_id).or_default();

        // First target/view has no prior format or settings to fall back to: draw directly.
        let Some(current_applied) = state.applied else {
            state.generation = state.generation.saturating_add(1);
            state.requested = Some(requested);
            state.applied = Some(requested);
            state.last_error = None;
            state.failed_settings = None;
            self.known_warm.insert((requested, has_post));
            return requested;
        };

        // Returned to the already-applied settings: supersede any pending request and draw now.
        if requested == current_applied {
            if state.in_flight.is_some() || state.requested != Some(current_applied) {
                state.generation = state.generation.saturating_add(1);
                if let Some(flight) = state.in_flight.take() {
                    if let Some(q) = queue {
                        flight.handle.stop(q);
                    }
                    state.stale.push(flight.handle);
                }
                state.requested = Some(current_applied);
                state.failed_settings = None;
                state.last_error = None;
            }
            return current_applied;
        }

        // A window view draws into the swapchain texture, whose format the surface fixes: the last
        // applied settings cannot draw into it, so a format change applies directly like a first draw.
        if matches!(view_id, DeferredViewId::Window { .. }) && requested.format != current_applied.format {
            state.generation = state.generation.saturating_add(1);
            if let Some(flight) = state.in_flight.take() {
                if let Some(q) = queue {
                    flight.handle.stop(q);
                }
                state.stale.push(flight.handle);
            }
            state.requested = Some(requested);
            state.applied = Some(requested);
            state.failed_settings = None;
            state.last_error = None;
            self.known_warm.insert((requested, has_post));
            return requested;
        }

        // Settings already warmed on this device & shader epoch: switch immediately with 0 creates.
        if self.known_warm.contains(&(requested, has_post))
            && runtime.0.has_pipes()
            && runtime.0.shader_epoch() == current_epoch
        {
            state.generation = state.generation.saturating_add(1);
            if let Some(flight) = state.in_flight.take() {
                if let Some(q) = queue {
                    flight.handle.stop(q);
                }
                state.stale.push(flight.handle);
            }
            state.requested = Some(requested);
            state.applied = Some(requested);
            state.failed_settings = None;
            state.last_error = None;
            return requested;
        }

        // Already warming this exact requested settings.
        if state.in_flight.is_some() && state.requested == Some(requested) {
            return current_applied;
        }

        // Latched failure for this exact requested settings: do not retry or synchronously compile.
        if state.failed_settings == Some(requested) {
            state.requested = Some(requested);
            return current_applied;
        }

        // New distinct request: bump generation and stop any superseded in-flight warm.
        state.generation = state.generation.saturating_add(1);
        let generation = state.generation;
        state.requested = Some(requested);
        state.failed_settings = None;
        if let Some(flight) = state.in_flight.take() {
            if let Some(q) = queue {
                flight.handle.stop(q);
            }
            state.stale.push(flight.handle);
        }

        let Some(q) = queue else {
            // No warm queue installed: explicit direct draw.
            state.applied = Some(requested);
            state.last_error = None;
            self.known_warm.insert((requested, has_post));
            return requested;
        };

        if !q.is_started() || q.live_workers() == 0 {
            state.last_error = Some("warm queue has no live workers".into());
            state.failed_settings = Some(requested);
            return current_applied;
        }
        if q.device_id().is_some_and(|id| id != current_device) {
            state.last_error = Some("warm queue belongs to another device".into());
            state.failed_settings = Some(requested);
            return current_applied;
        }

        let mut warm_frame = frame.clone();
        requested.apply_to_extracted(&mut warm_frame);
        let mut copy = FrameRenderer::new();
        copy.force_material_anisotropy(runtime.0.material_anisotropy());
        copy.set_forward_variant_mode(Some(runtime.0.forward_variant_mode()));
        copy.set_forward_lite(Some(requested.forward_lite));
        let hook = self.hook.clone();
        let label = format!("frame key warm ({}, gen {generation})", view_id.label());

        let handle = q.warm_renderer(WarmTier::Map, label, copy, move |copy_renderer, dev| {
            if let Some(hook) = hook.as_ref() {
                hook(view_id, generation, requested, DeferredWarmPhase::BeforeCompile)?;
            }
            warm_copy_view(copy_renderer, dev, &warm_frame, view_index, requested, has_post)?;
            if let Some(hook) = hook.as_ref() {
                hook(view_id, generation, requested, DeferredWarmPhase::AfterCompile)?;
            }
            Ok(())
        });

        state.in_flight = Some(InFlightKeyWarm {
            generation,
            settings: requested,
            has_post,
            device_id: current_device,
            shader_epoch: current_epoch,
            handle,
        });
        state.last_error = None;
        current_applied
    }

    /// Polls pending warms, resolves `view_id`, applies the effective settings, and renders
    /// `view_index` of `frame` into `runtime`'s offscreen target of `format` and `size`.
    /// Returns the rendered target and the effective settings that were drawn.
    ///
    /// # Errors
    /// Returns the renderer's error string if rendering fails.
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(skip_all)]
    pub fn render_view_offscreen(
        &mut self,
        device: &RenderDevice,
        queue: Option<&PipelineWarmQueue>,
        runtime: &mut RuntimeRenderer,
        view_id: DeferredViewId,
        frame: &ExtractedFrame,
        view_index: usize,
        format: wgpu::TextureFormat,
        size: (u32, u32),
    ) -> Result<(crate::OffscreenTarget, DeferredFrameSettings), String> {
        self.poll(device, runtime);
        let effective = self.resolve_view(device, queue, runtime, view_id, frame, view_index, format);
        crate::surface::sync_window_frame(&mut runtime.0, frame);
        let prev_lite = runtime.0.forward_lite_override();
        let needs_lite_override =
            crate::forward_lite::frame_tier(effective.forward_lite, prev_lite) != effective.forward_lite;
        if needs_lite_override {
            runtime.0.set_forward_lite(Some(effective.forward_lite));
        }
        runtime.0.set_light_extras(frame.light_extras.clone());
        runtime.0.set_occlusion_view(view_index);
        runtime
            .0
            .set_outdoor_portals(frame.outdoor_portals_for(view_index));

        let (width, height) = (size.0.max(1), size.1.max(1));
        let srgb = matches!(effective.format, wgpu::TextureFormat::Rgba8UnormSrgb);
        let target = runtime.0.offscreen_target(device, width, height, srgb);
        let mut scene = frame.frame_scene(view_index, width, height);
        effective.apply_to_scene(&mut scene);
        let frame_target = FrameTarget::full(&target.view, effective.format, width, height)
            .with_color(Some(&target.texture));
        runtime.0.set_next_view_up(frame.view_up(view_index));
        let result = runtime
            .0
            .render_into(device, &scene, frame_target)
            .map_err(|err| err.to_string());
        if needs_lite_override {
            runtime.0.set_forward_lite(prev_lite);
        }
        result?;
        Ok((target, effective))
    }
}

/// Renders one tiny representative frame on `copy` to compile the keyed pipelines for `settings`.
fn warm_copy_view(
    copy: &mut FrameRenderer,
    device: &RenderDevice,
    frame: &ExtractedFrame,
    view_index: usize,
    settings: DeferredFrameSettings,
    has_post: bool,
) -> Result<(), String> {
    let w = WARM_FRAME_SIZE;
    let h = WARM_FRAME_SIZE;
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("frame key warm target"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: settings.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    crate::surface::sync_window_frame(copy, frame);
    copy.set_forward_lite(Some(settings.forward_lite));
    copy.set_light_extras(frame.light_extras.clone());
    let rounds = if has_post { 2 } else { 1 };
    for _ in 0..rounds {
        let mut scene = frame.frame_scene(view_index, w, h);
        settings.apply_to_scene(&mut scene);
        if !has_post {
            scene.post = None;
        }
        let target = FrameTarget::full(&view, settings.format, w, h).with_color(Some(&texture));
        copy.render_into(device, &scene, target)
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}
