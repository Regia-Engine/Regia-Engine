// SPDX-License-Identifier: MPL-2.0
//! Cutout mask table for the ray-query sun trace (ADR-16426).
//!
//! Built when the device compiled the binding-array pipeline. Each masked instance gets a
//! record. A mesh whose masked draws share one albedo is split: opaque triangles go in an
//! opaque geometry, fully transparent triangles are left out, and the mixed remainder stays
//! non-opaque so the shader can test it. The index buffers stay alive with the bottom-level
//! structure that was built from them.

use std::collections::HashMap;

use crate::hwrt::casters::MASKED_CASTER_TAG;
use crate::hwrt::cutout::AlphaPyramid;
use crate::hwrt::cutout_mask::{
    CUTOUT_MASK_CAPACITY, GpuMaskRecord, alpha_fingerprint, split_cutout_triangles,
};
use crate::lab_frame::LabTexture;

use super::{FrameMesh, SunTraceInputs};

/// Index buffers of one masked mesh that replaced the original index buffer.
pub(super) struct SplitGpu {
    /// Masked twin key (`mesh ^ MASKED_CASTER_TAG`).
    pub key: u64,
    /// Opaque triangles. `None` when that class is empty.
    pub opaque_ib: Option<wgpu::Buffer>,
    /// Mixed triangles. `None` when that class is empty.
    pub mixed_ib: Option<wgpu::Buffer>,
    /// Indices in `opaque_ib`.
    pub opaque_index_count: u32,
    /// Indices in `mixed_ib`.
    pub mixed_index_count: u32,
    /// XORed into the twin's generation so a texture edit rebuilds the structure.
    pub generation_xor: u64,
}

/// GPU resources of one mask table. `samples` is false when every record stays on the coverage
/// hash: the trace keeps the fixed shader, and only `splits` is read.
pub(super) struct MaskScene {
    /// FNV-1a of the records, the UV stream, the primitive map and the split index lists.
    pub content: u64,
    /// At least one record samples an albedo. The mask pipeline is bound only then.
    pub samples: bool,
    /// Always [`CUTOUT_MASK_CAPACITY`] views when `samples` is true. A view keeps its texture
    /// alive, including the 1×1 placeholder in the unused slots, so the texture handles are not
    /// stored beside the views.
    pub views: Vec<wgpu::TextureView>,
    /// One [`GpuMaskRecord`] per top-level instance.
    pub records: Option<wgpu::Buffer>,
    /// Three UVs per primitive, same order as `primitive_map`.
    pub uvs: Option<wgpu::Buffer>,
    /// Source triangle of each primitive. `u32::MAX` is an unnamed slot.
    pub primitive_map: Option<wgpu::Buffer>,
    /// Meshes whose index buffer was replaced. Draw order of first use, not a hash iteration.
    pub splits: Vec<SplitGpu>,
}

/// Alpha fingerprint of every masked draw's material. A missing albedo is 0.
///
/// Called on the frames that rebuild the signature, so an in-place texture edit is a rebuild
/// rather than a refit. The same map is reused for the upload so a 4k image is not hashed twice.
pub(super) fn fingerprints(inputs: &SunTraceInputs<'_>) -> HashMap<u64, u64> {
    let mut out = HashMap::new();
    for draw in inputs.draws {
        if !super::masked_caster(draw) || out.contains_key(&draw.material) {
            continue;
        }
        let fp = albedo_clip(inputs, draw.material).map_or(0, |(tex, clip)| {
            let alpha = alpha_bytes(tex);
            alpha_fingerprint(tex.width, tex.height, &alpha, clip)
        });
        out.insert(draw.material, fp);
    }
    out
}

struct CpuMesh {
    key: u64,
    split: bool,
    opaque_indices: Vec<u32>,
    mixed_indices: Vec<u32>,
    opaque_base: u32,
    opaque_prims: u32,
    mixed_base: u32,
    mixed_prims: u32,
    generation_xor: u64,
}

struct CpuPlan {
    content: u64,
    samples: bool,
    records: Vec<GpuMaskRecord>,
    uvs: Vec<[f32; 2]>,
    map: Vec<u32>,
    meshes: Vec<CpuMesh>,
    textures: Vec<u64>,
}

