// SPDX-License-Identifier: MPL-2.0
//! The MetalFX calls (ADR-16909): the only place that reaches wgpu's Metal objects for the scalers.
//!
//! Invariants every block below keeps:
//! - **Device:** a scaler, its textures and its command buffer belong to one `MTLDevice`; textures
//!   of another are refused ([`raw_textures`]).
//! - **Resource states:** wgpu creates textures with Metal's tracked hazard mode, so Metal itself
//!   orders the scaler's reads and writes against wgpu's passes. No barrier is needed.
//! - **Command-buffer order:** a scaler is encoded on a fresh wgpu command buffer that holds nothing
//!   else ([`record`]); the caller submits it between the work before and after the upscale.
//! - **Lifetime:** wgpu's command buffers do not retain what they use, and wgpu does not know what
//!   the scaler uses. [`record`] keeps the scaler and every texture alive until the GPU has
//!   finished the buffer.
//! - **Threads:** a scaler is configured and encoded by its one owner through `&mut` at the public
//!   seam; other threads only drop references to it.
#![allow(unsafe_code)]
use super::{SpatialColor, SpatialDesc, Support, TemporalDesc, TemporalInputs};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2::{ClassType as _, sel};
use objc2_metal::{MTLCommandBuffer, MTLDevice, MTLPixelFormat, MTLResource as _, MTLTexture};
use objc2_metal_fx::{
    MTLFXSpatialScaler, MTLFXSpatialScalerBase as _, MTLFXSpatialScalerColorProcessingMode,
    MTLFXSpatialScalerDescriptor, MTLFXTemporalScaler, MTLFXTemporalScalerBase as _,
    MTLFXTemporalScalerDescriptor,
};

type Metal = wgpu::hal::api::Metal;
type RawTexture = Retained<ProtocolObject<dyn MTLTexture>>;

/// The `MTLDevice` of a wgpu device, `None` on another backend.
fn raw_device(device: &wgpu::Device) -> Option<Retained<ProtocolObject<dyn MTLDevice>>> {
    // SAFETY: the hal device is only read; the clone is a counted reference to the `MTLDevice`,
    // and the guard is dropped before this function returns.
    unsafe { device.as_hal::<Metal>().map(|hal| hal.raw_device().clone()) }
}

/// The `MTLTexture`s of `textures`, which must all belong to `device`.
fn raw_textures<const N: usize>(
    device: &ProtocolObject<dyn MTLDevice>,
    textures: [&wgpu::Texture; N],
) -> Result<[RawTexture; N], String> {
    use objc2::Message as _;
    let mut out = Vec::with_capacity(N);
    for texture in textures {
        // SAFETY: the hal texture is only read; `retain` takes a counted reference to the
        // `MTLTexture`, and the guard is dropped at the end of the statement.
        let raw = unsafe { texture.as_hal::<Metal>().map(|hal| hal.raw_handle().retain()) }
            .ok_or("a texture is destroyed or not a Metal texture")?;
        if !std::ptr::eq(&raw const *raw.device(), &raw const *device) {
            return Err("a texture belongs to another device".into());
        }
        out.push(raw);
    }
    out.try_into().map_err(|_| String::from("texture count"))
}

/// Records `encode` on a command buffer of its own and keeps `held` until the GPU finished it.
fn record<T: Send + 'static>(
    device: &wgpu::Device,
    label: &'static str,
    held: T,
    encode: impl FnOnce(&ProtocolObject<dyn MTLCommandBuffer>),
) -> Result<wgpu::CommandBuffer, String> {
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
    // SAFETY: the encoder is fresh, so no wgpu pass is open on its command buffer. `encode` adds
    // MetalFX's work and neither ends, commits nor keeps the buffer, and it cannot reach `encoder`.
    let recorded = unsafe {
        encoder.as_hal_mut::<Metal, _, _>(|hal| {
            let raw = hal?.raw_command_buffer()?;
            autoreleasepool(|_| encode(raw));
            Some(())
        })
    };
    recorded.ok_or("the device has no open Metal command buffer")?;
    let commands = encoder.finish();
    commands.on_submitted_work_done(move || drop(held));
    Ok(commands)
}

