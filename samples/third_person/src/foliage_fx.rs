// SPDX-License-Identifier: MIT-0
//! A row of shrubs in front of the start that the character brushes through (foliage contact,
//! `docs/specs/141-foliage-dynamics.md` § 6).
//!
//! Each shrub is five stems around its root, built in code as the exact rigid-stem modal model
//! (`regia_render::foliage_dynamics::contact::rigid_stem_plant`), so no cooked `.plantdyn.bin` is
//! needed. The mesh is a thin prism per stem plus leaf cards, every vertex bound to its stem's bone
//! (`bind_plant_mesh`), so the run time's palette bends it. The row stands across the walk from the
//! player start (x = −4, facing −Z): the path at x = −4 runs between two shrubs whose roots are
//! [`ROW_SPACING`] / 2 to either side, so the character's capsule parts their inner stems and
//! they spring back after it has passed. Nothing in the sample attaches a foliage component to the
//! character: `regia_framework`'s `FoliageContactPlugin` makes every character and moving body a
//! pusher.
//!
//! Agent-visible through `foliage.contacts` and `foliage.dynamics` (entities named `shrub-<n>`;
//! see `book/agents/third-person-demo.md`).

use std::sync::Arc;

use regia::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_render::foliage_dynamics::contact::{RigidStem, rigid_stem_plant};
use regia_render::foliage_dynamics::system::bind_plant_mesh;
use regia_render::foliage_dynamics::{FoliageDynamics, FoliagePlantModel, PlantDynamics, VertexBinding};
use regia_render::{CpuMaterial, CpuMesh, LabVertex, MeshRenderer};
use regia_scene::{GlobalTransform, Transform};

/// How many shrubs stand in the row.
pub const SHRUBS: usize = 5;
/// The row's z (across the walk from the start at z = 0, 3.5 m ahead).
pub const ROW_Z: f32 = -3.5;
/// The first shrub's x; the row runs along +x.
pub const ROW_START_X: f32 = -5.35;
/// Distance between neighbouring roots: the start's x = −4 is midway between shrubs 1 and 2.
pub const ROW_SPACING: f32 = 0.9;
/// The ground's top face (the level's ground box is 0.25 m half-height at the origin).
pub const GROUND_TOP: f32 = 0.25;
/// Stems per shrub.
const STEMS: usize = 5;
/// Stem height above the root, metres.
const STEM_HEIGHT: f32 = 0.85;
/// How far a stem's tip leans out from the shrub's centre, metres.
const STEM_LEAN: f32 = 0.2;
/// Radius of the ring of stem roots, metres.
const ROOT_RING: f32 = 0.06;
/// Structural damping ratio of the stems (the spec's field range for woody plants is 0.03-0.15).
const DAMPING: f32 = 0.12;
/// The joint's bend limit, radians.
const ALPHA_MAX: f32 = 1.2;

/// Marks a shrub of the row; `index` counts along +x from 0.
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[reflect(Component, Default)]
pub struct Shrub {
    /// Position in the row, 0 at [`ROW_START_X`].
    pub index: u8,
}

/// The root of shrub `index`, world space.
#[must_use]
pub fn shrub_root(index: usize) -> Vec3 {
    Vec3::new(ROW_START_X + index as f32 * ROW_SPACING, GROUND_TOP, ROW_Z)
}

/// The five stems of a shrub, object space (root at the origin). `turn` rotates the ring so the
/// shrubs of the row do not all look the same.
#[must_use]
pub fn shrub_stems(turn: f32) -> Vec<RigidStem> {
    (0..STEMS)
        .map(|i| {
            let a = turn + std::f32::consts::TAU * i as f32 / STEMS as f32;
            let (s, c) = a.sin_cos();
            // A slightly different height per stem; stiffness and mass give about 2.3 Hz.
            let h = STEM_HEIGHT * (0.9 + 0.05 * (i % 3) as f32);
            RigidStem {
                root: [ROOT_RING * c, 0.0, ROOT_RING * s],
                tip: [(ROOT_RING + STEM_LEAN) * c, h, (ROOT_RING + STEM_LEAN) * s],
                radius_m: 0.012,
                mass_kg: 0.3,
                stiffness: 12.0,
            }
        })
        .collect()
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalized(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-9);
    [v[0] / l, v[1] / l, v[2] / l]
}

fn along(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [0, 1, 2].map(|j| a[j] + t * (b[j] - a[j]))
}

