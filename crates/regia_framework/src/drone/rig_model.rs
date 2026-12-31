// SPDX-License-Identifier: MPL-2.0
//! Draws an authored model on a multirotor (`client` feature, ADR-16992). [`super::rig`] holds
//! the naming contract.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_animation::AnimationClip;
use regia_app::prelude::*;
use regia_asset::{default_lod_screen_size, parse_lod_name};
use regia_core::math::{Mat3, Mat4, Vec3};
use regia_physics::multirotor::MultirotorController;
use regia_render::cooked_model::{CookedModelLodPart, CookedModelLods, CookedVertexSpace};
use regia_render::{CpuMaterial, CpuMesh, LabVertex, MeshLodChain, MeshLodLevel, MeshRenderer};
use regia_scene::Transform;
use regia_scene::components::{Name, Visibility};

use super::rig::{DroneArmClips, DroneArmState, DroneRig, DroneRigError, bind_drone_rotors, node_transform};
use super::{DroneRotorVisual, DroneVisualModel};

/// Entities created by [`attach_drone_rig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedDroneRig {
    /// Visual root: a child of the drone with [`DroneVisualModel`] and [`DroneRig`].
    pub model: Entity,
    /// Turning rotor entities with [`DroneRotorVisual`], in rotor order. Each is a child of its
    /// rotor node's entity, and the node's meshes and child nodes hang below it.
    pub rotors: Vec<Entity>,
}

/// One drawable: the node it hangs on, its mesh, material and levels of detail.
struct RigMesh {
    node: usize,
    mesh: Arc<CpuMesh>,
    material: Arc<CpuMaterial>,
    lods: Option<MeshLodChain>,
}

/// Replaces the visual model of `drone` with the authored `model`, bound by node name.
///
/// Load `model` with `regia_render::cooked_model::load_cooked_models_all_lods_with` and
/// `CookedModelLodsOptions::node_local`, so each mesh follows its node. `clips` are the model's
/// imported animation clips; pass an empty slice when it has none. The arms start in the
/// `deployed` pose. Nothing changes on an error: the previous model stays.
///
/// Nodes `<stem>_LOD<n>` of one stem draw as one mesh with a [`MeshLodChain`], at the importer's
/// default screen sizes, with the materials of the most detailed level.
///
/// # Errors
///
/// [`DroneRigError`], naming the node or clip.
pub fn attach_drone_rig(
    world: &mut World,
    drone: Entity,
    model: &CookedModelLods,
    clips: &[AnimationClip],
) -> Result<AttachedDroneRig, DroneRigError> {
    let _span = tracing::debug_span!("attach_drone_rig", nodes = model.nodes.len()).entered();
    let Some(controller) = world.get::<MultirotorController>(drone) else {
        return Err(DroneRigError::WrongEntity {
            entity: drone,
            expected: "a multirotor",
        });
    };
    let names: Vec<&str> = model.nodes.iter().map(|node| node.name.as_str()).collect();
    let bound = bind_drone_rotors(&names, controller.multirotor.config())?;
    let clips = DroneArmClips::from_clips(clips, &names)?;
    let bind = model
        .nodes
        .iter()
        .map(|node| node_transform(&node.name, node.local))
        .collect::<Result<Vec<Transform>, _>>()?;
    for rotor in &bound {
        let node = &model.nodes[rotor.node];
        if node.world.determinant() < 0.0 {
            return Err(DroneRigError::NodeTransform {
                node: node.name.clone(),
                reason: "it is mirrored, so the rotor would turn the wrong way",
            });
        }
    }
    let meshes = rig_meshes(model)?;

    let previous: Vec<(Entity, Visibility)> = world
        .query::<(Entity, &DroneVisualModel, &Visibility)>()
        .iter(world)
        .filter(|(_, visual, _)| visual.drone == drone)
        .map(|(entity, _, visibility)| (entity, *visibility))
        .collect();
    let visibility = previous.first().map_or(Visibility::Visible, |(_, v)| *v);
    for (entity, _) in previous {
        world.despawn(entity);
    }

    let root = world
        .spawn((
            Transform::default(),
            visibility,
            ChildOf(drone),
            DroneVisualModel { drone },
        ))
        .id();
    let mut nodes: Vec<Entity> = Vec::with_capacity(model.nodes.len());
    // Where a node's meshes and child nodes hang: the node, or its turning child for a rotor.
    let mut anchors: Vec<Entity> = Vec::with_capacity(model.nodes.len());
    let mut rotors = vec![Entity::PLACEHOLDER; bound.len()];
    for (index, (node, transform)) in model.nodes.iter().zip(&bind).enumerate() {
        let parent = node
            .parent
            .and_then(|parent| anchors.get(parent).copied())
            .unwrap_or(root);
        let entity = world
            .spawn((
                Name::new(node.name.as_str()),
                *transform,
                Visibility::Inherited,
                ChildOf(parent),
            ))
            .id();
        nodes.push(entity);
        let rotor = bound.iter().position(|rotor| rotor.node == index);
        anchors.push(rotor.map_or(entity, |rotor_index| {
            let turning = world
                .spawn((
                    Transform::default(),
                    Visibility::Inherited,
                    ChildOf(entity),
                    DroneRotorVisual {
                        drone,
                        rotor_index,
                        angle_rad: 0.0,
                    },
                ))
                .id();
            rotors[rotor_index] = turning;
            turning
        }));
    }
    for mesh in meshes {
        let mut entity = world.spawn((
            Transform::default(),
            Visibility::Inherited,
            ChildOf(anchors[mesh.node]),
            MeshRenderer::new(mesh.mesh, mesh.material),
        ));
        if let Some(lods) = mesh.lods {
            entity.insert(lods);
        }
    }
    world.entity_mut(root).insert(DroneRig {
        nodes,
        names: names.into_iter().map(str::to_owned).collect(),
        bind,
        clips,
        state: DroneArmState::Deployed,
    });
    if let Err(error) = super::rig::pose_drone_arms(world, root, DroneArmState::Deployed, 1.0) {
        // The clip validated, so only a sampled matrix can fail here; the bind pose stays.
        tracing::warn!(target: "regia_framework", code = error.code(), "drone rig: {error}");
    }
    Ok(AttachedDroneRig { model: root, rotors })
}

