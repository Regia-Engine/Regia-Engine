// SPDX-License-Identifier: MPL-2.0
//! Ray-traced hit attributes from global vertex and index buffers (ADR-16043 item 1, ADR-16679).
//!
//! Each opaque TLAS instance receives a 1-based `instance_custom_data` selecting an
//! [`RtHitRecord`] in a storage buffer built alongside the BLAS and TLAS. The shared WGSL include
//! ([`RT_HIT_ATTRIBUTES_WGSL`]) reads `primitive_index * 3 + k` from the global index buffer and
//! the three vertices from the global vertex buffer, then interpolates the shading normal and UV
//! with the hit barycentrics. This removes the `EXPERIMENTAL_RAY_HIT_VERTEX_RETURN` requirement
//! from ReSTIR GI and gives ray-traced reflections real interpolated hit normals and UVs.
//!
//! Two halves, following [`super::accel`]:
//! - CPU planner ([`build_hit_attribute_plan`]) and reference evaluator
//!   ([`fetch_hit_attributes_cpu`]): testable without a GPU for instances, LOD variants,
//!   skinned/instanced draws, extra casters and storage-buffer limits.
//! - GPU buffer owner ([`GpuRtHitBuffers`]): grows and copies unique mesh slices via
//!   `copy_buffer_to_buffer` on `SceneChange::Rebuild`, and keeps per-instance material indices in
//!   sync without re-copying geometry on refits.

use std::collections::HashMap;
use std::mem::{offset_of, size_of};

use regia_core::glam::{Mat3, Mat4, Vec2, Vec3};

use super::accel::MAX_INSTANCE_CUSTOM_DATA;
use crate::TrackedDevice;
use crate::lab_frame::LabVertex;

/// Shared WGSL include for global-buffer ray-hit attribute fetch (`shaders/rt_hit_attributes.wgsl`).
pub const RT_HIT_ATTRIBUTES_WGSL: &str = include_str!("../../shaders/rt_hit_attributes.wgsl");

/// Flag bit (inside the high byte of [`RtHitRecord::vertex_stride_format`]) marking a non-indexed
/// triangle list (`primitive_index * 3 + k` indexes vertices directly).
pub const RT_HIT_FLAG_NON_INDEXED: u8 = 1;

/// Minimum storage buffer size in bytes (16 bytes keeps every runtime-sized WGSL array non-empty).
const MIN_STORAGE_BYTES: u64 = 16;

// Keep the WGSL `LabVertex` word offsets (+0 position, +3 normal, +6 uv, stride 24) pinned at compile time.
const _: () = {
    assert!(size_of::<LabVertex>() == 96);
    assert!(offset_of!(LabVertex, position) == 0);
    assert!(offset_of!(LabVertex, normal) == 12);
    assert!(offset_of!(LabVertex, uv) == 24);
};

/// Vertex attribute layout of a mesh slice in the global RT vertex buffer.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RtVertexFormat {
    /// Sentinel / no geometry.
    None = 0,
    /// Full [`LabVertex`] (96 bytes = 24 words: position +0..3, normal +3..6, uv +6..8).
    LabVertex = 1,
    /// Position-only `[f32; 3]` (12 bytes = 3 words: geometric face normal, zero UV).
    Position3 = 2,
}

impl RtVertexFormat {
    /// Canonical vertex stride in bytes for this format (`0` for [`Self::None`]).
    #[must_use]
    pub const fn default_stride_bytes(self) -> u32 {
        match self {
            Self::None => 0,
            Self::LabVertex => size_of::<LabVertex>() as u32,
            Self::Position3 => size_of::<[f32; 3]>() as u32,
        }
    }

    /// Minimum words per vertex required by the shader for this format.
    #[must_use]
    pub const fn min_words(self) -> u32 {
        match self {
            Self::None => 0,
            Self::LabVertex => 8,
            Self::Position3 => 3,
        }
    }

    /// Decodes a format byte from [`RtHitRecord::vertex_stride_format`].
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::LabVertex,
            2 => Self::Position3,
            _ => Self::None,
        }
    }
}

/// Packs `(stride_words, format, flags)` into [`RtHitRecord::vertex_stride_format`].
#[must_use]
pub const fn pack_vertex_stride_format(stride_words: u16, format: RtVertexFormat, flags: u8) -> u32 {
    (stride_words as u32) | ((format as u32) << 16) | ((flags as u32) << 24)
}

/// Unpacks `(stride_words, format, flags)` from [`RtHitRecord::vertex_stride_format`].
#[must_use]
pub const fn unpack_vertex_stride_format(packed: u32) -> (u16, RtVertexFormat, u8) {
    let stride_words = (packed & 0xFFFF) as u16;
    let format = RtVertexFormat::from_u8(((packed >> 16) & 0xFF) as u8);
    let flags = ((packed >> 24) & 0xFF) as u8;
    (stride_words, format, flags)
}

/// Per-instance offset record in the global RT hit-attribute table, indexed by
/// `instance_custom_data - 1`. Mirrors `RtHitRecord` in `shaders/rt_hit_attributes.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct RtHitRecord {
    /// First `u32` index in the global index buffer (`0` when non-indexed).
    pub index_offset: u32,
    /// First 32-bit float word (`byte_offset / 4`) of vertex 0 in the global vertex buffer.
    pub vertex_offset: u32,
    /// Packed `(stride_words, format, flags)` via [`pack_vertex_stride_format`].
    pub vertex_stride_format: u32,
    /// 1-based index into the pass's `HitMaterial` storage buffer (`0` = default material).
    pub material_index: u32,
}

const _: () = assert!(size_of::<RtHitRecord>() == 16);

/// Shader-contract rows for `RtHitRecord` across every ray-query shader that binds it.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "rt_reflections_ray_query.wgsl",
            "RtHitRecord",
            RtHitRecord {
                index_offset,
                vertex_offset,
                vertex_stride_format,
                material_index
            }
        ),
        crate::contract_row!(
            "restir_gi.wgsl",
            "RtHitRecord",
            RtHitRecord {
                index_offset,
                vertex_offset,
                vertex_stride_format,
                material_index
            }
        ),
    ]
}

