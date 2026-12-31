// SPDX-License-Identifier: MIT-0
//! `--foliage-dynamics` (spec 141, ADR-14802): the showcase adopts the foliage run time and stands a row of
//! dynamic shrubs at the camera's target, on the terrain.
//!
//! Off by default, so the shipped look and every existing run are unchanged. On, the app adds
//! `FoliageDynamicsPlugin` (wind, modal, bone, contact and bounds stages) and `regia_framework`'s
//! `FoliageContactPlugin` (every character and body is a pusher and every pusher tramples the grass, which adds
//! `GrassTramplePlugin`). The row is [`STAND_PLANTS`] shrubs of five stems each, built in code as the exact
//! rigid-stem modal model (`foliage_dynamics::contact::rigid_stem_plant`), so the scene needs no cooked
//! `.plantdyn.bin`. Every vertex is bound to its stem's bone, so the run time's palette bends the drawn mesh.
//!
//! Agent-visible through `foliage.dynamics`, `foliage.push`, `foliage.contacts` and `foliage.trample` (entities
//! carry [`StandShrub`] and are named `stand-<n>`; see `book/agents/foliage-dynamics.md`).

use std::sync::Arc;

use regia::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_render::foliage_dynamics::contact::{RigidStem, rigid_stem_plant};
use regia_render::foliage_dynamics::system::bind_plant_mesh;
use regia_render::foliage_dynamics::{FoliageDynamics, FoliagePlantModel, PlantDynamics, VertexBinding};
use regia_render::{CpuMaterial, CpuMesh, LabVertex, MeshRenderer};
use regia_scene::{GlobalTransform, Transform};

use crate::app::ShowcaseScene;

/// How many shrubs stand in the row.
pub const STAND_PLANTS: usize = 6;
/// Distance between neighboring roots along +X, meters.
pub const STAND_SPACING: f32 = 1.1;
/// Stems per shrub.
const STEMS: usize = 5;
/// Stem height above the root, meters.
pub const STEM_HEIGHT: f32 = 1.2;
/// How far a stem's tip leans out from the shrub's center, meters.
const STEM_LEAN: f32 = 0.25;
/// Radius of the ring of stem roots, meters.
const ROOT_RING: f32 = 0.07;
/// Structural damping ratio of the stems (the spec's field range for woody plants is 0.03-0.15).
const DAMPING: f32 = 0.1;
/// The joints' bend limit, radians.
const ALPHA_MAX: f32 = 1.2;

/// Marks a shrub of the stand; `index` counts along +X from 0.
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[reflect(Component, Default)]
pub struct StandShrub {
    /// Position in the row, 0 at the west end.
    pub index: u8,
}

/// The root of shrub `index`, world space: the row is centered on the camera's target and stands on `ground`
/// (world X, Z to height).
#[must_use]
pub fn stand_root(target: Vec3, index: usize, ground: impl Fn(f32, f32) -> f32) -> Vec3 {
    let x = target.x + (index as f32 - 0.5 * (STAND_PLANTS - 1) as f32) * STAND_SPACING;
    let z = target.z;
    Vec3::new(x, ground(x, z), z)
}

