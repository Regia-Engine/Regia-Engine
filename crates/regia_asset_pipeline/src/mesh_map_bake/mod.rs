// SPDX-License-Identifier: MPL-2.0
//! Mesh-map baker for the asset pipeline and the editor.
//!
//! The low mesh is rasterized in UV space. Each covered texel casts a cage ray at the
//! high mesh and writes the requested maps. The runtime does not link this module.
//!
//! Texel `(x, y)`, with `y` counted from the top of the image, maps to UV
//! `((x + 0.5) / width, (y + 0.5) / height)`, so V = 0 is the top (glTF 2.0).
//! Tangent frames are MikkTSpace, with a geometric fallback when that fit fails.
//!
//! Cage rays follow the GPU Gems 3 chapter 22 baking setup (a ray from outside the
//! low surface back along its normal, or from a user cage of the same vertex order).
//! Ambient occlusion and bent normals follow Real-Time Rendering, 4th ed., § 11.3,
//! with the sphere reference from <https://iquilezles.org/articles/sphereao/>.
//!
//! Every ray goes through one bounding-volume hierarchy, on the CPU or in compute kernels. The
//! CPU is the reference and the default. The map is baked in bands of rows, so a bake to files
//! ([`bake_to_dir`]) needs memory for a band and not for the whole map.

mod batch;
mod bvh;
mod dilate;
mod engine;
#[cfg(test)]
mod feature_tests;
mod gpu;
mod host;
mod output;
mod parts;
mod skew;
use output::write_atomic;

pub use batch::{
    BATCH_FORMAT, BATCH_FORMAT_VERSION, BatchItem, BatchItemReport, BatchManifest, BatchOutput, BatchReport,
    batch_migration_sources, batch_schema_fingerprint, parse_batch_manifest, run_batch,
};
pub use host::{agent_bake, agent_bake_batch, agent_stale};
pub use parts::{NameMatch, PartReport};
pub use skew::{RayDirection, SkewBase, SkewCorrection, SkewMap};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::{Arc, Mutex};

/// Rust and WGSL struct rows of the ray kernels (`regia_render::shader_contract`, ADR-3002).
#[must_use]
pub fn shader_contract_rows() -> Vec<regia_render::ContractRow> {
    gpu::contract_rows()
}

/// Resolution cap of the library and of `MBK1` files. The agent's single bake uses a lower cap.
pub const MAX_RESOLUTION: u32 = 8192;
/// Triangle cap of each mesh. The GPU copy of a mesh this large fits the 128 MiB storage binding
/// that WebGPU guarantees.
pub const MAX_TRIS: u32 = 2_000_000;
/// Largest [`BakeSettings::padding`].
pub const MAX_PADDING: u32 = 512;

/// Parameters the handler rejected.
pub const ERR_BAD_PARAMS: &str = "mesh_bake_bad_params";
/// The cancel flag was set between texels.
pub const ERR_CANCELLED: &str = "mesh_bake_cancelled";
/// A mesh is above [`MAX_TRIS`], or the scene does not fit the GPU's buffers.
pub const ERR_TOO_LARGE: &str = "mesh_bake_too_large";
/// A compute dispatch or readback failed.
pub const ERR_GPU: &str = "mesh_bake_gpu";
/// A texture or the sidecar could not be written or read.
pub const ERR_IO: &str = "mesh_bake_io";
/// The bake stopped for a reason that is not one of the codes above.
pub const ERR_FAILED: &str = "mesh_bake_failed";

/// Registry name of the `.meshbake.ron` sidecar (ADR-15461).
pub const MESHBAKE_FORMAT: &str = "meshbake";
/// Current sidecar version. Version 1 is the first version.
pub const MESHBAKE_FORMAT_VERSION: u32 = 1;
/// Registry name of the `MBK1` map image (ADR-15461).
pub const MBK1_FORMAT: &str = "mbk1";
/// Current `MBK1` version. Version 1 has no version word in the file.
pub const MBK1_FORMAT_VERSION: u32 = 1;
/// Four-byte magic at the start of an `MBK1` file.
pub const MBK1_MAGIC: [u8; 4] = *b"MBK1";
/// Bytes before the packed samples: magic, width, height, channel count.
pub const MBK1_HEADER_BYTES: usize = 16;

const RAY_EPS: f32 = 1.0e-4;
const DET_EPS: f32 = 1.0e-8;
/// Barycentric slack shared with the GPU tracer. Edge rays disagree by a few ulps
/// between the two evaluators; without this slack a CPU hit is a GPU miss and the
/// texel stays zero.
const BARY_EPS: f32 = 1.0e-3;
const MISS_CAP: usize = 4096;
const AO_BIAS: f32 = 1.0e-3;
const THICKNESS_BIAS: f32 = 0.05;

/// Failure from [`bake_cpu`], [`bake_gpu`] or the sidecar helpers.
#[derive(Clone, Debug)]
pub struct BakeError {
    /// Stable lowercase code (`mesh_bake_*`).
    pub code: &'static str,
    /// What failed, for logs and the agent message.
    pub message: String,
}

impl BakeError {
    /// A bake error with a stable code.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for BakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for BakeError {}

/// Which map to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapKind {
    /// High shading normal in the low mesh's tangent frame, stored as `n * 0.5 + 0.5`.
    Normal,
    /// Visibility, `1` minus cosine-weighted occlusion. `1` is unoccluded.
    AmbientOcclusion,
    /// Mean normal change in the tangent plane, stored as `0.5 + 0.5 * clamp(κ, -1, 1)`.
    Curvature,
    /// Distance along the reversed normal divided by [`BakeSettings::thickness_distance`].
    /// No hit stores `1`.
    Thickness,
    /// High-mesh hit position after [`BakeSettings::world_from_object`].
    WorldPosition,
    /// High-mesh hit position in the positions' space.
    ObjectPosition,
    /// High-mesh triangle material id. Float stores the id; unorm stores `id / 255`.
    MaterialId,
    /// High-mesh vertex color, RGBA. Missing colors store zero.
    VertexColor,
    /// Average unoccluded cosine-weighted direction, in the low tangent frame.
    BentNormal,
    /// Signed distance from the low surface to the high mesh along the cage ray, positive
    /// outward. Float stores the distance; unorm stores its place in [`HeightInfo::range`].
    /// Texels without a hit and without padding store distance `0` before that step.
    Height,
}

impl MapKind {
    /// Stable name used in JSON, file names and the sidecar.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::AmbientOcclusion => "ambient_occlusion",
            Self::Curvature => "curvature",
            Self::Thickness => "thickness",
            Self::WorldPosition => "world_position",
            Self::ObjectPosition => "object_position",
            Self::MaterialId => "material_id",
            Self::VertexColor => "vertex_color",
            Self::BentNormal => "bent_normal",
            Self::Height => "height",
        }
    }

    /// Parse [`MapKind::as_str`]. `ao` is accepted as [`MapKind::AmbientOcclusion`].
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "normal" => Some(Self::Normal),
            "ambient_occlusion" | "ao" => Some(Self::AmbientOcclusion),
            "curvature" => Some(Self::Curvature),
            "thickness" => Some(Self::Thickness),
            "world_position" => Some(Self::WorldPosition),
            "object_position" => Some(Self::ObjectPosition),
            "material_id" => Some(Self::MaterialId),
            "vertex_color" => Some(Self::VertexColor),
            "bent_normal" => Some(Self::BentNormal),
            "height" => Some(Self::Height),
            _ => None,
        }
    }

    /// Components stored per texel.
    pub fn channels(self) -> usize {
        match self {
            Self::Normal | Self::BentNormal | Self::WorldPosition | Self::ObjectPosition => 3,
            Self::VertexColor => 4,
            Self::AmbientOcclusion | Self::Curvature | Self::Thickness | Self::MaterialId | Self::Height => 1,
        }
    }
}

/// Bit depth of a baked map.
///
/// Normal and bent-normal values are `n * 0.5 + 0.5` in every format. Float position
/// stores raw coordinates; unorm position normalizes by the high mesh bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MapFormat {
    /// 8-bit unorm. Files are PNG (RGBA, alpha 255).
    #[default]
    Unorm8,
    /// 16-bit unorm. Files are a `MBK1` raw image.
    Unorm16,
    /// Little-endian `f32`. Files are a `MBK1` raw image.
    Float,
}

impl MapFormat {
    /// `unorm8`, `unorm16` or `float`.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "unorm8" => Some(Self::Unorm8),
            "unorm16" => Some(Self::Unorm16),
            "float" => Some(Self::Float),
            _ => None,
        }
    }

    /// Stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unorm8 => "unorm8",
            Self::Unorm16 => "unorm16",
            Self::Float => "float",
        }
    }
}