/// Uploads a mask table for `instances` (top-level order).
///
/// The first scene is what the build should use. `None` means no record samples an albedo and
/// no mesh was split, so the caller keeps the original index buffers. The second scene is the
/// previous table when the first one replaced it: a failed build puts it back, because the
/// live structure still names those buffers. A content match returns `(previous, None)`.
pub(super) fn prepare_swap(
    d: &crate::TrackedDevice,
    queue: &crate::device::TrackedQueue,
    inputs: &SunTraceInputs<'_>,
    instances: &[crate::hwrt::AccelInstance],
    fingerprints: &HashMap<u64, u64>,
    previous: Option<MaskScene>,
) -> (Option<MaskScene>, Option<MaskScene>) {
    let Some(plan) = cpu_plan(inputs, instances, fingerprints) else {
        return (None, previous);
    };
    if previous
        .as_ref()
        .is_some_and(|scene| scene.content == plan.content)
    {
        return (previous, None);
    }
    (Some(upload(d, queue, inputs, plan)), previous)
}

fn cpu_plan(
    inputs: &SunTraceInputs<'_>,
    instances: &[crate::hwrt::AccelInstance],
    fingerprints: &HashMap<u64, u64>,
) -> Option<CpuPlan> {
    let mut submitted: HashMap<u64, &FrameMesh<'_>> = HashMap::new();
    for (index, mesh) in inputs.scene.meshes.iter().enumerate() {
        submitted.insert(super::draw_key(index, mesh), mesh);
    }
    let mut records = Vec::new();
    let mut uvs = Vec::new();
    let mut map = Vec::new();
    let mut meshes: Vec<CpuMesh> = Vec::new();
    let mut textures: Vec<u64> = Vec::new();
    let mut emitted = 0usize;
    for (draw_index, draw) in inputs.draws.iter().enumerate() {
        let opaque = super::traced_caster(draw);
        let masked = super::masked_caster(draw);
        if !(opaque || masked) || !super::mesh_buildable(inputs, draw.mesh) {
            continue;
        }
        if emitted >= instances.len() {
            return None;
        }
        emitted += 1;
        let material_index = (draw_index as u32).saturating_add(1);
        if opaque {
            records.push(zero_record(material_index));
            continue;
        }
        let record = masked_record(
            inputs,
            &submitted,
            MaskedDraw {
                mesh_key: draw.mesh,
                material: draw.material,
                twin: draw.mesh ^ MASKED_CASTER_TAG,
                material_index,
            },
            fingerprints,
            &mut PlanLists {
                meshes: &mut meshes,
                textures: &mut textures,
                uvs: &mut uvs,
                map: &mut map,
            },
        );
        records.push(record);
    }
    if emitted > instances.len() {
        return None;
    }
    while records.len() < instances.len() {
        records.push(zero_record(0));
    }
    if records.len() != instances.len() {
        return None;
    }
    let samples = records.iter().any(|record| record.use_mask == 1);
    let split_any = meshes.iter().any(|mesh| mesh.split);
    if !samples && !split_any {
        return None;
    }
    let content = plan_hash(&records, &uvs, &map, &meshes, &textures, fingerprints);
    Some(CpuPlan {
        content,
        samples,
        records,
        uvs,
        map,
        meshes,
        textures,
    })
}

fn zero_record(material_index: u32) -> GpuMaskRecord {
    GpuMaskRecord {
        use_mask: 0,
        texture_index: 0,
        material_index,
        opaque_base: 0,
        opaque_count: 0,
        mixed_base: 0,
        mixed_count: 0,
        clip: 0.0,
    }
}

struct MaskedDraw {
    mesh_key: u64,
    material: u64,
    twin: u64,
    material_index: u32,
}

struct PlanLists<'a> {
    meshes: &'a mut Vec<CpuMesh>,
    textures: &'a mut Vec<u64>,
    uvs: &'a mut Vec<[f32; 2]>,
    map: &'a mut Vec<u32>,
}

