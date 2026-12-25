// SPDX-License-Identifier: MPL-2.0
//! CPU encode counters of the last main-view frame ([`crate::FrameRenderer::encode_counters`],
//! `render.get_frame_stats` `encode`): what the frame's draw list asked of the encoder and what
//! it uploaded, so a CPU bench can tell a draw-bound frame from an upload-bound one.
//!
//! - Draw-side counts come from the frame's visible draw list (one entry per mesh instance the
//!   colour passes draw): distinct meshes and materials, and the instances per
//!   [`crate::RenderOverride`] category. Encoder calls (draws, pipeline and material switches,
//!   material batches) are the sums of [`crate::FrameDrawCounts`] over every counted pass.
//! - Upload bytes are this thread's `write_buffer` / `write_texture` bytes between the frame's
//!   start and its end, split into texture writes, meshes uploaded to the renderer's mesh cache,
//!   and the staging belt's per-frame data. They are thread-local, like
//!   [`crate::FramePathCounters`], so a renderer on another thread does not add to them; uploads
//!   that worker threads make for the frame are not counted.
//!
//! Deterministic for a given scene and view: no timing.

use std::cell::Cell;

use crate::frame_stats::FrameDrawCounts;
use crate::key_hash::KeySet;
use crate::render_override::{
    OVERRIDE_ACTIVE, OVERRIDE_BLEND, OVERRIDE_EMISSIVE, OVERRIDE_UNLIT, OVERRIDE_XRAY,
};

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static TEXTURE_UPLOAD: Cell<u64> = const { Cell::new(0) };
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static MESH_UPLOAD: Cell<u64> = const { Cell::new(0) };
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static BELT_UPLOAD: Cell<u64> = const { Cell::new(0) };
}

fn bump(cell: &'static std::thread::LocalKey<Cell<u64>>, bytes: u64) {
    cell.with(|c| c.set(c.get().saturating_add(bytes)));
}

/// `bytes` written to a texture on this thread.
pub(crate) fn note_texture(bytes: u64) {
    bump(&TEXTURE_UPLOAD, bytes);
}

/// `bytes` of a mesh uploaded to a renderer's mesh cache on this thread.
pub(crate) fn note_mesh(bytes: u64) {
    bump(&MESH_UPLOAD, bytes);
}

/// `bytes` the staging belt wrote on this thread.
pub(crate) fn note_belt(bytes: u64) {
    bump(&BELT_UPLOAD, bytes);
}

/// Instances of the frame's visible draw list by [`crate::RenderOverride`] category. An
/// instance with several effects (a tinted x-ray, say) counts in each of them; [`Self::plain`]
/// counts the instances without an override, so `plain` plus the instances with one is the
/// draw list's length.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OverrideDraws {
    /// Instances without an override.
    pub plain: u64,
    /// Instances whose override changes the base colour ([`crate::RenderOverride::tint`]).
    pub tinted: u64,
    /// Ghosts: drawn through the blend pass for their coverage, depth test on.
    pub ghost: u64,
    /// X-ray instances: blend pass, depth test off.
    pub xray: u64,
    /// Unlit instances.
    pub unlit: u64,
    /// Instances with an added emissive colour.
    pub emissive: u64,
}

impl OverrideDraws {
    /// Counts one instance from its packed override lanes (`RenderOverride::pack`).
    pub(crate) fn note(&mut self, packed: [u32; 2]) {
        let flags = packed[1];
        if flags & OVERRIDE_ACTIVE == 0 {
            self.plain += 1;
            return;
        }
        // The tint's colour bytes are 255 when the override leaves the base colour alone.
        if packed[0].to_le_bytes()[..3].iter().any(|byte| *byte != u8::MAX) {
            self.tinted += 1;
        }
        if flags & OVERRIDE_XRAY != 0 {
            self.xray += 1;
        } else if flags & OVERRIDE_BLEND != 0 {
            self.ghost += 1;
        }
        if flags & OVERRIDE_UNLIT != 0 {
            self.unlit += 1;
        }
        if flags & OVERRIDE_EMISSIVE != 0 {
            self.emissive += 1;
        }
    }

