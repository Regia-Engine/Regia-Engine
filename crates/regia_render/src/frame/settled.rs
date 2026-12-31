// SPDX-License-Identifier: MPL-2.0
//! Cache visits settled ahead of the draw list, on the task pool.
//!
//! The draw list visits the mesh cache and the material cache once per distinct key
//! (`visit_memo`). In a frame whose draws share little, that is one visit per draw: look the
//! entry up, pack the material's constants and compare them with what the GPU holds. Nearly
//! every visit of a running scene ends with "nothing changed".
//!
//! This pass answers that question for all draws at once. It only reads the caches, so the rows
//! are checked in parallel; a row is *settled* when a visit would have changed nothing but the
//! entry's last use, which the pass stamps itself. The draw list skips the visit of a settled
//! draw and visits every other draw in order, as without the pass.
//!
//! A key that some draw of the frame did not settle (other data under the same key, a skinned
//! draw of the same mesh) is visited by all of its draws, so uploads, rewrites and their order
//! do not depend on the pass.

use std::sync::atomic::{AtomicU64, Ordering};

use super::culling::MeshBounds;
use super::gpu_types::pack_material;
use super::{
    FrameMesh, FrameRenderer, GpuMaterial, LOD_DITHER_MESH_TAG, LOD_DITHER_NONE, MaterialEntry, MeshEntry,
};
use crate::key_hash::{KeyMap, KeySet};
use crate::{FrameScene, LabMaterial, MaterialImage};

/// Distinct meshes and materials a frame must visit before the next one settles them ahead.
/// Below it the serial visits cost less than handing rows to the pool.
const SETTLE_MIN_VISITS: usize = 512;

/// Rows per pool task. Fixed, so the split does not depend on the worker count.
const SETTLE_CHUNK: usize = 128;

/// Last materials a chunk remembers, so draws that share one check it once per chunk.
const CHUNK_MATERIALS: usize = 16;

/// Bit 0: plain rigid opaque material eligible for prepared-draw reuse.
pub(super) const MAT_PLAIN_OPAQUE: u8 = 1 << 0;
/// Bit 1: material is double-sided.
pub(super) const MAT_DOUBLE_SIDED: u8 = 1 << 1;
/// Bit 2: material is unlit.
pub(super) const MAT_UNLIT: u8 = 1 << 2;
/// Bit 3: material has a height march (`pom_scale`), so the silhouette profile switch changes its draw.
pub(super) const MAT_RELIEF: u8 = 1 << 3;
/// Bit 4: a [`MAT_RELIEF`] material opts in to silhouette POM whatever the profile says.
pub(super) const MAT_SILHOUETTE_OPT_IN: u8 = 1 << 4;

/// Packs the material classification bits used by prepared-draw reuse.
///
/// `all_shared_images` is true when the caller already checked that every slot in `mat.images`
/// is [`MaterialImage::Shared`], avoiding a second walk of the image array.
pub(super) fn material_plain_flags(mat: &LabMaterial, all_shared_images: bool) -> u8 {
    let plain = mat.surface_graph.is_none()
        && mat.transmission <= 0.0
        && !mat.hair.enabled
        && !mat.thin_film.is_on()
        && !mat.has_weathering()
        && !mat.subsurface.is_on()
        && !mat.sky_layer
        && mat.alpha_mode == crate::lab_frame::ALPHA_OPAQUE
        && (all_shared_images
            || mat
                .images
                .iter()
                .all(|image| !matches!(image, MaterialImage::Dynamic(_))));
    let mut flags = u8::from(plain) * MAT_PLAIN_OPAQUE;
    if mat.double_sided {
        flags |= MAT_DOUBLE_SIDED;
    }
    if mat.unlit {
        flags |= MAT_UNLIT;
    }
    if mat.hard_surface.pom_scale > 1.0e-5 {
        flags |= MAT_RELIEF;
        if mat.hard_surface.pom_opt_in {
            flags |= MAT_SILHOUETTE_OPT_IN;
        }
    }
    flags
}