fn masked_record(
    inputs: &SunTraceInputs<'_>,
    submitted: &HashMap<u64, &FrameMesh<'_>>,
    draw: MaskedDraw,
    fingerprints: &HashMap<u64, u64>,
    lists: &mut PlanLists<'_>,
) -> GpuMaskRecord {
    let reused = lists
        .meshes
        .iter()
        .find(|mesh| mesh.key == draw.twin)
        .map(|mesh| {
            (
                mesh.opaque_base,
                mesh.opaque_prims,
                mesh.mixed_base,
                mesh.mixed_prims,
            )
        });
    if let Some((opaque_base, opaque_prims, mixed_base, mixed_prims)) = reused {
        let (use_mask, texture_index, clip) = texture_slot(inputs, draw.material, lists.textures);
        return GpuMaskRecord {
            use_mask,
            texture_index,
            material_index: draw.material_index,
            opaque_base,
            opaque_count: opaque_prims,
            mixed_base,
            mixed_count: mixed_prims,
            clip,
        };
    }
    let frame = submitted.get(&draw.mesh_key).copied();
    let shared = shared_albedo(inputs, draw.mesh_key);
    let mut cpu = CpuMesh {
        key: draw.twin,
        split: false,
        opaque_indices: Vec::new(),
        mixed_indices: Vec::new(),
        opaque_base: 0,
        opaque_prims: 0,
        mixed_base: 0,
        mixed_prims: 0,
        generation_xor: 0,
    };
    if let (Some(frame), Some(shared_material)) = (frame, shared) {
        if let Some((tex, clip)) = albedo_clip(inputs, shared_material) {
            let alpha = alpha_bytes(tex);
            let pyramid = AlphaPyramid::build(tex.width, tex.height, &alpha);
            let corners: Vec<[f32; 2]> = frame.vertices.iter().map(|vertex| vertex.uv).collect();
            let split = split_cutout_triangles(frame.indices, &corners, &pyramid, clip, 0, 0);
            if split.opaque_indices.is_empty() && split.mixed_indices.is_empty() {
                cpu.opaque_prims = 0;
                cpu.mixed_prims = 0;
            } else {
                cpu.split = true;
                cpu.generation_xor = fingerprints.get(&shared_material).copied().unwrap_or(0) | 1;
                cpu.opaque_base = lists.map.len() as u32;
                cpu.opaque_prims = split.map.opaque_primitive_to_triangle.len() as u32;
                lists
                    .map
                    .extend_from_slice(&split.map.opaque_primitive_to_triangle);
                lists.uvs.extend_from_slice(&split.opaque_uvs);
                cpu.mixed_base = lists.map.len() as u32;
                cpu.mixed_prims = split.map.mixed_primitive_to_triangle.len() as u32;
                lists
                    .map
                    .extend_from_slice(&split.map.mixed_primitive_to_triangle);
                lists.uvs.extend_from_slice(&split.mixed_uvs);
                cpu.opaque_indices = split.opaque_indices;
                cpu.mixed_indices = split.mixed_indices;
            }
        }
    } else if let Some(frame) = frame {
        let (triangles, _) = frame.indices.as_chunks::<3>();
        if !triangles.is_empty() {
            cpu.mixed_base = lists.map.len() as u32;
            cpu.mixed_prims = triangles.len() as u32;
            for (index, tri) in triangles.iter().enumerate() {
                lists.map.push(index as u32);
                for corner in tri {
                    let uv = frame
                        .vertices
                        .get(*corner as usize)
                        .map(|vertex| vertex.uv)
                        .unwrap_or([0.0, 0.0]);
                    lists.uvs.push(uv);
                }
            }
        }
    }
    let (use_mask, texture_index, clip) = texture_slot(inputs, draw.material, lists.textures);
    let record = GpuMaskRecord {
        use_mask,
        texture_index,
        material_index: draw.material_index,
        opaque_base: cpu.opaque_base,
        opaque_count: cpu.opaque_prims,
        mixed_base: cpu.mixed_base,
        mixed_count: cpu.mixed_prims,
        clip,
    };
    // A fully transparent mesh keeps the original indices and rejects every candidate.
    if cpu.opaque_prims == 0 && cpu.mixed_prims == 0 {
        cpu.split = false;
        cpu.generation_xor = 0;
    }
    lists.meshes.push(cpu);
    record
}