/// The shrub's mesh: a four-sided prism per stem and four leaf cards on its upper half, every
/// vertex bound to its stem's bone. Writes the binding into `model` and the skin attributes into
/// the mesh.
#[must_use]
pub fn shrub_mesh(model: &mut PlantDynamics, stems: &[RigidStem]) -> CpuMesh {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let mut binding = Vec::new();
    let mut push = |vertices: &mut Vec<LabVertex>, p: [f32; 3], n: [f32; 3], uv: [f32; 2], bone: usize| {
        vertices.push(LabVertex::from_pos_normal_uv(p, n, uv));
        binding.push(VertexBinding {
            bone: bone as u16,
            parent_weight: 0,
        });
    };
    for (i, s) in stems.iter().enumerate() {
        let d = normalized([s.tip[0] - s.root[0], s.tip[1] - s.root[1], s.tip[2] - s.root[2]]);
        let e1 = normalized(cross(d, [0.0, 0.0, 1.0]));
        let e2 = cross(d, e1);
        // The stem: four side quads.
        for (c, sn) in [(1.0f32, 0.0f32), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)] {
            let n = [0, 1, 2].map(|j| c * e1[j] + sn * e2[j]);
            let u = cross(d, n);
            let base = vertices.len() as u32;
            for (su, end, v) in [
                (-1.0f32, s.root, 0.0),
                (1.0, s.root, 0.0),
                (1.0, s.tip, 1.0),
                (-1.0, s.tip, 1.0),
            ] {
                let p = [0, 1, 2].map(|j| end[j] + s.radius_m * (n[j] + su * u[j]));
                push(&mut vertices, p, n, [0.5 * (su + 1.0), v], i);
            }
            indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        // Leaf cards: 0.22 × 0.14 m, turned a quarter around the stem each, from mid-stem up.
        for k in 0..4 {
            let t = 0.45 + 0.15 * k as f32;
            let centre = along(s.root, s.tip, t);
            let a = std::f32::consts::FRAC_PI_2 * k as f32 + 0.4 * i as f32;
            let (sa, ca) = a.sin_cos();
            let side = [0, 1, 2].map(|j| ca * e1[j] + sa * e2[j]);
            let n = cross(side, d);
            let base = vertices.len() as u32;
            for (x, y) in [(0.0f32, -0.07f32), (0.22, -0.07), (0.22, 0.07), (0.0, 0.07)] {
                let p = [0, 1, 2].map(|j| centre[j] + x * side[j] + y * d[j]);
                push(&mut vertices, p, n, [x / 0.22, 0.5 + y / 0.14], i);
            }
            indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    model.binding = binding;
    let mut mesh = CpuMesh { vertices, indices };
    bind_plant_mesh(&mut mesh, model);
    mesh
}

/// Spawns the row of [`SHRUBS`] shrubs (Startup, after the level).
pub fn setup(world: &mut World) {
    let material = Arc::new(CpuMaterial {
        base_color: [0.22, 0.48, 0.14, 1.0],
        metallic: 0.0,
        roughness: 0.85,
        double_sided: true,
        ..Default::default()
    });
    for index in 0..SHRUBS {
        let stems = shrub_stems(0.7 * index as f32);
        let mut model = rigid_stem_plant(&stems, DAMPING, ALPHA_MAX);
        let mesh = Arc::new(shrub_mesh(&mut model, &stems));
        let at = shrub_root(index);
        let name = format!("shrub-{index}");
        world.spawn((
            Transform::from_translation(at),
            GlobalTransform(Affine3A::from_translation(at)),
            MeshRenderer::new(mesh, Arc::clone(&material)),
            FoliageDynamics {
                plant: "plants/shrub.plantdyn.bin".into(),
                // Gameplay-relevant: the row keeps its tier ahead of distant plants.
                priority: 1.0,
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::new(model)),
            Shrub { index: index as u8 },
            Name::new(name.clone()),
            regia_scene::components::Name::new(name),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_walks_between_two_shrubs_and_brushes_their_inner_stems() {
        // The walk line x = −4 is midway between shrubs 1 and 2, every root stays outside the
        // character's capsule (r 0.3 m), and each of the two shrubs has a stem tip inside it.
        let path_x = -4.0f32;
        let (a, b) = (shrub_root(1).x, shrub_root(2).x);
        assert!((path_x - a - (b - path_x)).abs() < 1e-5, "{a} {b}");
        for index in [1usize, 2] {
            let root = shrub_root(index);
            let stems = shrub_stems(0.7 * index as f32);
            let roots_out = stems
                .iter()
                .all(|s| (root.x + s.root[0] - path_x).abs() > crate::character::CAPSULE_RADIUS);
            let tip_in = stems
                .iter()
                .any(|s| (root.x + s.tip[0] - path_x).abs() < crate::character::CAPSULE_RADIUS);
            assert!(roots_out, "shrub {index}: every root outside the capsule");
            assert!(tip_in, "shrub {index}: a stem tip in the capsule's path");
        }
    }

    #[test]
    fn the_shrub_mesh_binds_every_vertex_to_its_stem() {
        let stems = shrub_stems(0.0);
        let mut model = rigid_stem_plant(&stems, DAMPING, ALPHA_MAX);
        let mesh = shrub_mesh(&mut model, &stems);
        assert_eq!(model.binding.len(), mesh.vertices.len());
        // 4 stem sides + 4 leaf cards, 4 vertices each, per stem.
        assert_eq!(mesh.vertices.len(), STEMS * 8 * 4);
        assert_eq!(mesh.indices.len(), STEMS * 8 * 6);
        for (k, v) in mesh.vertices.iter().enumerate() {
            let bone = usize::from(model.binding[k].bone);
            assert_eq!(bone, k / 32, "vertex {k} belongs to stem {}", k / 32);
            assert_eq!(v.joints[0], bone as u32);
            assert_eq!(v.weights, [1.0, 0.0, 0.0, 0.0]);
        }
        assert_eq!(model.bones.len(), STEMS);
    }
}