/// Levels of one authored chain: `(level, node)`, and whether any member has a `_LOD<n>` suffix.
struct Chain<'a> {
    stem: &'a str,
    tagged: bool,
    levels: Vec<(u32, usize)>,
}

/// The model's drawables. Nodes of one `_LOD<n>` stem merge into the most detailed one, as the
/// importer groups them: by stem across the whole file.
fn rig_meshes(model: &CookedModelLods) -> Result<Vec<RigMesh>, DroneRigError> {
    let mut parts: BTreeMap<usize, Vec<&CookedModelLodPart>> = BTreeMap::new();
    for part in &model.parts {
        let placed = part
            .node_index
            .filter(|_| part.vertex_space == CookedVertexSpace::Node);
        let Some(node) = placed else {
            return Err(DroneRigError::NodeMesh {
                node: part.node.clone(),
                reason: "its mesh is not in node space: load with `node_local`, without a skin",
            });
        };
        parts.entry(node).or_default().push(part);
    }
    let mut chains: Vec<Chain<'_>> = Vec::new();
    for &node in parts.keys() {
        let name = model.nodes[node].name.as_str();
        let (stem, level, tagged) =
            parse_lod_name(name).map_or((name, 0, false), |(stem, level)| (stem, level, true));
        let slot = chains.iter_mut().find(|chain| {
            chain.stem == stem
                && (tagged || chain.tagged)
                && chain.levels.iter().all(|(taken, _)| *taken != level)
        });
        match slot {
            Some(chain) => {
                chain.tagged |= tagged;
                chain.levels.push((level, node));
            }
            None => chains.push(Chain {
                stem,
                tagged,
                levels: vec![(level, node)],
            }),
        }
    }
    let mut out = Vec::new();
    for chain in &mut chains {
        chain.levels.sort_unstable();
        let owner = chain.levels[0].1;
        for &(_, node) in &chain.levels {
            if parts[&node].len() != parts[&owner].len() {
                return Err(DroneRigError::NodeMesh {
                    node: model.nodes[node].name.clone(),
                    reason: "it has a different number of primitives than the most detailed level",
                });
            }
        }
        for primitive in 0..parts[&owner].len() {
            out.push(rig_mesh(model, &parts, chain, owner, primitive));
        }
    }
    Ok(out)
}