/// The one material key when every buildable masked draw of `mesh_key` shares an albedo.
fn shared_albedo(inputs: &SunTraceInputs<'_>, mesh_key: u64) -> Option<u64> {
    let mut material = None;
    for draw in inputs.draws {
        if !super::masked_caster(draw) || draw.mesh != mesh_key || !super::mesh_buildable(inputs, draw.mesh) {
            continue;
        }
        match material {
            None => material = Some(draw.material),
            Some(existing) if existing != draw.material => return None,
            Some(_) => {}
        }
    }
    material.filter(|key| albedo_clip(inputs, *key).is_some())
}

fn texture_slot(inputs: &SunTraceInputs<'_>, material: u64, textures: &mut Vec<u64>) -> (u32, u32, f32) {
    let Some((_, clip)) = albedo_clip(inputs, material) else {
        return (0, 0, 0.0);
    };
    if let Some(index) = textures.iter().position(|key| *key == material) {
        return (1, index as u32, clip);
    }
    if textures.len() >= CUTOUT_MASK_CAPACITY as usize {
        return (0, 0, 0.0);
    }
    textures.push(material);
    (1, (textures.len() - 1) as u32, clip)
}

fn albedo_clip<'a>(inputs: &'a SunTraceInputs<'_>, material: u64) -> Option<(&'a LabTexture, f32)> {
    inputs
        .scene
        .meshes
        .iter()
        .find(|mesh| mesh.material_key == material)
        .and_then(|mesh| {
            let clip = if mesh.material.alpha_cutoff.is_finite() {
                mesh.material.alpha_cutoff
            } else {
                0.5
            };
            mesh.material.albedo.as_ref().map(|tex| (tex, clip))
        })
}

fn alpha_bytes(tex: &LabTexture) -> Vec<u8> {
    let pixels = (tex.width as usize).saturating_mul(tex.height as usize);
    let mut alpha = vec![0u8; pixels];
    for (index, byte) in alpha.iter_mut().enumerate() {
        *byte = tex.rgba.get(index * 4 + 3).copied().unwrap_or(0);
    }
    alpha
}

fn mix(hash: &mut u64, value: u64) {
    *hash ^= value;
    *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
}

fn plan_hash(
    records: &[GpuMaskRecord],
    uvs: &[[f32; 2]],
    map: &[u32],
    meshes: &[CpuMesh],
    textures: &[u64],
    fingerprints: &HashMap<u64, u64>,
) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for record in records {
        mix(&mut hash, u64::from(record.use_mask));
        mix(&mut hash, u64::from(record.texture_index));
        mix(&mut hash, u64::from(record.material_index));
        mix(&mut hash, u64::from(record.opaque_base));
        mix(&mut hash, u64::from(record.opaque_count));
        mix(&mut hash, u64::from(record.mixed_base));
        mix(&mut hash, u64::from(record.mixed_count));
        mix(&mut hash, u64::from(record.clip.to_bits()));
    }
    for uv in uvs {
        mix(&mut hash, u64::from(uv[0].to_bits()));
        mix(&mut hash, u64::from(uv[1].to_bits()));
    }
    for item in map {
        mix(&mut hash, u64::from(*item));
    }
    for mesh in meshes {
        mix(&mut hash, mesh.key);
        mix(&mut hash, mesh.generation_xor);
        mix(&mut hash, u64::from(u8::from(mesh.split)));
        for index in &mesh.opaque_indices {
            mix(&mut hash, u64::from(*index));
        }
        for index in &mesh.mixed_indices {
            mix(&mut hash, u64::from(*index));
        }
    }
    for material in textures {
        mix(&mut hash, *material);
        mix(&mut hash, fingerprints.get(material).copied().unwrap_or(0));
    }
    hash
}