/// What `device` answers about both scalers; `None` when it is not a Metal device.
pub(super) fn support(device: &wgpu::Device) -> Option<Support> {
    let device = raw_device(device)?;
    let query = sel!(supportedInputContentMinScaleForDevice:);
    let has_query = MTLFXTemporalScalerDescriptor::class()
        .class_method(query)
        .is_some();
    // SAFETY: class queries with a live device; the scale pair is called only where the running
    // system has it (macOS 14), and only for a device that supports the scaler.
    Some(autoreleasepool(|_| unsafe {
        let temporal = MTLFXTemporalScalerDescriptor::supportsDevice(&device);
        let input_scale = if temporal && has_query {
            (
                MTLFXTemporalScalerDescriptor::supportedInputContentMinScaleForDevice(&device),
                MTLFXTemporalScalerDescriptor::supportedInputContentMaxScaleForDevice(&device),
            )
        } else {
            super::DEFAULT_INPUT_SCALE
        };
        Support {
            temporal,
            spatial: MTLFXSpatialScalerDescriptor::supportsDevice(&device),
            input_scale,
        }
    }))
}

/// A counted reference to a scaler.
struct Shared<T: ?Sized>(Retained<ProtocolObject<T>>);

impl<T: ?Sized> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

// SAFETY: Objective-C reference counts are atomic and Metal objects have no thread affinity, so a
// scaler may be used and released on any thread. `Shared` has no method of its own; the scalers
// below call theirs only from `encode`, whose owner holds the backend by `&mut`.
unsafe impl<T: ?Sized> Send for Shared<T> {}
// SAFETY: as above: a shared reference only allows cloning, which is an atomic retain.
unsafe impl<T: ?Sized> Sync for Shared<T> {}

/// A temporal scaler for one input and output size.
pub(super) struct TemporalScaler {
    scaler: Shared<dyn MTLFXTemporalScaler>,
    depth_reversed: bool,
}

impl TemporalScaler {
    pub(super) fn create(device: &wgpu::Device, desc: &TemporalDesc) -> Result<Self, String> {
        let device = raw_device(device).ok_or("not a Metal device")?;
        // SAFETY: plain property setters on a new descriptor, with sizes the caller checked against
        // the device's limits and scale range, then a creation call on a device that reported
        // support. A refusal is `None`.
        let scaler = autoreleasepool(|_| unsafe {
            let raw = MTLFXTemporalScalerDescriptor::new();
            raw.setColorTextureFormat(MTLPixelFormat::RGBA16Float);
            raw.setDepthTextureFormat(MTLPixelFormat::Depth32Float);
            raw.setMotionTextureFormat(MTLPixelFormat::RGBA16Float);
            raw.setOutputTextureFormat(MTLPixelFormat::RGBA16Float);
            raw.setInputWidth(desc.input.0 as usize);
            raw.setInputHeight(desc.input.1 as usize);
            raw.setOutputWidth(desc.output.0 as usize);
            raw.setOutputHeight(desc.output.1 as usize);
            raw.setAutoExposureEnabled(desc.auto_exposure);
            // The render size may move inside the range every frame (dynamic resolution).
            raw.setInputContentPropertiesEnabled(true);
            raw.setInputContentMinScale(desc.input_scale.0);
            raw.setInputContentMaxScale(desc.input_scale.1);
            raw.newTemporalScalerWithDevice(&device)
        })
        .ok_or_else(|| format!("no temporal scaler for {:?} to {:?}", desc.input, desc.output))?;
        Ok(Self {
            scaler: Shared(scaler),
            depth_reversed: desc.depth_reversed,
        })
    }

