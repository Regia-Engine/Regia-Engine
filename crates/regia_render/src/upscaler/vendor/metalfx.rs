// SPDX-License-Identifier: MPL-2.0
//! Apple MetalFX scalers (ADR-16909).
//!
//! The temporal scaler is a vendor backend beside DLSS and XeSS ([`MetalFx`]); the spatial scaler
//! ([`MetalFxSpatial`]) is a separate entry point for an image without history and never stands in
//! for the temporal one. MetalFX is part of macOS: there is nothing to find or load, so a build
//! with the `metalfx` cargo feature on macOS either supports the device or reports why not.
//!
//! Everything here is target independent. The calls into Metal are in `native`, which on every
//! other target, or without the feature, is a stub that reports no support.
use super::{
    FeatureDesc, FeatureHandle, OptimalSettings, VendorEvalParams, VendorEvaluate, VendorRuntimeApi,
    VulkanExtensionRequest,
};
use crate::upscaler::plugin::{
    GpuTarget, InputContract, InputNeed, UpscaleError, UpscaleFrame, UpscaleTarget, VendorRuntime,
};
use crate::upscaler::{UpscaleQuality, VendorUpscaler, reason};
use std::sync::Mutex;

#[cfg(all(feature = "metalfx", target_os = "macos"))]
mod native;
#[cfg(not(all(feature = "metalfx", target_os = "macos")))]
#[path = "metalfx/stub.rs"]
mod native;

/// Whether this build contains the MetalFX binding: the `metalfx` cargo feature on macOS.
pub const BINDING_BUILT: bool = cfg!(all(feature = "metalfx", target_os = "macos"));

/// Set to `0`, `off` or `false`, this environment variable keeps MetalFX off.
pub const ENV_VAR: &str = "REGIA_METALFX";

/// The temporal scaler's inputs: depth and motion required, no masks, render-pixel motion to the
/// previous frame and the projection's own jitter, no Vulkan hook.
pub const CONTRACT: InputContract = InputContract {
    reactive: InputNeed::Unused,
    transparency: InputNeed::Unused,
    vulkan_device_hook: false,
    ..InputContract::VENDOR
};

/// The input scale (display ÷ render, per axis) assumed where the system cannot be asked: the
/// device query exists from macOS 14.
pub const DEFAULT_INPUT_SCALE: (f32, f32) = (1.0, 2.0);

const COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
const MOTION_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// What a device answers about MetalFX.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Support {
    temporal: bool,
    spatial: bool,
    input_scale: (f32, f32),
}

/// The state of MetalFX on the last render device, exposed through the agent protocol.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetalFxStatus {
    /// Runtime availability state (of the temporal scaler).
    pub runtime: VendorRuntime,
    /// Whether this build contains the binding ([`BINDING_BUILT`]).
    pub binding_built: bool,
    /// Whether the device supports the temporal scaler; `None` before a device was asked.
    pub temporal: Option<bool>,
    /// Whether the device supports the spatial scaler; `None` before a device was asked.
    pub spatial: Option<bool>,
    /// The display ÷ render range the temporal scaler accepts, `(min, max)`.
    pub input_scale: Option<(f32, f32)>,
    /// Why MetalFX is not usable, or the last failure: `disabled_by_env`, `not_metal`,
    /// `temporal_unsupported`, `create_failed`, `encode_failed`.
    pub code: Option<&'static str>,
}

impl MetalFxStatus {
    const fn new(runtime: VendorRuntime, code: Option<&'static str>) -> Self {
        Self {
            runtime,
            binding_built: BINDING_BUILT,
            temporal: None,
            spatial: None,
            input_scale: None,
            code,
        }
    }