/// Description of one unique mesh's geometry for [`build_hit_attribute_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtHitMeshDesc {
    /// Stable mesh key (frame mesh key, LOD variant key, or extra-caster key).
    pub key: u64,
    /// Optional shared vertex-buffer identity (for example a counted asset LOD chain or dithered
    /// twin sharing one vertex buffer). Meshes with the same key, vertex count, stride and format
    /// share a single vertex slice in the global vertex buffer.
    pub vertex_dedup_key: Option<u64>,
    /// Vertices in this mesh slice.
    pub vertex_count: u32,
    /// `u32` indices in this mesh slice (`0` for a non-indexed triangle list).
    pub index_count: u32,
    /// Vertex stride in bytes (must be a multiple of 4 and at least `format.min_words() * 4`).
    pub vertex_stride_bytes: u32,
    /// Vertex attribute layout.
    pub format: RtVertexFormat,
}

/// One candidate draw or extra-caster instance for [`build_hit_attribute_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtHitInstanceDesc {
    /// Mesh key referencing an entry in `meshes`.
    pub mesh_key: u64,
    /// 1-based material table index (`0` = default material, e.g. extra casters).
    pub material_index: u32,
    /// Whether this instance is traceable in the static RT scene (`false` for multi-joint skinned,
    /// morphed, or graph-vertex draws, which are skipped without consuming a record slot).
    pub traceable: bool,
}

/// Byte and count limits for the global RT hit-attribute buffers (clamped from `wgpu::Limits`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtHitBufferLimits {
    /// Largest byte size allowed for the global vertex storage buffer.
    pub max_vertex_buffer_bytes: u64,
    /// Largest byte size allowed for the global index storage buffer.
    pub max_index_buffer_bytes: u64,
    /// Largest record count allowed (also bounded by [`MAX_INSTANCE_CUSTOM_DATA`]).
    pub max_records: u32,
}

impl RtHitBufferLimits {
    /// Derives limits from `limits`, clamping both vertex and index buffers to
    /// `min(max_storage_buffer_binding_size, max_buffer_size)` and records to the storage binding
    /// limit and [`MAX_INSTANCE_CUSTOM_DATA`].
    #[must_use]
    pub fn from_wgpu(limits: &wgpu::Limits) -> Self {
        let max_binding = limits.max_storage_buffer_binding_size.min(limits.max_buffer_size);
        let max_records_by_bytes =
            (max_binding / size_of::<RtHitRecord>() as u64).min(u64::from(u32::MAX)) as u32;
        Self {
            max_vertex_buffer_bytes: max_binding,
            max_index_buffer_bytes: max_binding,
            max_records: max_records_by_bytes.min(MAX_INSTANCE_CUSTOM_DATA),
        }
    }
}

/// One unique vertex slice to copy into the global RT vertex buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtVertexCopyPlan {
    /// Source mesh key.
    pub mesh_key: u64,
    /// Destination word offset (`byte_offset / 4`) in the global vertex buffer.
    pub dst_word_offset: u32,
    /// Vertices to copy.
    pub vertex_count: u32,
    /// Vertex stride in bytes.
    pub vertex_stride_bytes: u32,
}

impl RtVertexCopyPlan {
    /// Byte offset in the global vertex buffer.
    #[must_use]
    pub const fn dst_byte_offset(self) -> u64 {
        (self.dst_word_offset as u64) * 4
    }

    /// Byte count to copy.
    #[must_use]
    pub const fn byte_len(self) -> u64 {
        (self.vertex_count as u64) * (self.vertex_stride_bytes as u64)
    }
}

/// One unique index slice to copy into the global RT index buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtIndexCopyPlan {
    /// Source mesh key.
    pub mesh_key: u64,
    /// Destination `u32` index offset in the global index buffer.
    pub dst_index_offset: u32,
    /// `u32` indices to copy.
    pub index_count: u32,
}

impl RtIndexCopyPlan {
    /// Byte offset in the global index buffer.
    #[must_use]
    pub const fn dst_byte_offset(self) -> u64 {
        (self.dst_index_offset as u64) * 4
    }

    /// Byte count to copy.
    #[must_use]
    pub const fn byte_len(self) -> u64 {
        (self.index_count as u64) * 4
    }
}

/// Output of [`build_hit_attribute_plan`]: GPU copy instructions, per-instance records and
/// `instance_custom_data` assignments.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RtHitPlan {
    /// Unique vertex slices to copy into the global vertex buffer.
    pub vertex_copies: Vec<RtVertexCopyPlan>,
    /// Unique index slices to copy into the global index buffer.
    pub index_copies: Vec<RtIndexCopyPlan>,
    /// Dense per-traceable-instance offset records (`custom_data - 1` indexes this slice).
    pub records: Vec<RtHitRecord>,
    /// Parallel to the input `instances`: `Some(custom_data)` (1-based) for each traceable
    /// instance, `None` for skipped (skinned/deforming or missing-mesh) instances.
    pub instance_custom_data: Vec<Option<u32>>,
    /// Total bytes required for the global vertex buffer (at least 16, multiple of 4).
    pub total_vertex_bytes: u64,
    /// Total bytes required for the global index buffer (at least 16, multiple of 4).
    pub total_index_bytes: u64,
    /// Input instances skipped because `traceable == false`.
    pub skipped_untraceable: u32,
    /// Meshes that reused an existing vertex slice via `vertex_dedup_key`.
    pub vertex_dedup_hits: u32,
}

/// Why [`build_hit_attribute_plan`] refused a scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtHitPlanError {
    /// A mesh descriptor has an invalid stride or format.
    InvalidMeshLayout {
        /// Mesh key.
        mesh_key: u64,
        /// Byte stride given.
        stride_bytes: u32,
        /// Format given.
        format: RtVertexFormat,
    },
    /// Packed vertices exceed the global vertex storage buffer limit or `u32` word addressing.
    VertexBufferOverflow {
        /// Required bytes.
        needed_bytes: u64,
        /// Device or plan limit.
        limit_bytes: u64,
    },
    /// Packed indices exceed the global index storage buffer limit or `u32` index addressing.
    IndexBufferOverflow {
        /// Required bytes.
        needed_bytes: u64,
        /// Device or plan limit.
        limit_bytes: u64,
    },
    /// More traceable instances than `limits.max_records` (or 24-bit `instance_custom_data`).
    TooManyRecords {
        /// Traceable instances requested.
        count: usize,
        /// Maximum supported records.
        max: u32,
    },
}