/// Triangle mesh in the baker's input layout.
///
/// Empty `normals` are filled with area-weighted geometric normals. Empty `uvs` get a
/// planar projection. Low-mesh tangents are rebuilt (MikkTSpace, then a geometric
/// fallback) and `tangents` on the input is ignored.
#[derive(Clone, Debug, Default)]
pub struct BakeMesh {
    /// Object-space positions.
    pub positions: Vec<[f32; 3]>,
    /// Per-vertex normals. Empty asks the baker to generate them.
    pub normals: Vec<[f32; 3]>,
    /// Per-vertex UV0. Empty asks for a planar projection. V = 0 is the top of the image.
    pub uvs: Vec<[f32; 2]>,
    /// Ignored. Tangents are generated.
    pub tangents: Vec<[f32; 4]>,
    /// Triangle indices, three per triangle.
    pub indices: Vec<u32>,
    /// One material id per triangle. Empty stores `0`.
    pub material_ids: Vec<u32>,
    /// Per-vertex RGBA. Empty stores zero.
    pub colors: Vec<[f32; 4]>,
    /// Part (object or group) names for [`BakeSettings::match_by_name`].
    pub parts: Vec<String>,
    /// Index into `parts` per triangle. Empty makes the mesh one unnamed part.
    pub triangle_parts: Vec<u32>,
}

/// Where the transfer ray starts.
#[derive(Clone, Debug)]
pub enum CageMode {
    /// Start `front` along the low normal and travel back through the surface by `rear`.
    Auto,
    /// Same vertex count and order as the low mesh. The ray runs from the interpolated
    /// cage position toward the low position. A zero offset falls back to [`CageMode::Auto`].
    User(Box<BakeMesh>),
}

/// Bake parameters. Lengths are in the meshes' own units.
#[derive(Clone, Debug)]
pub struct BakeSettings {
    /// Maps to write, in this order.
    pub maps: Vec<MapKind>,
    /// Width and height in texels, `1..=`[`MAX_RESOLUTION`].
    pub resolution: u32,
    /// Output number format.
    pub format: MapFormat,
    /// Transfer-ray cage.
    pub cage: CageMode,
    /// Auto-cage offset along the low normal, before the surface. `>= 0`.
    pub front: f32,
    /// Extra distance past the low surface (auto) or past the cage segment (user). `>= 0`.
    pub rear: f32,
    /// Caps the ray length when `> 0`. `<= 0` leaves the cage segment uncapped.
    pub max_ray_distance: f32,
    /// Chebyshev padding into uncovered and missed texels. `0` does not fill them.
    pub padding: u32,
    /// Cosine-weighted samples for occlusion and bent normals. Capped at 4096.
    pub ao_rays: u32,
    /// Occlusion ray length.
    pub ao_distance: f32,
    /// Tangent-plane step for curvature.
    pub curvature_radius: f32,
    /// Thickness is stored as `distance / thickness_distance`.
    pub thickness_distance: f32,
    /// Column-major 4×4 object-to-world matrix (glam layout).
    pub world_from_object: [f32; 16],
    /// Distances that a unorm height map stores as `0` and `1`. `None` uses the span the cage
    /// rays can reach: `-rear` to `front`, or to the longest offset of a user cage.
    pub height_range: Option<[f32; 2]>,
    /// Rays from a low part only hit the high part of the same base name. `None` hits every part.
    pub match_by_name: Option<NameMatch>,
    /// Direction of the auto cage's rays. The tangent frame always uses the shading normal.
    pub ray_direction: RayDirection,
    /// Straightens details that averaged rays slant. Needs [`RayDirection::Averaged`].
    pub skew: Option<SkewCorrection>,
}

impl Default for BakeSettings {
    fn default() -> Self {
        Self {
            maps: vec![MapKind::Normal],
            resolution: 64,
            format: MapFormat::Float,
            cage: CageMode::Auto,
            front: 0.05,
            rear: 0.5,
            max_ray_distance: 0.0,
            padding: 4,
            ao_rays: 64,
            ao_distance: 10.0,
            curvature_radius: 0.1,
            thickness_distance: 4.0,
            world_from_object: IDENTITY,
            height_range: None,
            match_by_name: None,
            ray_direction: RayDirection::default(),
            skew: None,
        }
    }
}

/// One baked map, tightly packed, row-major, `y` from the top.
#[derive(Clone, Debug)]
pub struct BakeImage {
    /// Which map.
    pub kind: MapKind,
    /// Width in texels.
    pub width: u32,
    /// Height in texels.
    pub height: u32,
    /// Components per texel.
    pub channels: usize,
    /// Number format of `bytes`.
    pub format: MapFormat,
    /// Packed samples, no file header.
    pub bytes: Vec<u8>,
}

impl BakeImage {
    /// Little-endian `f32` samples. Empty when the format is not [`MapFormat::Float`].
    pub fn samples_f32(&self) -> Vec<f32> {
        if self.format != MapFormat::Float {
            return Vec::new();
        }
        let (chunks, _) = self.bytes.as_chunks::<4>();
        chunks.iter().copied().map(f32::from_le_bytes).collect()
    }
}

/// Distances of a height map, in the meshes' units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeightInfo {
    /// Distances stored as `0` and `1` in a unorm map.
    pub range: [f32; 2],
    /// Smallest and largest baked distance. `None` when no ray hit.
    pub measured: Option<[f32; 2]>,
}

/// Result of one bake. Missed texels are covered by the low mesh but the ray missed
/// the high mesh. UV gutters are not misses. Padding runs after the miss list is recorded.
#[derive(Clone, Debug)]
pub struct BakeOutput {
    /// One image per requested map. Empty after [`bake_to_dir`].
    pub images: Vec<BakeImage>,
    /// Texels whose UV lies on the low mesh.
    pub covered_texels: u32,
    /// Covered texels whose ray missed the high mesh.
    pub missed_texels: u32,
    /// Up to 4096 missed texel coordinates, `(x, y)` with `y` from the top.
    pub missed: Vec<(u32, u32)>,
    /// `"cpu"` or `"gpu"`.
    pub device: String,
    /// Set when [`MapKind::Height`] was baked.
    pub height: Option<HeightInfo>,
    /// Set when [`BakeSettings::match_by_name`] was set.
    pub parts: Option<PartReport>,
}

impl BakeOutput {
    fn new(images: Vec<BakeImage>, summary: engine::Summary, gpu: bool) -> Self {
        Self {
            images,
            covered_texels: summary.covered,
            missed_texels: summary.missed,
            missed: summary.missed_at,
            device: if gpu { "gpu" } else { "cpu" }.to_string(),
            height: summary.height,
            parts: summary.parts,
        }
    }
}

/// Progress callback. The argument is the new finished-texel count. A large CPU bake calls it
/// from several threads, so the counts can arrive out of order.
type StepFn = Arc<dyn Fn(u32) + Send + Sync>;

/// Cancel flag and texel counters shared with the caller.
///
/// The CPU bake reads `cancel` before every texel and the GPU bake before every submit.
pub struct BakeControl {
    /// Set to stop the bake.
    pub cancel: Arc<AtomicBool>,
    /// Texels finished.
    pub done: Arc<AtomicU32>,
    /// Texels in this bake (`resolution²`), set when the bake starts.
    pub total: Arc<AtomicU32>,
    step: Mutex<Option<StepFn>>,
}

impl BakeControl {
    /// Counters at zero and the cancel flag clear.
    pub fn new() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            done: Arc::new(AtomicU32::new(0)),
            total: Arc::new(AtomicU32::new(0)),
            step: Mutex::new(None),
        }
    }

    /// Called after each finished texel with the new `done` count.
    pub fn set_step(&self, hook: impl Fn(u32) + Send + Sync + 'static) {
        *self.step.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(hook));
    }

    /// Counters the caller already shares with a job.
    ///
    /// The baker stores the finished-texel count on `done` and the texel count on `total`.
    pub fn from_shared(cancel: Arc<AtomicBool>, done: Arc<AtomicU32>, total: Arc<AtomicU32>) -> Self {
        Self {
            cancel,
            done,
            total,
            step: Mutex::new(None),
        }
    }
}

impl Default for BakeControl {
    fn default() -> Self {
        Self::new()
    }
}

/// Sidecar written next to a baked mesh. The runtime does not read it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MeshBakeLink {
    /// File version. This writer emits `1`.
    pub version: u32,
    /// Low mesh path, as the caller passed it.
    pub mesh: String,
    /// High mesh path, as the caller passed it.
    pub high: String,
    /// FNV-1a 64 of the high mesh position bytes.
    pub high_hash: u64,
    /// `(map name, file name)` pairs, file names relative to the sidecar directory.
    pub maps: Vec<(String, String)>,
    /// `(map name, distance stored as 0, distance stored as 1)` for maps with a value range.
    pub ranges: Vec<(String, f32, f32)>,
}

/// Paths written by [`write_outputs`] and [`bake_to_dir`].
#[derive(Clone, Debug)]
pub struct WrittenBake {
    /// The `.meshbake.ron` sidecar.
    pub link_path: PathBuf,
    /// Map kind and the texture path.
    pub textures: Vec<(MapKind, PathBuf)>,
    /// BLAKE3 of each texture file, lowercase hex, in the order of `textures`.
    pub hashes: Vec<String>,
}

/// Where [`bake_to_dir`] writes, and the source paths for the sidecar.
#[derive(Clone, Copy, Debug)]
pub struct BakeTarget<'a> {
    /// Output directory. Created when it is missing.
    pub dir: &'a Path,
    /// Low mesh path. Its stem names the sidecar.
    pub mesh_path: &'a str,
    /// High mesh path.
    pub high_path: &'a str,
}

