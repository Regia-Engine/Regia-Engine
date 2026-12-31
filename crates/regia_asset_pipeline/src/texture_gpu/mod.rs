// SPDX-License-Identifier: MPL-2.0
//! Channel packing and texture effects on the GPU, with a CPU path that gives the same bytes
//! (ADR-16020, `docs/specs/12-assets.md`).
//!
//! A [`TextureProcessor`] runs on a [`RenderDevice`] or on the CPU. Both work on images of four
//! unorm16 channels and use the same integer arithmetic, so a result does not depend on the
//! machine that made it. A decoded [`SourceImage`] is converted and uploaded once; every effect
//! and pack that reads it shares that upload. A chain of effects ([`TextureProcessor::apply`],
//! [`TextureProcessor::continue_chain`]) stays on the GPU until [`TextureProcessor::read`] or
//! [`TextureProcessor::pack`] asks for bytes.
//!
//! [`export_texpack`] writes a `.texpack.ron` recipe's packed image as a PNG, and
//! [`export_effects`] writes several effect results of one source.

mod cpu;
mod effects;
mod export;
mod gpu;
mod uploads;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use regia_render::{RenderDevice, RenderError};
use serde::{Deserialize, Serialize};

use crate::texture_pack::PackChannel;
use cpu::Texel;
pub use effects::{
    BoxBlur, ChannelMask, ChannelPick, Channels, Levels, MAX_BLUR_RADIUS, MAX_EFFECTS, PickedChannel,
    TextureEffect,
};
pub use export::{EffectOutput, EffectsExport, TexpackExport, TextureFile, export_effects, export_texpack};
pub use gpu::shader_contract_rows;
use uploads::{Conversion, Uploads};

/// Bytes of converted sources a processor keeps for later effects.
const UPLOAD_BUDGET: u64 = 512 << 20;

/// Error codes of this module.
pub mod codes {
    /// The GPU was asked for and no adapter or device is available.
    pub const NO_ADAPTER: &str = "texture_gpu_no_adapter";
    /// The GPU was asked for and the image does not fit the device's limits.
    pub const LIMIT: &str = "texture_gpu_limit";
    /// The GPU was asked for and the device failed the work.
    pub const DEVICE: &str = "texture_gpu_device";
    /// An image has no texels, or its bytes do not match its size.
    pub const BAD_IMAGE: &str = "texture_gpu_bad_image";
    /// A pack mixes image sizes, names an image or channel that is not there, or an image belongs
    /// to another processor.
    pub const BAD_PACK: &str = "texture_gpu_bad_pack";
    /// An effect parameter is out of range, or a chain is too long.
    pub const BAD_EFFECT: &str = "texture_gpu_bad_effect";
    /// An output path is not a `.png`, is the source, or is named twice.
    pub const BAD_OUTPUT: &str = "texture_gpu_bad_output";
    /// An output file could not be written.
    pub const WRITE: &str = "texture_gpu_write";
}

/// A texture job that could not run: a stable code and a message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct TextureGpuError {
    /// One of [`codes`].
    pub code: &'static str,
    /// What is wrong.
    pub message: String,
}

impl TextureGpuError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The stable error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }
}

/// Where texture work should run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextureBackendChoice {
    /// The GPU when there is a hardware adapter and the image fits it, else the CPU.
    #[default]
    Auto,
    /// The CPU.
    Cpu,
    /// The GPU, software adapters included; an error instead of the CPU when it cannot run.
    Gpu,
}

impl FromStr for TextureBackendChoice {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "auto" => Ok(Self::Auto),
            "cpu" => Ok(Self::Cpu),
            "gpu" => Ok(Self::Gpu),
            _ => Err(format!("`{text}` is not one of auto, cpu, gpu")),
        }
    }
}

/// Where texture work ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextureBackend {
    /// On the CPU.
    Cpu,
    /// On the GPU.
    Gpu,
}

