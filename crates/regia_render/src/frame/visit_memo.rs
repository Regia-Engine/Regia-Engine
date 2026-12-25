// SPDX-License-Identifier: MPL-2.0
//! Once-per-frame cache visits of shared meshes and materials.
//!
//! The draw list visits the mesh cache and the material cache for every draw: it checks the
//! sizes and the content revision, packs the material's constants and compares them with what
//! the GPU holds. Many moving instances of one mesh repeat that check with the same input. The
//! memo records which data each key was visited with this frame, so the next draw of the same
//! key and the same data skips the visit.
//!
//! The scene borrows its vertices, indices and materials for the whole frame, so an equal
//! address and length inside one frame is the same, unchanged data. A key that comes back with
//! other data is visited again, as without the memo: the last visit of a key wins.
//!
//! A draw submitted with key 0 has no identity across frames, but inside the frame the same
//! borrowed data is the same mesh or material. Such draws take the key of the first one, so
//! they share one upload and one batch.

use super::culling::MeshBounds;
use super::settled::material_plain_flags;
use super::{FrameMesh, LOD_DITHER_NONE};
use crate::LabMaterial;
use crate::key_hash::KeyMap;

/// Direct-mapped L1 table size for repeated shared meshes (power of two).
const MESH_FAST_SLOTS: usize = 128;

/// Direct-mapped L1 table size for repeated shared materials (power of two).
const MATERIAL_FAST_SLOTS: usize = 16;

/// The data a mesh key was visited with. Addresses are compared, never read through.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct MeshVisit {
    vertices: (usize, usize),
    indices: (usize, usize),
    dithered: bool,
}

impl MeshVisit {
    /// What `mesh` borrows, or `None` when its entry cannot be shared or remembered: a skinned
    /// draw, or one without CPU vertices.
    fn of(mesh: &FrameMesh<'_>) -> Option<Self> {
        let rigid = mesh.joints.is_empty() && !mesh.vertices.is_empty() && !mesh.indices.is_empty();
        rigid.then_some(Self {
            vertices: (mesh.vertices.as_ptr() as usize, mesh.vertices.len()),
            indices: (mesh.indices.as_ptr() as usize, mesh.indices.len()),
            dithered: mesh.lod_dither != LOD_DITHER_NONE,
        })
    }
}

#[derive(Clone, Copy, Default)]
struct MeshMemoEntry {
    visit: MeshVisit,
    bounds: Option<MeshBounds>,
}

#[derive(Clone, Copy, Default)]
struct MeshFastSlot {
    key: u64,
    visit: MeshVisit,
    bounds: Option<MeshBounds>,
    filled: bool,
}

#[derive(Clone, Copy, Default)]
struct MaterialFastSlot {
    key: u64,
    address: usize,
    plain_flags: u8,
    filled: bool,
}

/// Outcome of checking whether a mesh was already visited with the same data this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum MeshVisitState {
    /// The caller must run `ensure_mesh` (first visit or changed data).
    NeedsVisit,
    /// Already visited this frame with the same borrowed data; carries the cached rest sphere.
    Seen(Option<MeshBounds>),
}

/// The mesh and material visits of the frame being built.
pub(super) struct VisitMemo {
    meshes: KeyMap<u64, MeshMemoEntry>,
    materials: KeyMap<u64, (usize, u8)>,
    mesh_fast: [MeshFastSlot; MESH_FAST_SLOTS],
    material_fast: [MaterialFastSlot; MATERIAL_FAST_SLOTS],
    /// The first key-0 draw of each borrowed mesh, with its second UV set.
    unkeyed_meshes: KeyMap<(MeshVisit, (usize, usize)), usize>,
    /// The first key-0 draw of each borrowed material.
    unkeyed_materials: KeyMap<usize, usize>,
}

impl Default for VisitMemo {
    fn default() -> Self {
        Self {
            meshes: KeyMap::default(),
            materials: KeyMap::default(),
            mesh_fast: [MeshFastSlot::default(); MESH_FAST_SLOTS],
            material_fast: [MaterialFastSlot::default(); MATERIAL_FAST_SLOTS],
            unkeyed_meshes: KeyMap::default(),
            unkeyed_materials: KeyMap::default(),
        }
    }
}

#[inline]
fn mesh_fast_index(key: u64) -> usize {
    ((key ^ (key >> 32)) as usize) & (MESH_FAST_SLOTS - 1)
}