/// Whether a draw whose material packs `flags` may take the silhouette-POM pipelines (ADR-16683).
///
/// Such a draw is prepared every frame: it binds its own pipeline, an object uniform and the
/// mesh's current curvature stream, which a prepared draw kept from the last frame does not refresh.
pub(super) fn may_draw_silhouette(flags: u8, profile_on: bool) -> bool {
    super::gpu_types::silhouette_pipelines_link()
        && flags & MAT_RELIEF != 0
        && (profile_on || flags & MAT_SILHOUETTE_OPT_IN != 0)
}

/// What the pass found for one submitted mesh. The default row settles nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct SettledRow {
    /// The mesh key whose visit can be skipped, 0 for none.
    mesh: u64,
    /// The material key whose visit can be skipped, 0 for none.
    material: u64,
    /// The settled mesh's rest-pose sphere.
    bounds: Option<MeshBounds>,
    /// Packed [`material_plain_flags`] of the settled material.
    plain_flags: u8,
}

impl SettledRow {
    /// Whether the visit of mesh `key` changes nothing this frame.
    pub(super) fn mesh(&self, key: u64) -> bool {
        key != 0 && self.mesh == key
    }

    /// Whether the visit of material `key` changes nothing this frame.
    pub(super) fn material(&self, key: u64) -> bool {
        key != 0 && self.material == key
    }

    /// The rest-pose sphere of the settled mesh.
    pub(super) fn bounds(&self) -> Option<MeshBounds> {
        self.bounds
    }

    /// Packed [`material_plain_flags`] of the settled material.
    pub(super) fn plain_flags(&self) -> u8 {
        self.plain_flags
    }
}

/// The last frame that settled a cache entry. Pool threads stamp it through a shared borrow.
#[derive(Debug, Default)]
pub(super) struct SettledAt(AtomicU64);

impl SettledAt {
    /// The frame of the last stamp, 0 before the first.
    pub(super) fn frame(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// Stamps frame `now`. Returns 1 for the frame's first stamp and 0 for the rest, so the sum
    /// over all threads counts distinct entries.
    fn stamp(&self, now: u64) -> usize {
        usize::from(self.frame() != now && self.0.swap(now, Ordering::Relaxed) != now)
    }
}

/// The pass's state between frames.
pub(super) struct SettleState {
    revisions: crate::runtime::MeshRevisions,
    blocked_meshes: KeySet<u64>,
    blocked_materials: KeySet<u64>,
    /// The frame `visits` counts.
    frame: u64,
    /// Distinct entries visited or settled in `frame`, all views together.
    visits: usize,
    /// The same of the frame before.
    last_visits: usize,
    /// [`SETTLE_MIN_VISITS`], or what a test sets.
    min_visits: usize,
}

impl Default for SettleState {
    fn default() -> Self {
        Self {
            revisions: crate::runtime::MeshRevisions::default(),
            blocked_meshes: KeySet::default(),
            blocked_materials: KeySet::default(),
            frame: 0,
            visits: 0,
            last_visits: 0,
            min_visits: SETTLE_MIN_VISITS,
        }
    }
}

impl SettleState {
    /// Adds `count` distinct visits of frame `now`.
    pub(super) fn note_visits(&mut self, now: u64, count: usize) {
        self.roll(now);
        self.visits += count;
    }

    fn roll(&mut self, now: u64) {
        if self.frame != now {
            self.last_visits = std::mem::take(&mut self.visits);
            self.frame = now;
        }
    }

    /// Runs the pass from `visits` distinct visits on (`usize::MAX`: never).
    #[cfg(test)]
    pub(super) fn set_min_visits(&mut self, visits: usize) {
        self.min_visits = visits;
    }

    /// Refreshes this frame's copy of the mesh content revision table once per frame.
    pub(super) fn refresh_revisions(&mut self) {
        self.revisions.refresh();
    }

    /// True when any mesh has a recorded content revision as of the last refresh.
    pub(super) fn has_revisions(&self) -> bool {
        !self.revisions.is_empty()
    }

