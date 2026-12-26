// SPDX-License-Identifier: MPL-2.0
//! Prepared draws kept in place across frames (ADR-16440).
//!
//! A plain rigid draw whose mesh, material and override did not change patches its `Draw`
//! record in place inside `FrameScratch::draws`, using a sequential per-draw metadata table
//! instead of a hash map or a cloned copy. The model, the frustum test, the visibility-buffer
//! instance and the object-uniform bit are updated in place. The mesh and material caches are
//! still checked through `settled` or `visit_memo`, so a content revision or a packed-parameter
//! change is uploaded. When every draw in the main view reuses its record with unchanged
//! visibility, membership and source index, the opaque, blend and shadow index lists are kept
//! in place without fingerprinting or copying.

use std::time::Duration;

use super::settled::MAT_PLAIN_OPAQUE;
use super::*;

/// Bytes and CPU time of one frame's instance, mesh and uniform uploads.
///
/// Times are nanoseconds. Milliseconds for the agent protocol are `ns / 1_000_000`.
/// A texture view does not reset or add to the counters; they describe the last main view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadCpuCounters {
    /// Instance-list bytes queued this frame (0 when the lists were unchanged).
    pub instance_bytes: u64,
    /// CPU time to pack and queue the instance lists, nanoseconds.
    pub instance_ns: u64,
    /// Mesh vertex and index bytes written this frame.
    pub mesh_bytes: u64,
    /// CPU time spent in those mesh writes, nanoseconds.
    pub mesh_ns: u64,
    /// Object-uniform bytes queued this frame.
    pub uniform_bytes: u64,
    /// CPU time to compare object blocks and queue the ones that changed, nanoseconds.
    pub uniform_ns: u64,
}

impl UploadCpuCounters {
    /// [`Self::instance_ns`] in milliseconds.
    #[must_use]
    pub fn instance_ms(self) -> f64 {
        ns_to_ms(self.instance_ns)
    }

    /// [`Self::mesh_ns`] in milliseconds.
    #[must_use]
    pub fn mesh_ms(self) -> f64 {
        ns_to_ms(self.mesh_ns)
    }

    /// [`Self::uniform_ns`] in milliseconds.
    #[must_use]
    pub fn uniform_ms(self) -> f64 {
        ns_to_ms(self.uniform_ns)
    }
}

fn ns_to_ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}

fn duration_ns(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

/// How many plain draws kept last frame's prepared record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PersistReport {
    /// Draws patched from last frame's record.
    pub kept: u64,
    /// Plain draws prepared again because the mesh, material or override changed, or they were new.
    pub reprepared: u64,
    /// The opaque, blend and shadow index lists were kept from the last main view.
    pub lists_reused: bool,
}

/// Bit 0 of [`PersistSlot::flags`]: this slot holds a reusable plain rigid opaque draw.
const SLOT_VALID: u32 = 1 << 0;

/// Bit 1 of [`PersistSlot::flags`]: `FrameMesh::is_static`.
const SLOT_STATIC: u32 = 1 << 1;

#[inline]
fn pack_slot_flags(is_static: bool, mat_flags: u8) -> u32 {
    SLOT_VALID | (u32::from(is_static) * SLOT_STATIC) | (u32::from(mat_flags) << 8)
}

/// Compact per-draw metadata parallel to `FrameScratch::draws`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PersistSlot {
    object_key: u64,
    mesh_key: u64,
    material_key: u64,
    content_rev: u64,
    vertex_len: u32,
    index_len: u32,
    receiver_layer: u32,
    flags: u32,
}

impl PersistSlot {
    #[inline]
    fn from_draw(mesh: &FrameMesh<'_>, content_rev: u64, mat_flags: u8) -> Option<Self> {
        let vertex_len = u32::try_from(mesh.vertices.len()).ok()?;
        let index_len = u32::try_from(mesh.indices.len()).ok()?;
        Some(Self {
            object_key: mesh.object_key,
            mesh_key: mesh.mesh_key,
            material_key: mesh.material_key,
            content_rev,
            vertex_len,
            index_len,
            receiver_layer: mesh.receiver_layer,
            flags: pack_slot_flags(mesh.is_static, mat_flags),
        })
    }