#[inline]
fn material_fast_index(key: u64) -> usize {
    ((key ^ (key >> 32)) as usize) & (MATERIAL_FAST_SLOTS - 1)
}

impl VisitMemo {
    /// Forgets every visit and keeps the room. Call it before the frame's first visit.
    pub(super) fn begin_frame(&mut self) {
        self.meshes.clear();
        self.materials.clear();
        for slot in &mut self.mesh_fast {
            slot.filled = false;
        }
        for slot in &mut self.material_fast {
            slot.filled = false;
        }
        self.unkeyed_meshes.clear();
        self.unkeyed_materials.clear();
    }

    /// Compact oversized visit tables during the renderer's idle sweep.
    pub(super) fn trim(&mut self) {
        crate::runtime::trim_identity_table(&mut self.meshes);
        crate::runtime::trim_identity_table(&mut self.materials);
        crate::runtime::trim_identity_table(&mut self.unkeyed_meshes);
        crate::runtime::trim_identity_table(&mut self.unkeyed_materials);
    }

    /// Distinct mesh and material keys visited this frame.
    pub(super) fn visits(&self) -> usize {
        self.meshes.len() + self.materials.len()
    }

    /// The list index that names key-0 `mesh`, submitted at `index`: the first rigid draw of
    /// the frame that borrows the same vertices, indices and second UV set, or its own.
    pub(super) fn unkeyed_mesh(&mut self, index: usize, mesh: &FrameMesh<'_>) -> usize {
        let Some(visit) = MeshVisit::of(mesh) else {
            return index;
        };
        let uv1 = match mesh.uv1 {
            [] => (0, 0),
            uv1 => (uv1.as_ptr() as usize, uv1.len()),
        };
        *self.unkeyed_meshes.entry((visit, uv1)).or_insert(index)
    }

    /// The list index that names key-0 `material`, submitted at `index`: the first draw of the
    /// frame that borrows it.
    pub(super) fn unkeyed_material(&mut self, index: usize, material: &LabMaterial) -> usize {
        let address = std::ptr::from_ref(material) as usize;
        *self.unkeyed_materials.entry(address).or_insert(index)
    }

    /// Whether `mesh` still needs its cache visit this frame; records the visit and returns the
    /// cached rest-pose sphere on repeat draws of the same key and borrowed slices.
    ///
    /// Only a rigid draw with CPU vertices is remembered. A skinned draw marks the entry's
    /// bound differently from a rigid one, and a counted or resident draw has no data to
    /// compare, so both are always visited and the key's record is dropped.
    pub(super) fn visit_mesh_cached(&mut self, mesh: &FrameMesh<'_>) -> MeshVisitState {
        let key = mesh.mesh_key;
        let fast = &mut self.mesh_fast[mesh_fast_index(key)];
        let Some(visit) = MeshVisit::of(mesh) else {
            if fast.filled && fast.key == key {
                fast.filled = false;
            }
            self.meshes.remove(&key);
            return MeshVisitState::NeedsVisit;
        };
        if fast.filled && fast.key == key && fast.visit == visit {
            return MeshVisitState::Seen(fast.bounds);
        }
        if let Some(entry) = self.meshes.get(&key)
            && entry.visit == visit
        {
            *fast = MeshFastSlot {
                key,
                visit,
                bounds: entry.bounds,
                filled: true,
            };
            return MeshVisitState::Seen(entry.bounds);
        }
        self.meshes.insert(key, MeshMemoEntry { visit, bounds: None });
        *fast = MeshFastSlot {
            key,
            visit,
            bounds: None,
            filled: true,
        };
        MeshVisitState::NeedsVisit
    }

    /// Stores the rest-pose sphere discovered by `ensure_mesh` for `key`, so subsequent draws
    /// of the same mesh in this frame skip `FrameRenderer::meshes` lookups.
    pub(super) fn record_mesh_bounds(&mut self, key: u64, bounds: Option<MeshBounds>) {
        if let Some(entry) = self.meshes.get_mut(&key) {
            entry.bounds = bounds;
        }
        let fast = &mut self.mesh_fast[mesh_fast_index(key)];
        if fast.filled && fast.key == key {
            fast.bounds = bounds;
        }
    }