    /// Content revision of `key` from the already-refreshed copy of the revision table.
    pub(super) fn content_revision_cached(&self, key: u64) -> u64 {
        self.revisions.of(key)
    }
}

/// The caches as the pool threads read them.
struct SettleInputs<'a> {
    meshes: &'a KeyMap<u64, MeshEntry>,
    materials: &'a KeyMap<u64, MaterialEntry>,
    shading: &'a std::collections::HashMap<u64, [[f32; 4]; crate::shading_model::SHADING_VEC4S]>,
    arena: Option<&'a crate::bindless::MaterialArena>,
    shared_textures: &'a crate::texture_residency::ResidentTextures,
    revisions: &'a crate::runtime::MeshRevisions,
    features: wgpu::Features,
    now: u64,
}

impl SettleInputs<'_> {
    /// The entry a visit of `mesh` would leave as it is, or `None` when the draw must visit.
    /// Mirrors the unchanged path of [`FrameRenderer::ensure_mesh`].
    fn mesh(&self, mesh: &FrameMesh<'_>) -> Option<&MeshEntry> {
        let plain = mesh.mesh_key != 0
            && mesh.lod_dither == LOD_DITHER_NONE
            && mesh.joints.is_empty()
            && !mesh.vertices.is_empty()
            && !mesh.indices.is_empty();
        if !plain {
            return None;
        }
        self.meshes.get(&mesh.mesh_key).filter(|entry| {
            entry.vertex_bytes == std::mem::size_of_val(mesh.vertices)
                && entry.index_bytes == std::mem::size_of_val(mesh.indices)
                && entry.content_rev == self.revisions.of(mesh.mesh_key)
                && (entry.static_bound || entry.bounds.is_none())
        })
    }

    /// The entry a visit of `mat` under `key` would leave as it is, or `None` when the draw must
    /// visit. Mirrors the unchanged path of [`FrameRenderer::ensure_material`]. Graph materials,
    /// and materials with a dynamic or a counted texture, always visit: their visit reads a clock,
    /// copies a picture or asks the uploader for a serial.
    fn material(&self, key: u64, mat: &LabMaterial) -> Option<&MaterialEntry> {
        let plain = key != 0
            && mat.surface_graph.is_none()
            && mat
                .images
                .iter()
                .all(|image| matches!(image, MaterialImage::Shared(_)));
        if !plain {
            return None;
        }
        let entry = self.materials.get(&key)?;
        if entry.graph_key.is_some() || entry.counted != 0 || entry.consts.foreign(self.arena) {
            return None;
        }
        let mut params = entry_params(mat, self.shading.get(&key), self.features);
        if let Some(stream) = entry.stream.as_ref() {
            params.detail[3] = stream.min_lod();
        }
        let samplers = match &entry.table {
            Some(indices) => indices.1 == mat.samplers.bits(),
            None => entry.sampler == mat.samplers.shared(),
        };
        (samplers && bytemuck::bytes_of(&entry.params) == bytemuck::bytes_of(&params)).then_some(entry)
    }

    /// Settles one chunk of rows. Returns the distinct entries it stamped first.
    fn settle_chunk(
        &self,
        meshes: &[FrameMesh<'_>],
        morphs: impl Fn(u64) -> bool,
        rows: &mut [SettledRow],
    ) -> usize {
        let mut stamped = 0;
        // `(key, address, settled, plain_flags)` by key: the scene borrows its materials for the
        // whole frame, so an equal address is the same data.
        let mut seen = [(0u64, 0usize, false, 0u8); CHUNK_MATERIALS];
        for (mesh, row) in meshes.iter().zip(rows) {
            // A morphed object draws its own copy under another key and leaves the base alone.
            if let Some(entry) = self.mesh(mesh).filter(|_| !morphs(mesh.object_key)) {
                stamped += entry.settled_at.stamp(self.now);
                row.mesh = mesh.mesh_key;
                row.bounds = entry.bounds;
            }
            let key = mesh.material_key;
            let address = std::ptr::from_ref(mesh.material) as usize;
            let slot = &mut seen[(key ^ (key >> 32)) as usize % CHUNK_MATERIALS];
            if (slot.0, slot.1) != (key, address) {
                let entry = self.material(key, mesh.material);
                let flags = if let Some(entry) = entry {
                    stamped += entry.settled_at.stamp(self.now);
                    self.shared_textures.touch(&entry.shares, self.now);
                    material_plain_flags(mesh.material, true)
                } else {
                    0
                };
                *slot = (key, address, entry.is_some(), flags);
            }
            if slot.2 {
                row.material = key;
                row.plain_flags = slot.3;
            }
        }
        stamped
    }
}