/// How an image's R, G and B bytes store their values. Alpha is always linear.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextureEncoding {
    /// The stored values are the values (roughness, height, masks).
    #[default]
    Linear,
    /// sRGB encoded (base color).
    Srgb,
}

impl FromStr for TextureEncoding {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "linear" => Ok(Self::Linear),
            "srgb" => Ok(Self::Srgb),
            _ => Err(format!("`{text}` is not one of linear, srgb")),
        }
    }
}

/// A decoded RGBA8 source. Its identity (the `Arc`) is what shared uploads are keyed by, so pass
/// clones of one `Arc` to the effects that should share it.
#[derive(Debug, PartialEq, Eq)]
pub struct SourceImage {
    width: u32,
    height: u32,
    rgba8: Vec<u8>,
}

impl SourceImage {
    /// An image of row-major RGBA8 texels.
    ///
    /// # Errors
    /// [`codes::BAD_IMAGE`] when an edge is zero or `rgba8` is not `width * height * 4` bytes.
    pub fn new(width: u32, height: u32, rgba8: Vec<u8>) -> Result<Arc<Self>, TextureGpuError> {
        // Two `u32` edges fit in 64 bits, their byte count need not.
        let want = (u64::from(width) * u64::from(height)).checked_mul(4);
        if want == Some(0) || want != Some(rgba8.len() as u64) {
            return Err(TextureGpuError::new(
                codes::BAD_IMAGE,
                format!("a {width}x{height} RGBA8 image with {} bytes", rgba8.len()),
            ));
        }
        Ok(Arc::new(Self { width, height, rgba8 }))
    }

    /// Width, texels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height, texels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Row-major RGBA8.
    #[must_use]
    pub fn rgba8(&self) -> &[u8] {
        &self.rgba8
    }
}

#[derive(Clone)]
enum Working {
    Cpu(Arc<Vec<Texel>>),
    Gpu { device: u64, buffer: wgpu::Buffer },
}

/// An image between effects: four linear unorm16 channels, in GPU memory when its work ran there.
#[derive(Clone)]
pub struct WorkingImage {
    width: u32,
    height: u32,
    data: Working,
}

impl WorkingImage {
    /// Width, texels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height, texels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Where the image is held.
    #[must_use]
    pub fn backend(&self) -> TextureBackend {
        match self.data {
            Working::Cpu(_) => TextureBackend::Cpu,
            Working::Gpu { .. } => TextureBackend::Gpu,
        }
    }
}

/// What one output channel of [`TextureProcessor::pack`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackSlot {
    /// The same byte everywhere.
    Constant(u8),
    /// A channel of one of the images.
    Image {
        /// Index into the pack's images.
        image: usize,
        /// 0 red, 1 green, 2 blue, 3 alpha.
        channel: usize,
        /// Store `255 - v`.
        invert: bool,
    },
}

/// Packed RGBA8 texels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessedImage {
    /// Width, texels.
    pub width: u32,
    /// Height, texels.
    pub height: u32,
    /// Row-major RGBA8.
    pub rgba8: Vec<u8>,
    /// Where the pack ran.
    pub backend: TextureBackend,
}

/// What a processor moved to and from the GPU since it was created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferStats {
    /// Converted sources uploaded.
    pub uploads: u64,
    /// Uses of a source that was already converted.
    pub uploads_shared: u64,
    /// Bytes uploaded.
    pub upload_bytes: u64,
    /// Compute dispatches.
    pub dispatches: u64,
    /// Results read back.
    pub readbacks: u64,
    /// Bytes read back.
    pub readback_bytes: u64,
}

#[derive(Default)]
struct Stats {
    uploads: AtomicU64,
    uploads_shared: AtomicU64,
    upload_bytes: AtomicU64,
    dispatches: AtomicU64,
    readbacks: AtomicU64,
    readback_bytes: AtomicU64,
}

