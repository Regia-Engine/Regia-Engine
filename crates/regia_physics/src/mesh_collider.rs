// SPDX-License-Identifier: MPL-2.0
//! Triangle-mesh colliders cooked from mesh assets (spec 15 § 2, ADR-10569; the "mesh-asset forms"
//! ADR-2250 listed as not built).
//!
//! [`ColliderShape::TriMesh`] takes raw vertices and triangles. This module builds one from what
//! the cook already wrote for drawing: a [`CookedMesh`] (LOD 0, the drawn surface) or a whole
//! imported model (every part's mesh, node transforms baked by the importer). For an entity,
//! [`MeshCollider`] names the mesh asset; the first frame the [`AssetServer`] can read it,
//! [`attach_mesh_colliders`] inserts the [`Collider`] and a [`MeshColliderStatus`].
//!
//! Opt-in, like [`crate::AuthoredCollision`]: nothing happens without the component, and an explicit
//! [`Collider`] on the entity wins. A triangle mesh is for static and kinematic bodies. On a dynamic
//! body the mesh becomes the convex hull of its vertices (`as_hull` in the status, with a warning);
//! a mesh too flat for a hull stays a triangle mesh, which the fixed step skips for a dynamic body.
//!
//! Deterministic: vertices and triangles keep the cooked order, parts follow the model's part
//! order, and the attach runs in the arrival order of [`MeshCollider`] (ADR-1347).

use regia_app::prelude::*;
use regia_asset::{
    AssetId, AssetLoadError, AssetServer, CookedMesh, CpuMesh, load_mesh_bytes, load_model_bytes,
};
use regia_core::math::Vec3;

use crate::components::{BodyKind, Collider, ColliderShape, RigidBody};
use crate::convex_decomposition::convex_hull_of_points;

/// The `model` sub-asset path of an imported glTF (its part list, `regia_asset::CookedModel`).
pub const MODEL_SUB_PATH: &str = "model";

/// Asks for a triangle-mesh collider built from a mesh asset: the first frame the [`AssetServer`]
/// can read it, the entity gets a [`Collider`] whose shape is [`ColliderShape::TriMesh`] over the
/// mesh's LOD 0 triangles ([`load_mesh_collider`]) and a [`MeshColliderStatus`]. Saved in levels and
/// prefabs.
///
/// `mesh` is a project-relative path or an asset id as text. A glTF (path or id) collides with every
/// part of its model; the id of one cooked mesh sub-asset (`<file>#mesh/<node>/primitive_<i>`'s id)
/// collides with that mesh alone.
///
/// # Example
///
/// ```
/// use regia_physics::{MeshCollider, RigidBody};
///
/// // A static rock whose drawn mesh is its collision.
/// let rock = (RigidBody::static_body(), MeshCollider::new("assets/props/rock.glb"));
/// assert_eq!(rock.1.mesh, "assets/props/rock.glb");
/// ```
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq, Eq)]
#[reflect(Component, Default)]
pub struct MeshCollider {
    /// The mesh asset: a project-relative path (`assets/props/rock.glb`, as in `MeshSource`) or its
    /// asset id as text.
    pub mesh: String,
}

impl MeshCollider {
    /// A collider from the mesh asset at `mesh`.
    #[must_use]
    pub fn new(mesh: impl Into<String>) -> Self {
        Self { mesh: mesh.into() }
    }
}

/// What [`MeshCollider`] did (inserted once per entity; never saved).
#[derive(Component, Debug, Clone, PartialEq, Eq)]
pub enum MeshColliderStatus {
    /// A [`Collider`] was inserted.
    Attached {
        /// Meshes merged into the collider (a model's parts, or 1).
        parts: usize,
        /// Vertices of the triangle mesh.
        vertices: usize,
        /// Triangles of the triangle mesh.
        triangles: usize,
        /// The body is dynamic, so the collider is the vertices' convex hull instead.
        as_hull: bool,
    },
    /// No collider was inserted.
    Failed {
        /// Stable lowercase code: `unknown_mesh`, `mesh_unreadable`, `mesh_corrupt`,
        /// `model_corrupt`, `mesh_no_triangles` or `mesh_invalid_shape`.
        code: String,
        /// What went wrong.
        message: String,
    },
}

/// The triangle mesh built from one or more meshes ([`trimesh_from_meshes`]).
#[derive(Debug, Clone, PartialEq)]
pub struct MeshTriangles {
    /// Vertices, in mesh order then vertex order.
    pub vertices: Vec<Vec3>,
    /// Triangles into [`Self::vertices`].
    pub indices: Vec<[u32; 3]>,
    /// Meshes merged.
    pub parts: usize,
}