    /// The state before a device was asked. The framework is part of the system, so a build with
    /// the binding has always found it.
    const fn before_device(binding_built: bool, disabled: bool) -> Self {
        if !binding_built {
            Self::new(VendorRuntime::NotBundled, None)
        } else if disabled {
            Self::new(VendorRuntime::ReportsUnsupported, Some("disabled_by_env"))
        } else {
            Self::new(VendorRuntime::Found, None)
        }
    }

    /// The state a device's answer gives; `None` is a device that is not Metal.
    fn from_support(support: Option<Support>) -> Self {
        let Some(support) = support else {
            return Self::new(VendorRuntime::ReportsUnsupported, Some("not_metal"));
        };
        let (runtime, code) = if support.temporal {
            (VendorRuntime::Ready, None)
        } else {
            (VendorRuntime::ReportsUnsupported, Some("temporal_unsupported"))
        };
        Self {
            temporal: Some(support.temporal),
            spatial: Some(support.spatial),
            input_scale: support.temporal.then_some(support.input_scale),
            ..Self::new(runtime, code)
        }
    }
}

static STATUS: Mutex<Option<MetalFxStatus>> = Mutex::new(None);

fn status_with<T>(f: impl FnOnce(&mut MetalFxStatus) -> T) -> T {
    let mut guard = STATUS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    f(guard.get_or_insert_with(|| MetalFxStatus::before_device(BINDING_BUILT, disabled())))
}

/// The state of MetalFX on the last render device. Reading it asks no device.
#[must_use]
pub fn metalfx_status() -> MetalFxStatus {
    status_with(|status| *status)
}

fn env_disables(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value.trim(), "0" | "off" | "false"))
}

fn disabled() -> bool {
    env_disables(regia_core::brand::env_var(ENV_VAR).ok().as_deref())
}

/// What MetalFX answers for `device`, without changing the recorded state.
#[must_use]
pub fn status_on_device(device: &wgpu::Device) -> MetalFxStatus {
    if !BINDING_BUILT || disabled() {
        return MetalFxStatus::before_device(BINDING_BUILT, true);
    }
    MetalFxStatus::from_support(native::support(device))
}

/// The runtime state of the temporal scaler on `device` ([`status_on_device`]).
#[must_use]
pub fn runtime_on_device(device: &wgpu::Device) -> VendorRuntime {
    status_on_device(device).runtime
}

/// Records what a new render device answers ([`metalfx_status`]). Creates no scaler.
pub(crate) fn probe_device(device: &wgpu::Device) {
    if BINDING_BUILT {
        let status = status_on_device(device);
        status_with(|recorded| *recorded = status);
    }
}

fn record_failure(code: &'static str, error: &str) {
    status_with(|status| status.code = Some(code));
    tracing::warn!(
        code,
        error,
        "MetalFX failed; using the built-in temporal upscaler"
    );
}

/// The smallest and largest input the scale range allows for `display`. The bounds round inward,
/// so display ÷ input never leaves the range.
fn input_limits(display: (u32, u32), scale: (f32, f32)) -> ((u32, u32), (u32, u32)) {
    // Below 1 the scaler would shrink the image; the contract never renders above the display.
    let least = f64::from(scale.0).max(1.0);
    let most = f64::from(scale.1).max(least);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let axis = |size: u32| {
        let low = (f64::from(size) / most).ceil() as u32;
        let high = (f64::from(size) / least).floor() as u32;
        (low.clamp(1, size.max(1)), high.clamp(1, size.max(1)))
    };
    let (x, y) = (axis(display.0), axis(display.1));
    ((x.0, y.0), (x.1.max(x.0), y.1.max(y.0)))
}

/// The mode's render sizes (ADR-324's rule) moved inside the device's input scale range: on a
/// device limited to 2.0, Ultra Performance renders at half the display size, not a third.
fn settings_for(display: (u32, u32), mode: UpscaleQuality, scale: (f32, f32)) -> OptimalSettings {
    let rule = OptimalSettings::from_rule(display, mode);
    let (low, high) = input_limits(display, scale);
    let inside = |size: (u32, u32)| (size.0.clamp(low.0, high.0), size.1.clamp(low.1, high.1));
    OptimalSettings {
        render_size: inside(rule.render_size),
        render_min: inside(rule.render_min),
        render_max: inside(rule.render_max),
        sharpness: rule.sharpness,
    }
}

