// SPDX-License-Identifier: MPL-2.0
//! The viewport's mesh-data show flags (Show ▸ Mesh data, `editor.set_viewport { mesh_normals,
//! mesh_tangents, mesh_vertices, mesh_pivots }`).
//!
//! For each selected entity, every [`MeshRenderer`] on it or on one of its model parts
//! ([`crate::mesh_source::MeshPart`]) draws its vertex data as world lines:
//!
//! - **Normals**: a line along each vertex normal (transformed by the inverse transpose of the
//!   mesh's world matrix, so non-uniform scale keeps them perpendicular to the surface).
//! - **Tangents**: a line along each vertex tangent (transformed by the world matrix).
//! - **Vertices**: a small three-axis cross on each vertex position.
//! - **Pivots**: the selected entity's local X, Y and Z axes from its origin.
//!
//! Line lengths follow each mesh's world-space radius, so a building and a pebble both read.
//! Vertices are drawn in their stored (bind) pose. A selection with more than
//! [`MAX_MESH_DATA_VERTICES`] vertices in total draws every `stride`-th vertex instead
//! ([`MeshDataOverlay::stride`]), which bounds the per-frame cost of a selected city block.

use regia_core::math::{Mat3, Mat4, Vec3};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::World;
use regia_render::{CpuMesh, MeshRenderer};
use std::sync::Arc;

use crate::mesh_source::{pick_owner, world_matrix};
use crate::selection::Selection;
use crate::theme::OverlayTokens;
use crate::views::ShowFlags;

/// Most vertices the mesh-data overlay draws per frame across the selection; a larger selection
/// draws an evenly spaced subset (every `stride`-th vertex of each mesh).
pub const MAX_MESH_DATA_VERTICES: usize = 8192;
/// Normal and tangent line length, as a fraction of the mesh's world radius.
const LINE_FRACTION: f32 = 0.08;
/// Half the size of a vertex cross, as a fraction of the mesh's world radius.
const CROSS_FRACTION: f32 = 0.01;
/// Pivot axis length, as a fraction of the largest selected mesh's world radius.
const PIVOT_FRACTION: f32 = 0.5;
/// Pivot axis length for a selected entity without meshes, in meters.
const PIVOT_DEFAULT: f32 = 0.5;
/// Shortest line drawn, in meters (degenerate and point-sized meshes).
const MIN_LENGTH: f32 = 0.002;

/// What the mesh-data overlay drew this frame.
#[derive(Debug, Clone, Default)]
pub struct MeshDataOverlay {
    /// World-space lines with their colors.
    pub segments: Vec<(Vec3, Vec3, egui::Color32)>,
    /// Vertices across the selected meshes.
    pub vertices: usize,
    /// Vertices drawn (at most [`MAX_MESH_DATA_VERTICES`]).
    pub drawn: usize,
    /// Vertex stride: 1 draws every vertex, `n` every `n`-th one (the selection passed the cap).
    pub stride: usize,
}

/// True when any mesh-data flag is on in `show`.
#[must_use]
pub fn any(show: &ShowFlags) -> bool {
    show.mesh_normals || show.mesh_tangents || show.mesh_vertices || show.mesh_pivots
}