/// Whether three triangle corners are finite and their edge cross product stays finite.
fn finite_triangle_corners(a: Vec3, b: Vec3, c: Vec3) -> bool {
    a.is_finite()
        && b.is_finite()
        && c.is_finite()
        && (b - a).is_finite()
        && (c - a).is_finite()
        && (b - a).cross(c - a).is_finite()
}

impl MeshTriangles {
    /// The triangles as a [`ColliderShape::TriMesh`].
    #[must_use]
    pub fn to_collider_shape(&self) -> ColliderShape {
        ColliderShape::TriMesh {
            vertices: self.vertices.clone(),
            indices: self.indices.clone(),
        }
    }

    /// Returns a copy containing only finite vertices referenced by at least one valid triangle,
    /// preserving original vertex and triangle order. `None` when no valid triangle remains.
    #[must_use]
    pub fn sanitized(&self) -> Option<Self> {
        let count = self.vertices.len();
        let mut used = vec![false; count];
        let mut kept: Vec<[u32; 3]> = Vec::new();
        for &[a, b, c] in &self.indices {
            if a == b || b == c || a == c {
                continue;
            }
            let (Some(&pa), Some(&pb), Some(&pc)) = (
                self.vertices.get(a as usize),
                self.vertices.get(b as usize),
                self.vertices.get(c as usize),
            ) else {
                continue;
            };
            if finite_triangle_corners(pa, pb, pc) {
                used[a as usize] = true;
                used[b as usize] = true;
                used[c as usize] = true;
                kept.push([a, b, c]);
            }
        }
        if kept.is_empty() {
            return None;
        }
        let mut vertices = Vec::new();
        let mut slot: Vec<u32> = vec![0; count];
        for (i, (&v, &u)) in self.vertices.iter().zip(&used).enumerate() {
            if u {
                slot[i] = u32::try_from(vertices.len()).ok()?;
                vertices.push(v);
            }
        }
        let indices = kept
            .into_iter()
            .map(|[a, b, c]| [slot[a as usize], slot[b as usize], slot[c as usize]])
            .collect();
        Some(Self {
            vertices,
            indices,
            parts: self.parts,
        })
    }
}

/// The triangles of `meshes` merged into one triangle mesh, indices shifted past the vertices of
/// the meshes before. Non-finite vertices and vertices not referenced by any surviving triangle are
/// left out of the buffer (the fixed step refuses a triangle mesh or hull with any non-finite
/// vertex, and orphaned vertices from dropped triangles must not skew dynamic hulls), preserving
/// original vertex order. Triangles with an index outside their mesh, a non-finite or overflowing
/// corner, or two equal indices are dropped. `None` when no triangle is left, or the merged mesh
/// would need more than `u32::MAX` vertices.
#[must_use]
pub fn trimesh_from_meshes(meshes: &[&CpuMesh]) -> Option<MeshTriangles> {
    let mut vertices: Vec<Vec3> = Vec::new();
    let mut indices: Vec<[u32; 3]> = Vec::new();
    for mesh in meshes {
        let count = mesh.positions.len();
        let mut used = vec![false; count];
        let mut kept: Vec<[u32; 3]> = Vec::new();
        for &[a, b, c] in mesh.indices.as_chunks::<3>().0 {
            if a == b || b == c || a == c {
                continue;
            }
            let (Some(&pa), Some(&pb), Some(&pc)) = (
                mesh.positions.get(a as usize),
                mesh.positions.get(b as usize),
                mesh.positions.get(c as usize),
            ) else {
                continue;
            };
            let (va, vb, vc) = (Vec3::from_array(pa), Vec3::from_array(pb), Vec3::from_array(pc));
            if finite_triangle_corners(va, vb, vc) {
                used[a as usize] = true;
                used[b as usize] = true;
                used[c as usize] = true;
                kept.push([a, b, c]);
            }
        }
        if kept.is_empty() {
            continue;
        }
        let used_count = used.iter().filter(|&&u| u).count();
        if u32::try_from(vertices.len() + used_count).is_err() {
            return None;
        }
        let mut slot: Vec<u32> = vec![0; count];
        for (i, (&p, &u)) in mesh.positions.iter().zip(&used).enumerate() {
            if u {
                slot[i] = u32::try_from(vertices.len()).ok()?;
                vertices.push(Vec3::from_array(p));
            }
        }
        for [a, b, c] in kept {
            indices.push([slot[a as usize], slot[b as usize], slot[c as usize]]);
        }
    }
    (!indices.is_empty()).then_some(MeshTriangles {
        vertices,
        indices,
        parts: meshes.len(),
    })
}