    /// Every category with its stable name (`render.get_frame_stats` keys), in field order.
    #[must_use]
    pub fn categories(&self) -> [(&'static str, u64); 6] {
        [
            ("plain", self.plain),
            ("tinted", self.tinted),
            ("ghost", self.ghost),
            ("xray", self.xray),
            ("unlit", self.unlit),
            ("emissive", self.emissive),
        ]
    }
}

/// What one main-view frame asked of the encoder and uploaded (see the module docs). All zero
/// before the first frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeCounters {
    /// Draw calls over every counted pass ([`FrameDrawCounts::total`]).
    pub draws: u64,
    /// Mesh instances in the frame's visible draw list (colour passes).
    pub instances: u64,
    /// Distinct meshes among [`Self::instances`]: distinct vertex and index buffer pairs. A
    /// morphed instance draws its own copy and a dithered LOD cross-fade draws under a key of
    /// its own, so each counts as a mesh.
    pub unique_meshes: u64,
    /// Distinct materials among [`Self::instances`].
    pub unique_materials: u64,
    /// Material batches over every counted pass (runs of draws sharing the material group;
    /// [`crate::PassDrawCounts::material_batches`]). The texture table path binds one shared
    /// group for every standard material, so there it counts runs, not materials.
    pub material_batches: u64,
    /// Material group binds over every counted pass (bind group slot 2 switches).
    pub material_changes: u64,
    /// Pipeline switches over every counted pass.
    pub pipeline_switches: u64,
    /// Bytes written through `write_buffer` / `write_texture` on the rendering thread during
    /// the frame.
    pub upload_bytes: u64,
    /// Of those, texture writes (a new material's textures land on the frame that first draws it).
    pub texture_upload_bytes: u64,
    /// Of those, meshes uploaded to the renderer's mesh cache (new keys or changed sizes).
    pub mesh_upload_bytes: u64,
    /// Of those, the staging belt's per-frame instance, uniform and draw data.
    pub belt_upload_bytes: u64,
    /// [`Self::instances`] by [`crate::RenderOverride`] category.
    pub overrides: OverrideDraws,
}

/// This thread's upload counters at a frame's start.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EncodeProbe {
    upload: u64,
    texture: u64,
    mesh: u64,
    belt: u64,
}

impl EncodeProbe {
    /// Reads this thread's upload counters now.
    pub(crate) fn start() -> Self {
        Self {
            upload: crate::frame_stats::counters().upload_bytes,
            texture: TEXTURE_UPLOAD.with(Cell::get),
            mesh: MESH_UPLOAD.with(Cell::get),
            belt: BELT_UPLOAD.with(Cell::get),
        }
    }

    /// The frame's counters: the uploads since [`Self::start`], the encoder calls in `counts`,
    /// and the draw list's `(mesh, material, packed override)` per visible instance. `keys`
    /// holds scratch lists the caller keeps between frames, so a steady frame allocates nothing.
    pub(crate) fn finish(
        self,
        counts: &FrameDrawCounts,
        instances: impl Iterator<Item = (u64, u64, [u32; 2])>,
        keys: &mut EncodeKeys,
    ) -> EncodeCounters {
        // Runs every main-view frame, over every visible instance.
        let _span = tracing::info_span!("encode_counters").entered();
        let now = Self::start();
        let total = counts.total();
        let mut out = EncodeCounters {
            draws: total.draws,
            material_batches: total.material_batches,
            material_changes: total.bind_group_switches[2],
            pipeline_switches: total.pipeline_switches,
            upload_bytes: now.upload.saturating_sub(self.upload),
            texture_upload_bytes: now.texture.saturating_sub(self.texture),
            mesh_upload_bytes: now.mesh.saturating_sub(self.mesh),
            belt_upload_bytes: now.belt.saturating_sub(self.belt),
            ..EncodeCounters::default()
        };
        keys.meshes.clear();
        keys.materials.clear();
        for (mesh, material, packed) in instances {
            out.instances += 1;
            out.overrides.note(packed);
            keys.meshes.insert(mesh);
            keys.materials.insert(material);
        }
        out.unique_meshes = keys.meshes.len() as u64;
        out.unique_materials = keys.materials.len() as u64;
        out
    }
}