    /// Whether `mesh` still needs its cache visit this frame; records the visit.
    #[cfg(test)]
    pub(super) fn visit_mesh(&mut self, mesh: &FrameMesh<'_>) -> bool {
        matches!(self.visit_mesh_cached(mesh), MeshVisitState::NeedsVisit)
    }

    /// Whether `material` still needs its cache visit under `key` this frame; records the visit
    /// and returns `(needs_visit, plain_flags)`.
    pub(super) fn visit_material_cached(&mut self, key: u64, material: &LabMaterial) -> (bool, u8) {
        let address = std::ptr::from_ref(material) as usize;
        let fast = &mut self.material_fast[material_fast_index(key)];
        if fast.filled && fast.key == key && fast.address == address {
            return (false, fast.plain_flags);
        }
        if let Some(&(prev_addr, flags)) = self.materials.get(&key)
            && prev_addr == address
        {
            *fast = MaterialFastSlot {
                key,
                address,
                plain_flags: flags,
                filled: true,
            };
            return (false, flags);
        }
        let flags = material_plain_flags(material, false);
        self.materials.insert(key, (address, flags));
        *fast = MaterialFastSlot {
            key,
            address,
            plain_flags: flags,
            filled: true,
        };
        (true, flags)
    }

    /// Whether `material` still needs its cache visit under `key` this frame; records the visit.
    #[cfg(test)]
    pub(super) fn visit_material(&mut self, key: u64, material: &LabMaterial) -> bool {
        self.visit_material_cached(key, material).0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JointMatrix, LabVertex, ShadowCast};