/// The LOD 0 triangles of a cooked mesh as a triangle mesh ([`trimesh_from_meshes`] of one mesh).
///
/// # Errors
///
/// `mesh_corrupt` when the cooked streams do not unpack, `mesh_no_triangles` when no usable
/// triangle is left.
pub fn trimesh_from_cooked_mesh(mesh: &CookedMesh) -> Result<MeshTriangles, (&'static str, String)> {
    let cpu = mesh.to_cpu_mesh().map_err(|e| ("mesh_corrupt", e.to_string()))?;
    trimesh_from_meshes(&[&cpu]).ok_or(("mesh_no_triangles", "the mesh has no usable triangle".to_string()))
}

/// Whether a load failed because the file is not there (not a corrupt one).
fn not_found(error: &AssetLoadError) -> bool {
    match error {
        AssetLoadError::NotFound(_) => true,
        AssetLoadError::Io(e) => e.kind() == std::io::ErrorKind::NotFound,
        AssetLoadError::Cooked(regia_asset::CookedIoError::Io(e)) => e.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

/// Reads the mesh asset `mesh` names (a path or an asset id) and builds its triangle mesh: every
/// part of a glTF's model, or the one cooked mesh the id names.
///
/// # Errors
///
/// A stable code and a message: `unknown_mesh` (no manifest entry for the path, or neither a model
/// nor a mesh under the id), `mesh_unreadable`, `mesh_corrupt`, `model_corrupt`,
/// `mesh_no_triangles`.
pub fn load_mesh_collider(
    server: &mut AssetServer,
    mesh: &str,
) -> Result<MeshTriangles, (&'static str, String)> {
    let id = match mesh.parse::<AssetId>() {
        Ok(id) => id,
        Err(_) => {
            let path = mesh.replace('\\', "/");
            server
                .id_for_path(&path)
                .ok_or_else(|| ("unknown_mesh", format!("no manifest entry for {path}")))?
        }
    };
    let mesh_ids = match server.read_cooked(AssetId::sub_asset(id, MODEL_SUB_PATH)) {
        Ok((bytes, _)) => {
            let (_, model) = load_model_bytes(&bytes).map_err(|e| ("model_corrupt", e.to_string()))?;
            model.parts.iter().map(|part| part.mesh).collect()
        }
        Err(e) if not_found(&e) => vec![id],
        Err(e) => return Err(("mesh_unreadable", e.to_string())),
    };
    let mut meshes = Vec::with_capacity(mesh_ids.len());
    for part in mesh_ids {
        let bytes = match server.read_cooked(part) {
            Ok((bytes, _)) => bytes,
            Err(e) if not_found(&e) => {
                return Err(("unknown_mesh", format!("{mesh}: no cooked model or mesh {part}")));
            }
            Err(e) => return Err(("mesh_unreadable", e.to_string())),
        };
        meshes.push(
            load_mesh_bytes(&bytes)
                .map_err(|e| ("mesh_corrupt", e.to_string()))?
                .mesh,
        );
    }
    let refs: Vec<&CpuMesh> = meshes.iter().collect();
    trimesh_from_meshes(&refs).ok_or(("mesh_no_triangles", format!("{mesh} has no usable triangle")))
}

/// The collider of a triangle mesh for a body: the triangle mesh, or with `dynamic` the convex hull
/// of its vertices when they enclose a volume (the second value is then `true`). Any non-finite or
/// unreferenced vertices in `triangles` are filtered out first so a stray non-finite entry never
/// voids the shape or misdiagnoses a dynamic mesh as flat.
#[must_use]
pub fn collider_from_triangles(triangles: &MeshTriangles, dynamic: bool) -> (Collider, bool) {
    let sanitized = triangles.sanitized();
    let usable = sanitized.as_ref().unwrap_or(triangles);
    let hull = dynamic
        .then(|| convex_hull_of_points(&usable.vertices, 0))
        .flatten();
    let (shape, as_hull) = match hull {
        Some(hull) => (hull.to_collider_shape(), true),
        None => (usable.to_collider_shape(), false),
    };
    (
        Collider {
            shape,
            ..Collider::default()
        },
        as_hull,
    )
}

/// Entities that asked for a mesh collider and have neither a collider nor a status yet.
type Pending = (Without<Collider>, Without<MeshColliderStatus>);

/// Inserts the [`Collider`] (and a [`MeshColliderStatus`]) on each new [`MeshCollider`] entity. Runs
/// in `PreUpdate`, so the collider reaches the body sync in the same frame's fixed step. Without an
/// [`AssetServer`] it waits. The list runs in the arrival order of [`MeshCollider`]
/// (`regia_ecs::spawn_order::SpawnOrder`), as [`crate::authored_collision::attach_authored_colliders`]
/// does, so the rapier insertion order does not follow entity ids (ADR-1347).
pub fn attach_mesh_colliders(
    pending: Query<(Entity, &MeshCollider, Option<&RigidBody>), Pending>,
    server: Option<ResMut<AssetServer>>,
    order: Option<Res<regia_ecs::spawn_order::SpawnOrder<MeshCollider>>>,
    mut commands: Commands,
) {
    let Some(mut server) = server else {
        return;
    };
    if pending.is_empty() {
        return;
    }
    let _span = tracing::info_span!("attach_mesh_colliders").entered();
    let mut list: Vec<_> = pending.iter().collect();
    list.sort_by_cached_key(|(entity, ..)| crate::step::spawn_key(order.as_deref(), *entity));
    for (entity, request, body) in list {
        let dynamic = body.is_some_and(|b| b.kind == BodyKind::Dynamic);
        let status = match load_mesh_collider(&mut server, &request.mesh) {
            Ok(triangles) => {
                let (collider, as_hull) = collider_from_triangles(&triangles, dynamic);
                if !crate::validate_shape(&collider.shape) {
                    let message = format!("{}: the mesh did not produce a valid physics shape", request.mesh);
                    tracing::warn!(
                        target: "regia_physics",
                        mesh = %request.mesh,
                        code = "mesh_invalid_shape",
                        "mesh collider: {message}"
                    );
                    MeshColliderStatus::Failed {
                        code: "mesh_invalid_shape".to_string(),
                        message,
                    }
                } else {
                    if as_hull {
                        tracing::warn!(
                            target: "regia_physics",
                            mesh = %request.mesh,
                            "a dynamic body cannot use a triangle mesh: the mesh collides as its convex hull"
                        );
                    }
                    commands.entity(entity).try_insert(collider);
                    MeshColliderStatus::Attached {
                        parts: triangles.parts,
                        vertices: triangles.vertices.len(),
                        triangles: triangles.indices.len(),
                        as_hull,
                    }
                }
            }
            Err((code, message)) => {
                tracing::warn!(target: "regia_physics", mesh = %request.mesh, code, "mesh collider: {message}");
                MeshColliderStatus::Failed {
                    code: code.to_string(),
                    message,
                }
            }
        };
        commands.entity(entity).try_insert(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad(y: f32) -> CpuMesh {
        CpuMesh {
            positions: vec![[-1.0, y, -1.0], [1.0, y, -1.0], [1.0, y, 1.0], [-1.0, y, 1.0]],
            indices: vec![0, 2, 1, 0, 3, 2],
            ..CpuMesh::default()
        }
    }

    #[test]
    fn meshes_merge_with_shifted_indices() {
        let (a, b) = (quad(0.0), quad(1.0));
        let merged = trimesh_from_meshes(&[&a, &b]).expect("triangles");
        assert_eq!(merged.parts, 2);
        assert_eq!(merged.vertices.len(), 8);
        assert_eq!(merged.indices, vec![[0, 2, 1], [0, 3, 2], [4, 6, 5], [4, 7, 6]]);
    }

    #[test]
    fn unusable_triangles_are_dropped() {
        let mut mesh = quad(0.0);
        mesh.indices = vec![0, 1, 9, 0, 0, 1, 0, 2, 1];
        mesh.positions.push([f32::NAN, 0.0, 0.0]);
        mesh.indices.extend([0, 1, 4]);
        let merged = trimesh_from_meshes(&[&mesh]).expect("one triangle is left");
        assert_eq!(merged.indices, vec![[0, 2, 1]]);
        mesh.indices = vec![0, 0, 1];
        assert_eq!(trimesh_from_meshes(&[&mesh]), None);
    }

    /// A non-finite vertex is not a triangle, and keeping it in the buffer voids the rest:
    /// `shape_params_valid` requires every vertex to be finite, so `shape_to_shared_shape` returns
    /// `None` and the fixed step builds no rapier collider. `attach_mesh_colliders` still records
    /// `MeshColliderStatus::Attached`. The same buffer is what `convex_hull_of_points` reads: one
    /// stray non-finite point makes the hull `None`, the dynamic path falls back to that triangle
    /// mesh, and the step then skips it (`as_hull` is false, reported as "too flat").
    #[test]
    fn a_non_finite_vertex_does_not_void_the_remaining_triangles() {
        let mut mesh = quad(0.0);
        mesh.positions.push([f32::NAN, 0.0, 0.0]);
        mesh.indices.extend([0, 1, 4]);
        let merged = trimesh_from_meshes(&[&mesh]).expect("the good triangles stay");
        assert_eq!(merged.indices, vec![[0, 2, 1], [0, 3, 2]]);
        assert!(
            merged.vertices.iter().all(|p| p.is_finite()),
            "a non-finite vertex left in the buffer makes the physics step refuse the whole shape"
        );
        let (collider, as_hull) = collider_from_triangles(&merged, false);
        assert!(!as_hull);
        assert!(
            crate::step::shape_to_shared_shape(&collider.shape).is_some(),
            "rapier must receive the remaining triangles"
        );

        let mut top = quad(1.0);
        top.positions.push([f32::INFINITY, 0.0, 0.0]);
        let slab = trimesh_from_meshes(&[&mesh, &top]).expect("the slab's triangles stay");
        assert!(
            slab.vertices.iter().all(|p| p.is_finite()),
            "a non-finite vertex on a later part voids the hull the same way"
        );
        let (collider, as_hull) = collider_from_triangles(&slab, true);
        assert!(
            as_hull,
            "one stray non-finite vertex must not collapse a volume to 'too flat'"
        );
        assert!(
            crate::step::shape_to_shared_shape(&collider.shape).is_some(),
            "the hull must reach rapier"
        );
    }

    #[test]
    fn a_dynamic_body_gets_the_hull_and_a_flat_mesh_stays_triangles() {
        let flat = trimesh_from_meshes(&[&quad(0.0)]).expect("triangles");
        let (collider, as_hull) = collider_from_triangles(&flat, true);
        assert!(!as_hull, "a flat mesh has no hull");
        assert!(matches!(collider.shape, ColliderShape::TriMesh { .. }));
        let (a, b) = (quad(0.0), quad(1.0));
        let slab = trimesh_from_meshes(&[&a, &b]).expect("triangles");
        let (collider, as_hull) = collider_from_triangles(&slab, true);
        assert!(as_hull);
        assert!(matches!(collider.shape, ColliderShape::ConvexHull { .. }));
        let (collider, as_hull) = collider_from_triangles(&slab, false);
        assert!(!as_hull);
        assert!(matches!(collider.shape, ColliderShape::TriMesh { .. }));
    }

    #[test]
    fn kib_collider_geometry_validation_mesh_collider_finite_and_referenced_vertices() {
        // Direct MeshTriangles with a stray non-finite vertex must still build a valid dynamic
        // hull (not fall back to a poisoned TriMesh with misleading as_hull = false).
        let (a, b) = (quad(0.0), quad(1.0));
        let mut slab = trimesh_from_meshes(&[&a, &b]).expect("triangles");
        slab.vertices.push(Vec3::new(f32::NAN, 0.0, 0.0));
        let (collider, as_hull) = collider_from_triangles(&slab, true);
        assert!(
            as_hull,
            "stray non-finite vertex must not misdiagnose a 3D mesh as flat"
        );
        assert!(
            crate::validate_shape(&collider.shape),
            "sanitized dynamic hull must pass physics shape validation"
        );
        let (static_collider, static_as_hull) = collider_from_triangles(&slab, false);
        assert!(!static_as_hull);
        assert!(
            crate::validate_shape(&static_collider.shape),
            "sanitized static trimesh must pass physics shape validation"
        );

        // An unreferenced finite vertex left behind by a dropped non-finite triangle must not
        // stay in the compacted vertex buffer or fabricate a volume on a dynamic body.
        let mut flat_plus_orphan = quad(0.0);
        flat_plus_orphan.positions.push([0.0, 5.0, 0.0]);
        flat_plus_orphan.positions.push([f32::NAN, 0.0, 0.0]);
        flat_plus_orphan.indices.extend([0, 4, 5]);
        let merged = trimesh_from_meshes(&[&flat_plus_orphan]).expect("good quad stays");
        assert_eq!(
            merged.vertices.len(),
            4,
            "vertex referenced only by a dropped NaN triangle must not remain"
        );
        let (_, orphan_hull) = collider_from_triangles(&merged, true);
        assert!(
            !orphan_hull,
            "a flat quad must stay flat when only a dropped NaN triangle reached off-plane"
        );
    }
}