/// The five stems of a shrub, object space (root at the origin). `turn` rotates the ring so the shrubs of the row
/// differ.
#[must_use]
pub fn stand_stems(turn: f32) -> Vec<RigidStem> {
    (0..STEMS)
        .map(|i| {
            let a = turn + std::f32::consts::TAU * i as f32 / STEMS as f32;
            let (s, c) = a.sin_cos();
            let h = STEM_HEIGHT * (0.9 + 0.05 * (i % 3) as f32);
            RigidStem {
                root: [ROOT_RING * c, 0.0, ROOT_RING * s],
                tip: [(ROOT_RING + STEM_LEAN) * c, h, (ROOT_RING + STEM_LEAN) * s],
                radius_m: 0.014,
                mass_kg: 0.4,
                stiffness: 14.0,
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

/// The shrub's mesh: a four-sided prism per stem and four leaf cards on its upper half, every vertex bound to its
/// stem's bone. Writes the binding into `model` and the skin attributes into the mesh.
#[must_use]
pub fn stand_mesh(model: &mut PlantDynamics, stems: &[RigidStem]) -> CpuMesh {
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
        // Leaf cards: 0.3 × 0.18 m, turned a quarter around the stem each, from mid-stem up.
        for k in 0..4 {
            let t = 0.45 + 0.15 * k as f32;
            let center = [0, 1, 2].map(|j| s.root[j] + t * (s.tip[j] - s.root[j]));
            let a = std::f32::consts::FRAC_PI_2 * k as f32 + 0.4 * i as f32;
            let (sa, ca) = a.sin_cos();
            let side = [0, 1, 2].map(|j| ca * e1[j] + sa * e2[j]);
            let n = cross(side, d);
            let base = vertices.len() as u32;
            for (x, y) in [(0.0f32, -0.09f32), (0.3, -0.09), (0.3, 0.09), (0.0, 0.09)] {
                let p = [0, 1, 2].map(|j| center[j] + x * side[j] + y * d[j]);
                push(&mut vertices, p, n, [x / 0.3, 0.5 + y / 0.18], i);
            }
            indices.extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    model.binding = binding;
    let mut mesh = CpuMesh { vertices, indices };
    bind_plant_mesh(&mut mesh, model);
    mesh
}

/// Adds the foliage run time and the stand (the `--foliage-dynamics` half of `ShowcasePlugin::build`).
pub fn install(app: &mut App) {
    app.register_type::<StandShrub>();
    // A plugin added twice is ignored, so a host that already runs either keeps its own.
    app.add_plugins(regia_render::foliage_dynamics::FoliageDynamicsPlugin)
        .add_plugins(regia_framework::foliage_contact::FoliageContactPlugin);
    app.add_systems(Startup, spawn_stand);
}

/// Spawns the row of [`STAND_PLANTS`] shrubs at the manifest camera's target, on the terrain.
fn spawn_stand(mut commands: Commands, scene: Res<ShowcaseScene>) {
    let data = &scene.0;
    let cam = data.manifest.camera;
    let target = Vec3::new(cam.target.0, cam.target.1, cam.target.2);
    let material = Arc::new(CpuMaterial {
        base_color: [0.2, 0.42, 0.12, 1.0],
        metallic: 0.0,
        roughness: 0.85,
        double_sided: true,
        ..Default::default()
    });
    for index in 0..STAND_PLANTS {
        let stems = stand_stems(0.7 * index as f32);
        let mut model = rigid_stem_plant(&stems, DAMPING, ALPHA_MAX);
        let mesh = Arc::new(stand_mesh(&mut model, &stems));
        let at = stand_root(target, index, |x, z| data.map.sample_bilinear(x, z));
        let name = format!("stand-{index}");
        commands.spawn((
            Transform::from_translation(at),
            GlobalTransform(Affine3A::from_translation(at)),
            MeshRenderer::new(mesh, Arc::clone(&material)),
            FoliageDynamics {
                plant: "plants/stand-shrub.plantdyn.bin".into(),
                // Gameplay-relevant: the row keeps its tier ahead of the streamed field.
                priority: 1.0,
                ..FoliageDynamics::default()
            },
            FoliagePlantModel(Arc::new(model)),
            StandShrub { index: index as u8 },
            Name::new(name.clone()),
            regia_scene::components::Name::new(name),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_row_is_centered_on_the_target_and_on_the_ground() {
        let target = Vec3::new(10.0, 99.0, -4.0);
        let roots: Vec<Vec3> = (0..STAND_PLANTS)
            .map(|i| stand_root(target, i, |x, _| 0.5 * x))
            .collect();
        let mid = 0.5 * (roots[0].x + roots[STAND_PLANTS - 1].x);
        assert!((mid - target.x).abs() < 1e-4);
        for r in &roots {
            assert_eq!(r.z, target.z);
            assert!((r.y - 0.5 * r.x).abs() < 1e-5, "on the ground: {r}");
        }
    }

    #[test]
    fn the_stand_mesh_binds_every_vertex_to_its_stem() {
        let stems = stand_stems(0.3);
        let mut model = rigid_stem_plant(&stems, DAMPING, ALPHA_MAX);
        let mesh = stand_mesh(&mut model, &stems);
        assert_eq!(model.binding.len(), mesh.vertices.len());
        // Per stem: 4 side quads and 4 leaf cards of 4 vertices.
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