/// Bake on the CPU.
pub fn bake_cpu(
    low: &BakeMesh,
    high: &BakeMesh,
    settings: &BakeSettings,
    control: Option<&BakeControl>,
) -> Result<BakeOutput, BakeError> {
    bake_to_memory(low, high, settings, control, None)
}

/// Bake with every ray traced on `device`. Shading and encoding stay on the CPU, so a texel
/// differs from [`bake_cpu`] only by the rounding of the device.
pub fn bake_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    low: &BakeMesh,
    high: &BakeMesh,
    settings: &BakeSettings,
    control: Option<&BakeControl>,
) -> Result<BakeOutput, BakeError> {
    bake_to_memory(low, high, settings, control, Some((device, queue)))
}

fn bake_to_memory(
    low: &BakeMesh,
    high: &BakeMesh,
    settings: &BakeSettings,
    control: Option<&BakeControl>,
    gpu: Option<engine::GpuDevice<'_>>,
) -> Result<BakeOutput, BakeError> {
    let mut sink = output::MemorySink::new(settings);
    let summary = engine::run(low, high, settings, control, gpu, &mut sink)?;
    Ok(BakeOutput::new(sink.images, summary, gpu.is_some()))
}

/// Bake and report coverage, misses and ranges without keeping the maps.
pub fn bake_metadata(
    low: &BakeMesh,
    high: &BakeMesh,
    settings: &BakeSettings,
    control: Option<&BakeControl>,
    gpu: Option<(&wgpu::Device, &wgpu::Queue)>,
) -> Result<BakeOutput, BakeError> {
    let summary = engine::run(low, high, settings, control, gpu, &mut output::NullSink)?;
    Ok(BakeOutput::new(Vec::new(), summary, gpu.is_some()))
}

/// Bake straight into map files and a sidecar, the same bytes as [`bake_cpu`] or [`bake_gpu`]
/// followed by [`write_outputs`].
///
/// Memory holds a band of rows and not the maps. The files replace earlier ones only when the
/// whole bake succeeded.
pub fn bake_to_dir(
    low: &BakeMesh,
    high: &BakeMesh,
    settings: &BakeSettings,
    control: Option<&BakeControl>,
    gpu: Option<(&wgpu::Device, &wgpu::Queue)>,
    target: &BakeTarget<'_>,
) -> Result<(BakeOutput, WrittenBake), BakeError> {
    let mut sink = output::FileSink::new(target.dir, settings)?;
    let summary = engine::run(low, high, settings, control, gpu, &mut sink)?;
    let output = BakeOutput::new(Vec::new(), summary, gpu.is_some());
    let written = finish_files(target, &high.positions, output.height, sink.finish()?)?;
    Ok((output, written))
}

/// FNV-1a 64 of position bytes, little-endian components, offset
/// `14695981039346656037`, prime `1099511628211`.
pub fn content_hash(positions: &[[f32; 3]]) -> u64 {
    let mut hash = 14_695_981_039_346_656_037u64;
    for p in positions {
        for c in p {
            for byte in c.to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(1_099_511_628_211);
            }
        }
    }
    hash
}

/// `true` when `high_hash` is not the hash stored in the sidecar.
pub fn link_is_stale(link: &MeshBakeLink, high_hash: u64) -> bool {
    link.high_hash != high_hash
}

/// Write map files and a version-1 `.meshbake.ron` sidecar into `dir`.
///
/// Unorm8 is a PNG. Unorm16 and float are a 16-byte `MBK1` header (magic, width,
/// height, channel count, all little-endian) followed by the packed samples.
pub fn write_outputs(
    dir: &Path,
    mesh_path: &str,
    high_path: &str,
    high_positions: &[[f32; 3]],
    output: &BakeOutput,
) -> Result<WrittenBake, BakeError> {
    let target = BakeTarget {
        dir,
        mesh_path,
        high_path,
    };
    let files = output::write_images(dir, &output.images)?;
    finish_files(&target, high_positions, output.height, files)
}

/// Write the sidecar for finished map files.
fn finish_files(
    target: &BakeTarget<'_>,
    high_positions: &[[f32; 3]],
    height: Option<HeightInfo>,
    files: Vec<output::WrittenMap>,
) -> Result<WrittenBake, BakeError> {
    let stem = Path::new(target.mesh_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("bake");
    let link_path = target.dir.join(format!("{stem}.meshbake.ron"));
    let link = MeshBakeLink {
        version: MESHBAKE_FORMAT_VERSION,
        mesh: target.mesh_path.to_string(),
        high: target.high_path.to_string(),
        high_hash: content_hash(high_positions),
        maps: files
            .iter()
            .map(|f| (f.kind.as_str().to_string(), f.name.clone()))
            .collect(),
        ranges: height
            .iter()
            .map(|h| (MapKind::Height.as_str().to_string(), h.range[0], h.range[1]))
            .collect(),
    };
    write_link(&link_path, &link)?;
    Ok(WrittenBake {
        link_path,
        hashes: files.iter().map(|f| f.hash.clone()).collect(),
        textures: files.into_iter().map(|f| (f.kind, f.path)).collect(),
    })
}

/// Canonical sidecar text. Fields are `version`, `mesh`, `high`, `high_hash`, then one
/// `map` line per entry and one `range` line per map with a value range. A later version is a
/// new file, not a silent extra field.
pub fn encode_link(link: &MeshBakeLink) -> String {
    let mut text = String::new();
    text.push_str(&format!("version {}\n", link.version));
    text.push_str(&format!("mesh {}\n", link.mesh));
    text.push_str(&format!("high {}\n", link.high));
    text.push_str(&format!("high_hash {}\n", link.high_hash));
    for (kind, file) in &link.maps {
        text.push_str(&format!("map {kind} {file}\n"));
    }
    for (kind, lo, hi) in &link.ranges {
        text.push_str(&format!("range {kind} {lo} {hi}\n"));
    }
    text
}

/// Write the sidecar text. The write is a temp file in the same directory plus rename.
pub fn write_link(path: &Path, link: &MeshBakeLink) -> Result<(), BakeError> {
    write_atomic(path, encode_link(link).as_bytes())
}

/// Read a sidecar written by [`write_link`].
pub fn read_link(path: &Path) -> Result<MeshBakeLink, BakeError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| BakeError::new(ERR_IO, format!("read {}: {e}", path.display())))?;
    parse_link_text(&text)
}

/// Parse sidecar text. Version 1 requires `version`, `mesh`, `high` and `high_hash`.
/// Any other version, a repeated field, or an unknown line is an error.
pub fn parse_link_text(text: &str) -> Result<MeshBakeLink, BakeError> {
    const MAX_LINE: usize = 4096;
    const MAX_MAPS: usize = 64;
    let mut version = None;
    let mut mesh = None;
    let mut high = None;
    let mut high_hash = None;
    let mut maps = Vec::new();
    let mut ranges: Vec<(String, f32, f32)> = Vec::new();
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.len() > MAX_LINE {
            return Err(BakeError::new(
                ERR_IO,
                format!("sidecar line {} is longer than {MAX_LINE} bytes", line_no + 1),
            ));
        }
        let Some((key, rest)) = line.split_once(' ') else {
            return Err(BakeError::new(
                ERR_IO,
                format!("sidecar line {}: expected a key and a value", line_no + 1),
            ));
        };
        if rest.is_empty() {
            return Err(BakeError::new(
                ERR_IO,
                format!("sidecar line {}: {key} has an empty value", line_no + 1),
            ));
        }
        match key {
            "version" => {
                if version.is_some() {
                    return Err(BakeError::new(ERR_IO, "sidecar version is repeated"));
                }
                let parsed = rest
                    .parse::<u32>()
                    .map_err(|_| BakeError::new(ERR_IO, "sidecar version is not an integer"))?;
                if parsed != MESHBAKE_FORMAT_VERSION {
                    return Err(BakeError::new(
                        ERR_IO,
                        format!(
                            "sidecar version {parsed} is not supported (this build reads version {MESHBAKE_FORMAT_VERSION})"
                        ),
                    ));
                }
                version = Some(parsed);
            }
            "mesh" => {
                if mesh.is_some() {
                    return Err(BakeError::new(ERR_IO, "sidecar mesh is repeated"));
                }
                mesh = Some(rest.to_string());
            }
            "high" => {
                if high.is_some() {
                    return Err(BakeError::new(ERR_IO, "sidecar high is repeated"));
                }
                high = Some(rest.to_string());
            }
            "high_hash" => {
                if high_hash.is_some() {
                    return Err(BakeError::new(ERR_IO, "sidecar high_hash is repeated"));
                }
                high_hash = Some(
                    rest.parse::<u64>()
                        .map_err(|_| BakeError::new(ERR_IO, "sidecar high_hash is not an integer"))?,
                );
            }
            "map" => {
                if maps.len() >= MAX_MAPS {
                    return Err(BakeError::new(ERR_IO, "sidecar has too many map lines"));
                }
                let Some((kind, file)) = rest.split_once(' ') else {
                    return Err(BakeError::new(
                        ERR_IO,
                        format!("sidecar line {}: map needs a kind and a path", line_no + 1),
                    ));
                };
                if kind.is_empty() || file.is_empty() {
                    return Err(BakeError::new(
                        ERR_IO,
                        format!("sidecar line {}: map kind or path is empty", line_no + 1),
                    ));
                }
                maps.push((kind.to_string(), file.to_string()));
            }
            "range" => {
                let fields: Vec<&str> = rest.split(' ').collect();
                let parsed = match fields[..] {
                    [kind, lo, hi] => lo
                        .parse::<f32>()
                        .ok()
                        .zip(hi.parse::<f32>().ok())
                        .map(|r| (kind, r)),
                    _ => None,
                };
                let Some((kind, (lo, hi))) =
                    parsed.filter(|(_, (lo, hi))| lo.is_finite() && hi.is_finite() && lo < hi)
                else {
                    return Err(BakeError::new(
                        ERR_IO,
                        format!(
                            "sidecar line {}: range needs a kind and two finite, increasing numbers",
                            line_no + 1
                        ),
                    ));
                };
                if ranges.iter().any(|(k, _, _)| k == kind) {
                    return Err(BakeError::new(
                        ERR_IO,
                        format!("sidecar range {kind} is repeated"),
                    ));
                }
                ranges.push((kind.to_string(), lo, hi));
            }
            _ => {
                return Err(BakeError::new(
                    ERR_IO,
                    format!("sidecar line {}: unknown field {key}", line_no + 1),
                ));
            }
        }
    }
    let (Some(version), Some(mesh), Some(high), Some(high_hash)) = (version, mesh, high, high_hash) else {
        return Err(BakeError::new(
            ERR_IO,
            "sidecar is missing version, mesh, high or high_hash",
        ));
    };
    Ok(MeshBakeLink {
        version,
        mesh,
        high,
        high_hash,
        maps,
        ranges,
    })
}