/// Builds one primitive of `chain`, with every level's vertices in `owner`'s space.
fn rig_mesh(
    model: &CookedModelLods,
    parts: &BTreeMap<usize, Vec<&CookedModelLodPart>>,
    chain: &Chain<'_>,
    owner: usize,
    primitive: usize,
) -> RigMesh {
    let finest = parts[&owner][primitive];
    let mut vertices = finest.vertices.clone();
    let mut levels: Vec<MeshLodLevel> = Vec::new();
    if chain.levels.len() == 1 {
        for (lod, range) in finest.index_lods.iter().enumerate() {
            if let Some(indices) = finest.lod_indices(lod) {
                levels.push(MeshLodLevel {
                    indices: Arc::new(indices.to_vec()),
                    screen_size: range.screen_relative_size,
                });
            }
        }
    } else {
        let to_owner = model.nodes[owner].world.inverse();
        for &(level, node) in &chain.levels {
            let part = parts[&node][primitive];
            let mut indices = part.lod_indices(0).unwrap_or(&part.indices).to_vec();
            if node != owner {
                let base = vertices.len() as u32;
                let matrix = to_owner * model.nodes[node].world;
                vertices.extend(part.vertices.iter().map(|vertex| moved(vertex, matrix)));
                if matrix.determinant() < 0.0 {
                    for triangle in indices.as_chunks_mut::<3>().0 {
                        triangle.swap(1, 2);
                    }
                }
                for index in &mut indices {
                    *index += base;
                }
            }
            levels.push(MeshLodLevel {
                indices: Arc::new(indices),
                screen_size: default_lod_screen_size(level),
            });
        }
    }
    if let Some(last) = levels.last_mut() {
        last.screen_size = 0.0;
    }
    let indices = levels
        .first()
        .map_or_else(|| finest.indices.clone(), |level| level.indices.as_ref().clone());
    let (bounds_center, bounds_radius) = bounding_sphere(&finest.vertices);
    RigMesh {
        node: owner,
        mesh: Arc::new(CpuMesh { vertices, indices }),
        material: Arc::new(model.materials.get(finest.material).cloned().unwrap_or_default()),
        lods: (levels.len() >= 2).then_some(MeshLodChain {
            levels,
            bounds_center,
            bounds_radius,
        }),
    }
}

/// `vertex` moved by `matrix`: normals by the inverse transpose, tangent sign flipped by a mirror.
fn moved(vertex: &LabVertex, matrix: Mat4) -> LabVertex {
    let linear = Mat3::from_mat4(matrix);
    let normal = (linear.inverse().transpose() * Vec3::from_array(vertex.normal)).normalize_or(Vec3::Y);
    let [x, y, z, w] = vertex.tangent;
    let tangent = (linear * Vec3::new(x, y, z)).normalize_or(Vec3::X);
    LabVertex {
        position: matrix
            .transform_point3(Vec3::from_array(vertex.position))
            .to_array(),
        normal: normal.to_array(),
        tangent: [
            tangent.x,
            tangent.y,
            tangent.z,
            if linear.determinant() < 0.0 { -w } else { w },
        ],
        ..*vertex
    }
}

/// Centre of the box around `vertices` and the farthest vertex from it.
fn bounding_sphere(vertices: &[LabVertex]) -> ([f32; 3], f32) {
    let points = || vertices.iter().map(|vertex| Vec3::from_array(vertex.position));
    let Some(first) = points().next() else {
        return ([0.0; 3], 0.0);
    };
    let (low, high) = points().fold((first, first), |(low, high), p| (low.min(p), high.max(p)));
    let center = (low + high) * 0.5;
    let radius = points().map(|p| p.distance(center)).fold(0.0, f32::max);
    (center.to_array(), radius)
}
