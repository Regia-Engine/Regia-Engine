// SPDX-License-Identifier: MPL-2.0
//! Which loaded asset a mesh's GPU upload belongs to, so the asset server's load-time table can
//! show the renderer's upload of a typed load (`book/agents/profiler.md` "Loads").
//!
//! A typed load hands the host plain CPU data; the renderer uploads it later, when it is first
//! drawn. [`link_mesh_upload`] names the asset a mesh's vertices came from; the mesh cache times
//! the upload of those vertices and reports it with [`regia_asset::load_times::note_upload`]. The
//! link is indexed by both the vertex storage (address and length) and the vertex content hash:
//! moving the mesh into an `Arc` hits by address in O(1), and cloning the mesh hits by content
//! hash even though the clone owns a new vertex slice. A link is consumed once across the
//! original and any clones and then forgotten; at most [`MAX_UPLOAD_LINKS`] wait, past that the
//! table is cleared.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use regia_asset::AssetId;

use crate::{LabMesh, LabVertex};

/// Most links waiting for their upload.
pub const MAX_UPLOAD_LINKS: usize = 16384;

type PtrKey = (usize, usize);
type ContentKey = ([u8; 32], usize);

struct LinkEntry {
    asset: AssetId,
    ptr_key: PtrKey,
    content_key: ContentKey,
}

#[derive(Default)]
struct LinkTable {
    next_id: u64,
    entries: HashMap<u64, LinkEntry>,
    by_ptr: HashMap<PtrKey, u64>,
    by_content: HashMap<ContentKey, VecDeque<u64>>,
}

impl LinkTable {
    fn clear(&mut self) {
        self.entries.clear();
        self.by_ptr.clear();
        self.by_content.clear();
    }

    fn remove_by_id(&mut self, id: u64) -> Option<LinkEntry> {
        let entry = self.entries.remove(&id)?;
        if self.by_ptr.get(&entry.ptr_key) == Some(&id) {
            self.by_ptr.remove(&entry.ptr_key);
        }
        if let Some(queue) = self.by_content.get_mut(&entry.content_key) {
            queue.retain(|&queued| queued != id);
            if queue.is_empty() {
                self.by_content.remove(&entry.content_key);
            }
        }
        Some(entry)
    }

    fn insert(&mut self, vertices: &[LabVertex], asset: AssetId) {
        let ptr_key = key(vertices);
        if let Some(old_id) = self.by_ptr.remove(&ptr_key) {
            self.remove_by_id(old_id);
        }
        if self.entries.len() >= MAX_UPLOAD_LINKS {
            // Links of meshes that were dropped or shared-uploaded are never taken; starting over
            // keeps new loads attributed instead of refusing them for the rest of the process.
            self.clear();
        }
        let ck = content_key(vertices);
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.entries.insert(
            id,
            LinkEntry {
                asset,
                ptr_key,
                content_key: ck,
            },
        );
        self.by_ptr.insert(ptr_key, id);
        self.by_content.entry(ck).or_default().push_back(id);
    }

    fn take(&mut self, vertices: &[LabVertex]) -> Option<AssetId> {
        let ptr_key = key(vertices);
        if let Some(&id) = self.by_ptr.get(&ptr_key) {
            return self.remove_by_id(id).map(|e| e.asset);
        }
        let ck = content_key(vertices);
        let id = {
            let queue = self.by_content.get_mut(&ck)?;
            let id = queue.pop_front()?;
            if queue.is_empty() {
                self.by_content.remove(&ck);
            }
            id
        };
        self.remove_by_id(id).map(|e| e.asset)
    }
}

static LINKS: Mutex<Option<LinkTable>> = Mutex::new(None);
/// Links waiting, read without the lock so a mesh upload with none waiting costs one load.
static WAITING: AtomicUsize = AtomicUsize::new(0);

fn key(vertices: &[LabVertex]) -> PtrKey {
    (vertices.as_ptr() as usize, vertices.len())
}

fn content_key(vertices: &[LabVertex]) -> ContentKey {
    let hash = blake3::hash(bytemuck::cast_slice(vertices));
    (*hash.as_bytes(), vertices.len())
}

fn links() -> std::sync::MutexGuard<'static, Option<LinkTable>> {
    // A poisoned lock only means a thread panicked while holding it; the map is still valid.
    LINKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Names `asset` as the load `vertices`' next GPU upload belongs to. Returns whether the link
/// was made (false for an empty vertex slice).
pub(crate) fn link_vertices_upload(vertices: &[LabVertex], asset: AssetId) -> bool {
    if vertices.is_empty() {
        return false;
    }
    let mut guard = links();
    let table = guard.get_or_insert_with(LinkTable::default);
    table.insert(vertices, asset);
    WAITING.store(table.entries.len(), Ordering::Relaxed);
    true
}

/// Names `asset` as the load `mesh`'s next GPU upload belongs to (its row in the server's
/// load-time table gains the upload time). A mesh without vertices is not linked. Returns
/// whether the link was made.
pub fn link_mesh_upload(mesh: &LabMesh, asset: AssetId) -> bool {
    link_vertices_upload(&mesh.vertices, asset)
}