impl RtHitPlanError {
    /// Stable lowercase protocol/diagnostic error code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidMeshLayout { .. } => "rt_hit_invalid_layout",
            Self::VertexBufferOverflow { .. } => "rt_hit_vertex_overflow",
            Self::IndexBufferOverflow { .. } => "rt_hit_index_overflow",
            Self::TooManyRecords { .. } => "rt_hit_too_many_records",
        }
    }
}

impl std::fmt::Display for RtHitPlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::InvalidMeshLayout {
                mesh_key,
                stride_bytes,
                format,
            } => write!(
                f,
                "RT hit mesh {mesh_key:#x} has invalid stride {stride_bytes} for format {format:?}"
            ),
            Self::VertexBufferOverflow {
                needed_bytes,
                limit_bytes,
            } => write!(
                f,
                "RT hit global vertex buffer needs {needed_bytes} bytes, limit is {limit_bytes}"
            ),
            Self::IndexBufferOverflow {
                needed_bytes,
                limit_bytes,
            } => write!(
                f,
                "RT hit global index buffer needs {needed_bytes} bytes, limit is {limit_bytes}"
            ),
            Self::TooManyRecords { count, max } => {
                write!(f, "RT hit table needs {count} records, limit is {max}")
            }
        }
    }
}

impl std::error::Error for RtHitPlanError {}

#[derive(Clone, Copy)]
struct PlacedMesh {
    vertex_offset: u32,
    index_offset: u32,
    vertex_stride_format: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct VertexDedupKey {
    source: u64,
    vertex_count: u32,
    stride_words: u16,
    format: RtVertexFormat,
}

/// Plans global RT vertex/index buffer packing and per-instance [`RtHitRecord`] entries for
/// `instances` over `meshes` within `limits`.
///
/// Unreferenced meshes are omitted; multiple instances of one mesh share its vertex and index
/// ranges; LOD variants or dithered twins sharing `vertex_dedup_key` (with identical vertex count,
/// stride and format) share one vertex slice while keeping separate index slices; untraceable
/// instances (e.g. multi-joint skinned draws) are skipped without shifting record indices.
///
/// # Errors
/// [`RtHitPlanError`] when a referenced mesh has an invalid stride/format or when packed buffers
/// or record counts exceed `limits`.
pub fn build_hit_attribute_plan(
    meshes: &[RtHitMeshDesc],
    instances: &[RtHitInstanceDesc],
    limits: &RtHitBufferLimits,
) -> Result<RtHitPlan, RtHitPlanError> {
    let mut by_key: HashMap<u64, &RtHitMeshDesc> = HashMap::with_capacity(meshes.len());
    for mesh in meshes {
        by_key.entry(mesh.key).or_insert(mesh);
    }

    let max_records = limits.max_records.min(MAX_INSTANCE_CUSTOM_DATA);
    let max_vertex_words = (limits.max_vertex_buffer_bytes / 4).min(u64::from(u32::MAX));
    let max_indices = (limits.max_index_buffer_bytes / 4).min(u64::from(u32::MAX));

    let mut plan = RtHitPlan {
        instance_custom_data: Vec::with_capacity(instances.len()),
        ..RtHitPlan::default()
    };
    let mut placed_meshes: HashMap<u64, PlacedMesh> = HashMap::new();
    let mut placed_vertex_sources: HashMap<VertexDedupKey, u32> = HashMap::new();
    let mut vertex_words: u64 = 0;
    let mut index_count_total: u64 = 0;

    for instance in instances {
        if !instance.traceable {
            plan.skipped_untraceable += 1;
            plan.instance_custom_data.push(None);
            continue;
        }
        let Some(&mesh) = by_key.get(&instance.mesh_key) else {
            plan.instance_custom_data.push(None);
            continue;
        };
        let placed = if let Some(&existing) = placed_meshes.get(&mesh.key) {
            existing
        } else {
            let min_bytes = mesh.format.min_words().saturating_mul(4);
            if mesh.format == RtVertexFormat::None
                || !mesh.vertex_stride_bytes.is_multiple_of(4)
                || mesh.vertex_stride_bytes < min_bytes
                || mesh.vertex_count == 0
            {
                return Err(RtHitPlanError::InvalidMeshLayout {
                    mesh_key: mesh.key,
                    stride_bytes: mesh.vertex_stride_bytes,
                    format: mesh.format,
                });
            }
            let Ok(stride_words) = u16::try_from(mesh.vertex_stride_bytes / 4) else {
                return Err(RtHitPlanError::InvalidMeshLayout {
                    mesh_key: mesh.key,
                    stride_bytes: mesh.vertex_stride_bytes,
                    format: mesh.format,
                });
            };
            let dedup_key = mesh.vertex_dedup_key.map(|source| VertexDedupKey {
                source,
                vertex_count: mesh.vertex_count,
                stride_words,
                format: mesh.format,
            });
            let vertex_offset = if let Some(key) = dedup_key
                && let Some(&existing_offset) = placed_vertex_sources.get(&key)
            {
                plan.vertex_dedup_hits += 1;
                existing_offset
            } else {
                let mesh_words = u64::from(mesh.vertex_count) * u64::from(stride_words);
                let next_words = vertex_words.saturating_add(mesh_words);
                if next_words > max_vertex_words {
                    return Err(RtHitPlanError::VertexBufferOverflow {
                        needed_bytes: next_words.saturating_mul(4),
                        limit_bytes: limits.max_vertex_buffer_bytes,
                    });
                }
                let dst_word_offset = vertex_words as u32;
                vertex_words = next_words;
                plan.vertex_copies.push(RtVertexCopyPlan {
                    mesh_key: mesh.key,
                    dst_word_offset,
                    vertex_count: mesh.vertex_count,
                    vertex_stride_bytes: mesh.vertex_stride_bytes,
                });
                if let Some(key) = dedup_key {
                    placed_vertex_sources.insert(key, dst_word_offset);
                }
                dst_word_offset
            };

            let (index_offset, flags) = if mesh.index_count == 0 {
                (0u32, RT_HIT_FLAG_NON_INDEXED)
            } else {
                let next_indices = index_count_total.saturating_add(u64::from(mesh.index_count));
                if next_indices > max_indices {
                    return Err(RtHitPlanError::IndexBufferOverflow {
                        needed_bytes: next_indices.saturating_mul(4),
                        limit_bytes: limits.max_index_buffer_bytes,
                    });
                }
                let dst_index_offset = index_count_total as u32;
                index_count_total = next_indices;
                plan.index_copies.push(RtIndexCopyPlan {
                    mesh_key: mesh.key,
                    dst_index_offset,
                    index_count: mesh.index_count,
                });
                (dst_index_offset, 0u8)
            };

            let entry = PlacedMesh {
                vertex_offset,
                index_offset,
                vertex_stride_format: pack_vertex_stride_format(stride_words, mesh.format, flags),
            };
            placed_meshes.insert(mesh.key, entry);
            entry
        };

        if plan.records.len() >= max_records as usize {
            return Err(RtHitPlanError::TooManyRecords {
                count: plan.records.len() + 1,
                max: max_records,
            });
        }
        plan.records.push(RtHitRecord {
            index_offset: placed.index_offset,
            vertex_offset: placed.vertex_offset,
            vertex_stride_format: placed.vertex_stride_format,
            material_index: instance.material_index,
        });
        plan.instance_custom_data.push(Some(plan.records.len() as u32));
    }

    plan.total_vertex_bytes = vertex_words.saturating_mul(4).max(MIN_STORAGE_BYTES);
    plan.total_index_bytes = index_count_total.saturating_mul(4).max(MIN_STORAGE_BYTES);
    Ok(plan)
}

/// CPU-side result of [`fetch_hit_attributes_cpu`], mirroring `RtHitAttributes` in WGSL.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuHitAttributes {
    /// World-space geometric face normal, unit length, facing against `ray_dir`.
    pub geo_normal: [f32; 3],
    /// World-space interpolated shading normal, unit length, facing against `ray_dir`.
    pub shading_normal: [f32; 3],
    /// Interpolated texture coordinates (`[0.0, 0.0]` for position-only geometry).
    pub uv: [f32; 2],
    /// 1-based material index from the hit record (`0` = default material).
    pub material_index: u32,
    /// Whether the lookup resolved a valid record and triangle.
    pub valid: bool,
}