    #[inline]
    fn matches(&self, mesh: &FrameMesh<'_>, content_rev: u64, mat_flags: u8) -> bool {
        let flags = pack_slot_flags(mesh.is_static, mat_flags);
        self.flags == flags
            && self.object_key == mesh.object_key
            && self.mesh_key == mesh.mesh_key
            && self.material_key == mesh.material_key
            && self.content_rev == content_rev
            && self.receiver_layer == mesh.receiver_layer
            && self.vertex_len as usize == mesh.vertices.len()
            && self.index_len as usize == mesh.indices.len()
    }
}

/// The renderer's sequential prepared-draw metadata and this frame's upload counters.
#[derive(Default)]
pub(super) struct PersistCache {
    slots: Vec<PersistSlot>,
    epoch: u64,
    /// True once the previous main view completed and returned `draws` and index lists intact.
    completed: bool,
    /// True when the frame currently being built left `slots` aligned with `draws`.
    armed: bool,
    /// True when `scratch.{opaque,blend,shadow}_ix` hold valid all-opaque lists from last frame.
    lists_valid: bool,
    kept: u64,
    reprepared: u64,
    lists_reused: bool,
    counting: bool,
    uploads: UploadCpuCounters,
}

impl PersistCache {
    /// Starts one draw-list build.
    ///
    /// Returns `(can_patch_in_place, can_reuse_lists)`. A texture view does not reset the main
    /// view's counters or reuse report, but invalidates in-place reuse because it borrows the
    /// shared scratch buffers.
    pub(super) fn begin(
        &mut self,
        epoch: u64,
        view_pass: bool,
        persist_frame_ok: bool,
        held_draws_len: usize,
    ) -> (bool, bool) {
        if view_pass {
            self.completed = false;
            self.armed = false;
            self.lists_valid = false;
            self.counting = false;
            return (false, false);
        }
        let can_patch =
            persist_frame_ok && self.completed && self.epoch == epoch && self.slots.len() == held_draws_len;
        let can_reuse_lists = can_patch && self.lists_valid;
        self.completed = false;
        self.armed = false;
        self.epoch = epoch;
        if !can_patch {
            self.slots.clear();
            self.lists_valid = false;
        }
        self.kept = 0;
        self.reprepared = 0;
        self.lists_reused = false;
        self.counting = true;
        self.uploads = UploadCpuCounters::default();
        (can_patch, can_reuse_lists)
    }

    /// True when slot `out_idx` matches `mesh`, `content_rev`, `mat_flags` and `shadow`.
    #[inline]
    pub(super) fn slot_matches(
        &self,
        out_idx: usize,
        mesh: &FrameMesh<'_>,
        content_rev: u64,
        mat_flags: u8,
        prev_shadow: ShadowCast,
    ) -> bool {
        self.slots
            .get(out_idx)
            .is_some_and(|slot| slot.matches(mesh, content_rev, mat_flags) && prev_shadow == mesh.shadow)
    }

    /// Records a kept (in-place patched) draw.
    #[inline]
    pub(super) fn note_kept(&mut self) {
        self.kept = self.kept.saturating_add(1);
    }

    /// Stores metadata for slot `out_idx` after the full prepare path built `draws[out_idx]`.
    #[inline]
    pub(super) fn store_slot(
        &mut self,
        out_idx: usize,
        mesh: &FrameMesh<'_>,
        content_rev: u64,
        mat_flags: u8,
        plain_eligible: bool,
    ) {
        let slot = if plain_eligible && mat_flags & MAT_PLAIN_OPAQUE != 0 {
            if let Some(slot) = PersistSlot::from_draw(mesh, content_rev, mat_flags) {
                self.reprepared = self.reprepared.saturating_add(1);
                slot
            } else {
                PersistSlot::default()
            }
        } else {
            PersistSlot::default()
        };
        if out_idx < self.slots.len() {
            self.slots[out_idx] = slot;
        } else {
            self.slots.push(slot);
        }
    }