impl Stats {
    fn upload(&self, bytes: u64) {
        self.uploads.fetch_add(1, Ordering::Relaxed);
        self.upload_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn dispatched(&self, count: u64) {
        self.dispatches.fetch_add(count, Ordering::Relaxed);
    }

    fn read_back(&self, bytes: u64) {
        self.readbacks.fetch_add(1, Ordering::Relaxed);
        self.readback_bytes.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Runs channel packs and texture effects on one GPU device or on the CPU.
pub struct TextureProcessor {
    gpu: Option<gpu::Gpu>,
    required: bool,
    fallback: Mutex<Option<String>>,
    uploads: Mutex<Uploads<Working>>,
    stats: Stats,
}

impl TextureProcessor {
    fn new(gpu: Option<gpu::Gpu>, required: bool, fallback: Option<String>) -> Self {
        Self {
            gpu,
            required,
            fallback: Mutex::new(fallback),
            uploads: Mutex::new(Uploads::new(UPLOAD_BUDGET)),
            stats: Stats::default(),
        }
    }

    /// A processor that works on the CPU.
    #[must_use]
    pub fn cpu() -> Self {
        Self::new(None, false, None)
    }

    /// A processor on a device the caller already has. [`TextureBackendChoice::Auto`] uses the CPU
    /// when the device is a software adapter.
    #[must_use]
    pub fn with_device(device: &RenderDevice, choice: TextureBackendChoice) -> Self {
        let info = device.adapter.get_info();
        match choice {
            TextureBackendChoice::Cpu => Self::cpu(),
            TextureBackendChoice::Auto if info.device_type == wgpu::DeviceType::Cpu => {
                Self::new(None, false, Some(format!("{} is a software adapter", info.name)))
            }
            choice => Self::new(
                Some(gpu::Gpu::new(device)),
                choice == TextureBackendChoice::Gpu,
                None,
            ),
        }
    }

    /// A processor on its own headless device, opened only when `choice` can use one.
    ///
    /// # Errors
    /// [`codes::NO_ADAPTER`] when `choice` is [`TextureBackendChoice::Gpu`] and no device opens.
    pub fn open(choice: TextureBackendChoice) -> Result<Self, TextureGpuError> {
        Self::open_with(choice, RenderDevice::headless)
    }

    /// [`Self::open`] with the function that opens the device.
    ///
    /// # Errors
    /// [`codes::NO_ADAPTER`] when `choice` is [`TextureBackendChoice::Gpu`] and `open` fails.
    pub fn open_with(
        choice: TextureBackendChoice,
        open: impl FnOnce() -> Result<RenderDevice, RenderError>,
    ) -> Result<Self, TextureGpuError> {
        if choice == TextureBackendChoice::Cpu {
            return Ok(Self::cpu());
        }
        match open() {
            Ok(device) => Ok(Self::with_device(&device, choice)),
            Err(error) if choice == TextureBackendChoice::Gpu => {
                Err(TextureGpuError::new(codes::NO_ADAPTER, error.to_string()))
            }
            Err(error) => {
                tracing::info!("texture work runs on the CPU: {error}");
                Ok(Self::new(None, false, Some(error.to_string())))
            }
        }
    }

    /// Why work that could have used the GPU ran on the CPU, if it did (the latest reason).
    #[must_use]
    pub fn fallback(&self) -> Option<String> {
        self.fallback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The transfers so far.
    #[must_use]
    pub fn stats(&self) -> TransferStats {
        let s = &self.stats;
        let read = |v: &AtomicU64| v.load(Ordering::Relaxed);
        TransferStats {
            uploads: read(&s.uploads),
            uploads_shared: read(&s.uploads_shared),
            upload_bytes: read(&s.upload_bytes),
            dispatches: read(&s.dispatches),
            readbacks: read(&s.readbacks),
            readback_bytes: read(&s.readback_bytes),
        }
    }

    /// Records why the GPU declined a job, or returns the reason when the GPU was required.
    fn declined(&self, error: TextureGpuError) -> Result<(), TextureGpuError> {
        if self.required {
            return Err(error);
        }
        tracing::info!("texture work continues on the CPU: {error}");
        *self.fallback.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.to_string());
        Ok(())
    }

    /// `source` converted, uploaded unless an earlier use still holds it.
    fn upload(
        &self,
        source: &Arc<SourceImage>,
        conversion: Conversion,
    ) -> Result<WorkingImage, TextureGpuError> {
        let image = |data| WorkingImage {
            width: source.width,
            height: source.height,
            data,
        };
        // Held over the conversion, so two threads asking for one source convert it once.
        let mut uploads = self.uploads.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(data) = uploads.get(source, conversion) {
            self.stats.uploads_shared.fetch_add(1, Ordering::Relaxed);
            return Ok(image(data));
        }
        let texels = cpu::convert(source, conversion);
        let bytes = texels.len() as u64 * gpu::TEXEL_BYTES;
        let on_gpu = match &self.gpu {
            Some(gpu) => match gpu.upload(&texels, &self.stats) {
                Ok(buffer) => Some(Working::Gpu {
                    device: gpu.device_id(),
                    buffer,
                }),
                Err(error) => {
                    self.declined(error)?;
                    None
                }
            },
            None => None,
        };
        let data = on_gpu.unwrap_or_else(|| Working::Cpu(Arc::new(texels)));
        uploads.insert(source, conversion, data.clone(), bytes);
        Ok(image(data))
    }

    /// The GPU and buffer of `image` when it is held there.
    fn on_gpu<'a>(
        &'a self,
        image: &'a WorkingImage,
    ) -> Result<Option<(&'a gpu::Gpu, &'a wgpu::Buffer)>, TextureGpuError> {
        match (&image.data, &self.gpu) {
            (Working::Cpu(_), _) => Ok(None),
            (Working::Gpu { device, buffer }, Some(gpu)) if *device == gpu.device_id() => {
                Ok(Some((gpu, buffer)))
            }
            (Working::Gpu { .. }, _) => Err(TextureGpuError::new(
                codes::BAD_PACK,
                "the image is on another processor's device",
            )),
        }
    }

    fn texels(&self, image: &WorkingImage) -> Result<Arc<Vec<Texel>>, TextureGpuError> {
        match (&image.data, self.on_gpu(image)?) {
            (Working::Cpu(texels), _) => Ok(Arc::clone(texels)),
            (Working::Gpu { .. }, Some((gpu, buffer))) => Ok(Arc::new(gpu.download(buffer, &self.stats)?)),
            (Working::Gpu { .. }, None) => {
                Err(TextureGpuError::new(codes::BAD_PACK, "the image has no device"))
            }
        }
    }

    /// Runs `effects` in order on `source`, whose bytes are stored as `encoding`. Nothing is read
    /// back. Calls that pass the same `Arc` and encoding share one upload.
    ///
    /// # Errors
    /// [`codes::BAD_EFFECT`], or the GPU's reason when it is required.
    pub fn apply(
        &self,
        source: &Arc<SourceImage>,
        encoding: TextureEncoding,
        effects: &[TextureEffect],
    ) -> Result<WorkingImage, TextureGpuError> {
        // Parameters first: a bad chain uploads nothing.
        let passes = effects::passes(effects)?;
        let conversion = match encoding {
            TextureEncoding::Linear => Conversion::Linear,
            TextureEncoding::Srgb => Conversion::Srgb,
        };
        let image = self.upload(source, conversion)?;
        self.run(&image, &passes)
    }

    /// Runs more `effects` on the result of an earlier chain, without a readback.
    ///
    /// # Errors
    /// [`codes::BAD_EFFECT`], [`codes::BAD_PACK`] when `image` is another processor's, or the GPU's
    /// reason when it is required.
    pub fn continue_chain(
        &self,
        image: &WorkingImage,
        effects: &[TextureEffect],
    ) -> Result<WorkingImage, TextureGpuError> {
        self.run(image, &effects::passes(effects)?)
    }

    fn run(&self, image: &WorkingImage, passes: &[effects::Pass]) -> Result<WorkingImage, TextureGpuError> {
        let gpu = self.on_gpu(image)?;
        if passes.is_empty() {
            return Ok(image.clone());
        }
        let size = (image.width, image.height);
        let result = |data| WorkingImage {
            width: size.0,
            height: size.1,
            data,
        };
        if let Some((gpu, buffer)) = gpu {
            match gpu.run_chain(buffer, size, passes, &self.stats) {
                Ok(buffer) => {
                    return Ok(result(Working::Gpu {
                        device: gpu.device_id(),
                        buffer,
                    }));
                }
                Err(error) => self.declined(error)?,
            }
        }
        let _span = tracing::info_span!("texture_cpu_chain", passes = passes.len()).entered();
        let mut texels = self.texels(image)?;
        for pass in passes {
            texels = Arc::new(cpu::run_pass(&texels, size.0, size.1, pass));
        }
        Ok(result(Working::Cpu(texels)))
    }

    /// Packs channels of up to four images of one size into RGBA8, R, G and B stored as `encoding`.
    ///
    /// # Errors
    /// [`codes::BAD_PACK`], or the GPU's reason when it is required.
    pub fn pack(
        &self,
        images: &[&WorkingImage],
        slots: &[PackSlot; 4],
        encoding: TextureEncoding,
    ) -> Result<ProcessedImage, TextureGpuError> {
        let bad = |message: String| Err(TextureGpuError::new(codes::BAD_PACK, message));
        let Some(first) = images.first() else {
            return bad("a pack needs at least one image".into());
        };
        let size = (first.width, first.height);
        if images.len() > 4 {
            return bad(format!("{} images in one pack; the most is 4", images.len()));
        }
        if let Some(other) = images.iter().find(|i| (i.width, i.height) != size) {
            return bad(format!(
                "a {}x{} image with a {}x{} image",
                other.width, other.height, size.0, size.1
            ));
        }
        for slot in slots {
            if let PackSlot::Image { image, channel, .. } = *slot
                && (image >= images.len() || channel > 3)
            {
                return bad(format!("channel {channel} of image {image} of {}", images.len()));
            }
        }
        let result = |rgba8, backend| ProcessedImage {
            width: size.0,
            height: size.1,
            rgba8,
            backend,
        };
        let held = images
            .iter()
            .map(|i| self.on_gpu(i))
            .collect::<Result<Vec<_>, _>>()?;
        if let (Some(gpu), Some(buffers)) = (
            &self.gpu,
            held.iter()
                .map(|h| h.map(|(_, buffer)| buffer))
                .collect::<Option<Vec<_>>>(),
        ) {
            match gpu.pack(&buffers, size, slots, encoding, &self.stats) {
                Ok(rgba8) => return Ok(result(rgba8, TextureBackend::Gpu)),
                Err(error) => self.declined(error)?,
            }
        }
        let _span = tracing::info_span!("texture_cpu_pack").entered();
        let texels = images
            .iter()
            .map(|i| self.texels(i))
            .collect::<Result<Vec<_>, _>>()?;
        let texels: Vec<&[Texel]> = texels.iter().map(|t| t.as_slice()).collect();
        let count = size.0 as usize * size.1 as usize;
        Ok(result(
            cpu::pack(&texels, count, slots, encoding),
            TextureBackend::Cpu,
        ))
    }

    /// The RGBA8 bytes of `image`, R, G and B stored as `encoding`.
    ///
    /// # Errors
    /// As [`Self::pack`].
    pub fn read(
        &self,
        image: &WorkingImage,
        encoding: TextureEncoding,
    ) -> Result<ProcessedImage, TextureGpuError> {
        let slots = std::array::from_fn(|channel| PackSlot::Image {
            image: 0,
            channel,
            invert: false,
        });
        self.pack(&[image], &slots, encoding)
    }

    /// Packs an occlusion map (its red) and a metallic-roughness map (green roughness, blue
    /// metalness) into occlusion, roughness, metalness and 255: [`crate::pack_orm_rgba8`] for
    /// separate RGBA8 maps of one size. A missing map gives occlusion 255, roughness 255 and
    /// metalness 0.
    ///
    /// # Errors
    /// [`codes::BAD_PACK`] when both maps are missing or their sizes differ, or the GPU's reason
    /// when it is required.
    pub fn pack_orm(
        &self,
        occlusion: Option<&Arc<SourceImage>>,
        metallic_roughness: Option<&Arc<SourceImage>>,
    ) -> Result<ProcessedImage, TextureGpuError> {
        let mut images = Vec::with_capacity(2);
        let mut add = |source: Option<&Arc<SourceImage>>| -> Result<Option<usize>, TextureGpuError> {
            let Some(source) = source else { return Ok(None) };
            images.push(self.upload(source, Conversion::Linear)?);
            Ok(Some(images.len() - 1))
        };
        let (ao, mr) = (add(occlusion)?, add(metallic_roughness)?);
        let slot = |image: Option<usize>, channel, missing| {
            image.map_or(PackSlot::Constant(missing), |image| PackSlot::Image {
                image,
                channel,
                invert: false,
            })
        };
        let slots = [
            slot(ao, 0, 255),
            slot(mr, 1, 255),
            slot(mr, 2, 0),
            PackSlot::Constant(255),
        ];
        self.pack(
            &images.iter().collect::<Vec<_>>(),
            &slots,
            TextureEncoding::Linear,
        )
    }

    /// Whether recipe packs should come here rather than to the CPU packer.
    pub(crate) fn has_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    /// Packs a recipe's `channels` from its sources, all resized to one size already. `None` when no
    /// channel reads a source (there is nothing to upload).
    pub(crate) fn pack_recipe(
        &self,
        sources: &BTreeMap<String, Arc<SourceImage>>,
        channels: [&PackChannel; 4],
    ) -> Result<Option<ProcessedImage>, TextureGpuError> {
        let mut used: Vec<(*const SourceImage, Conversion)> = Vec::with_capacity(4);
        let mut images = Vec::with_capacity(4);
        let mut slots = [PackSlot::Constant(0); 4];
        for (slot, channel) in slots.iter_mut().zip(channels) {
            *slot = match channel {
                PackChannel::Constant(value) => {
                    PackSlot::Constant(crate::texture_pack::constant_byte(*value))
                }
                PackChannel::Source {
                    source,
                    channel,
                    invert,
                } => {
                    let Some(image) = sources.get(source) else {
                        return Err(TextureGpuError::new(
                            codes::BAD_PACK,
                            format!("no source `{source}`"),
                        ));
                    };
                    let (conversion, channel) = match channel.as_str() {
                        "r" => (Conversion::Linear, 0),
                        "g" => (Conversion::Linear, 1),
                        "b" => (Conversion::Linear, 2),
                        "a" => (Conversion::Linear, 3),
                        _ => (Conversion::Luma, 0),
                    };
                    let key = (Arc::as_ptr(image), conversion);
                    let index = match used.iter().position(|k| *k == key) {
                        Some(index) => index,
                        None => {
                            images.push(self.upload(image, conversion)?);
                            used.push(key);
                            images.len() - 1
                        }
                    };
                    PackSlot::Image {
                        image: index,
                        channel,
                        invert: *invert,
                    }
                }
            };
        }
        if images.is_empty() {
            return Ok(None);
        }
        self.pack(
            &images.iter().collect::<Vec<_>>(),
            &slots,
            TextureEncoding::Linear,
        )
        .map(Some)
    }
}