/// One `MBK1` image: a 16-byte header and packed samples.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MbkImage {
    /// Width in texels.
    pub width: u32,
    /// Height in texels.
    pub height: u32,
    /// Components per texel.
    pub channels: u32,
    /// Packed samples. Length is `width * height * channels * sample_bytes`, and
    /// `sample_bytes` is 2 (unorm16) or 4 (float).
    pub bytes: Vec<u8>,
}

/// Decode an `MBK1` file. The header is magic, width, height and channel count.
/// The payload must be 2 or 4 bytes per component.
pub fn parse_mbk(bytes: &[u8]) -> Result<MbkImage, BakeError> {
    if bytes.len() < MBK1_HEADER_BYTES {
        return Err(BakeError::new(ERR_IO, "MBK1 file is shorter than its header"));
    }
    if bytes[..4] != MBK1_MAGIC {
        return Err(BakeError::new(ERR_IO, "MBK1 magic is not MBK1"));
    }
    let width = read_u32(&bytes[4..8]);
    let height = read_u32(&bytes[8..12]);
    let channels = read_u32(&bytes[12..16]);
    let payload = &bytes[MBK1_HEADER_BYTES..];
    check_mbk_shape(width, height, channels, payload.len())?;
    Ok(MbkImage {
        width,
        height,
        channels,
        bytes: payload.to_vec(),
    })
}

/// Encode an `MBK1` file. Fails when the sample length is not 2 or 4 bytes per component
/// or the size is outside the baker's resolution cap.
pub fn encode_mbk(image: &MbkImage) -> Result<Vec<u8>, BakeError> {
    check_mbk_shape(image.width, image.height, image.channels, image.bytes.len())?;
    let mut buf = Vec::with_capacity(MBK1_HEADER_BYTES + image.bytes.len());
    buf.extend_from_slice(&MBK1_MAGIC);
    buf.extend_from_slice(&image.width.to_le_bytes());
    buf.extend_from_slice(&image.height.to_le_bytes());
    buf.extend_from_slice(&image.channels.to_le_bytes());
    buf.extend_from_slice(&image.bytes);
    Ok(buf)
}

fn read_u32(bytes: &[u8]) -> u32 {
    let mut buf = [0u8; 4];
    buf.copy_from_slice(bytes);
    u32::from_le_bytes(buf)
}

fn check_mbk_shape(width: u32, height: u32, channels: u32, payload_len: usize) -> Result<(), BakeError> {
    if width == 0 || height == 0 || width > MAX_RESOLUTION || height > MAX_RESOLUTION {
        return Err(BakeError::new(
            ERR_IO,
            format!("MBK1 size {width}x{height} is outside 1..={MAX_RESOLUTION}"),
        ));
    }
    if channels == 0 || channels > 4 {
        return Err(BakeError::new(
            ERR_IO,
            format!("MBK1 channel count {channels} is outside 1..=4"),
        ));
    }
    let texels = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(u64::from(channels));
    let Ok(payload) = u64::try_from(payload_len) else {
        return Err(BakeError::new(ERR_IO, "MBK1 payload is too large"));
    };
    if texels == 0 || !payload.is_multiple_of(texels) {
        return Err(BakeError::new(
            ERR_IO,
            "MBK1 payload length does not match the header",
        ));
    }
    let sample_bytes = payload / texels;
    if sample_bytes != 2 && sample_bytes != 4 {
        return Err(BakeError::new(
            ERR_IO,
            format!("MBK1 sample size {sample_bytes} is not 2 or 4"),
        ));
    }
    Ok(())
}

/// Field list hashed by `cargo xtask check-formats` for [`MESHBAKE_FORMAT`].
#[must_use]
pub fn meshbake_schema_fingerprint() -> String {
    [
        "meshbake",
        "version:u32",
        "mesh:string",
        "high:string",
        "high_hash:u64",
        "maps:(kind:string,file:string)*",
        "ranges:(kind:string,min:f32,max:f32)*",
        "syntax:line keys version mesh high high_hash map range",
        "unknown_line:reject",
    ]
    .join("\n")
}

/// No older sidecar exists. Version 1 is the first version.
#[must_use]
pub fn meshbake_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Field list hashed by `cargo xtask check-formats` for [`MBK1_FORMAT`].
#[must_use]
pub fn mbk1_schema_fingerprint() -> String {
    [
        "mbk1",
        "magic:MBK1",
        "header_bytes:16",
        "width:u32le",
        "height:u32le",
        "channels:u32le",
        "sample_bytes:2_or_4",
        "payload:width*height*channels*sample_bytes",
        "version_word:none",
    ]
    .join("\n")
}

/// No older `MBK1` file exists. Version 1 is the first version.
#[must_use]
pub fn mbk1_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Parse a Wavefront OBJ subset: `v`, `vt`, `vn`, `o`, `g` and `f` (`v`, `v/vt`, `v/vt/vn`,
/// `v//vn`). A face's part is its object, or its group when no object is named.
/// Faces are fan-triangulated. Missing normals and UVs stay empty so the baker fills them.
pub fn parse_obj(text: &str) -> Result<BakeMesh, BakeError> {
    let mut positions = Vec::new();
    let mut uvs = Vec::new();
    let mut normals = Vec::new();
    let mut out_pos = Vec::new();
    let mut out_uv = Vec::new();
    let mut out_nrm = Vec::new();
    let mut indices = Vec::new();
    let mut saw_uv = false;
    let mut saw_nrm = false;
    let (mut object, mut group) = (String::new(), String::new());
    let mut parts_seen: Vec<String> = Vec::new();
    let mut part_ids = std::collections::BTreeMap::new();
    let mut triangle_parts = Vec::new();
    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let tag = parts.next().unwrap_or("");
        match tag {
            "v" => positions.push(parse_vec3(&mut parts, line_no)?),
            "vt" => {
                let u = parse_f32(parts.next(), line_no)?;
                let v = parse_f32(parts.next(), line_no)?;
                uvs.push([u, v]);
            }
            "vn" => normals.push(parse_vec3(&mut parts, line_no)?),
            "o" => object = parts.collect::<Vec<_>>().join(" "),
            "g" => group = parts.collect::<Vec<_>>().join(" "),
            "f" => {
                let mut face: Vec<(usize, Option<usize>, Option<usize>)> = Vec::new();
                for tok in parts {
                    face.push(parse_face_vert(
                        tok,
                        positions.len(),
                        uvs.len(),
                        normals.len(),
                        line_no,
                    )?);
                }
                if face.len() < 3 {
                    return Err(BakeError::new(
                        ERR_BAD_PARAMS,
                        format!("OBJ line {}: face has fewer than 3 vertices", line_no + 1),
                    ));
                }
                let name = if object.is_empty() { &group } else { &object };
                let part = match part_ids.get(name) {
                    Some(id) => *id,
                    None => {
                        let id = parts_seen.len() as u32;
                        part_ids.insert(name.clone(), id);
                        parts_seen.push(name.clone());
                        id
                    }
                };
                for i in 1..face.len() - 1 {
                    triangle_parts.push(part);
                    for corner in [face[0], face[i], face[i + 1]] {
                        let (pi, ti, ni) = corner;
                        let index = u32::try_from(out_pos.len()).map_err(|_| {
                            BakeError::new(ERR_BAD_PARAMS, "OBJ has more vertices than u32 can index")
                        })?;
                        out_pos.push(positions[pi]);
                        if let Some(ti) = ti {
                            saw_uv = true;
                            out_uv.push(uvs[ti]);
                        } else {
                            out_uv.push([0.0, 0.0]);
                        }
                        if let Some(ni) = ni {
                            saw_nrm = true;
                            out_nrm.push(normals[ni]);
                        } else {
                            out_nrm.push([0.0, 0.0, 0.0]);
                        }
                        indices.push(index);
                    }
                }
            }
            _ => {}
        }
    }
    if out_pos.is_empty() {
        return Err(BakeError::new(ERR_BAD_PARAMS, "OBJ has no faces"));
    }
    Ok(BakeMesh {
        positions: out_pos,
        normals: if saw_nrm { out_nrm } else { Vec::new() },
        uvs: if saw_uv { out_uv } else { Vec::new() },
        indices,
        parts: parts_seen,
        triangle_parts,
        ..Default::default()
    })
}