/// What an image has to be for a scaler to read or write it.
#[derive(Debug, Clone, Copy)]
struct ImageNeed {
    input: &'static str,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
    size: (u32, u32),
    /// The image may be larger than `size` (the scaler reads its top-left part).
    larger_ok: bool,
}

/// The properties of a texture the scalers depend on.
#[derive(Debug, Clone, Copy)]
struct ImageFacts {
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
    size: (u32, u32),
    /// Sample count, mip levels and layers are all 1 and the dimension is 2D.
    plain: bool,
}

impl ImageFacts {
    fn of(texture: &wgpu::Texture) -> Self {
        Self {
            format: texture.format(),
            usage: texture.usage(),
            size: (texture.width(), texture.height()),
            plain: texture.sample_count() == 1
                && texture.mip_level_count() == 1
                && texture.depth_or_array_layers() == 1
                && texture.dimension() == wgpu::TextureDimension::D2,
        }
    }
}

/// MetalFX gets the whole texture behind a view and Metal's validation aborts the process on a
/// wrong one, so every property is checked first.
fn check_image(facts: ImageFacts, need: ImageNeed) -> Result<(), UpscaleError> {
    let ImageNeed { input, format, .. } = need;
    if facts.format != format {
        return Err(UpscaleError::Backend(format!(
            "metalfx {input}: format {:?}, expected {format:?}",
            facts.format
        )));
    }
    if !facts.plain {
        return Err(UpscaleError::Backend(format!(
            "metalfx {input}: needs a 2D texture with one sample, mip level and layer"
        )));
    }
    if !facts.usage.contains(need.usage) {
        return Err(UpscaleError::Backend(format!(
            "metalfx {input}: usage {:?} lacks {:?}",
            facts.usage,
            need.usage - facts.usage
        )));
    }
    let fits = if need.larger_ok {
        facts.size.0 >= need.size.0 && facts.size.1 >= need.size.1
    } else {
        facts.size == need.size
    };
    if fits {
        Ok(())
    } else {
        Err(UpscaleError::SizeMismatch {
            input,
            got: facts.size,
            expected: need.size,
        })
    }
}

/// The scaler multiplies the color by the exposure: a value it could not use becomes 1.
fn exposure_bits(exposure: f32) -> u16 {
    let usable = exposure.is_finite() && exposure > 0.0;
    crate::ibl::f16_bits(if usable { exposure.min(65504.0) } else { 1.0 })
}

/// How a temporal scaler is created. Only the binding reads the fields.
#[cfg_attr(not(all(feature = "metalfx", target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
struct TemporalDesc {
    input: (u32, u32),
    output: (u32, u32),
    input_scale: (f32, f32),
    auto_exposure: bool,
    depth_reversed: bool,
}

/// One frame of the temporal scaler. Only the binding reads the fields.
#[cfg_attr(not(all(feature = "metalfx", target_os = "macos")), allow(dead_code))]
struct TemporalInputs<'a> {
    color: &'a wgpu::Texture,
    depth: &'a wgpu::Texture,
    motion: &'a wgpu::Texture,
    exposure: &'a wgpu::Texture,
    output: &'a wgpu::Texture,
    render_size: (u32, u32),
    jitter: [f32; 2],
    motion_scale: [f32; 2],
    reset: bool,
}

struct Feature {
    handle: FeatureHandle,
    scaler: native::TemporalScaler,
    display: (u32, u32),
    exposure: wgpu::Texture,
    /// The value in `exposure`, as binary16 bits.
    exposure_bits: Option<u16>,
}