fn upload(
    d: &crate::TrackedDevice,
    queue: &crate::device::TrackedQueue,
    inputs: &SunTraceInputs<'_>,
    plan: CpuPlan,
) -> MaskScene {
    let mut views = Vec::new();
    let mut records = None;
    let mut uvs = None;
    let mut primitive_map = None;
    if plan.samples {
        let clear = upload_rgba(d, queue, "cutout mask placeholder", 1, 1, &[0, 0, 0, 0]);
        let mut textures = Vec::new();
        for material in &plan.textures {
            let texture = if let Some((tex, _)) = albedo_clip(inputs, *material) {
                upload_rgba(d, queue, "cutout mask albedo", tex.width, tex.height, &tex.rgba)
            } else {
                clear.clone()
            };
            textures.push(texture);
        }
        for index in 0..CUTOUT_MASK_CAPACITY {
            let source = textures.get(index as usize).unwrap_or(&clear);
            views.push(source.create_view(&wgpu::TextureViewDescriptor {
                label: Some("cutout mask"),
                format: Some(wgpu::TextureFormat::Rgba8Unorm),
                dimension: Some(wgpu::TextureViewDimension::D2),
                ..Default::default()
            }));
        }
        records = Some(upload_bytes(
            d,
            queue,
            "cutout mask records",
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            bytemuck::cast_slice(&plan.records),
        ));
        let uv_bytes = if plan.uvs.is_empty() {
            vec![0u8; 8]
        } else {
            bytemuck::cast_slice(&plan.uvs).to_vec()
        };
        uvs = Some(upload_bytes(
            d,
            queue,
            "cutout mask uvs",
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            &uv_bytes,
        ));
        let map_bytes = if plan.map.is_empty() {
            u32::MAX.to_ne_bytes().to_vec()
        } else {
            bytemuck::cast_slice(&plan.map).to_vec()
        };
        primitive_map = Some(upload_bytes(
            d,
            queue,
            "cutout mask primitive map",
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            &map_bytes,
        ));
    }
    let mut splits = Vec::new();
    for mesh in &plan.meshes {
        if !mesh.split {
            continue;
        }
        splits.push(SplitGpu {
            key: mesh.key,
            opaque_ib: upload_indices(d, queue, &mesh.opaque_indices),
            mixed_ib: upload_indices(d, queue, &mesh.mixed_indices),
            opaque_index_count: mesh.opaque_indices.len() as u32,
            mixed_index_count: mesh.mixed_indices.len() as u32,
            generation_xor: mesh.generation_xor,
        });
    }
    MaskScene {
        content: plan.content,
        samples: plan.samples,
        views,
        records,
        uvs,
        primitive_map,
        splits,
    }
}

fn upload_indices(
    d: &crate::TrackedDevice,
    queue: &crate::device::TrackedQueue,
    indices: &[u32],
) -> Option<wgpu::Buffer> {
    if indices.is_empty() {
        return None;
    }
    Some(upload_bytes(
        d,
        queue,
        "cutout mask indices",
        wgpu::BufferUsages::BLAS_INPUT | wgpu::BufferUsages::COPY_DST,
        bytemuck::cast_slice(indices),
    ))
}

fn upload_bytes(
    d: &crate::TrackedDevice,
    queue: &crate::device::TrackedQueue,
    label: &str,
    usage: wgpu::BufferUsages,
    bytes: &[u8],
) -> wgpu::Buffer {
    let buffer = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: bytes.len() as u64,
        usage,
        mapped_at_creation: false,
    });
    queue.write_buffer(&buffer, 0, bytes);
    buffer
}

fn upload_rgba(
    d: &crate::TrackedDevice,
    queue: &crate::device::TrackedQueue,
    label: &str,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> wgpu::Texture {
    let width = width.max(1);
    let height = height.max(1);
    // A row stride that does not fit in `u32`, or a packed image that does not fit in `usize`,
    // cannot be uploaded. The slot still needs a view, so it gets the 1×1 clear.
    let Some(row) = width
        .saturating_mul(4)
        .checked_next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
    else {
        return upload_rgba(d, queue, label, 1, 1, &[0, 0, 0, 0]);
    };
    let Some(packed_len) = (row as usize).checked_mul(height as usize) else {
        return upload_rgba(d, queue, label, 1, 1, &[0, 0, 0, 0]);
    };
    let mut packed = vec![0u8; packed_len];
    let tight = (width as usize).saturating_mul(4);
    for y in 0..height as usize {
        let src = y.saturating_mul(tight);
        let dst = y.saturating_mul(row as usize);
        let copy = tight.min(rgba.len().saturating_sub(src));
        packed[dst..dst + copy].copy_from_slice(&rgba[src..src + copy]);
    }
    let texture = d.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        texture.as_image_copy(),
        &packed,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(row),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    texture
}