    /// Finishes the draw-list loop for a main view.
    pub(super) fn finish_build(
        &mut self,
        draw_count: usize,
        persist_frame_ok: bool,
        lists_reused: bool,
        lists_all_opaque: bool,
    ) {
        if persist_frame_ok {
            self.slots.truncate(draw_count);
            self.armed = true;
            self.lists_reused = lists_reused;
            self.lists_valid = lists_all_opaque;
        } else {
            self.slots.clear();
            self.armed = false;
            self.lists_reused = false;
            self.lists_valid = false;
        }
    }

    /// Marks that `finish_frame` returned `draws` and the index lists to `FrameScratch`.
    pub(super) fn mark_frame_completed(&mut self, view_pass: bool) {
        if !view_pass {
            self.completed = self.armed;
        }
    }

    pub(super) fn report(&self) -> PersistReport {
        PersistReport {
            kept: self.kept,
            reprepared: self.reprepared,
            lists_reused: self.lists_reused,
        }
    }

    pub(super) fn uploads(&self) -> UploadCpuCounters {
        self.uploads
    }

    pub(super) fn note_instance(&mut self, bytes: u64, elapsed: Duration) {
        if !self.counting {
            return;
        }
        self.uploads.instance_bytes = self.uploads.instance_bytes.saturating_add(bytes);
        self.uploads.instance_ns = self.uploads.instance_ns.saturating_add(duration_ns(elapsed));
    }

    pub(super) fn note_mesh(&mut self, bytes: u64, elapsed: Duration) {
        if !self.counting {
            return;
        }
        self.uploads.mesh_bytes = self.uploads.mesh_bytes.saturating_add(bytes);
        self.uploads.mesh_ns = self.uploads.mesh_ns.saturating_add(duration_ns(elapsed));
    }

    pub(super) fn note_uniform(&mut self, bytes: u64, elapsed: Duration) {
        if !self.counting {
            return;
        }
        self.uploads.uniform_bytes = self.uploads.uniform_bytes.saturating_add(bytes);
        self.uploads.uniform_ns = self.uploads.uniform_ns.saturating_add(duration_ns(elapsed));
    }
}

impl FrameRenderer {
    /// Upload counters of the last main view.
    #[must_use]
    pub fn upload_cpu_counters(&self) -> UploadCpuCounters {
        self.persist.uploads()
    }

    /// Prepared-draw reuse of the last main view.
    #[must_use]
    pub fn persist_report(&self) -> PersistReport {
        self.persist.report()
    }
}

/// True when `key` is a non-zero persistent key (neither ephemeral nor shadow-LOD).
#[inline]
pub(super) fn stable_key(key: u64) -> bool {
    key != 0 && key >> 56 != EPHEMERAL_KEY >> 56 && key >> 56 != SHADOW_LOD_MESH_TAG >> 56
}

/// Frustum sphere test for a rigid draw's model matrix and rest-pose sphere.
#[inline]
pub(super) fn sphere_visible(model: [[f32; 4]; 4], bounds: MeshBounds, frustum: &Frustum) -> bool {
    let model = regia_core::glam::Mat4::from_cols_array_2d(&model);
    let center = model.transform_point3(regia_core::glam::Vec3::from_array(bounds.center));
    let scale = (model
        .x_axis
        .length_squared()
        .max(model.y_axis.length_squared())
        .max(model.z_axis.length_squared()))
    .sqrt();
    frustum.intersects_sphere(center.to_array(), bounds.radius * scale)
}

#[cfg(test)]
mod tests {
    use super::super::settled::material_plain_flags;
    use super::*;

