// SPDX-License-Identifier: MPL-2.0
//! Portable pipeline inputs observed through the first presentation of a prepared scene.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use super::{PrepareError, io_err};
use crate::{FrameQuality, RenderDevice, RenderProfilePreset, pipeline_cache};

#[cfg(regia_prepare_capture)]
mod capture;
#[cfg(regia_prepare_capture)]
pub(crate) use capture::device_ready;
mod replay;

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct FileRecord {
    version: u32,
    engine_shaders: String,
    scene: String,
    profile: String,
    tier: String,
    window_format: wgpu_types::TextureFormat,
    prepare_format: wgpu_types::TextureFormat,
    hdr_format: wgpu_types::TextureFormat,
    msaa_samples: u32,
    ray_queries: bool,
    #[serde(default)]
    texture_arrays: bool,
    shaders: BTreeMap<String, Shader>,
    pipelines: Vec<Pipeline>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Shader {
    Wgsl { label: String, source: String },
    Naga(String),
}

impl Shader {
    fn digest(&self) -> String {
        let mut hash = blake3::Hasher::new();
        match self {
            Self::Wgsl { label, source } => {
                hash.update(b"wgsl");
                hash.update(&(label.len() as u64).to_le_bytes());
                hash.update(label.as_bytes());
                hash.update(source.as_bytes());
            }
            Self::Naga(module) => {
                hash.update(b"naga");
                hash.update(module.as_bytes());
            }
        }
        hash.finalize().to_hex().to_string()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
struct Layout {
    groups: Vec<Option<Vec<wgpu_types::BindGroupLayoutEntry>>>,
    immediate_size: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Stage {
    shader: String,
    entry: String,
    constants: BTreeMap<String, f64>,
    zero_initialize: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Buffer {
    stride: u64,
    step: wgpu_types::VertexStepMode,
    attributes: Vec<wgpu_types::VertexAttribute>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum PipelineKind {
    Compute { stage: Stage },
    Render(Box<RenderDescriptor>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RenderDescriptor {
    vertex: Stage,
    buffers: Vec<Option<Buffer>>,
    fragment: Option<Stage>,
    targets: Vec<Option<wgpu_types::ColorTargetState>>,
    primitive: wgpu_types::PrimitiveState,
    depth_stencil: Option<wgpu_types::DepthStencilState>,
    multisample: wgpu_types::MultisampleState,
    multiview_mask: Option<NonZeroU32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pipeline {
    label: String,
    layout: Layout,
    kind: PipelineKind,
}

impl Pipeline {
    fn stages(&self) -> impl Iterator<Item = &Stage> {
        let (first, second) = match &self.kind {
            PipelineKind::Compute { stage } => (stage, None),
            PipelineKind::Render(render) => (&render.vertex, render.fragment.as_ref()),
        };
        std::iter::once(first).chain(second)
    }
}

/// An immutable, portable scene prepare record. Pass selected records to [`super::run_with_records`].
#[derive(Clone)]
pub struct PrepareRecord {
    data: Arc<FileRecord>,
    pub(super) fingerprint: String,
}

impl std::fmt::Debug for PrepareRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrepareRecord")
            .field("scene", &self.scene())
            .field("tier", &self.tier())
            .field("pipelines", &self.pipeline_count())
            .finish()
    }
}

impl PrepareRecord {
    /// Reads the record once. The stamp fingerprints these same bytes even if the file is replaced.
    ///
    /// # Errors
    ///
    /// Returns a path-qualified error for an unreadable, incompatible or incomplete record.
    pub fn read(path: impl AsRef<Path>) -> Result<Self, PrepareError> {
        let path = path.as_ref();
        let invalid = |why: String| io_err(path, io::Error::new(io::ErrorKind::InvalidData, why));
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|e| io_err(path, e))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("scene prepare record exceeds 256 MiB".into()));
        }
        let data: FileRecord = serde_json::from_slice(&bytes).map_err(|e| invalid(e.to_string()))?;
        if data.version != VERSION || data.engine_shaders != pipeline_cache::engine_shader_hash() {
            return Err(invalid(
                "scene prepare record version or engine shader build differs".into(),
            ));
        }
        if data.pipelines.is_empty() || data.scene.is_empty() || data.tier.is_empty() {
            return Err(invalid(
                "scene prepare record has no scene, tier or pipelines".into(),
            ));
        }
        for pipeline in &data.pipelines {
            if pipeline.stages().any(|s| !data.shaders.contains_key(&s.shader)) {
                return Err(invalid(format!(
                    "{} references an absent shader module",
                    pipeline.label
                )));
            }
        }
        for (key, source) in &data.shaders {
            if source.digest() != *key {
                return Err(invalid("scene prepare shader digest mismatch".into()));
            }
        }
        Ok(Self {
            data: Arc::new(data),
            fingerprint: blake3::hash(&bytes).to_hex().to_string(),
        })
    }

    /// Host identifier of the recorded scene.
    #[must_use]
    pub fn scene(&self) -> &str {
        &self.data.scene
    }

    /// Host's installed quality tier for this capture.
    #[must_use]
    pub fn tier(&self) -> &str {
        &self.data.tier
    }

    /// Render profile selected by the packaging host for this record.
    #[must_use]
    pub fn profile(&self) -> &str {
        &self.data.profile
    }

    /// Number of distinct recorded render and compute descriptors.
    #[must_use]
    pub fn pipeline_count(&self) -> usize {
        self.data.pipelines.len()
    }

    pub(super) fn uses_ray_queries(&self) -> bool {
        self.data.ray_queries
    }

    pub(super) fn uses_texture_arrays(&self) -> bool {
        self.data.texture_arrays
    }
}

/// Install as a resource before the window device is created to record one scene on its
/// successful [`crate::SceneReady`] edge. Packaging builds enable the `prepare-record` feature.
/// A custom render loop can call [`Self::write`] after its warm completes.
#[derive(Resource)]
pub struct ScenePrepareRecording {
    scene: String,
    profile: RenderProfilePreset,
    tier: String,
    path: PathBuf,
    result: Option<Result<usize, String>>,
    #[cfg(regia_prepare_capture)]
    session: Option<capture::Session>,
}

impl ScenePrepareRecording {
    /// Starts collecting pipeline inputs, including bootstrap resources used again by the window.
    ///
    /// # Errors
    ///
    /// Capture requires a native packaging build and one active recorder per process.
    pub fn new(
        scene: impl Into<String>,
        profile: RenderProfilePreset,
        tier: impl Into<String>,
        path: impl Into<PathBuf>,
    ) -> Result<Self, PrepareError> {
        let scene = scene.into();
        let tier = tier.into();
        let path = path.into();
        if scene.is_empty() || tier.is_empty() || path.as_os_str().is_empty() {
            return Err(PrepareError::Warm(
                "scene, tier and record output path are required".into(),
            ));
        }
        #[cfg(regia_prepare_capture)]
        {
            Ok(Self {
                scene,
                profile,
                tier,
                path,
                result: None,
                session: Some(capture::Session::start()?),
            })
        }
        #[cfg(not(regia_prepare_capture))]
        {
            let _ = profile;
            Err(PrepareError::Warm(
                "recording needs a native build with the prepare-record feature and the matching wgpu-hal patch".into(),
            ))
        }
    }

    /// Identifier of the scene whose successful prepare completes this capture.
    #[must_use]
    pub fn scene(&self) -> &str {
        &self.scene
    }

    /// Capture output path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Completed descriptor count or the reason this capture failed. `None` while collecting.
    #[must_use]
    pub fn result(&self) -> Option<Result<usize, &str>> {
        self.result
            .as_ref()
            .map(|r| r.as_ref().copied().map_err(String::as_str))
    }

    /// Atomically publishes the descriptors collected on `device` since recording began.
    /// Uses the actual window format and the extracted frame's effective quality.
    ///
    /// # Errors
    ///
    /// Unsupported pipelines, a missing dependency or an output error fails the recording.
    pub fn write(
        &mut self,
        device: &RenderDevice,
        format: wgpu::TextureFormat,
        quality: &FrameQuality,
    ) -> Result<usize, PrepareError> {
        self.write_targets(device, format, format, quality)
    }

    fn write_targets(
        &mut self,
        device: &RenderDevice,
        window: wgpu::TextureFormat,
        format: wgpu::TextureFormat,
        quality: &FrameQuality,
    ) -> Result<usize, PrepareError> {
        if let Some(result) = &self.result {
            return result.clone().map_err(PrepareError::Warm);
        }
        #[cfg(regia_prepare_capture)]
        let result = self.write_native(device, window, format, quality);
        #[cfg(not(regia_prepare_capture))]
        let result = {
            let _ = (device, window, format, quality, self.profile, &self.tier);
            Err(PrepareError::Warm(
                "scene capture unavailable in this build".into(),
            ))
        };
        self.result = Some(result.as_ref().copied().map_err(ToString::to_string));
        result
    }

    #[cfg(regia_prepare_capture)]
    fn write_native(
        &mut self,
        device: &RenderDevice,
        window: wgpu::TextureFormat,
        format: wgpu::TextureFormat,
        quality: &FrameQuality,
    ) -> Result<usize, PrepareError> {
        let session = self
            .session
            .take()
            .ok_or_else(|| PrepareError::Warm("recording has finished".into()))?;
        let (shaders, pipelines) = session.finish(device).map_err(PrepareError::Warm)?;
        drop(session);
        let count = pipelines.len();
        let data = FileRecord {
            version: VERSION,
            engine_shaders: pipeline_cache::engine_shader_hash(),
            scene: self.scene.clone(),
            profile: self.profile.name().into(),
            tier: self.tier.clone(),
            window_format: window,
            prepare_format: format,
            hdr_format: match quality.hdr_target {
                crate::HdrTarget::Rg11B10 => wgpu::TextureFormat::Rg11b10Ufloat,
                crate::HdrTarget::Rgba16f => wgpu::TextureFormat::Rgba16Float,
            },
            msaa_samples: quality.msaa_samples,
            ray_queries: device
                .device
                .features()
                .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY),
            texture_arrays: device
                .device
                .features()
                .contains(crate::texture_table::TABLE_FEATURES),
            shaders,
            pipelines,
        };
        let bytes = serde_json::to_vec(&data).map_err(|e| io_err(&self.path, e.into()))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(PrepareError::Warm("scene prepare record exceeds 256 MiB".into()));
        }
        pipeline_cache::write_atomic(&self.path, &bytes).map_err(|e| io_err(&self.path, e))?;
        Ok(count)
    }
}

pub(crate) fn record_presented_scene(
    recording: Option<ResMut<ScenePrepareRecording>>,
    ready: Option<Res<crate::SceneReadiness>>,
    surfaces: Option<Res<crate::WindowSurfaces>>,
    device: Option<Res<RenderDevice>>,
    warm: Option<Res<crate::GameFrameWarm>>,
) {
    let (Some(mut recording), Some(ready)) = (recording, ready) else {
        return;
    };
    let status = ready.status();
    if recording.result.is_some() || !ready.is_ready() || status.map_id.as_deref() != Some(recording.scene())
    {
        return;
    }
    let _span = tracing::info_span!("write_scene_prepare_record").entered();
    let result = if status.timed_out
        || status.error.is_some()
        || status.complete != Some(true)
        || !status.presented_to_window
    {
        Err(PrepareError::Warm(
            "scene prepare did not complete and present the scene to a window".into(),
        ))
    } else if let (Some(device), Some(window), Some((format, quality))) = (
        device,
        surfaces.and_then(|s| s.primary_format()),
        warm.and_then(|w| w.prepared_target()),
    ) {
        recording.write_targets(&device, window, format, &quality)
    } else {
        Err(PrepareError::Warm(
            "scene ready without a window target and extracted frame".into(),
        ))
    };
    if let Err(error) = result {
        #[cfg(regia_prepare_capture)]
        {
            recording.session.take();
        }
        tracing::error!(%error, "scene prepare recording failed");
        recording.result = Some(Err(error.to_string()));
    }
}