    fn mesh<'a>(
        key: u64,
        vertices: &'a [LabVertex],
        indices: &'a [u32],
        material: &'a LabMaterial,
        joints: &'a [JointMatrix],
    ) -> FrameMesh<'a> {
        FrameMesh {
            is_static: false,
            mesh_key: key,
            material_key: key,
            object_key: 1,
            vertices,
            indices,
            material,
            model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
            joints,
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: LOD_DITHER_NONE,
        }
    }

    fn vertices(count: usize) -> Vec<LabVertex> {
        vec![LabVertex::from_pos_normal_uv([0.0; 3], [0.0, 1.0, 0.0], [0.0; 2]); count]
    }

    #[test]
    fn idle_sweep_trims_visit_maps_without_forgetting_this_frame() {
        let mut renderer = crate::FrameRenderer::new();
        let material = LabMaterial::default();
        for key in 1..8193 {
            assert!(renderer.visit_memo.visit_material(key, &material));
        }
        renderer.visit_memo.begin_frame();
        assert!(renderer.visit_memo.visit_material(7, &material));
        renderer.evict(256, false);
        assert!(!renderer.visit_memo.visit_material(7, &material));
        assert!(renderer.visit_memo.materials.capacity() <= 256);
    }

    /// Instances of one mesh visit the cache once a frame, and again the next frame.
    #[test]
    fn a_shared_mesh_is_visited_once_a_frame() {
        let (verts, indices, material) = (vertices(3), [0u32, 1, 2], LabMaterial::default());
        let mut memo = VisitMemo::default();
        let bounds = Some(MeshBounds {
            center: [1.0, 2.0, 3.0],
            radius: 4.0,
        });
        for _ in 0..2 {
            memo.begin_frame();
            let mut draw = mesh(7, &verts, &indices, &material, &[]);
            assert_eq!(memo.visit_mesh_cached(&draw), MeshVisitState::NeedsVisit);
            memo.record_mesh_bounds(7, bounds);
            draw.model[3][0] = 4.0;
            draw.object_key = 2;
            assert_eq!(
                memo.visit_mesh_cached(&draw),
                MeshVisitState::Seen(bounds),
                "a moved instance reuses the frame's cached bounds"
            );
            assert_eq!(memo.visits(), 1);
        }
    }

    /// Two meshes submitted under one key are both visited, every time they alternate.
    #[test]
    fn one_key_with_other_data_is_visited_again() {
        let (a, b, indices) = (vertices(3), vertices(3), [0u32, 1, 2]);
        let material = LabMaterial::default();
        let mut memo = VisitMemo::default();
        for _ in 0..2 {
            assert!(memo.visit_mesh(&mesh(7, &a, &indices, &material, &[])));
            assert!(memo.visit_mesh(&mesh(7, &b, &indices, &material, &[])));
        }
        assert!(memo.visit_mesh(&mesh(7, &b[..2], &indices, &material, &[])));
        assert!(memo.visit_mesh(&mesh(7, &b[..2], &indices[..2], &material, &[])));
    }

    /// A skinned draw is always visited, and the rigid draw after it as well.
    #[test]
    fn a_skinned_draw_drops_the_record() {
        let (verts, indices, material) = (vertices(3), [0u32, 1, 2], LabMaterial::default());
        let joints = [JointMatrix::identity(); 2];
        let mut memo = VisitMemo::default();
        assert!(memo.visit_mesh(&mesh(7, &verts, &indices, &material, &[])));
        assert!(memo.visit_mesh(&mesh(7, &verts, &indices, &material, &joints)));
        assert!(memo.visit_mesh(&mesh(7, &verts, &indices, &material, &joints)));
        assert!(memo.visit_mesh(&mesh(7, &verts, &indices, &material, &[])));
    }

    /// A draw without CPU data (a counted or resident mesh) is always visited.
    #[test]
    fn a_draw_without_cpu_data_is_always_visited() {
        let material = LabMaterial::default();
        let mut memo = VisitMemo::default();
        for _ in 0..2 {
            assert!(memo.visit_mesh(&mesh(7, &[], &[], &material, &[])));
        }
    }

    /// Key-0 draws of one borrowed mesh are named by the first of them, for one frame.
    #[test]
    fn unkeyed_draws_of_one_mesh_share_the_first_index() {
        let (a, b, indices) = (vertices(3), vertices(3), [0u32, 1, 2]);
        let (material, uv1) = (LabMaterial::default(), [[0.0f32; 2]; 3]);
        let joints = [JointMatrix::identity(); 2];
        let mut memo = VisitMemo::default();
        let first = mesh(0, &a, &indices, &material, &[]);
        assert_eq!(memo.unkeyed_mesh(4, &first), 4);
        assert_eq!(memo.unkeyed_mesh(5, &first), 4);
        let other = mesh(0, &b, &indices, &material, &[]);
        assert_eq!(
            memo.unkeyed_mesh(6, &other),
            6,
            "equal bytes elsewhere are not compared"
        );
        let mut faded = first;
        faded.lod_dither = 0.5;
        assert_eq!(
            memo.unkeyed_mesh(7, &faded),
            7,
            "a fade draws under its own entry"
        );
        let second_uv = FrameMesh { uv1: &uv1, ..first };
        assert_eq!(memo.unkeyed_mesh(8, &second_uv), 8);
        let skinned = mesh(0, &a, &indices, &material, &joints);
        assert_eq!(memo.unkeyed_mesh(9, &skinned), 9);
        assert_eq!(
            memo.unkeyed_mesh(10, &skinned),
            10,
            "a skinned draw keeps its own"
        );
        memo.begin_frame();
        assert_eq!(memo.unkeyed_mesh(11, &first), 11, "no identity across frames");
    }

    /// Key-0 draws of one borrowed material are named by the first of them, for one frame.
    #[test]
    fn unkeyed_draws_of_one_material_share_the_first_index() {
        let (a, b) = (LabMaterial::default(), LabMaterial::default());
        let mut memo = VisitMemo::default();
        assert_eq!(memo.unkeyed_material(2, &a), 2);
        assert_eq!(memo.unkeyed_material(3, &b), 3);
        assert_eq!(memo.unkeyed_material(4, &a), 2);
        memo.begin_frame();
        assert_eq!(memo.unkeyed_material(5, &a), 5);
    }

    /// A material is visited once per key and address, and caches its plain-opaque flags.
    #[test]
    fn a_shared_material_is_visited_once_a_frame() {
        let (a, mut b) = (LabMaterial::default(), LabMaterial::default());
        b.double_sided = true;
        let mut memo = VisitMemo::default();
        let (visit, flags_a) = memo.visit_material_cached(1, &a);
        assert!(visit);
        assert_eq!(memo.visit_material_cached(1, &a), (false, flags_a));
        let (visit, flags_b) = memo.visit_material_cached(2, &b);
        assert!(visit);
        assert_ne!(flags_a, flags_b);
        assert_eq!(memo.visit_material_cached(1, &b), (true, flags_b));
        assert_eq!(memo.visit_material_cached(1, &a), (true, flags_a));
        assert_eq!(memo.visits(), 2);
        memo.begin_frame();
        assert!(memo.visit_material(1, &a));
    }
}