const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

struct HighTri {
    pos: [[f32; 3]; 3],
    nrm: [[f32; 3]; 3],
    color: [[f32; 4]; 3],
    material: u32,
}

#[derive(Clone, Copy)]
struct Hit {
    tri: u32,
    u: f32,
    v: f32,
    t: f32,
}

struct Aabb {
    min: [f32; 3],
    max: [f32; 3],
}

struct Attr {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    tangents: Vec<[f32; 4]>,
    indices: Vec<u32>,
    colors: Vec<[f32; 4]>,
    aabb: Aabb,
}

fn prepare(mesh: &BakeMesh, want_tangents: bool) -> Result<Attr, BakeError> {
    if mesh.positions.is_empty() || mesh.indices.is_empty() {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            "mesh has no vertices or no indices",
        ));
    }
    if mesh.positions.iter().any(|p| !finite3(*p)) {
        return Err(BakeError::new(ERR_BAD_PARAMS, "position is not finite"));
    }
    let (_, rest) = mesh.indices.as_chunks::<3>();
    if !rest.is_empty() {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            "index count is not a multiple of 3",
        ));
    }
    let vc = mesh.positions.len();
    for (offset, &index) in mesh.indices.iter().enumerate() {
        if index as usize >= vc {
            return Err(BakeError::new(
                ERR_BAD_PARAMS,
                format!("index {index} at {offset} is past {vc} vertices"),
            ));
        }
    }
    if !mesh.normals.is_empty() && mesh.normals.len() != vc {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            "normal count does not match positions",
        ));
    }
    if !mesh.uvs.is_empty() && mesh.uvs.len() != vc {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            "uv count does not match positions",
        ));
    }
    if !mesh.colors.is_empty() && mesh.colors.len() != vc {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            "color count does not match positions",
        ));
    }
    if mesh.normals.iter().any(|n| !finite3(*n))
        || mesh.uvs.iter().any(|u| !u[0].is_finite() || !u[1].is_finite())
    {
        return Err(BakeError::new(ERR_BAD_PARAMS, "normal or uv is not finite"));
    }
    let positions = mesh.positions.clone();
    let indices = mesh.indices.clone();
    let normals = if mesh.normals.is_empty() {
        geometric_normals(&positions, &indices)
    } else {
        mesh.normals.clone()
    };
    let uvs = if mesh.uvs.is_empty() {
        planar_uvs(&positions)
    } else {
        mesh.uvs.clone()
    };
    let colors = if mesh.colors.is_empty() {
        vec![[0.0; 4]; vc]
    } else {
        mesh.colors.clone()
    };
    let mut tangents = if want_tangents {
        mikkt_or_geometric(&positions, &normals, &uvs, &indices)
    } else {
        vec![[1.0, 0.0, 0.0, 1.0]; vc]
    };
    repair_tangents(&mut tangents, &normals);
    let mut aabb = Aabb {
        min: [f32::MAX; 3],
        max: [f32::MIN; 3],
    };
    for p in &positions {
        for (axis, component) in p.iter().enumerate() {
            aabb.min[axis] = aabb.min[axis].min(*component);
            aabb.max[axis] = aabb.max[axis].max(*component);
        }
    }
    Ok(Attr {
        positions,
        normals,
        uvs,
        tangents,
        indices,
        colors,
        aabb,
    })
}

fn mikkt_or_geometric(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
) -> Vec<[f32; 4]> {
    let cpu = regia_asset::CpuMesh {
        positions: positions.to_vec(),
        normals: normals.to_vec(),
        uvs: uvs.to_vec(),
        indices: indices.to_vec(),
        ..Default::default()
    };
    if let Ok(t) = crate::gltf_import::generate_mikkt_tangents(&cpu)
        && t.len() == positions.len()
        && t.iter().any(|tan| length4(tan) > 1.0e-6)
    {
        return t;
    }
    geometric_tangents(positions, normals, uvs, indices)
}

fn repair_tangents(tangents: &mut [[f32; 4]], normals: &[[f32; 3]]) {
    for (tan, n) in tangents.iter_mut().zip(normals.iter()) {
        if length4(tan) < 1.0e-6 {
            let p = perpendicular(*n);
            *tan = [p[0], p[1], p[2], 1.0];
        }
    }
}

fn geometric_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<[f32; 3]> {
    let mut n = vec![[0.0; 3]; positions.len()];
    let (tris, _) = indices.as_chunks::<3>();
    for &[i0, i1, i2] in tris {
        let a = positions[i0 as usize];
        let b = positions[i1 as usize];
        let c = positions[i2 as usize];
        let face = cross(sub(b, a), sub(c, a));
        for i in [i0, i1, i2] {
            let slot = &mut n[i as usize];
            *slot = add(*slot, face);
        }
    }
    for v in &mut n {
        *v = normalize_or(*v, [0.0, 1.0, 0.0]);
    }
    n
}

fn geometric_tangents(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
) -> Vec<[f32; 4]> {
    let mut sdir = vec![[0.0; 3]; positions.len()];
    let mut tdir = vec![[0.0; 3]; positions.len()];
    let (tris, _) = indices.as_chunks::<3>();
    for &[i0, i1, i2] in tris {
        let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
        let e1 = sub(positions[b], positions[a]);
        let e2 = sub(positions[c], positions[a]);
        let duv1 = [uvs[b][0] - uvs[a][0], uvs[b][1] - uvs[a][1]];
        let duv2 = [uvs[c][0] - uvs[a][0], uvs[c][1] - uvs[a][1]];
        let det = duv1[0] * duv2[1] - duv2[0] * duv1[1];
        if det.abs() < 1.0e-20 {
            continue;
        }
        let r = 1.0 / det;
        let s = [
            (e1[0] * duv2[1] - e2[0] * duv1[1]) * r,
            (e1[1] * duv2[1] - e2[1] * duv1[1]) * r,
            (e1[2] * duv2[1] - e2[2] * duv1[1]) * r,
        ];
        let t = [
            (e2[0] * duv1[0] - e1[0] * duv2[0]) * r,
            (e2[1] * duv1[0] - e1[1] * duv2[0]) * r,
            (e2[2] * duv1[0] - e1[2] * duv2[0]) * r,
        ];
        for i in [a, b, c] {
            sdir[i] = add(sdir[i], s);
            tdir[i] = add(tdir[i], t);
        }
    }
    let mut out = Vec::with_capacity(positions.len());
    for i in 0..positions.len() {
        let n = normals[i];
        let mut tan = sub(sdir[i], scale(n, dot(sdir[i], n)));
        if length(tan) < 1.0e-8 {
            tan = perpendicular(n);
        } else {
            tan = normalize(tan);
        }
        let sign = if dot(cross(n, tan), tdir[i]) < 0.0 {
            -1.0
        } else {
            1.0
        };
        out.push([tan[0], tan[1], tan[2], sign]);
    }
    out
}

fn planar_uvs(positions: &[[f32; 3]]) -> Vec<[f32; 2]> {
    let mut min = [f32::MAX; 3];
    let mut max = [f32::MIN; 3];
    for p in positions {
        for (axis, component) in p.iter().enumerate() {
            min[axis] = min[axis].min(*component);
            max[axis] = max[axis].max(*component);
        }
    }
    let ext = [max[0] - min[0], max[1] - min[1], max[2] - min[2]];
    let (u_axis, v_axis) = if ext[0] <= ext[1] && ext[0] <= ext[2] {
        (1, 2)
    } else if ext[1] <= ext[0] && ext[1] <= ext[2] {
        (0, 2)
    } else {
        (0, 1)
    };
    positions
        .iter()
        .map(|p| {
            let u = if ext[u_axis] > 1.0e-20 {
                (p[u_axis] - min[u_axis]) / ext[u_axis]
            } else {
                0.0
            };
            let v = if ext[v_axis] > 1.0e-20 {
                (p[v_axis] - min[v_axis]) / ext[v_axis]
            } else {
                0.0
            };
            [u, v]
        })
        .collect()
}