    pub(super) fn encode(
        &self,
        device: &wgpu::Device,
        inputs: &TemporalInputs<'_>,
    ) -> Result<wgpu::CommandBuffer, String> {
        let textures = [
            inputs.color,
            inputs.depth,
            inputs.motion,
            inputs.exposure,
            inputs.output,
        ];
        let raw = raw_device(device).ok_or("not a Metal device")?;
        let [color, depth, motion, exposure, output] = raw_textures(&raw, textures)?;
        let held = (self.scaler.clone(), textures.map(wgpu::Texture::clone));
        let scaler = &*self.scaler.0;
        record(device, "metalfx temporal", held, |commands| {
            // SAFETY: the textures have the formats, sizes and usages the scaler was created for
            // (checked by the caller) and live on its device. The scaler reads its properties
            // during `encodeToCommandBuffer`, `record` keeps all of them until the GPU is done, and
            // the texture properties are cleared so that the scaler keeps none of them afterwards.
            unsafe {
                scaler.setInputContentWidth(inputs.render_size.0 as usize);
                scaler.setInputContentHeight(inputs.render_size.1 as usize);
                scaler.setColorTexture(Some(&color));
                scaler.setDepthTexture(Some(&depth));
                scaler.setMotionTexture(Some(&motion));
                scaler.setExposureTexture(Some(&exposure));
                scaler.setOutputTexture(Some(&output));
                scaler.setJitterOffsetX(inputs.jitter[0]);
                scaler.setJitterOffsetY(inputs.jitter[1]);
                scaler.setMotionVectorScaleX(inputs.motion_scale[0]);
                scaler.setMotionVectorScaleY(inputs.motion_scale[1]);
                scaler.setReset(inputs.reset);
                scaler.setDepthReversed(self.depth_reversed);
                scaler.encodeToCommandBuffer(commands);
                scaler.setColorTexture(None);
                scaler.setDepthTexture(None);
                scaler.setMotionTexture(None);
                scaler.setExposureTexture(None);
                scaler.setOutputTexture(None);
            }
        })
    }
}

/// A spatial scaler for one input and output size.
pub(super) struct SpatialScaler {
    scaler: Shared<dyn MTLFXSpatialScaler>,
}

impl SpatialScaler {
    pub(super) fn create(device: &wgpu::Device, desc: &SpatialDesc) -> Result<Self, String> {
        let device = raw_device(device).ok_or("not a Metal device")?;
        let format = match desc.format {
            wgpu::TextureFormat::Rgba16Float => MTLPixelFormat::RGBA16Float,
            wgpu::TextureFormat::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
            wgpu::TextureFormat::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
            other => return Err(format!("format {other:?}")),
        };
        let mode = match desc.color {
            SpatialColor::Perceptual => MTLFXSpatialScalerColorProcessingMode::Perceptual,
            SpatialColor::Linear => MTLFXSpatialScalerColorProcessingMode::Linear,
            SpatialColor::Hdr => MTLFXSpatialScalerColorProcessingMode::HDR,
        };
        // SAFETY: as in `TemporalScaler::create`.
        let scaler = autoreleasepool(|_| unsafe {
            let raw = MTLFXSpatialScalerDescriptor::new();
            raw.setColorTextureFormat(format);
            raw.setOutputTextureFormat(format);
            raw.setInputWidth(desc.input.0 as usize);
            raw.setInputHeight(desc.input.1 as usize);
            raw.setOutputWidth(desc.output.0 as usize);
            raw.setOutputHeight(desc.output.1 as usize);
            raw.setColorProcessingMode(mode);
            raw.newSpatialScalerWithDevice(&device)
        })
        .ok_or_else(|| format!("no spatial scaler for {:?} to {:?}", desc.input, desc.output))?;
        Ok(Self {
            scaler: Shared(scaler),
        })
    }

    pub(super) fn encode(
        &self,
        device: &wgpu::Device,
        color: &wgpu::Texture,
        output: &wgpu::Texture,
    ) -> Result<wgpu::CommandBuffer, String> {
        let raw = raw_device(device).ok_or("not a Metal device")?;
        let [raw_color, raw_output] = raw_textures(&raw, [color, output])?;
        let held = (self.scaler.clone(), [color.clone(), output.clone()]);
        let scaler = &*self.scaler.0;
        record(device, "metalfx spatial", held, |commands| {
            // SAFETY: as in `TemporalScaler::encode`.
            unsafe {
                scaler.setInputContentWidth(raw_color.width());
                scaler.setInputContentHeight(raw_color.height());
                scaler.setColorTexture(Some(&raw_color));
                scaler.setOutputTexture(Some(&raw_output));
                scaler.encodeToCommandBuffer(commands);
                scaler.setColorTexture(None);
                scaler.setOutputTexture(None);
            }
        })
    }
}