    fn sample_mesh<'a>(
        material: &'a LabMaterial,
        vertices: &'a [LabVertex],
        indices: &'a [u32],
    ) -> FrameMesh<'a> {
        FrameMesh {
            mesh_key: 7,
            material_key: 9,
            object_key: 11,
            vertices,
            indices,
            material,
            model: [[0.0; 4]; 4],
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: LOD_DITHER_NONE,
            is_static: false,
        }
    }

    #[test]
    fn slot_ignores_model_and_detects_revision_and_material_changes() {
        let material = LabMaterial::default();
        let vertices = [];
        let indices = [];
        let mesh = sample_mesh(&material, &vertices, &indices);
        let flags = material_plain_flags(&material, false);
        assert_ne!(flags & MAT_PLAIN_OPAQUE, 0);

        let mut cache = PersistCache::default();
        assert_eq!(cache.begin(1, false, true, 0), (false, false));
        cache.store_slot(0, &mesh, 0, flags, true);
        cache.finish_build(1, true, false, true);
        cache.mark_frame_completed(false);

        assert_eq!(cache.begin(1, false, true, 1), (true, true));
        let moved = FrameMesh {
            model: [[1.0; 4]; 4],
            ..mesh
        };
        assert!(cache.slot_matches(0, &moved, 0, flags, ShadowCast::All));
        assert!(!cache.slot_matches(0, &moved, 1, flags, ShadowCast::All));
        assert!(!cache.slot_matches(0, &moved, 0, flags, ShadowCast::Off));

        let ds_mat = LabMaterial {
            double_sided: true,
            ..LabMaterial::default()
        };
        let ds_flags = material_plain_flags(&ds_mat, false);
        assert_ne!(ds_flags, flags);
        assert!(!cache.slot_matches(0, &moved, 0, ds_flags, ShadowCast::All));

        let blend_mat = LabMaterial {
            alpha_mode: crate::lab_frame::ALPHA_BLEND,
            ..LabMaterial::default()
        };
        let blend_flags = material_plain_flags(&blend_mat, false);
        assert_eq!(blend_flags & MAT_PLAIN_OPAQUE, 0);
        assert!(!cache.slot_matches(0, &moved, 0, blend_flags, ShadowCast::All));
    }

    /// A material that may take the silhouette-POM pipelines never reuses last frame's draw, and a
    /// height scale or an opt-in edited under one material key is a different slot.
    #[test]
    fn silhouette_pom_materials_are_prepared_every_frame() {
        use super::super::settled::may_draw_silhouette;

        let flat = LabMaterial::default();
        let mut relief = LabMaterial::default();
        relief.hard_surface.pom_scale = 0.05;
        let mut opted_in = relief.clone();
        opted_in.hard_surface.pom_opt_in = true;
        let mut flat_opted_in = LabMaterial::default();
        flat_opted_in.hard_surface.pom_opt_in = true;

        let flags = |material: &LabMaterial| material_plain_flags(material, false);
        for (material, profile_off, profile_on) in [
            (&flat, false, false),
            (&relief, false, true),
            (&opted_in, true, true),
            (&flat_opted_in, false, false),
        ] {
            assert_ne!(flags(material) & MAT_PLAIN_OPAQUE, 0);
            assert_eq!(may_draw_silhouette(flags(material), false), profile_off);
            assert_eq!(may_draw_silhouette(flags(material), true), profile_on);
        }

        let mesh = sample_mesh(&flat, &[], &[]);
        let mut cache = PersistCache::default();
        cache.begin(1, false, true, 0);
        cache.store_slot(0, &mesh, 0, flags(&flat), true);
        cache.finish_build(1, true, false, true);
        cache.mark_frame_completed(false);
        assert_eq!(cache.begin(1, false, true, 1), (true, true));
        assert!(cache.slot_matches(0, &mesh, 0, flags(&flat), ShadowCast::All));
        assert!(!cache.slot_matches(0, &mesh, 0, flags(&relief), ShadowCast::All));
        assert!(!cache.slot_matches(0, &mesh, 0, flags(&opted_in), ShadowCast::All));
    }

    #[test]
    fn view_pass_and_incomplete_frame_disable_in_place_reuse() {
        let material = LabMaterial::default();
        let vertices = [];
        let indices = [];
        let mesh = sample_mesh(&material, &vertices, &indices);
        let flags = material_plain_flags(&material, false);

        let mut cache = PersistCache::default();
        cache.begin(1, false, true, 0);
        cache.store_slot(0, &mesh, 0, flags, true);
        cache.finish_build(1, true, false, true);
        // Without `mark_frame_completed`, next frame must not assume scratch holds the draws.
        assert_eq!(cache.begin(1, false, true, 1), (false, false));

        cache.store_slot(0, &mesh, 0, flags, true);
        cache.finish_build(1, true, false, true);
        cache.mark_frame_completed(false);
        // A texture view preserves counters/report but invalidates in-place reuse.
        assert_eq!(cache.begin(1, true, true, 1), (false, false));
        assert_eq!(cache.report().reprepared, 1);
        cache.mark_frame_completed(true);
        assert_eq!(cache.begin(1, false, true, 1), (false, false));
    }

    #[test]
    fn in_place_persist_matches_full_prepare_pixels_and_reports_reuse() {
        let device = crate::test_device();
        let quad_verts = |x: f32| {
            let c = |sx: f32, sy: f32| {
                LabVertex::from_pos_normal_uv([x + sx * 0.25, sy * 0.25, 0.0], [0.0, 0.0, 1.0], [sx, sy])
            };
            vec![c(-1.0, -1.0), c(1.0, -1.0), c(1.0, 1.0), c(-1.0, 1.0)]
        };
        let mesh_a = std::sync::Arc::new(crate::CpuMesh {
            vertices: quad_verts(-0.3),
            indices: vec![0, 1, 2, 0, 2, 3],
        });
        let key_a = crate::mesh_key(&mesh_a);
        let mat_a = LabMaterial {
            base_color: [0.8, 0.3, 0.2, 1.0],
            ..LabMaterial::default()
        };
        let lab = crate::LabScene {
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
            directional: crate::DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0; 3], 20_000.0),
            local_lights: Vec::new(),
            materials: vec![mat_a.clone()],
            meshes: Vec::new(),
        };
        let mut renderer = FrameRenderer::new();
        let make_scene = |tx: f32| {
            let mut scene = lab.as_frame_scene_with_quality(crate::FrameQuality::default());
            let mut model = regia_core::glam::Mat4::IDENTITY.to_cols_array_2d();
            model[3][0] = tx;
            scene.meshes = vec![FrameMesh {
                mesh_key: key_a,
                material_key: 0x1234_5678,
                object_key: 0x8765_4321,
                vertices: &mesh_a.vertices,
                indices: &mesh_a.indices,
                material: &mat_a,
                model,
                joints: &[],
                receiver_layer: 0,
                shadow: ShadowCast::All,
                uv1: &[],
                lod_dither: LOD_DITHER_NONE,
                is_static: false,
            }];
            scene
        };
        // Frame 1 prepares the draw; frame 2 moves it and reuses both the Draw and the lists.
        let _ = renderer
            .render_offscreen(&device, &make_scene(0.0))
            .expect("frame 1");
        assert_eq!(renderer.persist_report().reprepared, 1);
        assert_eq!(renderer.persist_report().kept, 0);
        assert!(!renderer.persist_report().lists_reused);

        let moved = renderer
            .render_offscreen(&device, &make_scene(0.4))
            .expect("frame 2");
        assert_eq!(renderer.persist_report().kept, 1);
        assert_eq!(renderer.persist_report().reprepared, 0);
        assert!(renderer.persist_report().lists_reused);

        // Moving out of frustum changes visibility -> draw still kept, lists rebuilt.
        let _ = renderer
            .render_offscreen(&device, &make_scene(500.0))
            .expect("frame 3");
        assert_eq!(renderer.persist_report().kept, 1);
        assert!(!renderer.persist_report().lists_reused);

        // Fresh renderer draws the moved frame identically.
        let mut fresh = FrameRenderer::new();
        let expected = fresh.render_offscreen(&device, &make_scene(0.4)).expect("fresh");
        assert_eq!(moved.pixels, expected.pixels);
    }
}