fn shade(tri: &HighTri, u: f32, v: f32) -> ([f32; 3], [f32; 3], [f32; 4]) {
    let w = 1.0 - u - v;
    let pos = lerp3(tri.pos[0], tri.pos[1], tri.pos[2], w, u, v);
    let mut n = normalize(lerp3(tri.nrm[0], tri.nrm[1], tri.nrm[2], w, u, v));
    if length(n) < 1.0e-8 {
        n = normalize_or(
            cross(sub(tri.pos[1], tri.pos[0]), sub(tri.pos[2], tri.pos[0])),
            [0.0, 1.0, 0.0],
        );
    }
    let color = [
        w * tri.color[0][0] + u * tri.color[1][0] + v * tri.color[2][0],
        w * tri.color[0][1] + u * tri.color[1][1] + v * tri.color[2][1],
        w * tri.color[0][2] + u * tri.color[1][2] + v * tri.color[2][2],
        w * tri.color[0][3] + u * tri.color[1][3] + v * tri.color[2][3],
    ];
    (pos, n, color)
}

fn frame(low_n: [f32; 3], tangent: [f32; 4]) -> Option<([f32; 3], [f32; 3], [f32; 3])> {
    let n = normalize(low_n);
    if length(n) < 1.0e-8 {
        return None;
    }
    let tn = [tangent[0], tangent[1], tangent[2]];
    let mut t = sub(tn, scale(n, dot(tn, n)));
    let tl = length(t);
    if tl < 1.0e-6 {
        return None;
    }
    t = scale(t, 1.0 / tl);
    let sign = if tangent[3] < 0.0 { -1.0 } else { 1.0 };
    let b = scale(cross(n, t), sign);
    Some((t, b, n))
}

fn tangent_normal(high_n: [f32; 3], low_n: [f32; 3], tangent: [f32; 4]) -> Option<[f32; 3]> {
    let (t, b, n) = frame(low_n, tangent)?;
    let ts = [dot(high_n, t), dot(high_n, b), dot(high_n, n)];
    let l = length(ts);
    if l < 1.0e-8 {
        None
    } else {
        Some(scale(ts, 1.0 / l))
    }
}

fn encode_unit(n: [f32; 3]) -> [f32; 3] {
    [n[0] * 0.5 + 0.5, n[1] * 0.5 + 0.5, n[2] * 0.5 + 0.5]
}

fn basis(n: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let up = if n[1].abs() < 0.9 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let t = normalize_or(cross(up, n), [1.0, 0.0, 0.0]);
    let b = cross(n, t);
    (t, b)
}

/// Sphere occlusion fraction. `1` is fully occluded.
///
/// Above the horizon the fraction is `max(n·l, 0) / h²` with `h = distance / radius`
/// (Quilez, <https://iquilezles.org/articles/sphereao/>). A sphere that crosses the
/// horizon uses the disk integral on <https://iquilezles.org/articles/spherefunctions/>.
/// The bake tests compare plane hits with this closed form.
#[cfg(test)]
fn sphere_occlusion(pos: [f32; 3], nor: [f32; 3], center: [f32; 3], radius: f32) -> f32 {
    if radius <= 0.0 {
        return 0.0;
    }
    let di = sub(center, pos);
    let l = length(di);
    if l <= radius {
        return 1.0;
    }
    let nl = dot(nor, scale(di, 1.0 / l));
    let h = l / radius;
    let h2 = h * h;
    let k2 = 1.0 - h2 * nl * nl;
    if k2 <= 1.0e-4 {
        return (nl / h2).max(0.0);
    }
    let denom = (1.0 - nl * nl).max(1.0e-8);
    let arg = (-nl * ((h2 - 1.0) / denom).max(0.0).sqrt()).clamp(-1.0, 1.0);
    let mut res = nl * arg.acos() - (k2 * (h2 - 1.0)).max(0.0).sqrt();
    res = res / h2 + (k2 / (h2 - 1.0).max(1.0e-8)).max(0.0).sqrt().atan();
    (res / std::f32::consts::PI).clamp(0.0, 1.0)
}

fn transform_point(m: &[f32; 16], p: [f32; 3]) -> [f32; 3] {
    [
        m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12],
        m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13],
        m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14],
    ]
}

fn norm_axis(v: f32, min: f32, max: f32) -> f32 {
    let extent = max - min;
    if extent.abs() < 1.0e-20 {
        0.0
    } else {
        ((v - min) / extent).clamp(0.0, 1.0)
    }
}

fn quant8(v: f32) -> u8 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 255.0).round().clamp(0.0, 255.0) as u8
}

fn quant16(v: f32) -> u16 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 65535.0).round().clamp(0.0, 65535.0) as u16
}

fn parse_f32(token: Option<&str>, line_no: usize) -> Result<f32, BakeError> {
    let Some(token) = token else {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            format!("OBJ line {}: missing number", line_no + 1),
        ));
    };
    token.parse::<f32>().map_err(|_| {
        BakeError::new(
            ERR_BAD_PARAMS,
            format!("OBJ line {}: {token:?} is not a number", line_no + 1),
        )
    })
}

fn parse_vec3<'a>(parts: &mut impl Iterator<Item = &'a str>, line_no: usize) -> Result<[f32; 3], BakeError> {
    Ok([
        parse_f32(parts.next(), line_no)?,
        parse_f32(parts.next(), line_no)?,
        parse_f32(parts.next(), line_no)?,
    ])
}

fn parse_face_vert(
    token: &str,
    positions: usize,
    uvs: usize,
    normals: usize,
    line_no: usize,
) -> Result<(usize, Option<usize>, Option<usize>), BakeError> {
    let mut slots = token.split('/');
    let pi = obj_index(slots.next().unwrap_or(""), positions, line_no)?;
    let ti = match slots.next() {
        Some("") | None => None,
        Some(tok) => Some(obj_index(tok, uvs, line_no)?),
    };
    let ni = match slots.next() {
        Some("") | None => None,
        Some(tok) => Some(obj_index(tok, normals, line_no)?),
    };
    Ok((pi, ti, ni))
}

