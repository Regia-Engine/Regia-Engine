// SPDX-License-Identifier: MPL-2.0
//! Cumulative CPU upload counters of one [`FrameRenderer`] ([`FrameRenderer::upload_stats`]).
//!
//! Each counted scope takes a mark (a clock reading and this thread's counted upload bytes,
//! `frame_stats::local_upload_bytes`) when it starts and adds the difference when it ends, so a
//! renderer's totals hold only the uploads it made on the thread running it. Reading the totals
//! copies a struct: no GPU wait, no queue call, no change to upload order.

use std::time::Instant;

use super::FrameRenderer;

/// Cumulative upload work of one [`FrameRenderer`] since it was created: bytes handed to the
/// GPU queue and the CPU time of the code that prepared and wrote them, per kind.
///
/// Take a copy before and after the work to measure and subtract with [`Self::since`]:
///
/// ```no_run
/// # fn frame(renderer: &mut regia_render::FrameRenderer) {
/// let before = renderer.upload_stats();
/// // ... render_into / render_offscreen / prepare_materials ...
/// let uploads = renderer.upload_stats().since(&before);
/// println!("{} texture bytes in {:.2} ms", uploads.texture_bytes, uploads.texture_upload_cpu_ms());
/// # }
/// ```
///
/// Scopes, and where they overlap:
///
/// - **Mesh**: copying a mesh's vertices and indices into the mesh arenas or its own buffers,
///   a mesh's second UV stream, and a counted mesh's LOD index list.
/// - **Material**: building a material entry the first time its key is drawn or prepared (or
///   again after eviction or a rebuild): its constants, its textures (the full RGBA8 mip
///   chain, cooked levels, or a streamed material's first-use levels) and its bind group.
///   [`Self::material_bytes`] counts every byte that build wrote, textures included.
/// - **Texture**: every texture byte a material build or the per-frame texture streaming pass
///   wrote. Material textures count in both [`Self::material_bytes`] and
///   [`Self::texture_bytes`]; [`Self::texture_upload_cpu_ns`] includes the whole time of the
///   material builds and streaming passes that wrote texture bytes, so it overlaps
///   [`Self::material_upload_cpu_ns`].
///
/// Not counted: per-frame uniforms and instance data, parameter rewrites of a resident material,
/// video and other dynamic texture writes, the renderer's own start-up tables, and
/// [`crate::UploadQueue`] (a separate render-plugin resource the renderer does not own; it has
/// its own [`crate::UploadStats`]). CPU times are wall-clock nanoseconds on the calling thread;
/// GPU completion is not measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RendererUploadStats {
    /// Mesh uploads counted (each geometry copy, second UV stream or counted LOD index list).
    pub mesh_uploads: u64,
    /// Vertex and index bytes those uploads wrote.
    pub mesh_bytes: u64,
    /// CPU time of those uploads, nanoseconds.
    pub mesh_upload_cpu_ns: u64,
    /// Material entries built (first use, a rebuild, or a return after eviction).
    pub material_uploads: u64,
    /// Bytes those builds wrote: constants and textures.
    pub material_bytes: u64,
    /// CPU time of those builds, nanoseconds (mip filtering, copies, stream setup, bind group
    /// creation).
    pub material_upload_cpu_ns: u64,
    /// Texture bytes written by material builds and texture streaming.
    pub texture_bytes: u64,
    /// CPU time of the material builds and streaming passes that wrote texture bytes,
    /// nanoseconds (overlaps [`Self::material_upload_cpu_ns`]).
    pub texture_upload_cpu_ns: u64,
}

impl RendererUploadStats {
    /// The counts since `previous` (an earlier copy from the same renderer); a field that went
    /// down (a different renderer's copy) reads zero.
    #[must_use]
    pub fn since(&self, previous: &Self) -> Self {
        Self {
            mesh_uploads: self.mesh_uploads.saturating_sub(previous.mesh_uploads),
            mesh_bytes: self.mesh_bytes.saturating_sub(previous.mesh_bytes),
            mesh_upload_cpu_ns: self
                .mesh_upload_cpu_ns
                .saturating_sub(previous.mesh_upload_cpu_ns),
            material_uploads: self.material_uploads.saturating_sub(previous.material_uploads),
            material_bytes: self.material_bytes.saturating_sub(previous.material_bytes),
            material_upload_cpu_ns: self
                .material_upload_cpu_ns
                .saturating_sub(previous.material_upload_cpu_ns),
            texture_bytes: self.texture_bytes.saturating_sub(previous.texture_bytes),
            texture_upload_cpu_ns: self
                .texture_upload_cpu_ns
                .saturating_sub(previous.texture_upload_cpu_ns),
        }
    }

    /// [`Self::mesh_upload_cpu_ns`] in milliseconds.
    #[must_use]
    pub fn mesh_upload_cpu_ms(&self) -> f64 {
        ns_to_ms(self.mesh_upload_cpu_ns)
    }