/// The distinct keys [`EncodeProbe::finish`] counts (kept by the renderer between frames).
#[derive(Debug, Default)]
pub(crate) struct EncodeKeys {
    meshes: KeySet<u64>,
    materials: KeySet<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DirectionalLightUniform, FrameMesh, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
        LabTexture, LabVertex, RenderOverride,
    };

    #[test]
    fn override_categories_follow_the_packed_flags() {
        let mut draws = OverrideDraws::default();
        for over in [
            RenderOverride::default(),
            RenderOverride::tinted([1.0, 0.2, 0.2, 1.0]),
            RenderOverride::ghost(0.5),
            RenderOverride::xray(0.7),
            RenderOverride {
                unlit: true,
                emissive: Some([0.0, 1.0, 0.0]),
                ..RenderOverride::default()
            },
            // Coverage only: a ghost that keeps its colour.
            RenderOverride::tinted([1.0, 1.0, 1.0, 0.5]),
        ] {
            draws.note(over.pack());
        }
        assert_eq!(
            draws,
            OverrideDraws {
                plain: 1,
                tinted: 1,
                ghost: 2,
                xray: 1,
                unlit: 1,
                emissive: 1,
            }
        );
        assert_eq!(draws.categories()[3], ("xray", 1));
    }

    #[test]
    fn finish_counts_each_key_once() {
        let mut keys = EncodeKeys::default();
        let mut count = |meshes: &[u64]| {
            let out = EncodeProbe::start().finish(
                &FrameDrawCounts::default(),
                meshes.iter().map(|&mesh| (mesh, mesh / 4, [0, 0])),
                &mut keys,
            );
            (out.instances, out.unique_meshes, out.unique_materials)
        };
        assert_eq!(count(&[]), (0, 0, 0));
        assert_eq!(count(&[5, 1, 5, 5, 2, 1]), (6, 3, 2));
        // The kept sets do not carry a frame's keys into the next one.
        assert_eq!(count(&[7, 7]), (2, 1, 1));
        assert_eq!(count(&[]), (0, 0, 0));
    }

    /// Records the name of every span created on the thread it is the default for.
    struct SpanNames(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);

    impl tracing::Subscriber for SpanNames {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            let mut names = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            names.push(span.metadata().name());
            tracing::span::Id::from_u64(u64::try_from(names.len()).unwrap_or(u64::MAX))
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The per-frame count (one walk over the visible draw list) shows up in a profile.
    #[test]
    fn finish_runs_under_a_profiling_span() {
        let names = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        // A second live dispatcher makes callsite interest a union re-checked per span, so a
        // parallel test that reached the callsite first with no subscriber cannot cache "never".
        let _union = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let counters = tracing::subscriber::with_default(SpanNames(names.clone()), || {
            tracing::callsite::rebuild_interest_cache();
            let mut keys = EncodeKeys::default();
            EncodeProbe::start().finish(
                &FrameDrawCounts::default(),
                [(1, 2, [0, 0]), (1, 3, [0, 0])].into_iter(),
                &mut keys,
            )
        });
        assert_eq!((counters.unique_meshes, counters.unique_materials), (1, 2));
        let names = names.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(names.contains(&"encode_counters"), "{names:?}");
    }

    fn quad() -> LabMesh {
        LabMesh {
            vertices: vec![
                LabVertex::from_pos_normal_uv([-0.3, -0.3, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0]),
                LabVertex::from_pos_normal_uv([0.3, -0.3, 0.0], [0.0, 0.0, 1.0], [1.0, 1.0]),
                LabVertex::from_pos_normal_uv([0.3, 0.3, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0]),
                LabVertex::from_pos_normal_uv([-0.3, 0.3, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            material: 0,
            ..LabMesh::unskinned()
        }
    }

    fn lab(materials: Vec<LabMaterial>) -> LabScene {
        LabScene {
            width: 64,
            height: 32,
            eye: [0.0, 0.0, 3.0],
            target: [0.0, 0.0, 0.0],
            fov_y: 0.9,
            near: 0.1,
            far: 20.0,
            depth_prepass: true,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 12.0,
            ambient_lux: 5_000.0,
            double_sided: false,
            post: None,
            directional: DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0; 3], 20_000.0),
            local_lights: Vec::new(),
            materials,
            meshes: vec![quad()],
        }
    }

    fn translation(x: f32) -> [[f32; 4]; 4] {
        [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [x, 0.0, 0.0, 1.0],
        ]
    }

    /// One mesh drawn twice with two materials reports one mesh, two materials and (off the
    /// texture table path) two material batches per pass; a material whose texture is new
    /// uploads that texture's bytes on the frame that first draws it, and a mesh's bytes land
    /// on its first frame only.
    #[test]
    fn one_mesh_two_materials_and_a_new_texture() {
        const MESH: u64 = 7;
        const TEXTURE_SIDE: u32 = 8;
        let device = crate::device::test_device();
        let textured = LabMaterial {
            albedo: Some(LabTexture {
                width: TEXTURE_SIDE,
                height: TEXTURE_SIDE,
                rgba: vec![200; (TEXTURE_SIDE * TEXTURE_SIDE * 4) as usize],
            }),
            ..LabMaterial::default()
        };
        let red = LabMaterial {
            base_color: [0.8, 0.1, 0.1, 1.0],
            ..LabMaterial::default()
        };
        let blue = LabMaterial {
            base_color: [0.1, 0.1, 0.8, 1.0],
            ..LabMaterial::default()
        };
        let lab = lab(vec![red, blue, textured]);
        let base = lab.as_frame_scene_with_quality(FrameQuality::LAB);
        let instance = |material: usize, x: f32| FrameMesh {
            mesh_key: MESH,
            material_key: 20 + material as u64,
            object_key: 100 + material as u64,
            material: &lab.materials[material],
            model: translation(x),
            ..base.meshes[0]
        };
        let two = crate::FrameScene {
            meshes: vec![instance(0, -0.8), instance(1, 0.0)],
            ..base.clone()
        };
        let three = crate::FrameScene {
            meshes: vec![instance(0, -0.8), instance(1, 0.0), instance(2, 0.8)],
            ..base.clone()
        };
        let mut renderer = FrameRenderer::new();
        assert_eq!(renderer.encode_counters(), EncodeCounters::default());

        renderer.render_offscreen(&device, &two).expect("first frame");
        let first = renderer.encode_counters();
        assert_eq!(first.instances, 2, "{first:?}");
        assert_eq!(first.unique_meshes, 1, "one mesh drawn twice: {first:?}");
        assert_eq!(first.unique_materials, 2, "{first:?}");
        let table = crate::texture_table::device_support(&device.device)
            .capacity()
            .is_some();
        let opaque = renderer.draw_counts().opaque;
        assert_eq!(
            opaque.material_batches,
            if table { 1 } else { 2 },
            "two materials, two batches off the shared table group: {opaque:?}"
        );
        let total = renderer.draw_counts().total();
        assert_eq!(first.draws, total.draws);
        assert_eq!(first.material_batches, total.material_batches);
        assert_eq!(first.material_changes, total.bind_group_switches[2]);
        let mesh_bytes = (4 * std::mem::size_of::<LabVertex>() + 6 * 4) as u64;
        assert!(
            first.mesh_upload_bytes >= mesh_bytes,
            "the mesh uploads on its first frame: {first:?}"
        );
        assert!(first.upload_bytes >= first.texture_upload_bytes + first.mesh_upload_bytes);
        assert_eq!(first.overrides.plain, 2);

        renderer.render_offscreen(&device, &two).expect("steady frame");
        let steady = renderer.encode_counters();
        assert_eq!(
            steady.mesh_upload_bytes, 0,
            "a cached mesh uploads nothing: {steady:?}"
        );
        assert_eq!(
            (steady.instances, steady.unique_meshes, steady.unique_materials),
            (2, 1, 2)
        );

        renderer
            .render_offscreen(&device, &three)
            .expect("new material frame");
        let fresh = renderer.encode_counters();
        assert_eq!(
            (fresh.instances, fresh.unique_meshes, fresh.unique_materials),
            (3, 1, 3),
            "{fresh:?}"
        );
        let texel_bytes = u64::from(TEXTURE_SIDE * TEXTURE_SIDE * 4);
        assert!(
            fresh.texture_upload_bytes >= steady.texture_upload_bytes + texel_bytes,
            "the new albedo's bytes land on its first frame: {fresh:?} vs {steady:?}"
        );
        assert_eq!(fresh.mesh_upload_bytes, 0, "{fresh:?}");

        renderer.render_offscreen(&device, &three).expect("steady again");
        let settled = renderer.encode_counters();
        assert!(
            settled.texture_upload_bytes < fresh.texture_upload_bytes,
            "the texture uploads once: {settled:?} vs {fresh:?}"
        );

        renderer.set_render_overrides([
            (101, RenderOverride::tinted([1.0, 0.3, 0.3, 1.0])),
            (102, RenderOverride::ghost(0.5)),
        ]);
        renderer
            .render_offscreen(&device, &three)
            .expect("override frame");
        let overrides = renderer.encode_counters().overrides;
        assert_eq!(
            (overrides.plain, overrides.tinted, overrides.ghost),
            (1, 1, 1),
            "{overrides:?}"
        );
    }
}