/// The selection's mesh-data lines for the flags on in `show`, colored from `colors` (normals
/// `gizmo_z`, tangents `gizmo_x`, vertex crosses `selection_outline`, pivots `gizmo_x/y/z`).
/// Empty with every flag off or nothing selected.
#[must_use]
pub fn mesh_data_segments(world: &World, show: &ShowFlags, colors: &OverlayTokens) -> MeshDataOverlay {
    let mut overlay = MeshDataOverlay {
        stride: 1,
        ..MeshDataOverlay::default()
    };
    if !any(show) {
        return overlay;
    }
    let Some(selection) = world
        .get_resource::<Selection>()
        .filter(|s| !s.entities().is_empty())
    else {
        return overlay;
    };
    let _span = tracing::trace_span!(target: "regia_editor", "mesh_data_overlay").entered();
    let selected = selection.entities();
    let vertex_flags = show.mesh_normals || show.mesh_tangents || show.mesh_vertices;
    // Every renderer on a selected entity or on one of its model parts, with its world matrix.
    let meshes: Vec<(Entity, Arc<CpuMesh>, Mat4)> = world
        .try_query::<(Entity, &MeshRenderer)>()
        .map(|mut q| {
            q.iter(world)
                .filter_map(|(entity, renderer)| {
                    let owner = pick_owner(world, entity);
                    if !selected.contains(&owner) {
                        return None;
                    }
                    let model = world_matrix(world, entity)?;
                    Some((owner, Arc::clone(&renderer.mesh), model))
                })
                .collect()
        })
        .unwrap_or_default();
    overlay.vertices = meshes.iter().map(|(_, m, _)| m.vertices.len()).sum();
    overlay.stride = overlay.vertices.div_ceil(MAX_MESH_DATA_VERTICES).max(1);
    let per_vertex = usize::from(show.mesh_normals)
        + usize::from(show.mesh_tangents)
        + 3 * usize::from(show.mesh_vertices);
    let expected_verts = overlay
        .vertices
        .div_ceil(overlay.stride)
        .min(MAX_MESH_DATA_VERTICES);
    let pivot_segments = if show.mesh_pivots { selected.len() * 3 } else { 0 };
    overlay
        .segments
        .reserve(expected_verts * per_vertex + pivot_segments);
    let mut owner_radius: Vec<(Entity, f32)> = Vec::new();
    for (owner, mesh, model) in &meshes {
        let vertices = &mesh.vertices;
        let radius = world_radius(model, vertices.iter().map(|v| v.position), overlay.stride);
        if !vertices.is_empty() {
            match owner_radius.iter_mut().find(|(e, _)| e == owner) {
                Some((_, r)) => *r = r.max(radius),
                None => owner_radius.push((*owner, radius)),
            }
        }
        if !vertex_flags {
            continue;
        }
        let normal_matrix = show
            .mesh_normals
            .then(|| {
                let linear = Mat3::from_mat4(*model);
                let det = linear.determinant();
                (det.is_finite() && det.abs() > 1e-12).then(|| linear.inverse().transpose())
            })
            .flatten();
        let line = (radius * LINE_FRACTION).max(MIN_LENGTH);
        let cross = (radius * CROSS_FRACTION).max(MIN_LENGTH);
        for vertex in vertices.iter().step_by(overlay.stride) {
            if overlay.drawn >= MAX_MESH_DATA_VERTICES {
                break;
            }
            overlay.drawn += 1;
            let p = model.transform_point3(Vec3::from(vertex.position));
            if let Some(normal_matrix) = normal_matrix
                && let Some(n) = (normal_matrix * Vec3::from(vertex.normal)).try_normalize()
            {
                overlay.segments.push((p, p + n * line, colors.gizmo_z));
            }
            if show.mesh_tangents {
                let [x, y, z, _] = vertex.tangent;
                if let Some(t) = model.transform_vector3(Vec3::new(x, y, z)).try_normalize() {
                    overlay.segments.push((p, p + t * line, colors.gizmo_x));
                }
            }
            if show.mesh_vertices {
                for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
                    overlay
                        .segments
                        .push((p - axis * cross, p + axis * cross, colors.selection_outline));
                }
            }
        }
    }
    if show.mesh_pivots {
        for &entity in selected {
            let Some(model) = world_matrix(world, entity) else {
                continue;
            };
            let length = owner_radius
                .iter()
                .find(|(e, _)| *e == entity)
                .map_or(PIVOT_DEFAULT, |(_, r)| (r * PIVOT_FRACTION).max(MIN_LENGTH));
            let origin = model.transform_point3(Vec3::ZERO);
            for (axis, color) in [
                (Vec3::X, colors.gizmo_x),
                (Vec3::Y, colors.gizmo_y),
                (Vec3::Z, colors.gizmo_z),
            ] {
                let direction = model.transform_vector3(axis).try_normalize().unwrap_or(axis);
                overlay
                    .segments
                    .push((origin, origin + direction * length, color));
            }
        }
    }
    overlay
}