    /// [`Self::material_upload_cpu_ns`] in milliseconds.
    #[must_use]
    pub fn material_upload_cpu_ms(&self) -> f64 {
        ns_to_ms(self.material_upload_cpu_ns)
    }

    /// [`Self::texture_upload_cpu_ns`] in milliseconds.
    #[must_use]
    pub fn texture_upload_cpu_ms(&self) -> f64 {
        ns_to_ms(self.texture_upload_cpu_ns)
    }

    /// Adds a mesh upload that started at `mark`.
    pub(crate) fn note_mesh(&mut self, mark: &UploadMark) {
        let (bytes, ns) = mark.elapsed();
        self.mesh_uploads = self.mesh_uploads.saturating_add(1);
        self.mesh_bytes = self.mesh_bytes.saturating_add(bytes[2]);
        self.mesh_upload_cpu_ns = self.mesh_upload_cpu_ns.saturating_add(ns);
    }

    /// Adds a material build that started at `mark`.
    pub(crate) fn note_material(&mut self, mark: &UploadMark) {
        let (bytes, ns) = mark.elapsed();
        self.material_uploads = self.material_uploads.saturating_add(1);
        self.material_bytes = self.material_bytes.saturating_add(bytes[0]);
        self.material_upload_cpu_ns = self.material_upload_cpu_ns.saturating_add(ns);
        self.note_texture_bytes(bytes[1], ns);
    }

    /// Adds a texture streaming pass that started at `mark`, if it wrote texture bytes.
    pub(crate) fn note_texture_pass(&mut self, mark: &UploadMark) {
        let (bytes, ns) = mark.elapsed();
        self.note_texture_bytes(bytes[1], ns);
    }

    fn note_texture_bytes(&mut self, bytes: u64, ns: u64) {
        if bytes > 0 {
            self.texture_bytes = self.texture_bytes.saturating_add(bytes);
            self.texture_upload_cpu_ns = self.texture_upload_cpu_ns.saturating_add(ns);
        }
    }
}

fn ns_to_ms(ns: u64) -> f64 {
    ns as f64 / 1.0e6
}

/// The start of a counted upload scope: the clock and this thread's counted upload bytes.
pub(crate) struct UploadMark {
    start: Instant,
    bytes: [u64; 3],
}

impl UploadMark {
    /// Marks now.
    pub(crate) fn now() -> Self {
        Self {
            start: Instant::now(),
            bytes: crate::frame_stats::local_upload_bytes(),
        }
    }

    /// `([all, texture, mesh] bytes, nanoseconds)` since the mark, on this thread.
    fn elapsed(&self) -> ([u64; 3], u64) {
        let now = crate::frame_stats::local_upload_bytes();
        let ns = u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        (
            [
                now[0].saturating_sub(self.bytes[0]),
                now[1].saturating_sub(self.bytes[1]),
                now[2].saturating_sub(self.bytes[2]),
            ],
            ns,
        )
    }
}

impl FrameRenderer {
    /// This renderer's cumulative upload counters ([`RendererUploadStats`]): mesh, material and
    /// texture bytes and the CPU time spent uploading them since the renderer was created.
    /// A copy of plain counters: reading it waits for nothing and changes no upload.
    #[must_use]
    pub fn upload_stats(&self) -> RendererUploadStats {
        self.upload_stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_subtracts_and_saturates() {
        let before = RendererUploadStats {
            mesh_uploads: 1,
            mesh_bytes: 100,
            texture_bytes: 50,
            ..Default::default()
        };
        let after = RendererUploadStats {
            mesh_uploads: 3,
            mesh_bytes: 400,
            texture_bytes: 40,
            material_bytes: 7,
            ..Default::default()
        };
        let delta = after.since(&before);
        assert_eq!(delta.mesh_uploads, 2);
        assert_eq!(delta.mesh_bytes, 300);
        assert_eq!(delta.texture_bytes, 0);
        assert_eq!(delta.material_bytes, 7);
        assert_eq!(after.since(&after), RendererUploadStats::default());
    }

    #[test]
    fn a_material_scope_counts_its_texture_bytes_twice_and_a_pass_without_bytes_nothing() {
        let mut stats = RendererUploadStats::default();
        let mark = UploadMark::now();
        crate::frame_stats::note_upload(64);
        crate::frame_stats::note_upload(1024);
        crate::frame_stats::note_texture_upload(1024);
        stats.note_material(&mark);
        assert_eq!(stats.material_uploads, 1);
        assert_eq!(stats.material_bytes, 1088);
        assert_eq!(stats.texture_bytes, 1024);
        assert_eq!(stats.texture_upload_cpu_ns, stats.material_upload_cpu_ns);
        let before = stats;
        stats.note_texture_pass(&UploadMark::now());
        assert_eq!(stats, before);
        let mark = UploadMark::now();
        crate::frame_stats::note_mesh_upload(96, 2);
        stats.note_mesh(&mark);
        assert_eq!((stats.mesh_uploads, stats.mesh_bytes), (1, 96));
    }
}