struct Live {
    device: wgpu::Device,
    input_scale: (f32, f32),
    features: Vec<Feature>,
    next: u64,
}

/// The MetalFX temporal scaler behind the renderer's vendor API, or an unavailable stub.
pub struct MetalFx {
    state: VendorRuntime,
    live: Option<Live>,
}

impl MetalFx {
    /// Attaches to a render device. A device without support is reported as a runtime state.
    #[must_use]
    pub fn for_device(device: &wgpu::Device) -> Self {
        let status = status_on_device(device);
        if BINDING_BUILT {
            status_with(|recorded| *recorded = status);
        }
        Self {
            state: status.runtime,
            live: (status.runtime == VendorRuntime::Ready).then(|| Live {
                device: device.clone(),
                input_scale: status.input_scale.unwrap_or(DEFAULT_INPUT_SCALE),
                features: Vec::new(),
                next: 1,
            }),
        }
    }

    fn unavailable(&self) -> UpscaleError {
        UpscaleError::RuntimeUnavailable {
            reason: self.state.blocker().unwrap_or(reason::SDK_NOT_BUNDLED),
        }
    }
}

impl VendorRuntimeApi for MetalFx {
    fn contract(&self) -> InputContract {
        CONTRACT
    }

    fn vendor(&self) -> VendorUpscaler {
        VendorUpscaler::MetalFx
    }

    fn runtime(&self) -> VendorRuntime {
        self.state
    }

    fn vulkan_extensions(&self) -> Result<VulkanExtensionRequest, UpscaleError> {
        if self.live.is_some() {
            Ok(VulkanExtensionRequest::default())
        } else {
            Err(self.unavailable())
        }
    }

    fn optimal_settings(
        &self,
        display: (u32, u32),
        mode: UpscaleQuality,
    ) -> Result<OptimalSettings, UpscaleError> {
        let live = self.live.as_ref().ok_or_else(|| self.unavailable())?;
        Ok(settings_for(display, mode, live.input_scale))
    }

    fn release_feature(&mut self, handle: FeatureHandle) {
        if let Some(live) = &mut self.live {
            live.features.retain(|feature| feature.handle != handle);
        }
    }
}