impl FrameRenderer {
    /// Settles the cache visits of `scene`'s draws ahead of the draw list. One row per submitted
    /// mesh, or none when the last frame's visits were few. Hand the list back to
    /// `scratch.settled`.
    #[tracing::instrument(skip_all)]
    pub(super) fn settle_visits(
        &mut self,
        d: &wgpu::Device,
        scene: &FrameScene<'_>,
        now: u64,
    ) -> Vec<SettledRow> {
        let mut rows = self.scratch.settled.take();
        self.settle.roll(now);
        if self.settle.last_visits < self.settle.min_visits {
            return rows;
        }
        // The test hook replays an older cache whose visits always wrote.
        #[cfg(test)]
        if self.entries.legacy_skinned_visit_clears_bound {
            return rows;
        }
        rows.resize(scene.meshes.len(), SettledRow::default());
        self.settle.revisions.refresh();
        let inputs = SettleInputs {
            meshes: &self.meshes,
            materials: &self.materials,
            shading: &self.material_shading,
            arena: self.material_arena.as_ref(),
            shared_textures: &self.shared_textures,
            revisions: &self.settle.revisions,
            features: d.features(),
            now,
        };
        let morph = &self.morph;
        let submitted = &scene.meshes[..];
        let stamped: usize = regia_core::tasks::par_chunks_mut(&mut rows, SETTLE_CHUNK, |chunk, rows| {
            let meshes = submitted.get(chunk * SETTLE_CHUNK..).unwrap_or_default();
            inputs.settle_chunk(meshes, |object| morph.deforms(object), rows)
        })
        .into_iter()
        .sum();
        self.settle.note_visits(now, stamped);
        block_shared_keys(
            submitted,
            &mut rows,
            &mut self.settle.blocked_meshes,
            &mut self.settle.blocked_materials,
        );
        rows
    }
}