/// Packed global hit-attribute tables for [`fetch_hit_attributes_cpu`].
#[derive(Debug, Clone, Copy)]
pub struct CpuHitTables<'a> {
    /// Per-instance offset records (`instance_custom_data - 1` indexes this slice).
    pub records: &'a [RtHitRecord],
    /// Global `u32` triangle indices (`primitive_index * 3 + k`).
    pub indices: &'a [u32],
    /// Global `f32` vertex attribute words.
    pub vertices: &'a [f32],
}

/// Ray-hit intersection parameters for [`fetch_hit_attributes_cpu`].
#[derive(Debug, Clone, Copy)]
pub struct CpuHitQuery {
    /// 1-based TLAS `instance_custom_data`.
    pub custom_data: u32,
    /// Committed triangle `primitive_index`.
    pub primitive_index: u32,
    /// Committed hit barycentrics `(u, v)`.
    pub barycentrics: [f32; 2],
    /// Instance object-to-world matrix (column-major).
    pub object_to_world: [[f32; 4]; 4],
    /// World-space incoming ray direction.
    pub ray_dir: [f32; 3],
}

/// Reference CPU implementation of `rt_fetch_hit_attributes` in `shaders/rt_hit_attributes.wgsl`.
/// Used by unit tests and to verify GPU hit-attribute readbacks.
#[must_use]
pub fn fetch_hit_attributes_cpu(tables: &CpuHitTables<'_>, query: &CpuHitQuery) -> CpuHitAttributes {
    let dir = Vec3::from_array(query.ray_dir);
    let fallback_n = if dir.length() > 1e-12 {
        (-dir).normalize()
    } else {
        Vec3::Y
    };
    let fallback = |material_index: u32| CpuHitAttributes {
        geo_normal: fallback_n.to_array(),
        shading_normal: fallback_n.to_array(),
        uv: [0.0, 0.0],
        material_index,
        valid: false,
    };

    if query.custom_data == 0 || query.custom_data as usize > tables.records.len() {
        return fallback(0);
    }
    let rec = tables.records[(query.custom_data - 1) as usize];
    let (stride, format, flags) = unpack_vertex_stride_format(rec.vertex_stride_format);
    let stride = u32::from(stride);
    if format == RtVertexFormat::None || stride < 3 {
        return fallback(rec.material_index);
    }

    let (i0, i1, i2) = if flags & RT_HIT_FLAG_NON_INDEXED != 0 {
        let base = query.primitive_index.saturating_mul(3);
        (base, base + 1, base + 2)
    } else {
        let idx_base = rec.index_offset as usize + (query.primitive_index as usize) * 3;
        if idx_base + 2 >= tables.indices.len() {
            return fallback(rec.material_index);
        }
        (
            tables.indices[idx_base],
            tables.indices[idx_base + 1],
            tables.indices[idx_base + 2],
        )
    };

    let b0 = rec.vertex_offset as usize + (i0 as usize) * (stride as usize);
    let b1 = rec.vertex_offset as usize + (i1 as usize) * (stride as usize);
    let b2 = rec.vertex_offset as usize + (i2 as usize) * (stride as usize);
    let need = format.min_words() as usize;
    if b0 + need > tables.vertices.len()
        || b1 + need > tables.vertices.len()
        || b2 + need > tables.vertices.len()
    {
        return fallback(rec.material_index);
    }

    let load3 = |base: usize| {
        Vec3::new(
            tables.vertices[base],
            tables.vertices[base + 1],
            tables.vertices[base + 2],
        )
    };
    let load2 = |base: usize| Vec2::new(tables.vertices[base], tables.vertices[base + 1]);

    let o2w = Mat4::from_cols_array_2d(&query.object_to_world);
    let w0 = o2w.transform_point3(load3(b0));
    let w1 = o2w.transform_point3(load3(b1));
    let w2 = o2w.transform_point3(load3(b2));
    let mut geo_n = (w1 - w0).cross(w2 - w0);
    geo_n = if geo_n.length() > 1e-12 {
        geo_n.normalize()
    } else {
        fallback_n
    };
    if geo_n.dot(dir) > 0.0 {
        geo_n = -geo_n;
    }

    if format != RtVertexFormat::LabVertex {
        return CpuHitAttributes {
            geo_normal: geo_n.to_array(),
            shading_normal: geo_n.to_array(),
            uv: [0.0, 0.0],
            material_index: rec.material_index,
            valid: true,
        };
    }

    let bw1 = query.barycentrics[0];
    let bw2 = query.barycentrics[1];
    let bw0 = 1.0 - bw1 - bw2;
    let obj_n = bw0 * load3(b0 + 3) + bw1 * load3(b1 + 3) + bw2 * load3(b2 + 3);
    let w2o3 = Mat3::from_mat4(o2w.inverse());
    let mut sh_n = w2o3.transpose() * obj_n;
    sh_n = if sh_n.length() > 1e-12 {
        sh_n.normalize()
    } else {
        geo_n
    };
    if sh_n.dot(dir) > 0.0 {
        sh_n = -sh_n;
    }
    let uv = bw0 * load2(b0 + 6) + bw1 * load2(b1 + 6) + bw2 * load2(b2 + 6);

    CpuHitAttributes {
        geo_normal: geo_n.to_array(),
        shading_normal: sh_n.to_array(),
        uv: uv.to_array(),
        material_index: rec.material_index,
        valid: true,
    }
}