impl VendorEvaluate<GpuTarget> for MetalFx {
    fn create_feature(
        &mut self,
        ctx: &mut <GpuTarget as UpscaleTarget>::Context<'_>,
        desc: &FeatureDesc,
        settings: &OptimalSettings,
    ) -> Result<FeatureHandle, UpscaleError> {
        let unavailable = self.unavailable();
        let live = self.live.as_mut().ok_or(unavailable)?;
        if *ctx.device != live.device {
            return Err(UpscaleError::Backend("metalfx device_mismatch".into()));
        }
        if desc.flags.motion_vectors_jittered || !desc.flags.motion_vectors_render_size {
            return Err(UpscaleError::Backend(
                "metalfx motion: needs render-size vectors without jitter".into(),
            ));
        }
        let _span = tracing::info_span!("metalfx_create_scaler").entered();
        let scaler = native::TemporalScaler::create(
            ctx.device,
            &TemporalDesc {
                input: settings.render_max,
                output: desc.display_size,
                input_scale: live.input_scale,
                auto_exposure: desc.flags.auto_exposure,
                depth_reversed: desc.flags.depth_inverted,
            },
        )
        .map_err(|error| {
            record_failure("create_failed", &error);
            UpscaleError::Backend(format!("metalfx create_failed: {error}"))
        })?;
        let exposure = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("metalfx exposure"),
            size: wgpu::Extent3d::default(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let handle = FeatureHandle(live.next);
        live.next += 1;
        live.features.push(Feature {
            handle,
            scaler,
            display: desc.display_size,
            exposure,
            exposure_bits: None,
        });
        Ok(handle)
    }

    fn evaluate(
        &mut self,
        handle: FeatureHandle,
        ctx: &mut <GpuTarget as UpscaleTarget>::Context<'_>,
        frame: &UpscaleFrame<'_, wgpu::TextureView>,
        eval: &VendorEvalParams,
    ) -> Result<(), UpscaleError> {
        let unavailable = self.unavailable();
        let live = self.live.as_mut().ok_or(unavailable)?;
        if *ctx.device != live.device {
            return Err(UpscaleError::Backend("metalfx device_mismatch".into()));
        }
        let _span = tracing::info_span!("metalfx_vendor_evaluate").entered();
        let feature = live
            .features
            .iter_mut()
            .find(|feature| feature.handle == handle)
            .ok_or_else(|| UpscaleError::Backend("metalfx feature_not_found".into()))?;
        let depth = frame.depth.ok_or(UpscaleError::MissingInput { input: "depth" })?;
        let motion = frame
            .motion
            .ok_or(UpscaleError::MissingInput { input: "motion" })?;
        let (color, depth) = (frame.color.texture(), depth.texture());
        let (motion, output) = (motion.texture(), ctx.output.texture());
        for (texture, input, format) in [
            (color, "color", COLOR_FORMAT),
            (depth, "depth", DEPTH_FORMAT),
            (motion, "motion", MOTION_FORMAT),
        ] {
            let need = ImageNeed {
                input,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                size: eval.render_size,
                larger_ok: true,
            };
            check_image(ImageFacts::of(texture), need)?;
        }
        check_image(
            ImageFacts::of(output),
            ImageNeed {
                input: "output",
                format: COLOR_FORMAT,
                usage: OUTPUT_USAGE,
                size: feature.display,
                larger_ok: false,
            },
        )?;
        let bits = exposure_bits(eval.exposure);
        if feature.exposure_bits != Some(bits) {
            ctx.queue.write_texture(
                feature.exposure.as_image_copy(),
                &bits.to_le_bytes(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(2),
                    rows_per_image: Some(1),
                },
                wgpu::Extent3d::default(),
            );
            feature.exposure_bits = Some(bits);
        }
        let commands = feature
            .scaler
            .encode(
                ctx.device,
                &TemporalInputs {
                    color,
                    depth,
                    motion,
                    exposure: &feature.exposure,
                    output,
                    render_size: eval.render_size,
                    jitter: eval.jitter,
                    motion_scale: eval.motion_scale,
                    reset: eval.reset,
                },
            )
            .map_err(|error| {
                record_failure("encode_failed", &error);
                UpscaleError::Backend(format!("metalfx encode_failed: {error}"))
            })?;
        let fresh = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame after metalfx"),
            });
        let before = std::mem::replace(ctx.encoder, fresh);
        ctx.finished.push(before.finish());
        ctx.finished.push(commands);
        status_with(|status| {
            status.runtime = VendorRuntime::Ready;
            status.code = None;
        });
        Ok(())
    }
}

/// The scalers write their output as a storage image or a render target, whichever they choose.
const OUTPUT_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::TEXTURE_BINDING
    .union(wgpu::TextureUsages::STORAGE_BINDING)
    .union(wgpu::TextureUsages::RENDER_ATTACHMENT);

/// What the spatial scaler's color values are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpatialColor {
    /// Display-referred values with a perceptual transfer (a tonemapped, encoded image), 0–1.
    #[default]
    Perceptual,
    /// Display-referred linear values, 0–1.
    Linear,
    /// Scene-referred linear values, not limited to 1.
    Hdr,
}

/// How a [`MetalFxSpatial`] is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpatialDesc {
    /// Size of the image to enlarge.
    pub input: (u32, u32),
    /// Size of the result, not smaller than `input` on either axis.
    pub output: (u32, u32),
    /// Format of both images: `Rgba16Float`, `Rgba8Unorm` or `Bgra8Unorm`.
    pub format: wgpu::TextureFormat,
    /// What the color values are.
    pub color: SpatialColor,
}