/// Clears the settled keys that another draw of the frame still has to visit: that visit may
/// rewrite the entry, and the last visit of a key wins.
fn block_shared_keys(
    meshes: &[FrameMesh<'_>],
    rows: &mut [SettledRow],
    blocked_meshes: &mut KeySet<u64>,
    blocked_materials: &mut KeySet<u64>,
) {
    blocked_meshes.clear();
    blocked_materials.clear();
    for (mesh, row) in meshes.iter().zip(rows.iter()) {
        if row.mesh == 0 && mesh.mesh_key != 0 {
            // A dithered draw visits its own key; a counted variant visits its mesh's too.
            if mesh.lod_dither == LOD_DITHER_NONE {
                blocked_meshes.insert(mesh.mesh_key);
            } else {
                blocked_meshes.insert(mesh.mesh_key ^ LOD_DITHER_MESH_TAG);
            }
            if mesh.vertices.is_empty()
                && let Some((base, _)) = FrameRenderer::counted_draw(mesh)
            {
                blocked_meshes.insert(base);
            }
        }
        if row.material == 0 && mesh.material_key != 0 {
            blocked_materials.insert(mesh.material_key);
        }
    }
    if blocked_meshes.is_empty() && blocked_materials.is_empty() {
        return;
    }
    for row in rows {
        if blocked_meshes.contains(&row.mesh) {
            row.mesh = 0;
        }
        if blocked_materials.contains(&row.material) {
            row.material = 0;
            row.plain_flags = 0;
        }
    }
}

/// The constants a cached material's record holds, before a streamed material's fade:
/// [`pack_material`] with the key's shading block, its subsurface words and the normal map's
/// layout bits.
pub(super) fn entry_params(
    mat: &LabMaterial,
    shading: Option<&[[f32; 4]; crate::shading_model::SHADING_VEC4S]>,
    features: wgpu::Features,
) -> GpuMaterial {
    let mut params = pack_material(mat);
    if let Some(shading) = shading {
        params.shading = *shading;
        // The table replaces the whole block; the authored specular and any sheen the table
        // left off are laid back in (`crate::dielectric_response`).
        crate::dielectric_response::overlay_authored(&mut params.shading, &mat.specular, &mat.sheen);
    }
    // Subsurface scattering (`crate::subsurface`): the words only the `SUBSURFACE` variant
    // reads. The eye's block uses `shading_c`; it does not scatter (`Draw::subsurface`).
    let (subsurface_word, subsurface_block) = mat.subsurface.pack();
    if subsurface_word > 0.0 && params.shading[0][0] != crate::shading_model::MODEL_EYE {
        params.shading[0][2] = subsurface_word;
        params.shading[3] = subsurface_block;
    }
    // The normal slot's channel layout depends on what this device samples (a cooked
    // BC5 / ASTC normal map, or its RGBA8 decode). It shares `alpha.z` with the unlit
    // flag (bit 0) as bits 1-2; `transmit.w` is the refraction thickness.
    params.alpha[2] +=
        2.0 * crate::compressed_texture::normal_layout(mat.compressed.as_ref(), features).shader_code();
    // Bit 3: a cooked normal map. Its normal-variance roughness is already baked into the
    // cooked ORM mips (ADR-091), so the runtime Toksvig term must not add it again — also
    // when the device lacks BC and samples the RGBA8 CPU decode, whose filtered length
    // would otherwise count the same variance twice.
    if mat.compressed.as_ref().is_some_and(|maps| maps.normal.is_some()) {
        params.alpha[2] += 8.0;
    }
    params
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        CpuMesh, DirectionalLightUniform, FrameQuality, JointMatrix, LabMesh, LabScene, LabVertex, ShadowCast,
    };

    /// A quad of half size `half` at `(x, y)`.
    fn quad(x: f32, y: f32, half: f32) -> CpuMesh {
        let corner = |sx: f32, sy: f32| {
            LabVertex::from_pos_normal_uv([x + sx * half, y + sy * half, 0.0], [0.0, 0.0, 1.0], [sx, sy])
        };
        CpuMesh {
            vertices: vec![
                corner(-1.0, -1.0),
                corner(1.0, -1.0),
                corner(1.0, 1.0),
                corner(-1.0, 1.0),
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
        }
    }

    fn material(red: f32) -> LabMaterial {
        LabMaterial {
            base_color: [red, 0.4, 0.2, 1.0],
            ..LabMaterial::default()
        }
    }

    /// The camera and light of every test frame, without meshes.
    fn lab() -> LabScene {
        LabScene {
            width: 48,
            height: 32,
            eye: [0.0, 0.0, 3.0],
            target: [0.0, 0.0, 0.0],
            fov_y: 0.9,
            near: 0.1,
            far: 20.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: false,
            exposure_ev: 12.0,
            ambient_lux: 5_000.0,
            double_sided: false,
            post: None,
            directional: DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0; 3], 20_000.0),
            local_lights: Vec::new(),
            materials: vec![LabMaterial::default()],
            meshes: vec![LabMesh {
                vertices: quad(0.0, -0.9, 0.1).vertices,
                indices: vec![0, 1, 2, 0, 2, 3],
                ..LabMesh::unskinned()
            }],
        }
    }

    fn draw<'a>(
        mesh_key: u64,
        mesh: &'a CpuMesh,
        material_key: u64,
        material: &'a LabMaterial,
    ) -> FrameMesh<'a> {
        FrameMesh {
            is_static: false,
            mesh_key,
            material_key,
            object_key: mesh_key,
            vertices: &mesh.vertices,
            indices: &mesh.indices,
            material,
            model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: LOD_DITHER_NONE,
        }
    }

    /// One renderer that settles from the first frame on and one that never does, fed the same
    /// frames.
    struct Pair {
        device: crate::RenderDevice,
        lab: LabScene,
        gpu_driven: bool,
        on: FrameRenderer,
        off: FrameRenderer,
    }

    impl Pair {
        fn new(gpu_driven: bool) -> Self {
            let (mut on, mut off) = (FrameRenderer::new(), FrameRenderer::new());
            on.settle.set_min_visits(0);
            off.settle.set_min_visits(usize::MAX);
            Self {
                device: crate::test_device(),
                lab: lab(),
                gpu_driven,
                on,
                off,
            }
        }

        /// Draws `meshes` with both renderers, compares what they drew and what their caches
        /// did, and returns the number of rows that settled a mesh and a material.
        fn frame(&mut self, what: &str, meshes: &[FrameMesh<'_>]) -> (usize, usize) {
            let quality = FrameQuality {
                gpu_driven: self.gpu_driven,
                ..FrameQuality::default()
            };
            let mut scene = self.lab.as_frame_scene_with_quality(quality);
            scene.meshes = meshes.to_vec();
            let on = self.on.render_offscreen(&self.device, &scene).expect("frame");
            let off = self.off.render_offscreen(&self.device, &scene).expect("frame");
            assert_eq!(on.pixels, off.pixels, "{what}: pixels");
            assert_eq!(self.on.cache_stats(), self.off.cache_stats(), "{what}: caches");
            assert_eq!(
                self.on.mesh_key_conflicts(),
                self.off.mesh_key_conflicts(),
                "{what}: conflicts"
            );
            assert_eq!(
                self.on.mesh_generation, self.off.mesh_generation,
                "{what}: rewrites"
            );
            let rows = self.on.scratch.settled.take();
            self.on.scratch.settled.give(rows);
            let now = self.on.frame_index;
            let count = |stamps: &mut dyn Iterator<Item = u64>| {
                let last: Vec<u64> = stamps.collect();
                last.iter().filter(|&&frame| frame == now && frame != 0).count()
            };
            (
                count(&mut self.on.meshes.values().map(|entry| entry.settled_at.frame())),
                count(&mut self.on.materials.values().map(|entry| entry.settled_at.frame())),
            )
        }
    }

    /// Frames that change a mesh's bytes, a material's constants, the data behind a key and the
    /// set of draws give the same pixels, uploads, rewrites and evictions with the pass on and
    /// off; unchanged frames do settle.
    #[test]
    fn settled_frames_match_visited_frames() {
        for gpu_driven in [false, true] {
            let mut pair = Pair::new(gpu_driven);
            let mut cpu: Vec<Arc<CpuMesh>> = [-0.9, -0.3, 0.3, 0.9]
                .into_iter()
                .map(|x| Arc::new(quad(x, 0.0, 0.25)))
                .collect();
            let keys: Vec<u64> = cpu.iter().map(crate::mesh_key).collect();
            let mut materials = [material(0.1), material(0.8)];
            let key_of = |i: usize| 0x5E77_1ED0 + (i % 2) as u64;

            macro_rules! draws {
                () => {
                    (0..4)
                        .map(|i| draw(keys[i], &cpu[i], key_of(i), &materials[i % 2]))
                        .collect::<Vec<_>>()
                };
            }
            assert_eq!(pair.frame("first", &draws!()), (0, 0), "nothing is cached yet");
            assert_eq!(pair.frame("unchanged", &draws!()), (4, 2));

            materials[1].roughness = 0.9;
            materials[1].base_color = [0.1, 0.9, 0.1, 1.0];
            assert_eq!(pair.frame("new constants", &draws!()).1, 1);
            assert_eq!(pair.frame("unchanged constants", &draws!()), (4, 2));

            let moved = quad(0.3, 0.5, 0.2).vertices;
            crate::with_unique_mesh_mut(&mut cpu[2], |mesh| mesh.vertices = moved).expect("unique owner");
            crate::note_mesh_content_changed(&cpu[2]);
            assert_eq!(pair.frame("rewritten mesh", &draws!()).0, 3);
            assert_eq!(pair.frame("unchanged rewrite", &draws!()), (4, 2));

            // Two materials and two meshes of different sizes under one key each, in one frame.
            let mut triangle = quad(0.0, 0.6, 0.2);
            triangle.indices.truncate(3);
            for _ in 0..2 {
                let mut clash = draws!();
                clash.push(draw(keys[0], &triangle, key_of(0), &materials[1]));
                pair.frame("two data sets under one key", &clash);
            }
            assert_eq!(pair.on.mesh_key_conflicts(), pair.off.mesh_key_conflicts());

            // A skinned draw of a mesh that is also drawn rigid.
            let palette = [JointMatrix::translation(0.0, 0.1, 0.0), JointMatrix::identity()];
            let mut skinned = draws!();
            skinned.push(FrameMesh {
                object_key: 99,
                joints: &palette,
                ..skinned[1]
            });
            for _ in 0..2 {
                pair.frame("rigid and skinned", &skinned);
            }

            // A draw that fades under its own key, and the pressure sweep.
            let mut faded = draws!();
            faded.push(FrameMesh {
                object_key: 98,
                mesh_key: keys[3] ^ LOD_DITHER_MESH_TAG,
                lod_dither: 0.5,
                ..faded[3]
            });
            for _ in 0..2 {
                pair.frame("cross-fade", &faded);
            }
            for renderer in [&mut pair.on, &mut pair.off] {
                renderer.frame_index += 50_000;
                renderer.trim_memory();
            }
            assert_eq!(pair.frame("sweep", &draws!()[..2]), (2, 2));
            assert!(
                pair.on.meshes.contains_key(&keys[1]),
                "a settled mesh outlives the sweep"
            );
            pair.frame("drawn again", &draws!());
        }
    }

    /// A draw of a weathered material is not reused from an earlier frame: scalars that change
    /// after identical frames show in the next one.
    #[test]
    fn a_settled_weathered_draw_shows_new_scalars() {
        let mut pair = Pair::new(true);
        let mesh = quad(0.0, 0.0, 0.8);
        let weathered = LabMaterial {
            weathering_mask: Some(crate::LabTexture {
                width: 1,
                height: 1,
                rgba: vec![255; 4],
            }),
            ..material(0.1)
        };
        assert_eq!(material_plain_flags(&material(0.1), true) & MAT_PLAIN_OPAQUE, 1);
        assert_eq!(material_plain_flags(&weathered, true) & MAT_PLAIN_OPAQUE, 0);

        let draws = [draw(0x5E77_1EE0, &mesh, 0x5E77_1EE1, &weathered)];
        for what in ["first", "second", "third"] {
            pair.frame(what, &draws);
        }
        let quality = FrameQuality {
            gpu_driven: true,
            ..FrameQuality::default()
        };
        let mut scene = pair.lab.as_frame_scene_with_quality(quality);
        scene.meshes = draws.to_vec();
        // Both renderers drew the same pixels so far; only one gets the scalars, so a difference in
        // this frame comes from them and not from the frame index.
        pair.on.set_weathering(&[crate::WeatheringInstance {
            object_key: draws[0].object_key,
            weathering: crate::Weathering {
                wear: 0.0,
                dirt: 1.0,
                age: 0.0,
            },
        }]);
        let dirty = pair.on.render_offscreen(&pair.device, &scene).expect("frame");
        let clean = pair.off.render_offscreen(&pair.device, &scene).expect("frame");
        assert_eq!(pair.on.weathering_stats().drawn, 1, "the draw kept its layers");
        assert_ne!(clean.pixels, dirty.pixels, "the new scalars show at once");
    }

    /// The rows and the count of distinct entries do not depend on how many threads share the
    /// list.
    #[test]
    fn threads_settle_the_same_rows() {
        const DRAWS: usize = 600;
        let device = crate::test_device();
        let d = &device.device;
        let q = crate::device::TrackedQueue::observe(&device.queue);
        let cpu: Vec<CpuMesh> = (0..40).map(|i| quad(i as f32, 0.0, 0.25)).collect();
        let materials: Vec<LabMaterial> = (0..30).map(|i| material(i as f32 / 30.0)).collect();
        // Mesh 7 and material 11 are never cached, so the draws that name them stay unsettled.
        let draws: Vec<FrameMesh<'_>> = (0..DRAWS)
            .map(|i| {
                let (mesh, mat) = (i * 7 % 40, i * 13 % 30);
                draw(
                    0x7EAD_0000 + mesh as u64,
                    &cpu[mesh],
                    0x7EAD_1000 + mat as u64,
                    &materials[mat],
                )
            })
            .collect();
        let settle = |threads: usize| {
            let mut renderer = FrameRenderer::new();
            // One frame builds the material layouts the uploads below need.
            let lab = lab();
            renderer
                .render_offscreen(&device, &lab.as_frame_scene_with_quality(FrameQuality::LAB))
                .expect("layouts");
            for (i, _) in cpu.iter().enumerate().filter(|&(i, _)| i != 7) {
                let first = draw(0x7EAD_0000 + i as u64, &cpu[i], 0, &materials[0]);
                renderer.ensure_mesh(d, &q, &first, 1, false).expect("upload");
            }
            for (i, mat) in materials.iter().enumerate().filter(|&(i, _)| i != 11) {
                renderer
                    .ensure_material(d, &q, 0x7EAD_1000 + i as u64, mat, 1)
                    .expect("material");
            }
            renderer.settle.revisions.refresh();
            let inputs = SettleInputs {
                meshes: &renderer.meshes,
                materials: &renderer.materials,
                shading: &renderer.material_shading,
                arena: renderer.material_arena.as_ref(),
                shared_textures: &renderer.shared_textures,
                revisions: &renderer.settle.revisions,
                features: d.features(),
                now: 2,
            };
            let mut rows = vec![SettledRow::default(); DRAWS];
            let part = DRAWS.div_ceil(threads);
            let stamped: usize = std::thread::scope(|scope| {
                let workers: Vec<_> = draws
                    .chunks(part)
                    .zip(rows.chunks_mut(part))
                    .map(|(meshes, rows)| scope.spawn(|| inputs.settle_chunk(meshes, |_| false, rows)))
                    .collect();
                workers.into_iter().map(|w| w.join().expect("worker")).sum()
            });
            (rows, stamped)
        };
        let (serial, stamped) = settle(1);
        assert_eq!(stamped, 39 + 29);
        for (i, row) in serial.iter().enumerate() {
            assert_eq!(row.mesh(draws[i].mesh_key), i * 7 % 40 != 7, "mesh of draw {i}");
            assert_eq!(
                row.material(draws[i].material_key),
                i * 13 % 30 != 11,
                "material of draw {i}"
            );
        }
        for threads in [2, 4, 8] {
            assert_eq!(settle(threads), (serial.clone(), stamped), "{threads} threads");
        }
    }

    /// A key that one draw still has to visit is settled for no draw.
    #[test]
    fn a_key_with_one_visit_is_visited_by_all() {
        let (mesh, mat) = (quad(0.0, 0.0, 0.5), material(0.5));
        let draws = [
            draw(1, &mesh, 10, &mat),
            draw(1, &mesh, 11, &mat),
            draw(2, &mesh, 10, &mat),
        ];
        let settled = |mesh, material| SettledRow {
            mesh,
            material,
            bounds: None,
            plain_flags: 0,
        };
        let mut rows = [settled(1, 10), settled(0, 11), settled(2, 0)];
        block_shared_keys(&draws, &mut rows, &mut KeySet::default(), &mut KeySet::default());
        assert_eq!(rows, [settled(0, 0), settled(0, 11), settled(2, 0)]);
    }
}