/// Source buffers of one mesh slice to copy into [`GpuRtHitBuffers`].
#[derive(Clone, Copy)]
pub struct GpuRtMeshSource<'a> {
    /// Mesh key matching [`RtHitMeshDesc::key`].
    pub key: u64,
    /// Source vertex buffer (must carry `COPY_SRC`).
    pub vertex_buffer: &'a wgpu::Buffer,
    /// First vertex in `vertex_buffer`.
    pub first_vertex: u32,
    /// Source index buffer (must carry `COPY_SRC` when indexed).
    pub index_buffer: Option<&'a wgpu::Buffer>,
    /// First `u32` index in `index_buffer`.
    pub first_index: u32,
}

/// Borrowed GPU handles of the global RT hit-attribute tables bound by ReSTIR GI and RT reflections.
#[derive(Clone, Copy)]
pub struct RtHitBindings<'a> {
    /// Per-instance [`RtHitRecord`] storage buffer.
    pub records: &'a wgpu::Buffer,
    /// Global `u32` triangle index storage buffer.
    pub indices: &'a wgpu::Buffer,
    /// Global `f32` vertex storage buffer.
    pub vertices: &'a wgpu::Buffer,
    /// Number of valid records in [`Self::records`].
    pub record_count: u32,
}

/// Persistent GPU storage buffers holding the global RT hit-attribute tables alongside the TLAS.
pub struct GpuRtHitBuffers {
    records: wgpu::Buffer,
    records_capacity: usize,
    indices: wgpu::Buffer,
    indices_capacity_bytes: u64,
    vertices: wgpu::Buffer,
    vertices_capacity_bytes: u64,
    last_records: Vec<RtHitRecord>,
    epoch: u64,
}