impl SpatialDesc {
    fn check(&self) -> Result<(), UpscaleError> {
        let (input, output) = (self.input, self.output);
        if input.0 == 0 || input.1 == 0 || input.0 > output.0 || input.1 > output.1 {
            return Err(UpscaleError::InvalidSize {
                render: input,
                display: output,
            });
        }
        if matches!(
            self.format,
            wgpu::TextureFormat::Rgba16Float
                | wgpu::TextureFormat::Rgba8Unorm
                | wgpu::TextureFormat::Bgra8Unorm
        ) {
            Ok(())
        } else {
            Err(UpscaleError::Backend(format!(
                "metalfx spatial: format {:?} is not supported",
                self.format
            )))
        }
    }
}

/// The MetalFX spatial scaler: enlarges one finished image, with no depth, motion or history.
///
/// It is not a [`VendorUpscaler`]: it neither anti-aliases nor accumulates, so nothing selects it
/// in place of a temporal upscaler.
pub struct MetalFxSpatial {
    device: wgpu::Device,
    desc: SpatialDesc,
    scaler: native::SpatialScaler,
    output: wgpu::Texture,
}

impl MetalFxSpatial {
    /// Creates the scaler and its output texture.
    ///
    /// # Errors
    ///
    /// The build has no binding, the device does not support the scaler, or `desc` is invalid.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, desc: SpatialDesc) -> Result<Self, UpscaleError> {
        desc.check()?;
        let status = status_on_device(device);
        if status.spatial != Some(true) {
            let runtime = match status.runtime {
                // The device was asked and supports only the temporal scaler.
                VendorRuntime::Ready => VendorRuntime::ReportsUnsupported,
                other => other,
            };
            return Err(UpscaleError::RuntimeUnavailable {
                reason: runtime.blocker().unwrap_or(reason::SDK_NOT_BUNDLED),
            });
        }
        let limit = device.limits().max_texture_dimension_2d;
        if desc.output.0 > limit || desc.output.1 > limit {
            return Err(UpscaleError::InvalidSize {
                render: desc.input,
                display: desc.output,
            });
        }
        let scaler = native::SpatialScaler::create(device, &desc)
            .map_err(|error| UpscaleError::Backend(format!("metalfx spatial create_failed: {error}")))?;
        let output = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("metalfx spatial output"),
            size: wgpu::Extent3d {
                width: desc.output.0,
                height: desc.output.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: desc.format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        // wgpu clears a texture before its first read unless wgpu itself wrote it, and it does not
        // see the scaler's writes: one clear now marks the texture initialised.
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("metalfx spatial output clear"),
        });
        let view = output.create_view(&wgpu::TextureViewDescriptor::default());
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("metalfx spatial output clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        }));
        queue.submit([encoder.finish()]);
        Ok(Self {
            device: device.clone(),
            desc,
            scaler,
            output,
        })
    }

    /// What the scaler was created for.
    #[must_use]
    pub const fn desc(&self) -> SpatialDesc {
        self.desc
    }

    /// The texture [`Self::upscale`] writes (sampled, copy source).
    #[must_use]
    pub const fn output(&self) -> &wgpu::Texture {
        &self.output
    }

    /// Records one upscale of `color` into [`Self::output`]. The caller submits the returned
    /// buffer after the work that writes `color` and before the work that reads the output.
    ///
    /// # Errors
    ///
    /// `color` is not a sampled texture of the created size and format on the same device.
    pub fn upscale(&mut self, color: &wgpu::Texture) -> Result<wgpu::CommandBuffer, UpscaleError> {
        let _span = tracing::info_span!("metalfx_spatial").entered();
        check_image(
            ImageFacts::of(color),
            ImageNeed {
                input: "color",
                format: self.desc.format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                size: self.desc.input,
                larger_ok: false,
            },
        )?;
        self.scaler
            .encode(&self.device, color, &self.output)
            .map_err(|error| UpscaleError::Backend(format!("metalfx spatial encode_failed: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [UpscaleQuality; 5] = [
        UpscaleQuality::Native,
        UpscaleQuality::Quality,
        UpscaleQuality::Balanced,
        UpscaleQuality::Performance,
        UpscaleQuality::UltraPerformance,
    ];

    #[test]
    fn modes_keep_the_engine_ratios_on_a_device_that_reaches_three() {
        let display = (2560, 1440);
        for mode in MODES {
            let settings = settings_for(display, mode, (1.0, 3.0));
            let rule = OptimalSettings::from_rule(display, mode);
            let near = |a: (u32, u32), b: (u32, u32)| a.0.abs_diff(b.0) <= 1 && a.1.abs_diff(b.1) <= 1;
            assert!(near(settings.render_size, rule.render_size), "{mode:?}");
            assert!(near(settings.render_min, rule.render_min), "{mode:?}");
        }
        assert_eq!(
            settings_for((3840, 2160), UpscaleQuality::Performance, (1.0, 3.0)).render_size,
            (1920, 1080)
        );
    }

    #[test]
    fn a_narrower_input_scale_raises_the_low_modes() {
        let settings = settings_for(
            (2560, 1440),
            UpscaleQuality::UltraPerformance,
            DEFAULT_INPUT_SCALE,
        );
        assert_eq!(settings.render_size, (1280, 720));
        assert_eq!(settings.render_min, (1280, 720));
        assert_eq!(settings.render_max, (1280, 720));
        let quality = settings_for((2560, 1440), UpscaleQuality::Quality, DEFAULT_INPUT_SCALE);
        assert_eq!(quality.render_size, (1707, 960));
    }

    #[test]
    fn every_answer_is_sane_and_inside_the_scale_range() {
        for display in [(1, 1), (2, 3), (640, 360), (853, 481), (1512, 982), (3456, 2234)] {
            for mode in MODES {
                for scale in [(1.0, 3.0), (1.0, 2.0), (1.0, 1.0), (0.5, 1.5), (3.0, 1.0)] {
                    let settings = settings_for(display, mode, scale);
                    assert!(settings.is_sane_for(display), "{display:?} {mode:?} {scale:?}");
                    // A display of a few pixels has no whole input size inside every range.
                    if display.0 >= 640 && scale.0 <= 1.0 {
                        let ratio = f64::from(display.0) / f64::from(settings.render_min.0);
                        assert!(ratio <= f64::from(scale.1) + 1e-9, "{display:?} {mode:?} {ratio}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_environment_switch_takes_the_usual_off_words() {
        for off in ["0", "off", "false", " off "] {
            assert!(env_disables(Some(off)), "{off:?}");
        }
        for on in [None, Some("1"), Some("on"), Some("")] {
            assert!(!env_disables(on), "{on:?}");
        }
    }

    #[test]
    fn the_state_names_what_is_missing() {
        let state = |binding, off| {
            let status = MetalFxStatus::before_device(binding, off);
            (status.runtime, status.code)
        };
        assert_eq!(state(false, false), (VendorRuntime::NotBundled, None));
        assert_eq!(state(false, true), (VendorRuntime::NotBundled, None));
        assert_eq!(state(true, false), (VendorRuntime::Found, None));
        assert_eq!(
            state(true, true),
            (VendorRuntime::ReportsUnsupported, Some("disabled_by_env"))
        );

        let other = MetalFxStatus::from_support(None);
        assert_eq!(other.runtime, VendorRuntime::ReportsUnsupported);
        assert_eq!(other.code, Some("not_metal"));
        let spatial_only = MetalFxStatus::from_support(Some(Support {
            temporal: false,
            spatial: true,
            input_scale: DEFAULT_INPUT_SCALE,
        }));
        assert_eq!(spatial_only.runtime, VendorRuntime::ReportsUnsupported);
        assert_eq!(spatial_only.code, Some("temporal_unsupported"));
        assert_eq!(spatial_only.spatial, Some(true));
        assert_eq!(spatial_only.input_scale, None);
        let both = MetalFxStatus::from_support(Some(Support {
            temporal: true,
            spatial: true,
            input_scale: (1.0, 3.0),
        }));
        assert_eq!((both.runtime, both.code), (VendorRuntime::Ready, None));
        assert_eq!(both.input_scale, Some((1.0, 3.0)));
    }

    #[test]
    fn without_the_binding_the_recorded_state_is_not_bundled() {
        let status = metalfx_status();
        assert_eq!(status.binding_built, BINDING_BUILT);
        if !BINDING_BUILT {
            assert_eq!(status.runtime, VendorRuntime::NotBundled);
            assert_eq!(status.temporal, None);
        }
    }

    #[test]
    fn the_contract_needs_depth_and_motion_and_no_vulkan_hook() {
        assert_eq!(CONTRACT.depth, InputNeed::Required);
        assert_eq!(CONTRACT.motion, InputNeed::Required);
        assert_eq!(CONTRACT.reactive, InputNeed::Unused);
        assert_eq!(CONTRACT.transparency, InputNeed::Unused);
        const { assert!(!CONTRACT.vulkan_device_hook) };
    }

    #[test]
    fn an_image_the_scaler_cannot_use_is_refused() {
        let need = ImageNeed {
            input: "color",
            format: COLOR_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            size: (320, 180),
            larger_ok: true,
        };
        let good = ImageFacts {
            format: COLOR_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
            size: (320, 180),
            plain: true,
        };
        assert_eq!(check_image(good, need), Ok(()));
        let larger = ImageFacts {
            size: (384, 200),
            ..good
        };
        assert_eq!(check_image(larger, need), Ok(()));
        let exact = ImageNeed {
            larger_ok: false,
            ..need
        };
        let mismatch = check_image(larger, exact);
        assert!(matches!(
            mismatch,
            Err(UpscaleError::SizeMismatch { input: "color", .. })
        ));
        for bad in [
            ImageFacts {
                format: wgpu::TextureFormat::Rgba8Unorm,
                ..good
            },
            ImageFacts { plain: false, ..good },
            ImageFacts {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                ..good
            },
        ] {
            assert!(
                matches!(check_image(bad, need), Err(UpscaleError::Backend(_))),
                "{bad:?}"
            );
        }
        let small = ImageFacts {
            size: (319, 180),
            ..good
        };
        assert!(matches!(
            check_image(small, need),
            Err(UpscaleError::SizeMismatch { .. })
        ));
    }

    #[test]
    fn an_unusable_exposure_becomes_one() {
        let one = crate::ibl::f16_bits(1.0);
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(exposure_bits(bad), one, "{bad}");
        }
        assert_eq!(exposure_bits(0.5), crate::ibl::f16_bits(0.5));
        assert_eq!(exposure_bits(1.0e9), crate::ibl::f16_bits(65504.0));
    }

    #[test]
    fn a_spatial_scaler_only_enlarges_and_only_known_formats() {
        let desc = SpatialDesc {
            input: (640, 360),
            output: (1280, 720),
            format: wgpu::TextureFormat::Rgba8Unorm,
            color: SpatialColor::default(),
        };
        assert_eq!(desc.check(), Ok(()));
        for (input, output) in [((0, 360), (1280, 720)), ((1281, 360), (1280, 720))] {
            let bad = SpatialDesc {
                input,
                output,
                ..desc
            };
            assert!(matches!(bad.check(), Err(UpscaleError::InvalidSize { .. })));
        }
        let format = SpatialDesc {
            format: wgpu::TextureFormat::R8Unorm,
            ..desc
        };
        assert!(matches!(format.check(), Err(UpscaleError::Backend(_))));
    }
}