/// The asset linked to `vertices`, forgetting the link so the upload is attributed once across
/// the original mesh and any clones.
pub(crate) fn take_mesh_link(vertices: &[LabVertex]) -> Option<AssetId> {
    if vertices.is_empty() || WAITING.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let mut guard = links();
    let table = guard.as_mut()?;
    let asset = table.take(vertices);
    WAITING.store(table.entries.len(), Ordering::Relaxed);
    asset
}

/// Reports the upload of `vertices` that started at `started` to the asset linked to them, if any.
pub(crate) fn note_mesh_uploaded(vertices: &[LabVertex], started: Instant) {
    if let Some(asset) = take_mesh_link(vertices) {
        let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        regia_asset::load_times::note_upload(asset, ns);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mesh(n: usize) -> LabMesh {
        LabMesh {
            vertices: vec![bytemuck::Zeroable::zeroed(); n],
            ..LabMesh::unskinned()
        }
    }

    #[test]
    fn a_link_follows_the_mesh_into_an_arc_and_is_used_once() {
        let asset = AssetId::new_random();
        let m = mesh(3);
        assert!(link_mesh_upload(&m, asset));
        let shared = std::sync::Arc::new(m);
        let copy = (*shared).clone();
        assert_eq!(take_mesh_link(&shared.vertices), Some(asset));
        assert_eq!(take_mesh_link(&shared.vertices), None, "used once");
        assert_eq!(
            take_mesh_link(&copy.vertices),
            None,
            "clone does not double-count after the original consumed the link"
        );
        assert!(!link_mesh_upload(&mesh(0), asset), "no vertices, nothing to key");
    }

    #[test]
    fn kib_render_upload_recovery_cloned_cooked_mesh_keeps_model_attribution_once() {
        let asset = AssetId::new_random();
        let mut original = LabMesh {
            vertices: vec![
                LabVertex::from_pos_normal_uv([0.1, 0.2, 0.3], [0.0, 0.0, 1.0], [0.0, 0.0]),
                LabVertex::from_pos_normal_uv([1.1, 0.2, 0.3], [0.0, 0.0, 1.0], [1.0, 0.0]),
                LabVertex::from_pos_normal_uv([0.1, 1.2, 0.3], [0.0, 0.0, 1.0], [0.0, 1.0]),
            ],
            indices: vec![0, 1, 2],
            ..LabMesh::unskinned()
        };
        assert!(link_mesh_upload(&original, asset));

        // A mutated mesh must not steal the link.
        let mut mutated = original.clone();
        mutated.vertices[0].position[0] = 99.0;
        assert_eq!(
            take_mesh_link(&mutated.vertices),
            None,
            "mutated geometry must not match"
        );

        // A clone has a new vertex slice address, yet must keep attribution and consume it once.
        let clone_a = original.clone();
        let clone_b = original.clone();
        assert_ne!(
            clone_a.vertices.as_ptr(),
            original.vertices.as_ptr(),
            "clone allocates a distinct vertex slice"
        );
        assert_eq!(
            take_mesh_link(&clone_a.vertices),
            Some(asset),
            "cloned cooked mesh must retain model upload attribution"
        );
        assert_eq!(
            take_mesh_link(&original.vertices),
            None,
            "original must not double-count after clone consumed the link"
        );
        assert_eq!(
            take_mesh_link(&clone_b.vertices),
            None,
            "second clone must not double-count"
        );

        // Producer-to-consumer: rendering a clone attributes the upload time to the model's LoadTime.
        original.vertices[1].position[2] = 0.75;
        let model_asset = AssetId::new_random();
        assert!(link_mesh_upload(&original, model_asset));
        let cloned_for_render = original.clone();
        let device = crate::device::test_device();
        let scene = crate::LabScene {
            width: 16,
            height: 16,
            eye: [0.0, 0.0, 3.0],
            target: [0.0, 0.0, 0.0],
            fov_y: 0.9,
            near: 0.1,
            far: 20.0,
            depth_prepass: false,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 12.0,
            ambient_lux: 5_000.0,
            double_sided: true,
            post: None,
            directional: crate::DirectionalLightUniform::new([0.0, 0.0, -1.0], [1.0; 3], 20_000.0),
            local_lights: Vec::new(),
            materials: vec![crate::LabMaterial::default()],
            meshes: vec![cloned_for_render],
        };
        let mut renderer = crate::FrameRenderer::new();
        renderer
            .render_offscreen(
                &device,
                &scene.as_frame_scene_with_quality(crate::FrameQuality::LAB),
            )
            .expect("render clone");
        let mut times = regia_asset::load_times::LoadTimes::default();
        let now = regia_asset::load_times::now_ns();
        times.record(regia_asset::load_times::LoadTime {
            id: model_asset,
            kind: "model",
            bytes: 128,
            read_ns: 1,
            decode_ns: 1,
            upload_ns: 0,
            source: "cache",
            ok: true,
            seq: 0,
            start_ns: now,
            end_ns: now,
            renderer_upload_ns: 0,
            uploaded_at_ns: 0,
        });
        assert!(
            times.apply_pending_uploads() >= 1,
            "rendering the cloned mesh must report an upload for the model"
        );
        let row = times.get(model_asset).expect("model row");
        assert!(
            row.uploaded_at_ns > 0,
            "model LoadTime row must gain upload attribution from the clone"
        );
    }
}