fn create_storage(d: &TrackedDevice, label: &'static str, size: u64) -> wgpu::Buffer {
    d.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size.max(MIN_STORAGE_BYTES).next_multiple_of(4),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn next_capacity(needed: u64, max_limit: u64) -> u64 {
    let min_bytes = needed.max(MIN_STORAGE_BYTES).next_multiple_of(4);
    let pow2 = min_bytes.checked_next_power_of_two().unwrap_or(min_bytes);
    pow2.min(max_limit.max(min_bytes))
}

impl GpuRtHitBuffers {
    /// Allocates minimal empty global RT hit-attribute buffers.
    #[must_use]
    pub fn new(d: &TrackedDevice) -> Self {
        Self {
            records: create_storage(d, "rt hit records", size_of::<RtHitRecord>() as u64),
            records_capacity: 1,
            indices: create_storage(d, "rt hit indices", MIN_STORAGE_BYTES),
            indices_capacity_bytes: MIN_STORAGE_BYTES,
            vertices: create_storage(d, "rt hit vertices", MIN_STORAGE_BYTES),
            vertices_capacity_bytes: MIN_STORAGE_BYTES,
            last_records: Vec::new(),
            epoch: 1,
        }
    }

    /// Grows buffers as needed, records `copy_buffer_to_buffer` for every unique vertex and index
    /// slice in `plan`, and uploads `plan.records`. Returns `true` when any GPU buffer handle was
    /// reallocated (callers must bump their bind-group cache epoch).
    pub fn apply_plan(
        &mut self,
        d: &TrackedDevice,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        plan: &RtHitPlan,
        sources: &[GpuRtMeshSource<'_>],
        limits: &RtHitBufferLimits,
    ) -> bool {
        self.apply_plan_with_writer(d, encoder, plan, sources, limits, |buf, data| {
            queue.write_buffer(buf, 0, data);
        })
    }

    /// Frame-path entry point using `TrackedQueue` so upload counters and staging
    /// flushes see the record table write.
    pub(crate) fn apply_plan_tracked(
        &mut self,
        d: &TrackedDevice,
        queue: &crate::device::TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        plan: &RtHitPlan,
        sources: &[GpuRtMeshSource<'_>],
        limits: &RtHitBufferLimits,
    ) -> bool {
        self.apply_plan_with_writer(d, encoder, plan, sources, limits, |buf, data| {
            queue.write_buffer(buf, 0, data);
        })
    }

    fn apply_plan_with_writer(
        &mut self,
        d: &TrackedDevice,
        encoder: &mut wgpu::CommandEncoder,
        plan: &RtHitPlan,
        sources: &[GpuRtMeshSource<'_>],
        limits: &RtHitBufferLimits,
        mut write_buffer: impl FnMut(&wgpu::Buffer, &[u8]),
    ) -> bool {
        let _span = tracing::debug_span!(
            "rt_hit_buffers_pack",
            records = plan.records.len(),
            vertex_bytes = plan.total_vertex_bytes,
            index_bytes = plan.total_index_bytes
        )
        .entered();
        let mut reallocated = false;

        let needed_records = plan.records.len().max(1);
        if self.records_capacity < needed_records {
            let cap = needed_records
                .next_power_of_two()
                .min(limits.max_records.max(needed_records as u32) as usize);
            self.records = create_storage(d, "rt hit records", (cap * size_of::<RtHitRecord>()) as u64);
            self.records_capacity = cap;
            self.last_records.clear();
            reallocated = true;
        }
        if self.indices_capacity_bytes < plan.total_index_bytes {
            let cap = next_capacity(plan.total_index_bytes, limits.max_index_buffer_bytes);
            self.indices = create_storage(d, "rt hit indices", cap);
            self.indices_capacity_bytes = cap;
            reallocated = true;
        }
        if self.vertices_capacity_bytes < plan.total_vertex_bytes {
            let cap = next_capacity(plan.total_vertex_bytes, limits.max_vertex_buffer_bytes);
            self.vertices = create_storage(d, "rt hit vertices", cap);
            self.vertices_capacity_bytes = cap;
            reallocated = true;
        }
        if reallocated {
            self.epoch = self.epoch.wrapping_add(1);
        }

        let by_key: HashMap<u64, &GpuRtMeshSource<'_>> = sources.iter().map(|src| (src.key, src)).collect();
        for copy in &plan.vertex_copies {
            let Some(src) = by_key.get(&copy.mesh_key) else {
                continue;
            };
            let len = copy.byte_len();
            if len == 0 {
                continue;
            }
            let src_offset = u64::from(src.first_vertex) * u64::from(copy.vertex_stride_bytes);
            encoder.copy_buffer_to_buffer(
                src.vertex_buffer,
                src_offset,
                &self.vertices,
                copy.dst_byte_offset(),
                len,
            );
        }
        for copy in &plan.index_copies {
            let Some(src) = by_key.get(&copy.mesh_key) else {
                continue;
            };
            let Some(ib) = src.index_buffer else {
                continue;
            };
            let len = copy.byte_len();
            if len == 0 {
                continue;
            }
            let src_offset = u64::from(src.first_index) * 4;
            encoder.copy_buffer_to_buffer(ib, src_offset, &self.indices, copy.dst_byte_offset(), len);
        }

        self.write_records(&mut write_buffer, &plan.records);
        reallocated
    }

    /// Updates only `material_index` entries on a steady or refit frame when non-caster draws
    /// shifted draw indices. Writes nothing when every record matches the last upload.
    pub fn sync_material_indices(&mut self, queue: &wgpu::Queue, material_indices: &[u32]) {
        self.sync_material_indices_with_writer(material_indices, |buf, data| {
            queue.write_buffer(buf, 0, data);
        });
    }

    /// Frame-path entry point using `TrackedQueue`.
    pub(crate) fn sync_material_indices_tracked(
        &mut self,
        queue: &crate::device::TrackedQueue,
        material_indices: &[u32],
    ) {
        self.sync_material_indices_with_writer(material_indices, |buf, data| {
            queue.write_buffer(buf, 0, data);
        });
    }

    fn sync_material_indices_with_writer(
        &mut self,
        material_indices: &[u32],
        mut write_buffer: impl FnMut(&wgpu::Buffer, &[u8]),
    ) {
        if material_indices.len() != self.last_records.len() {
            return;
        }
        let changed = self
            .last_records
            .iter()
            .zip(material_indices)
            .any(|(rec, &mat)| rec.material_index != mat);
        if !changed {
            return;
        }
        for (rec, &mat) in self.last_records.iter_mut().zip(material_indices) {
            rec.material_index = mat;
        }
        if !self.last_records.is_empty() {
            write_buffer(&self.records, bytemuck::cast_slice(&self.last_records));
        }
    }

    fn write_records(
        &mut self,
        write_buffer: &mut impl FnMut(&wgpu::Buffer, &[u8]),
        records: &[RtHitRecord],
    ) {
        if records.is_empty() {
            let sentinel = [RtHitRecord::default()];
            if !self.last_records.is_empty() {
                self.last_records.clear();
            }
            write_buffer(&self.records, bytemuck::cast_slice(&sentinel));
            return;
        }
        if self.last_records != records {
            self.last_records.clear();
            self.last_records.extend_from_slice(records);
            write_buffer(&self.records, bytemuck::cast_slice(records));
        }
    }

    /// Borrowed handles for binding into ReSTIR GI and RT reflection passes.
    #[must_use]
    pub fn bindings(&self) -> RtHitBindings<'_> {
        RtHitBindings {
            records: &self.records,
            indices: &self.indices,
            vertices: &self.vertices,
            record_count: self.last_records.len() as u32,
        }
    }

    /// Increments whenever any backing buffer is reallocated.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generous_limits() -> RtHitBufferLimits {
        RtHitBufferLimits {
            max_vertex_buffer_bytes: 128 << 20,
            max_index_buffer_bytes: 128 << 20,
            max_records: MAX_INSTANCE_CUSTOM_DATA,
        }
    }

    fn lab_mesh(key: u64, dedup: Option<u64>, vertices: u32, indices: u32) -> RtHitMeshDesc {
        RtHitMeshDesc {
            key,
            vertex_dedup_key: dedup,
            vertex_count: vertices,
            index_count: indices,
            vertex_stride_bytes: RtVertexFormat::LabVertex.default_stride_bytes(),
            format: RtVertexFormat::LabVertex,
        }
    }

    fn pos3_mesh(key: u64, vertices: u32, indices: u32) -> RtHitMeshDesc {
        RtHitMeshDesc {
            key,
            vertex_dedup_key: None,
            vertex_count: vertices,
            index_count: indices,
            vertex_stride_bytes: RtVertexFormat::Position3.default_stride_bytes(),
            format: RtVertexFormat::Position3,
        }
    }

    #[test]
    fn pack_and_unpack_stride_format_roundtrip() {
        let packed = pack_vertex_stride_format(24, RtVertexFormat::LabVertex, RT_HIT_FLAG_NON_INDEXED);
        assert_eq!(
            unpack_vertex_stride_format(packed),
            (24, RtVertexFormat::LabVertex, RT_HIT_FLAG_NON_INDEXED)
        );
        let pos3 = pack_vertex_stride_format(3, RtVertexFormat::Position3, 0);
        assert_eq!(
            unpack_vertex_stride_format(pos3),
            (3, RtVertexFormat::Position3, 0)
        );
    }

    /// Offset-record plan across multiple instances of shared meshes, LOD variants (sharing and
    /// separate vertex buffers), multi-joint skinned draws (skipped), rigid-folded skinned draws
    /// (included), instanced scatter / terrain extra casters (`Position3`), and non-indexed meshes.
    #[test]
    fn offset_record_plan_handles_instances_lods_skinned_and_instanced_meshes() {
        const MESH_BASE: u64 = 100;
        const MESH_LOD1_SHARED_VB: u64 = 101;
        const MESH_LOD2_OWN_VB: u64 = 102;
        const MESH_SKINNED_MULTI: u64 = 200;
        const MESH_SKINNED_FOLDED: u64 = 201;
        const MESH_SCATTER_POS3: u64 = 300;
        const MESH_NON_INDEXED: u64 = 400;
        const MESH_UNREFERENCED: u64 = 999;

        let meshes = [
            lab_mesh(MESH_BASE, Some(10), 24, 36),
            // Counted LOD 1 shares the same vertex buffer as LOD 0, different index count.
            lab_mesh(MESH_LOD1_SHARED_VB, Some(10), 24, 18),
            // Separate LOD 2 with its own vertex buffer.
            lab_mesh(MESH_LOD2_OWN_VB, None, 12, 12),
            lab_mesh(MESH_SKINNED_MULTI, None, 50, 90),
            lab_mesh(MESH_SKINNED_FOLDED, None, 8, 12),
            pos3_mesh(MESH_SCATTER_POS3, 6, 6),
            lab_mesh(MESH_NON_INDEXED, None, 9, 0),
            lab_mesh(MESH_UNREFERENCED, None, 100, 300),
        ];

        let instances = [
            // Two instances of MESH_BASE with different materials.
            RtHitInstanceDesc {
                mesh_key: MESH_BASE,
                material_index: 1,
                traceable: true,
            },
            RtHitInstanceDesc {
                mesh_key: MESH_BASE,
                material_index: 2,
                traceable: true,
            },
            // LOD 1 sharing vertex buffer with MESH_BASE.
            RtHitInstanceDesc {
                mesh_key: MESH_LOD1_SHARED_VB,
                material_index: 3,
                traceable: true,
            },
            // LOD 2 with separate vertex buffer.
            RtHitInstanceDesc {
                mesh_key: MESH_LOD2_OWN_VB,
                material_index: 4,
                traceable: true,
            },
            // Multi-joint skinned draw: skipped without shifting records.
            RtHitInstanceDesc {
                mesh_key: MESH_SKINNED_MULTI,
                material_index: 5,
                traceable: false,
            },
            // One-joint rigid-folded skinned draw: traceable.
            RtHitInstanceDesc {
                mesh_key: MESH_SKINNED_FOLDED,
                material_index: 6,
                traceable: true,
            },
            // Three instanced scatter meshes (Position3, default material 0).
            RtHitInstanceDesc {
                mesh_key: MESH_SCATTER_POS3,
                material_index: 0,
                traceable: true,
            },
            RtHitInstanceDesc {
                mesh_key: MESH_SCATTER_POS3,
                material_index: 0,
                traceable: true,
            },
            RtHitInstanceDesc {
                mesh_key: MESH_SCATTER_POS3,
                material_index: 0,
                traceable: true,
            },
            // Non-indexed triangle list.
            RtHitInstanceDesc {
                mesh_key: MESH_NON_INDEXED,
                material_index: 10,
                traceable: true,
            },
        ];

        let plan = build_hit_attribute_plan(&meshes, &instances, &generous_limits()).expect("plan");

        assert_eq!(plan.skipped_untraceable, 1);
        assert_eq!(plan.vertex_dedup_hits, 1);
        assert_eq!(plan.records.len(), 9);
        assert_eq!(
            plan.instance_custom_data,
            vec![
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                None,
                Some(5),
                Some(6),
                Some(7),
                Some(8),
                Some(9),
            ]
        );

        // Unreferenced mesh and skipped skinned mesh must never appear in copy plans.
        assert!(
            plan.vertex_copies
                .iter()
                .all(|c| c.mesh_key != MESH_UNREFERENCED && c.mesh_key != MESH_SKINNED_MULTI)
        );
        // 5 unique vertex slices: BASE (reused by LOD1), LOD2, FOLDED, SCATTER, NON_INDEXED.
        assert_eq!(plan.vertex_copies.len(), 5);
        // 5 unique index slices: BASE, LOD1, LOD2, FOLDED, SCATTER (NON_INDEXED has 0 indices).
        assert_eq!(plan.index_copies.len(), 5);

        // Instances 0 and 1 share MESH_BASE's vertex & index offsets, differ only in material.
        assert_eq!(plan.records[0].vertex_offset, 0);
        assert_eq!(plan.records[0].index_offset, 0);
        assert_eq!(plan.records[0].material_index, 1);
        assert_eq!(plan.records[1].vertex_offset, 0);
        assert_eq!(plan.records[1].index_offset, 0);
        assert_eq!(plan.records[1].material_index, 2);

        // LOD 1 reuses MESH_BASE's vertex_offset (0), gets its own index_offset (36).
        assert_eq!(plan.records[2].vertex_offset, 0);
        assert_eq!(plan.records[2].index_offset, 36);
        assert_eq!(plan.records[2].material_index, 3);

        // LOD 2 starts after MESH_BASE's 24 * 24 = 576 words, index_offset 36 + 18 = 54.
        assert_eq!(plan.records[3].vertex_offset, 24 * 24);
        assert_eq!(plan.records[3].index_offset, 54);

        // Rigid-folded skinned mesh starts after LOD 2 (576 + 12 * 24 = 864), index_offset 54 + 12 = 66.
        assert_eq!(plan.records[4].vertex_offset, 36 * 24);
        assert_eq!(plan.records[4].index_offset, 66);
        assert_eq!(plan.records[4].material_index, 6);

        // All three scatter instances share one Position3 slice (stride 3 words) and material 0.
        let scatter_voff = 44 * 24;
        let scatter_ioff = 78;
        for slot in 5..8 {
            assert_eq!(plan.records[slot].vertex_offset, scatter_voff);
            assert_eq!(plan.records[slot].index_offset, scatter_ioff);
            assert_eq!(plan.records[slot].material_index, 0);
            assert_eq!(
                unpack_vertex_stride_format(plan.records[slot].vertex_stride_format),
                (3, RtVertexFormat::Position3, 0)
            );
        }

        // Non-indexed mesh sets RT_HIT_FLAG_NON_INDEXED and starts after scatter's 6 * 3 = 18 words.
        assert_eq!(plan.records[8].vertex_offset, scatter_voff + 6 * 3);
        assert_eq!(plan.records[8].index_offset, 0);
        assert_eq!(
            unpack_vertex_stride_format(plan.records[8].vertex_stride_format),
            (24, RtVertexFormat::LabVertex, RT_HIT_FLAG_NON_INDEXED)
        );
    }

    #[test]
    fn planner_rejects_limit_overflows_and_bad_layouts() {
        let m = [lab_mesh(1, None, 10, 12)];
        let inst = [RtHitInstanceDesc {
            mesh_key: 1,
            material_index: 1,
            traceable: true,
        }];

        let tight_v = RtHitBufferLimits {
            max_vertex_buffer_bytes: 96 * 9,
            ..generous_limits()
        };
        assert!(matches!(
            build_hit_attribute_plan(&m, &inst, &tight_v),
            Err(RtHitPlanError::VertexBufferOverflow { .. })
        ));

        let tight_i = RtHitBufferLimits {
            max_index_buffer_bytes: 4 * 11,
            ..generous_limits()
        };
        assert!(matches!(
            build_hit_attribute_plan(&m, &inst, &tight_i),
            Err(RtHitPlanError::IndexBufferOverflow { .. })
        ));

        let tight_r = RtHitBufferLimits {
            max_records: 0,
            ..generous_limits()
        };
        assert!(matches!(
            build_hit_attribute_plan(&m, &inst, &tight_r),
            Err(RtHitPlanError::TooManyRecords { .. })
        ));

        let bad_stride = [RtHitMeshDesc {
            key: 1,
            vertex_dedup_key: None,
            vertex_count: 3,
            index_count: 3,
            vertex_stride_bytes: 10,
            format: RtVertexFormat::Position3,
        }];
        assert!(matches!(
            build_hit_attribute_plan(&bad_stride, &inst, &generous_limits()),
            Err(RtHitPlanError::InvalidMeshLayout { .. })
        ));
    }

    #[test]
    fn cpu_hit_fetch_interpolates_normals_uvs_and_handles_non_uniform_scale() {
        let v0 = LabVertex::from_pos_normal_uv([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0]);
        let v1 = LabVertex::from_pos_normal_uv([1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [1.0, 0.0]);
        let v2 = LabVertex::from_pos_normal_uv([0.0, 0.0, 1.0], [0.0, 1.0, 1.0], [0.0, 1.0]);
        let verts: Vec<f32> = [v0, v1, v2]
            .iter()
            .flat_map(|v| {
                bytemuck::cast_slice::<LabVertex, f32>(std::slice::from_ref(v))
                    .iter()
                    .copied()
            })
            .collect();
        let indices = [0u32, 1, 2];
        let records = [RtHitRecord {
            index_offset: 0,
            vertex_offset: 0,
            vertex_stride_format: pack_vertex_stride_format(24, RtVertexFormat::LabVertex, 0),
            material_index: 7,
        }];

        // Non-uniform scale (2, 1, 0.5) + translation (3, 4, 5).
        let o2w = Mat4::from_scale_rotation_translation(
            Vec3::new(2.0, 1.0, 0.5),
            regia_core::glam::Quat::IDENTITY,
            Vec3::new(3.0, 4.0, 5.0),
        )
        .to_cols_array_2d();
        let bary = [0.25_f32, 0.5_f32]; // w0 = 0.25, w1 = 0.25, w2 = 0.5
        let hit = fetch_hit_attributes_cpu(
            &CpuHitTables {
                records: &records,
                indices: &indices,
                vertices: &verts,
            },
            &CpuHitQuery {
                custom_data: 1,
                primitive_index: 0,
                barycentrics: bary,
                object_to_world: o2w,
                ray_dir: [0.0, -1.0, 0.0],
            },
        );
        assert!(hit.valid);
        assert_eq!(hit.material_index, 7);
        assert!((hit.uv[0] - 0.25).abs() < 1e-6);
        assert!((hit.uv[1] - 0.5).abs() < 1e-6);
        // Geometric normal of the xz plane is +Y (facing against ray_dir -Y).
        assert!((Vec3::from_array(hit.geo_normal) - Vec3::Y).length() < 1e-5);
        // Interpolated object normal: (0.25, 1.0, 0.5); inverse-transpose scales by (0.5, 1.0, 2.0) -> (0.125, 1.0, 1.0).
        let expected_sh = Vec3::new(0.125, 1.0, 1.0).normalize();
        assert!((Vec3::from_array(hit.shading_normal) - expected_sh).length() < 1e-5);
    }

    #[test]
    fn shared_wgsl_parses_with_host_bindings() {
        let host = format!(
            "@group(0) @binding(0) var<storage, read> rt_hit_records: array<RtHitRecord>;\n\
             @group(0) @binding(1) var<storage, read> rt_hit_indices: array<u32>;\n\
             @group(0) @binding(2) var<storage, read> rt_hit_vertices: array<f32>;\n\
             {RT_HIT_ATTRIBUTES_WGSL}\n\
             @compute @workgroup_size(1) fn main() {{\n\
                 let _m = rt_hit_material_index(1u);\n\
             }}\n"
        );
        let module = naga::front::wgsl::parse_str(&host)
            .map_err(|e| e.emit_to_string(&host))
            .expect("parse rt_hit_attributes.wgsl");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("validate rt_hit_attributes.wgsl");
    }
}
