// SPDX-License-Identifier: MPL-2.0
//! Which loaded asset a mesh's GPU upload belongs to, so the asset server's load-time table can
//! show the renderer's upload of a typed load (`book/agents/profiler.md` "Loads").
//!
//! A typed load hands the host plain CPU data; the renderer uploads it later, when it is first
//! drawn. [`link_mesh_upload`] names the asset a mesh's vertices came from; the mesh cache times
//! the upload of those vertices and reports it with [`regia_asset::load_times::note_upload`]. The
//! link is keyed by the vertex storage (address and length): moving the mesh into an `Arc` keeps
//! it, a clone does not (the clone's upload is not reported). A link is used once and then
//! forgotten; at most [`MAX_UPLOAD_LINKS`] wait, past that the table is cleared.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use regia_asset::AssetId;

use crate::{LabMesh, LabVertex};

/// Most links waiting for their upload.
pub const MAX_UPLOAD_LINKS: usize = 16384;

static LINKS: Mutex<Option<HashMap<(usize, usize), AssetId>>> = Mutex::new(None);
/// Links waiting, read without the lock so a mesh upload with none waiting costs one load.
static WAITING: AtomicUsize = AtomicUsize::new(0);

fn key(vertices: &[LabVertex]) -> (usize, usize) {
    (vertices.as_ptr() as usize, vertices.len())
}

fn links() -> std::sync::MutexGuard<'static, Option<HashMap<(usize, usize), AssetId>>> {
    // A poisoned lock only means a thread panicked while holding it; the map is still valid.
    LINKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Names `asset` as the load `mesh`'s next GPU upload belongs to (its row in the server's
/// load-time table gains the upload time). A mesh without vertices is not linked. Returns
/// whether the link was made.
pub fn link_mesh_upload(mesh: &LabMesh, asset: AssetId) -> bool {
    if mesh.vertices.is_empty() {
        return false;
    }
    let mut guard = links();
    let map = guard.get_or_insert_with(HashMap::new);
    if map.len() >= MAX_UPLOAD_LINKS && !map.contains_key(&key(&mesh.vertices)) {
        // Links of meshes that were dropped or shared-uploaded are never taken; starting over keeps
        // new loads attributed instead of refusing them for the rest of the process.
        map.clear();
    }
    map.insert(key(&mesh.vertices), asset);
    WAITING.store(map.len(), Ordering::Relaxed);
    true
}

/// The asset linked to `vertices`, forgetting the link.
pub(crate) fn take_mesh_link(vertices: &[LabVertex]) -> Option<AssetId> {
    if vertices.is_empty() || WAITING.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let mut guard = links();
    let map = guard.as_mut()?;
    let asset = map.remove(&key(vertices));
    WAITING.store(map.len(), Ordering::Relaxed);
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
        assert_eq!(take_mesh_link(&copy.vertices), None, "a clone is another upload");
        assert_eq!(take_mesh_link(&shared.vertices), Some(asset));
        assert_eq!(take_mesh_link(&shared.vertices), None, "used once");
        assert!(!link_mesh_upload(&mesh(0), asset), "no vertices, nothing to key");
    }
}