fn obj_index(token: &str, len: usize, line_no: usize) -> Result<usize, BakeError> {
    let i: i32 = token.parse().map_err(|_| {
        BakeError::new(
            ERR_BAD_PARAMS,
            format!("OBJ line {}: {token:?} is not an index", line_no + 1),
        )
    })?;
    let resolved = if i > 0 {
        i as usize - 1
    } else if i < 0 {
        // Relative to the elements read so far; one before the first is out of range.
        len.checked_sub(i.unsigned_abs() as usize).unwrap_or(len)
    } else {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            format!("OBJ line {}: index 0 is not valid", line_no + 1),
        ));
    };
    if resolved >= len {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            format!("OBJ line {}: index {token} is out of range", line_no + 1),
        ));
    }
    Ok(resolved)
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn length(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}
fn length4(t: &[f32; 4]) -> f32 {
    (t[0] * t[0] + t[1] * t[1] + t[2] * t[2]).sqrt()
}
fn normalize(a: [f32; 3]) -> [f32; 3] {
    let l = length(a);
    if l < 1.0e-20 { [0.0; 3] } else { scale(a, 1.0 / l) }
}
fn normalize_or(a: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let l = length(a);
    if l < 1.0e-20 { fallback } else { scale(a, 1.0 / l) }
}
fn finite3(p: [f32; 3]) -> bool {
    p.iter().all(|c| c.is_finite())
}
fn perpendicular(n: [f32; 3]) -> [f32; 3] {
    let axis = if n[1].abs() < 0.9 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    normalize_or(cross(axis, n), [1.0, 0.0, 0.0])
}
fn lerp3(a: [f32; 3], b: [f32; 3], c: [f32; 3], w: f32, u: f32, v: f32) -> [f32; 3] {
    [
        w * a[0] + u * b[0] + v * c[0],
        w * a[1] + u * b[1] + v * c[1],
        w * a[2] + u * b[2] + v * c[2],
    ]
}
fn lerp4(a: [f32; 4], b: [f32; 4], c: [f32; 4], w: f32, u: f32, v: f32) -> [f32; 4] {
    [
        w * a[0] + u * b[0] + v * c[0],
        w * a[1] + u * b[1] + v * c[1],
        w * a[2] + u * b[2] + v * c[2],
        w * a[3] + u * b[3] + v * c[3],
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::engine::HitRec;
    use super::*;

    fn bake_detailed(
        low: &BakeMesh,
        high: &BakeMesh,
        settings: &BakeSettings,
    ) -> Result<(BakeOutput, Vec<Option<HitRec>>), BakeError> {
        let mut sink = output::MemorySink::new(settings);
        let mut summary = engine::run(low, high, settings, None, None, &mut sink)?;
        let records = std::mem::take(&mut summary.records);
        Ok((BakeOutput::new(sink.images, summary, false), records))
    }

    fn must(result: Result<BakeOutput, BakeError>) -> BakeOutput {
        match result {
            Ok(v) => v,
            Err(e) => panic!("{e}"),
        }
    }

    fn must_detail(
        low: &BakeMesh,
        high: &BakeMesh,
        settings: &BakeSettings,
    ) -> (BakeOutput, Vec<Option<HitRec>>) {
        match bake_detailed(low, high, settings) {
            Ok(v) => v,
            Err(e) => panic!("{e}"),
        }
    }

    fn uv_sphere(stacks: u32, slices: u32, radius: f32) -> BakeMesh {
        let stacks = stacks.max(2);
        let slices = slices.max(3);
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        for stack in 0..=stacks {
            let v = stack as f32 / stacks as f32;
            let phi = v * std::f32::consts::PI;
            let y = radius * phi.cos();
            let ring = radius * phi.sin();
            for slice in 0..=slices {
                let u = slice as f32 / slices as f32;
                let theta = u * std::f32::consts::TAU;
                let p = [ring * theta.cos(), y, ring * theta.sin()];
                let n = if radius > 0.0 {
                    [p[0] / radius, p[1] / radius, p[2] / radius]
                } else {
                    [0.0, 1.0, 0.0]
                };
                positions.push(p);
                normals.push(n);
                uvs.push([u, v]);
            }
        }
        let stride = slices + 1;
        let mut indices = Vec::new();
        for stack in 0..stacks {
            for slice in 0..slices {
                let a = stack * stride + slice;
                let b = a + stride;
                indices.extend([a, b, a + 1, b, b + 1, a + 1]);
            }
        }
        BakeMesh {
            positions,
            normals,
            uvs,
            indices,
            ..Default::default()
        }
    }

    fn uv_sphere_at(stacks: u32, slices: u32, radius: f32, center: [f32; 3]) -> BakeMesh {
        let mut mesh = uv_sphere(stacks, slices, radius);
        for p in &mut mesh.positions {
            *p = add(*p, center);
        }
        mesh
    }

    fn uv_plane(extent: f32, z: f32) -> BakeMesh {
        BakeMesh {
            positions: vec![
                [-extent, -extent, z],
                [extent, -extent, z],
                [extent, extent, z],
                [-extent, extent, z],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        }
    }

    fn unit_quad() -> BakeMesh {
        BakeMesh {
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            indices: vec![0, 1, 2, 0, 2, 3],
            ..Default::default()
        }
    }

    fn append(dst: &mut BakeMesh, src: &BakeMesh) {
        let base = u32::try_from(dst.positions.len()).unwrap_or(0);
        dst.positions.extend_from_slice(&src.positions);
        dst.normals.extend_from_slice(&src.normals);
        dst.uvs.extend_from_slice(&src.uvs);
        dst.colors.extend_from_slice(&src.colors);
        dst.indices.extend(src.indices.iter().map(|i| i + base));
    }

    fn settings(maps: Vec<MapKind>, resolution: u32) -> BakeSettings {
        BakeSettings {
            maps,
            resolution,
            format: MapFormat::Float,
            padding: 0,
            ..BakeSettings::default()
        }
    }

    #[test]
    fn sphere_occlusion_matches_the_closed_form() {
        let occ = sphere_occlusion([1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, 1.0], 1.0);
        assert!((occ - 0.353_553_38).abs() < 1.0e-4, "tangent case {occ}");
        let crossing = sphere_occlusion([2.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, 0.0], 1.0);
        assert!(
            (crossing - 0.028_837).abs() < 1.0e-4,
            "horizon crossing {crossing}"
        );
        let inside = sphere_occlusion([0.0, 0.0, 0.5], [0.0, 0.0, 1.0], [0.0, 0.0, 0.5], 0.5);
        assert!((inside - 1.0).abs() < 1.0e-6);
    }

    #[test]
    fn high_poly_sphere_normal_matches_analytic() {
        let low = uv_sphere(6, 12, 1.0);
        let high = uv_sphere(14, 28, 1.0);
        let (out, records) = must_detail(&low, &high, &settings(vec![MapKind::Normal], 24));
        let image = out
            .images
            .iter()
            .find(|i| i.kind == MapKind::Normal)
            .unwrap_or_else(|| panic!("missing normal map"));
        let samples = image.samples_f32();
        let mut good = 0u32;
        let mut worst = 0.0f32;
        for (i, rec) in records.iter().enumerate() {
            let Some(rec) = rec else { continue };
            if length(rec.ts) < 0.5 {
                continue;
            }
            let Some((t, b, n)) = frame(rec.low_n, rec.low_t) else {
                continue;
            };
            let world = normalize(add(
                add(scale(t, rec.ts[0]), scale(b, rec.ts[1])),
                scale(n, rec.ts[2]),
            ));
            let expected = normalize(rec.high_pos);
            let err = length(sub(world, expected));
            worst = worst.max(err);
            let base = i * 3;
            if let (Some(x), Some(y), Some(z)) = (
                samples.get(base).copied(),
                samples.get(base + 1).copied(),
                samples.get(base + 2).copied(),
            ) {
                let encoded = encode_unit(rec.ts);
                let pack = (x - encoded[0]).abs() + (y - encoded[1]).abs() + (z - encoded[2]).abs();
                assert!(pack < 1.0e-4, "packed normal drifted by {pack}");
            }
            good += 1;
        }
        assert!(good >= 20, "only {good} stable texels");
        assert!(worst < 0.02, "normal error {worst} over {good} texels");
    }

    #[test]
    fn sphere_on_plane_ao_matches_closed_form() {
        let low = uv_plane(3.0, 0.0);
        let mut high = uv_plane(3.0, 0.0);
        append(&mut high, &uv_sphere_at(12, 24, 0.5, [0.0, 0.0, 0.5]));
        let mut cfg = settings(vec![MapKind::AmbientOcclusion], 16);
        cfg.ao_rays = 96;
        cfg.ao_distance = 8.0;
        cfg.front = 0.05;
        cfg.rear = 0.15;
        let (out, records) = must_detail(&low, &high, &cfg);
        let image = &out.images[0];
        let samples = image.samples_f32();
        let mut count = 0u32;
        let mut err = 0.0f32;
        for (i, rec) in records.iter().enumerate() {
            let Some(rec) = rec else { continue };
            let d = (rec.high_pos[0] * rec.high_pos[0] + rec.high_pos[1] * rec.high_pos[1]).sqrt();
            if rec.high_pos[2].abs() > 0.02 || !(0.8..=2.5).contains(&d) {
                continue;
            }
            let occ = sphere_occlusion(rec.high_pos, [0.0, 0.0, 1.0], [0.0, 0.0, 0.5], 0.5);
            let expected = 1.0 - occ;
            let actual = samples.get(i).copied().unwrap_or(0.0);
            err += (actual - expected).abs();
            count += 1;
        }
        assert!(count >= 8, "only {count} plane samples in range");
        let mean = err / count as f32;
        assert!(mean < 0.08, "mean AO error {mean} over {count} texels");
    }

    #[test]
    fn short_rays_from_a_shifted_cage_report_missed_texels() {
        let low = unit_quad();
        let high = unit_quad();
        let mut cage = unit_quad();
        for p in &mut cage.positions {
            p[0] += 5.0;
        }
        let mut cfg = settings(vec![MapKind::Normal], 8);
        cfg.cage = CageMode::User(Box::new(cage));
        cfg.max_ray_distance = 0.5;
        let out = must(bake_cpu(&low, &high, &cfg, None));
        assert!(out.covered_texels > 0, "the quad covers no texels");
        assert_eq!(out.missed_texels, out.covered_texels);
        assert!(!out.missed.is_empty());
    }

    #[test]
    fn formats_round_trip_unorm8_unorm16_and_float() {
        let mesh = unit_quad();
        for format in [MapFormat::Float, MapFormat::Unorm8, MapFormat::Unorm16] {
            let mut cfg = settings(vec![MapKind::Normal], 4);
            cfg.format = format;
            let out = must(bake_cpu(&mesh, &mesh, &cfg, None));
            let image = &out.images[0];
            assert_eq!(image.format, format);
            match format {
                MapFormat::Float => {
                    let s = image.samples_f32();
                    let mid = 2 * 4 + 2;
                    let base = mid * 3;
                    let z = s.get(base + 2).copied().unwrap_or(0.0);
                    let x = s.get(base).copied().unwrap_or(0.0);
                    assert!((z - 1.0).abs() < 1.0e-4, "float z {z}");
                    assert!((x - 0.5).abs() < 1.0e-3, "float x {x}");
                }
                MapFormat::Unorm8 => {
                    let mid = 2 * 4 + 2;
                    let base = mid * 3;
                    assert_eq!(image.bytes.get(base).copied(), Some(128));
                    assert_eq!(image.bytes.get(base + 1).copied(), Some(128));
                    assert_eq!(image.bytes.get(base + 2).copied(), Some(255));
                }
                MapFormat::Unorm16 => {
                    let (chunks, _) = image.bytes.as_chunks::<2>();
                    let words: Vec<u16> = chunks.iter().copied().map(u16::from_le_bytes).collect();
                    let mid = 2 * 4 + 2;
                    let base = mid * 3;
                    assert_eq!(words.get(base).copied(), Some(32768));
                    assert_eq!(words.get(base + 2).copied(), Some(65535));
                }
            }
        }
    }

    #[test]
    fn padding_fills_texels_outside_the_uv_island() {
        let mut mesh = unit_quad();
        for uv in &mut mesh.uvs {
            uv[0] = 0.25 + uv[0] * 0.5;
            uv[1] = 0.25 + uv[1] * 0.5;
        }
        let mut cfg = settings(vec![MapKind::Normal], 8);
        cfg.padding = 2;
        let out = must(bake_cpu(&mesh, &mesh, &cfg, None));
        let samples = out.images[0].samples_f32();
        let z = samples.get(2).copied().unwrap_or(0.0);
        assert!(z > 0.8, "corner texel was not padded, z={z}");
    }

    #[test]
    fn attribute_maps_match_the_high_mesh() {
        let plane = uv_plane(1.0, 0.0);
        let mut cfg = settings(
            vec![
                MapKind::Curvature,
                MapKind::BentNormal,
                MapKind::ObjectPosition,
                MapKind::WorldPosition,
                MapKind::MaterialId,
                MapKind::VertexColor,
            ],
            8,
        );
        cfg.ao_rays = 64;
        cfg.world_from_object[12] = 3.0;
        let mut colored = plane.clone();
        colored.colors = vec![[0.25, 0.5, 0.75, 1.0]; 4];
        colored.material_ids = vec![7, 7];
        let out = must(bake_cpu(&plane, &colored, &cfg, None));
        let by = |kind: MapKind| {
            out.images
                .iter()
                .find(|i| i.kind == kind)
                .unwrap_or_else(|| panic!("missing {kind:?}"))
                .samples_f32()
        };
        let curve = by(MapKind::Curvature);
        let mid = curve[curve.len() / 2];
        assert!((mid - 0.5).abs() < 0.05, "plane curvature {mid}");
        let bent = by(MapKind::BentNormal);
        let b = bent.len() / 2 / 3 * 3;
        assert!((bent[b] - 0.5).abs() < 0.05 && (bent[b + 2] - 1.0).abs() < 0.05);
        let obj = by(MapKind::ObjectPosition);
        let world = by(MapKind::WorldPosition);
        assert!(obj[2].abs() < 0.05, "object z {}", obj[2]);
        assert!((world[0] - obj[0] - 3.0).abs() < 1.0e-3, "world x shift");
        let id = by(MapKind::MaterialId);
        assert!(
            id.iter().any(|v| (*v - 7.0).abs() < 1.0e-3),
            "material id missing"
        );
        let color = by(MapKind::VertexColor);
        assert!((color[0] - 0.25).abs() < 1.0e-4 && (color[3] - 1.0).abs() < 1.0e-4);

        let sphere = uv_sphere(12, 24, 1.0);
        let mut scfg = settings(vec![MapKind::Curvature, MapKind::Thickness], 12);
        scfg.curvature_radius = 0.12;
        scfg.thickness_distance = 4.0;
        let (sout, srec) = must_detail(&sphere, &sphere, &scfg);
        let curve_s = sout.images[0].samples_f32();
        let thick_s = sout.images[1].samples_f32();
        let mut curve_sum = 0.0;
        let mut thick_sum = 0.0;
        let mut n = 0.0;
        for (i, rec) in srec.iter().enumerate() {
            let Some(rec) = rec else { continue };
            if rec.high_pos[1].abs() > 0.7 {
                continue;
            }
            curve_sum += curve_s.get(i).copied().unwrap_or(0.0);
            thick_sum += thick_s.get(i).copied().unwrap_or(0.0);
            n += 1.0;
        }
        assert!(n >= 8.0, "sphere samples {n}");
        let mean_c = curve_sum / n;
        let mean_t = thick_sum / n;
        assert!(mean_c > 0.55, "sphere curvature {mean_c}");
        assert!((0.35..=0.65).contains(&mean_t), "sphere thickness {mean_t}");
    }

    #[test]
    fn rebake_marks_stale_when_the_high_poly_changes() {
        let dir = regia_test_utils::TempDir::new("mesh_bake");
        let low = unit_quad();
        let mut high = unit_quad();
        let mut cfg = settings(vec![MapKind::Normal], 4);
        cfg.format = MapFormat::Unorm8;
        let out = must(bake_cpu(&low, &high, &cfg, None));
        let written = write_outputs(dir.path(), "hero.obj", "hero_high.obj", &high.positions, &out)
            .unwrap_or_else(|e| panic!("{e}"));
        let png = std::fs::read(&written.textures[0].1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let link = read_link(&written.link_path).unwrap_or_else(|e| panic!("{e}"));
        assert!(!link_is_stale(&link, content_hash(&high.positions)));
        high.positions[0][2] += 0.25;
        assert!(link_is_stale(&link, content_hash(&high.positions)));

        cfg.format = MapFormat::Float;
        let fout = must(bake_cpu(&low, &high, &cfg, None));
        let fwritten = write_outputs(dir.path(), "hero.obj", "hero_high.obj", &high.positions, &fout)
            .unwrap_or_else(|e| panic!("{e}"));
        let mbk = std::fs::read(&fwritten.textures[0].1).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(&mbk[..4], b"MBK1");
        let decoded = parse_mbk(&mbk).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(decoded.width, 4);
        assert_eq!(encode_mbk(&decoded).unwrap_or_else(|e| panic!("{e}")), mbk);
    }

    #[test]
    fn sidecar_rejects_a_newer_version_and_mbk_rejects_a_bad_magic() {
        let text = "version 1\nmesh low.obj\nhigh high.obj\nhigh_hash 7\nmap normal normal.mbk\n";
        let link = parse_link_text(text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(encode_link(&link), text);
        let newer = text.replacen("version 1", "version 2", 1);
        let err = parse_link_text(&newer).expect_err("version 2");
        assert!(err.to_string().contains("version"), "{err}");
        let mut bad = encode_mbk(&MbkImage {
            width: 1,
            height: 1,
            channels: 1,
            bytes: vec![0, 0, 0, 0],
        })
        .unwrap_or_else(|e| panic!("{e}"));
        bad[0] = 0xff;
        assert!(parse_mbk(&bad).is_err());
    }

    #[test]
    fn cancel_stops_before_the_last_texel() {
        let mesh = unit_quad();
        let cfg = settings(vec![MapKind::Normal], 8);
        let control = BakeControl::new();
        let flag = Arc::clone(&control.cancel);
        control.set_step(move |done| {
            if done >= 1 {
                flag.store(true, Ordering::Relaxed);
            }
        });
        match bake_cpu(&mesh, &mesh, &cfg, Some(&control)) {
            Ok(_) => panic!("bake ran to completion"),
            Err(e) => assert_eq!(e.code, ERR_CANCELLED),
        }
        let done = control.done.load(Ordering::Relaxed);
        let total = control.total.load(Ordering::Relaxed);
        assert!(done < total, "done {done} total {total}");
        assert!(done >= 1);
    }

    #[test]
    fn parse_obj_reads_a_triangle() {
        let text = "v 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nvn 0 0 1\nf 1/1/1 2/2/1 3/3/1\n";
        let mesh = parse_obj(text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(mesh.positions.len(), 3);
        assert_eq!(mesh.indices, vec![0, 1, 2]);
        assert!((mesh.uvs[1][0] - 1.0).abs() < 1.0e-6);
    }

    #[test]
    fn gpu_normal_matches_cpu_on_lavapipe() {
        let device = regia_render::RenderDevice::shared_headless()
            .unwrap_or_else(|e| panic!("headless GPU (lavapipe): {e}"));
        let low = uv_sphere(4, 8, 1.0);
        let high = uv_sphere(8, 16, 1.0);
        let cfg = settings(vec![MapKind::Normal], 16);
        let cpu = must(bake_cpu(&low, &high, &cfg, None));
        let gpu = must(bake_gpu(&device.device, &device.queue, &low, &high, &cfg, None));
        let a = cpu.images[0].samples_f32();
        let b = gpu.images[0].samples_f32();
        assert_eq!(a.len(), b.len());
        assert_eq!(gpu.device, "gpu");
        let mut compared = 0u32;
        let mut worst = 0.0f32;
        let mut worst_cpu = [0.0f32; 3];
        let mut worst_gpu = [0.0f32; 3];
        for (ca, cb) in a.chunks(3).zip(b.chunks(3)) {
            if ca.get(2).copied().unwrap_or(0.0) < 0.5 {
                continue;
            }
            let err = (ca[0] - cb[0]).abs() + (ca[1] - cb[1]).abs() + (ca[2] - cb[2]).abs();
            if err >= worst {
                worst = err;
                worst_cpu = [ca[0], ca[1], ca[2]];
                worst_gpu = [cb[0], cb[1], cb[2]];
            }
            compared += 1;
        }
        assert!(compared >= 8, "only {compared} texels compared");
        assert!(
            worst < 2.0e-3,
            "gpu/cpu normal delta {worst} cpu {worst_cpu:?} gpu {worst_gpu:?} missed cpu {} gpu {}",
            cpu.missed_texels,
            gpu.missed_texels
        );
    }

    /// A relative index before the first vertex is refused like one past the last.
    #[test]
    fn parse_obj_refuses_a_relative_index_before_the_first_vertex() {
        let text = |face: &str| format!("v 0 0 0\nv 1 0 0\nv 0 1 0\n{face}\n");
        assert_eq!(
            parse_obj(&text("f -3 -2 -1"))
                .unwrap_or_else(|e| panic!("{e}"))
                .indices,
            vec![0, 1, 2]
        );
        for face in ["f -4 -2 -1", "f -2147483648 1 2"] {
            let err = parse_obj(&text(face))
                .err()
                .unwrap_or_else(|| panic!("{face} parsed"));
            assert!(err.to_string().contains("out of range"), "{err}");
        }
        assert!(parse_obj("f -2147483648 -1 -1\n").is_err());
    }
}