/// The world-space radius of a mesh around its sampled vertices' center (every `stride`-th
/// position), 0 for an empty mesh.
fn world_radius(model: &Mat4, positions: impl Iterator<Item = [f32; 3]>, stride: usize) -> f32 {
    let mut points = positions
        .step_by(stride.max(1))
        .take(MAX_MESH_DATA_VERTICES)
        .map(|p| model.transform_point3(Vec3::from(p)));
    let Some(first) = points.next() else {
        return 0.0;
    };
    let (min, max) = points.fold((first, first), |(min, max), p| (min.min(p), max.max(p)));
    (max - min).length() * 0.5
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::{Affine3A, Quat};
    use regia_render::{LabMaterial, LabVertex};
    use regia_scene::GlobalTransform;

    /// A grid of `count` vertices on the XY plane, normals +Z, tangents +X.
    fn plane(count: usize) -> Arc<CpuMesh> {
        let vertices = (0..count)
            .map(|i| {
                LabVertex::from_pos_normal_uv(
                    [(i % 100) as f32, (i / 100) as f32, 0.0],
                    [0.0, 0.0, 1.0],
                    [0.0; 2],
                )
            })
            .collect();
        Arc::new(CpuMesh {
            vertices,
            indices: Vec::new(),
        })
    }

    fn spawn(world: &mut World, mesh: Arc<CpuMesh>, at: Affine3A) -> Entity {
        world
            .spawn((
                MeshRenderer::new(mesh, Arc::new(LabMaterial::default())),
                GlobalTransform(at),
            ))
            .id()
    }

    fn select(world: &mut World, entities: &[Entity]) {
        let mut selection = Selection::default();
        selection.select_only(entities);
        world.insert_resource(selection);
    }

    fn colors() -> OverlayTokens {
        crate::theme::tokens(&World::new()).overlay
    }

    /// VPD-09: each mesh-data flag draws the selected mesh's data in world space (normals
    /// rotate with the entity), unselected meshes draw nothing, and model parts draw for their
    /// selected owner.
    #[test]
    fn mesh_data_flags_draw_the_selection() {
        let mut world = World::new();
        let turn = Affine3A::from_rotation_translation(
            Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
            Vec3::new(5.0, 0.0, 0.0),
        );
        let selected = spawn(&mut world, plane(4), turn);
        let _unselected = spawn(&mut world, plane(6), Affine3A::IDENTITY);
        let owner = world.spawn(GlobalTransform(Affine3A::IDENTITY)).id();
        let part = spawn(&mut world, plane(3), Affine3A::IDENTITY);
        world
            .entity_mut(part)
            .insert(crate::mesh_source::MeshPart { owner });
        let colors = colors();
        let off = ShowFlags::default();
        select(&mut world, &[selected]);
        assert!(
            mesh_data_segments(&world, &off, &colors).segments.is_empty(),
            "flags default off"
        );

        let normals = ShowFlags {
            mesh_normals: true,
            ..ShowFlags::default()
        };
        let drawn = mesh_data_segments(&world, &normals, &colors);
        assert_eq!((drawn.vertices, drawn.drawn, drawn.stride), (4, 4, 1));
        assert_eq!(
            drawn.segments.len(),
            4,
            "one normal per vertex, the unselected mesh draws none"
        );
        for (a, b, color) in &drawn.segments {
            let direction = (*b - *a).normalize();
            assert!(
                direction.abs_diff_eq(Vec3::X, 1e-4),
                "+Z turned 90 degrees about Y is +X: {direction}"
            );
            assert_eq!(*color, colors.gizmo_z);
        }

        let all = ShowFlags {
            mesh_normals: true,
            mesh_tangents: true,
            mesh_vertices: true,
            mesh_pivots: true,
            ..ShowFlags::default()
        };
        let drawn = mesh_data_segments(&world, &all, &colors);
        // Per vertex: a normal, a tangent and three cross arms; then three pivot axes.
        assert_eq!(drawn.segments.len(), 4 * 5 + 3);
        let tangent = drawn
            .segments
            .iter()
            .find(|s| s.2 == colors.gizmo_x)
            .expect("a tangent");
        assert!(
            (tangent.1 - tangent.0).normalize().abs_diff_eq(Vec3::NEG_Z, 1e-4),
            "+X turned is -Z"
        );
        let pivot_origin = drawn.segments.last().expect("pivot").0;
        assert!(pivot_origin.abs_diff_eq(Vec3::new(5.0, 0.0, 0.0), 1e-4));

        select(&mut world, &[owner]);
        let drawn = mesh_data_segments(&world, &normals, &colors);
        assert_eq!(drawn.vertices, 3, "the owner draws its model part");
    }

    /// VPD-09: a selection past [`MAX_MESH_DATA_VERTICES`] draws a strided subset under the cap.
    #[test]
    fn mesh_data_overlay_caps_large_meshes() {
        let mut world = World::new();
        let total = MAX_MESH_DATA_VERTICES * 3 + 5;
        let big = spawn(&mut world, plane(total), Affine3A::IDENTITY);
        select(&mut world, &[big]);
        let vertices = ShowFlags {
            mesh_vertices: true,
            ..ShowFlags::default()
        };
        let drawn = mesh_data_segments(&world, &vertices, &colors());
        assert_eq!(drawn.vertices, total);
        assert_eq!(drawn.stride, 4);
        assert!(drawn.drawn <= MAX_MESH_DATA_VERTICES && drawn.drawn > MAX_MESH_DATA_VERTICES / 2);
        assert_eq!(drawn.segments.len(), drawn.drawn * 3);
    }

    /// VPD-09: a singular (zero-scale) transform never panics, emits only finite endpoints, and
    /// skips normals while still drawing vertices and pivots.
    #[test]
    fn singular_transform_does_not_panic_and_still_draws_vertices_and_pivots() {
        let mut world = World::new();
        let flat = spawn(
            &mut world,
            plane(4),
            Affine3A::from_scale(Vec3::new(0.0, 1.0, 1.0)),
        );
        let collapsed = spawn(&mut world, plane(2), Affine3A::from_scale(Vec3::ZERO));
        select(&mut world, &[flat, collapsed]);
        let all = ShowFlags {
            mesh_normals: true,
            mesh_tangents: true,
            mesh_vertices: true,
            mesh_pivots: true,
            ..ShowFlags::default()
        };
        let drawn = mesh_data_segments(&world, &all, &colors());
        assert_eq!(drawn.vertices, 6);
        assert_eq!(drawn.drawn, 6);
        for (a, b, _) in &drawn.segments {
            assert!(
                a.is_finite() && b.is_finite(),
                "non-finite segment: {a:?} -> {b:?}"
            );
        }
        // 6 vertices * 3 cross arms + 2 entities * 3 pivot axes; no normals or zero-scaled tangents.
        assert_eq!(drawn.segments.len(), 6 * 3 + 2 * 3);
    }

    /// VPD-09: non-uniform scale transforms vertex normals by the inverse transpose so they stay
    /// perpendicular to the scaled surface.
    #[test]
    fn non_uniform_scale_transforms_normals_by_inverse_transpose() {
        let mut world = World::new();
        let diag = Vec3::new(1.0, 1.0, 0.0).normalize();
        let mesh = Arc::new(CpuMesh {
            vertices: vec![
                LabVertex::from_pos_normal_uv([0.0, 0.0, 0.0], diag.to_array(), [0.0; 2]),
                LabVertex::from_pos_normal_uv([1.0, -1.0, 0.0], diag.to_array(), [0.0; 2]),
            ],
            indices: Vec::new(),
        });
        let entity = spawn(&mut world, mesh, Affine3A::from_scale(Vec3::new(1.0, 2.0, 1.0)));
        select(&mut world, &[entity]);
        let normals = ShowFlags {
            mesh_normals: true,
            ..ShowFlags::default()
        };
        let drawn = mesh_data_segments(&world, &normals, &colors());
        assert_eq!(drawn.segments.len(), 2);
        let expected = Vec3::new(2.0, 1.0, 0.0).normalize();
        for (a, b, _) in &drawn.segments {
            let dir = (*b - *a).normalize();
            assert!(
                dir.abs_diff_eq(expected, 1e-4),
                "expected inverse-transpose normal {expected}, got {dir}"
            );
        }
    }

    /// VPD-09: a selected entity whose mesh has no vertices falls back to the default pivot length.
    #[test]
    fn empty_mesh_pivot_uses_default_length() {
        let mut world = World::new();
        let empty = Arc::new(CpuMesh {
            vertices: Vec::new(),
            indices: Vec::new(),
        });
        let entity = spawn(&mut world, empty, Affine3A::IDENTITY);
        select(&mut world, &[entity]);
        let pivots = ShowFlags {
            mesh_pivots: true,
            ..ShowFlags::default()
        };
        let drawn = mesh_data_segments(&world, &pivots, &colors());
        assert_eq!(drawn.segments.len(), 3);
        for (a, b, _) in &drawn.segments {
            let len = (*b - *a).length();
            assert!(
                (len - PIVOT_DEFAULT).abs() < 1e-4,
                "expected default pivot length {PIVOT_DEFAULT}, got {len}"
            );
        }
    }
}
