// SPDX-License-Identifier: MPL-2.0
//! Skins and morph targets as UsdSkel: a `SkelRoot` with its `Skeleton`, `SkelAnimation`s and meshes.

use std::collections::{BTreeMap, HashMap, HashSet};

use regia_core::glam::{DMat4, DQuat, DVec3};

use super::anim::{Clip, NodeTracks, target_count};
use super::geometry::{PrimData, SkelLink, write_mesh};
use super::notes::label;
use super::text::{
    IDENTITY, Matrix, open_prim, push_line, push_list, push_quat, push_tuple, unique_name, write_matrices,
    write_samples, write_tokens, write_value,
};
use super::{Stage, UsdaError};

/// A node's meshes, for the `SkelRoot` they are written in.
pub(super) struct Member {
    pub(super) node: usize,
    prims: Vec<PrimData>,
    /// The glTF name of each morph target.
    shapes: Vec<String>,
    /// Each morph target's weight when no animation runs.
    weights: Vec<f32>,
}

impl Member {
    pub(super) fn new(
        stage: &Stage<'_>,
        node: &gltf::Node<'_>,
        mesh: &gltf::Mesh<'_>,
        prims: Vec<PrimData>,
    ) -> Result<Self, UsdaError> {
        let count = target_count(mesh);
        if prims.iter().any(|prim| prim.morphs.len() != count) {
            return Err(invalid(
                "the primitives of a mesh do not have the same morph targets",
            ));
        }
        let weights = match node.weights().or_else(|| mesh.weights()) {
            Some(weights) if weights.len() == count => weights.to_vec(),
            Some(_) => return Err(invalid("a mesh does not have one weight per morph target")),
            None => vec![0.0; count],
        };
        let names = &stage.json["meshes"][mesh.index()]["extras"]["targetNames"];
        let shapes = (0..count)
            .map(|index| names[index].as_str().unwrap_or("").to_string())
            .collect();
        Ok(Self {
            node: node.index(),
            prims,
            shapes,
            weights,
        })
    }
}

/// Translation, rotation and scale, applied scale first.
#[derive(Clone, Copy, PartialEq)]
struct Pose {
    translation: DVec3,
    rotation: DQuat,
    scale: DVec3,
}

impl Pose {
    /// `self` applied after `inner`. A scale that differs per axis over a turned `inner` is a shear,
    /// which a pose cannot hold; the pose is then the closest one.
    fn then_inner(self, inner: Self) -> Self {
        Self {
            translation: self.translation + self.rotation * (self.scale * inner.translation),
            rotation: self.rotation * inner.rotation,
            scale: self.scale * inner.scale,
        }
    }

    fn shears(self, inner: Self) -> bool {
        let uneven = self.scale.x != self.scale.y || self.scale.y != self.scale.z;
        uneven && inner.rotation.w.abs() != 1.0
    }
}

/// The joints of a skin, parents first.
struct Skeleton {
    /// Each joint's path from its root joint.
    tokens: Vec<String>,
    /// The nodes from below the parent joint (or from the scene root) down to the joint.
    chains: Vec<Vec<usize>>,
    /// Each glTF joint number's place in `tokens`.
    places: Vec<usize>,
    binds: Vec<Matrix>,
    rests: Vec<Matrix>,
}

impl Skeleton {
    /// One still joint, for meshes that only blend shapes deform.
    fn still() -> Self {
        Self {
            tokens: vec!["root".to_string()],
            chains: vec![Vec::new()],
            places: Vec::new(),
            binds: vec![IDENTITY],
            rests: vec![IDENTITY],
        }
    }

    fn from_skin(stage: &mut Stage<'_>, skin: &gltf::Skin<'_>) -> Result<Self, UsdaError> {
        let subject = label("skin", skin.name(), skin.index());
        let joints: Vec<gltf::Node<'_>> = skin.joints().collect();
        let mut number_of = HashMap::new();
        for (number, joint) in joints.iter().enumerate() {
            if number_of.insert(joint.index(), number).is_some() {
                return Err(invalid("a skin lists a joint twice"));
            }
        }
        let mut below: Vec<Vec<usize>> = vec![Vec::new(); joints.len()];
        let mut roots = Vec::new();
        let mut chains = Vec::with_capacity(joints.len());
        for (number, joint) in joints.iter().enumerate() {
            let mut chain = vec![joint.index()];
            let mut at = joint.index();
            let parent = loop {
                let Some(parent) = stage.parents.get(&at) else {
                    break None;
                };
                if let Some(parent) = number_of.get(parent) {
                    break Some(*parent);
                }
                if chain.len() > stage.parents.len() {
                    return Err(invalid("the glTF node hierarchy has a cycle"));
                }
                chain.push(*parent);
                at = *parent;
            };
            chain.reverse();
            chains.push(chain);
            match parent {
                Some(parent) => below[parent].push(number),
                None => roots.push(number),
            }
        }

        let mut order = Vec::with_capacity(joints.len());
        let mut tokens: Vec<String> = Vec::with_capacity(joints.len());
        let mut used: HashMap<Option<usize>, HashSet<String>> = HashMap::new();
        let mut open: Vec<(usize, Option<usize>)> = roots.iter().rev().map(|root| (*root, None)).collect();
        while let Some((number, parent)) = open.pop() {
            let joint = &joints[number];
            let name = unique_name(
                joint.name().unwrap_or(""),
                &format!("Node{}", joint.index()),
                used.entry(parent).or_default(),
            );
            let place = tokens.len();
            tokens.push(match parent {
                Some(parent) => format!("{}/{name}", tokens[parent]),
                None => name,
            });
            order.push(number);
            open.extend(below[number].iter().rev().map(|child| (*child, Some(place))));
        }
        if order.len() != joints.len() {
            return Err(invalid("the glTF node hierarchy has a cycle"));
        }
        let mut places = vec![0; joints.len()];
        for (place, number) in order.iter().enumerate() {
            places[*number] = place;
        }

        let inverse_binds = match skin.inverse_bind_matrices() {
            Some(accessor) => {
                let rows = super::accessor::floats::<16>(&accessor, stage.buffers, "an inverse bind matrix")?;
                if rows.len() < joints.len() {
                    return Err(invalid("a skin has fewer inverse bind matrices than joints"));
                }
                rows
            }
            None => vec![DMat4::IDENTITY.as_mat4().to_cols_array(); joints.len()],
        };
        let mut worlds: Vec<DMat4> = Vec::with_capacity(joints.len());
        let mut skeleton = Self {
            tokens,
            chains: Vec::with_capacity(joints.len()),
            places,
            binds: Vec::with_capacity(joints.len()),
            rests: Vec::with_capacity(joints.len()),
        };
        for number in &order {
            let chain = std::mem::take(&mut chains[*number]);
            let local = chain
                .iter()
                .fold(DMat4::IDENTITY, |local, node| local * stage.node_matrix(*node));
            // A chain ends below its parent joint, whose place comes earlier in `order`.
            let parent = chain.first().and_then(|top| stage.parents.get(top));
            let world = match parent.and_then(|parent| number_of.get(parent)) {
                Some(parent) => worlds[skeleton.places[*parent]] * local,
                None => local,
            };
            let bind = DMat4::from_cols_array(&inverse_binds[*number].map(f64::from)).inverse();
            let bind = if bind.is_finite() {
                bind
            } else {
                stage.notes.add(
                    &subject,
                    &format!(
                        "the inverse bind matrix of joint {number} has no inverse; the joint's rest \
                         transform is its bind transform"
                    ),
                );
                world
            };
            skeleton.binds.push(narrow(&bind)?);
            skeleton.rests.push(narrow(&local)?);
            skeleton.chains.push(chain);
            worlds.push(world);
        }
        Ok(skeleton)
    }
}

/// Writes one `SkelRoot` directly below the stage root for every skin a written mesh uses.
///
/// glTF places a skinned mesh by its joints alone and ignores its node's transform, so the mesh does
/// not sit under its node.
pub(super) fn write_skins(
    stage: &mut Stage<'_>,
    skinned: BTreeMap<usize, Vec<Member>>,
    names: &BTreeMap<usize, String>,
) -> Result<(), UsdaError> {
    for skin in stage.document.skins() {
        let (Some(members), Some(name)) = (skinned.get(&skin.index()), names.get(&skin.index())) else {
            continue;
        };
        let skeleton = Skeleton::from_skin(stage, &skin)?;
        let subject = label("skin", skin.name(), skin.index());
        write_root(stage, 1, &format!("/World/{name}"), &subject, &skeleton, members)?;
    }
    Ok(())
}

/// Writes the `SkelRoot` of a mesh that only its morph targets deform, below its node.
pub(super) fn write_morphs(
    stage: &mut Stage<'_>,
    indent: usize,
    path: &str,
    member: Member,
) -> Result<(), UsdaError> {
    write_root(stage, indent, path, "", &Skeleton::still(), &[member])
}

fn write_root(
    stage: &mut Stage<'_>,
    indent: usize,
    path: &str,
    subject: &str,
    skeleton: &Skeleton,
    members: &[Member],
) -> Result<(), UsdaError> {
    let mut used: HashSet<String> = HashSet::from(["Skeleton".to_string()]);
    let mut shape_names = HashSet::new();
    let shapes: Vec<Vec<String>> = members
        .iter()
        .map(|member| {
            let names = member.shapes.iter().enumerate();
            names
                .map(|(index, name)| unique_name(name, &format!("target{index}"), &mut shape_names))
                .collect()
        })
        .collect();

    let mut clips: Vec<(Option<&Clip>, String)> = Vec::new();
    for clip in stage.clips.iter().filter(|clip| touches(clip, skeleton, members)) {
        let name = unique_name(&clip.name, &clip.fallback, &mut used);
        clips.push((Some(clip), name));
    }
    let first = stage.clips.first().map(|clip| clip.label.as_str());
    let plays = clips
        .first()
        .filter(|(clip, _)| clip.map(|clip| clip.label.as_str()) == first)
        .map(|(_, name)| name.clone());
    // Blend shape weights live in an animation only, so weights that hold still need one too.
    let still = members
        .iter()
        .any(|member| member.weights.iter().any(|weight| *weight != 0.0));
    let source = plays.or_else(|| {
        still.then(|| {
            let name = unique_name("Rest", "Rest", &mut used);
            clips.push((None, name.clone()));
            name
        })
    });

    let name = path.rsplit('/').next().unwrap_or(path);
    open_prim(&mut stage.out, indent, "SkelRoot", name, &[]);
    let inner = indent + 1;
    open_prim(&mut stage.out, inner, "Skeleton", "Skeleton", &["SkelBindingAPI"]);
    let out = &mut stage.out;
    write_tokens(out, inner + 1, "uniform token[] joints", &skeleton.tokens);
    let decl = "uniform matrix4d[] bindTransforms";
    write_matrices(out, inner + 1, decl, &skeleton.binds);
    let decl = "uniform matrix4d[] restTransforms";
    write_matrices(out, inner + 1, decl, &skeleton.rests);
    if let Some(source) = source {
        let line = format!("rel skel:animationSource = <{path}/{source}>");
        push_line(out, inner + 1, &line);
    }
    push_line(out, inner, "}");

    let tokens: Vec<&String> = shapes.iter().flatten().collect();
    for (clip, name) in &clips {
        open_prim(&mut stage.out, inner, "SkelAnimation", name, &[]);
        if let Some(clip) = clip {
            write_joint_tracks(stage, inner + 1, subject, clip, skeleton);
        }
        if !tokens.is_empty() {
            let out = &mut stage.out;
            write_tokens(out, inner + 1, "uniform token[] blendShapes", &tokens);
            write_weights(out, inner + 1, *clip, members);
        }
        push_line(&mut stage.out, inner, "}");
    }
    stage.posed.extend(skeleton.chains.iter().flatten());
    for (member, shapes) in members.iter().zip(&shapes) {
        if !shapes.is_empty() {
            stage.shaped.insert(member.node);
        }
        for prim in &member.prims {
            let joints = match prim.influences {
                0 => None,
                _ => Some(place_joints(prim, skeleton)?),
            };
            let name = unique_name(&prim.name_hint, "Mesh", &mut used);
            let material = stage.bind(prim.material);
            let link = SkelLink {
                skeleton: &format!("{path}/Skeleton"),
                joints,
                shapes,
            };
            write_mesh(
                &mut stage.out,
                inner,
                &format!("{path}/{name}"),
                prim,
                material.as_deref(),
                Some(&link),
            );
            stage.meshes += 1;
        }
    }
    push_line(&mut stage.out, indent, "}");
    Ok(())
}

fn touches(clip: &Clip, skeleton: &Skeleton, members: &[Member]) -> bool {
    moves_joints(clip, skeleton)
        || members.iter().any(|member| {
            let tracks = clip.tracks.get(&member.node);
            !member.shapes.is_empty() && tracks.is_some_and(|tracks| tracks.weights.is_some())
        })
}

fn moves_joints(clip: &Clip, skeleton: &Skeleton) -> bool {
    let mut nodes = skeleton.chains.iter().flatten();
    nodes.any(|node| {
        let tracks = clip.tracks.get(node);
        tracks.is_some_and(|tracks| tracks.transform().next().is_some())
    })
}

/// The influences of `prim` as places in the skeleton. An influence of weight 0 may name any joint.
fn place_joints(prim: &PrimData, skeleton: &Skeleton) -> Result<Vec<i32>, UsdaError> {
    prim.joints
        .iter()
        .zip(&prim.weights)
        .map(|(joint, weight)| {
            let number = usize::try_from(*joint).ok();
            match number.and_then(|number| skeleton.places.get(number)) {
                Some(place) => {
                    i32::try_from(*place).map_err(|_| invalid("a skin has too many joints for a USDA int"))
                }
                None if *weight == 0.0 => Ok(0),
                None => Err(invalid(&format!(
                    "{}: a joint number is outside its skin",
                    prim.label
                ))),
            }
        })
        .collect()
}

/// The joint part of a `SkelAnimation`: every joint's pose at every key of any joint.
///
/// UsdSkel stores all joints in each sample, so joints whose keys differ are interpolated to the
/// others' times.
fn write_joint_tracks(stage: &mut Stage<'_>, indent: usize, subject: &str, clip: &Clip, skeleton: &Skeleton) {
    if !moves_joints(clip, skeleton) {
        return;
    }
    let mut sheared = false;
    let mut pose_at = |time: Option<f32>| -> Vec<Pose> {
        let mut poses = Vec::with_capacity(skeleton.chains.len());
        for chain in &skeleton.chains {
            let mut pose: Option<Pose> = None;
            for node in chain {
                let inner = node_pose(stage, *node, time.map(|time| (clip.tracks.get(node), time)));
                pose = Some(match pose {
                    Some(outer) => {
                        sheared |= outer.shears(inner);
                        outer.then_inner(inner)
                    }
                    None => inner,
                });
            }
            poses.extend(pose);
        }
        poses
    };
    let rest = pose_at(None);
    let nodes = skeleton.chains.iter().flatten();
    let tracks = nodes.filter_map(|node| clip.tracks.get(node));
    let times = key_times(tracks.flat_map(NodeTracks::transform));
    let samples: Vec<(f32, Vec<Pose>)> = times
        .into_iter()
        .map(|time| (time, pose_at(Some(time))))
        .collect();
    if sheared {
        stage.notes.add(
            &clip.label,
            &format!(
                "{subject} has a turned joint under an uneven scale; a joint pose holds no shear, so it is \
                 the closest pose"
            ),
        );
    }

    let out = &mut stage.out;
    write_tokens(out, indent, "uniform token[] joints", &skeleton.tokens);
    type Part = fn(&Pose) -> Vec<f32>;
    type Push = fn(&mut String, &[f32]);
    let parts: [(&str, Part, Push); 3] = [
        (
            "float3[] translations",
            |pose| pose.translation.as_vec3().to_array().to_vec(),
            push_tuple,
        ),
        (
            "quatf[] rotations",
            |pose| pose.rotation.as_quat().to_array().to_vec(),
            push_quat,
        ),
        (
            "half3[] scales",
            |pose| pose.scale.as_vec3().to_array().to_vec(),
            push_tuple,
        ),
    ];
    for (decl, part, push) in parts {
        let row = |poses: &Vec<Pose>| poses.iter().map(part).collect::<Vec<_>>();
        let push_row = |out: &mut String, row: &Vec<Vec<f32>>| push_list(out, row, |out, v| push(out, v));
        let rest = row(&rest);
        let rows: Vec<_> = samples.iter().map(|(time, poses)| (*time, row(poses))).collect();
        write_value(out, indent, decl, |out| push_row(out, &rest));
        if rows.iter().any(|(_, row)| *row != rest) {
            write_samples(out, indent, decl, &rows, push_row);
        }
    }
}

/// A node's pose at rest, or with the clip's tracks at a time.
fn node_pose(stage: &Stage<'_>, node: usize, at: Option<(Option<&NodeTracks>, f32)>) -> Pose {
    let (mut translation, mut rotation, mut scale) = stage.node_parts(node);
    if let Some((Some(tracks), time)) = at {
        let value = |track: &Option<super::anim::Track>| track.as_ref().map(|track| track.at(time));
        if let Some(value) = value(&tracks.translation) {
            copy(&mut translation, &value);
        }
        if let Some(value) = value(&tracks.rotation) {
            copy(&mut rotation, &value);
        }
        if let Some(value) = value(&tracks.scale) {
            copy(&mut scale, &value);
        }
    }
    Pose {
        translation: DVec3::from_array(translation.map(f64::from)),
        rotation: DQuat::from_array(rotation.map(f64::from)),
        scale: DVec3::from_array(scale.map(f64::from)),
    }
}

fn copy<const N: usize>(into: &mut [f32; N], from: &[f32]) {
    for (into, from) in into.iter_mut().zip(from) {
        *into = *from;
    }
}

fn write_weights(out: &mut String, indent: usize, clip: Option<&Clip>, members: &[Member]) {
    let decl = "float[] blendShapeWeights";
    let push = |out: &mut String, row: &Vec<f32>| {
        push_list(out, row, |out, value| super::text::push_f32(out, *value));
    };
    let rest: Vec<f32> = members.iter().flat_map(|member| member.weights.clone()).collect();
    write_value(out, indent, decl, |out| push(out, &rest));
    let track = |member: &Member| clip?.tracks.get(&member.node)?.weights.as_ref();
    let rows: Vec<(f32, Vec<f32>)> = key_times(members.iter().filter_map(track))
        .into_iter()
        .map(|time| {
            let row = members.iter().flat_map(|member| match track(member) {
                Some(track) => track.at(time),
                None => member.weights.clone(),
            });
            (time, row.collect())
        })
        .collect();
    if rows.iter().any(|(_, row)| *row != rest) {
        write_samples(out, indent, decl, &rows, push);
    }
}

/// Every key time of any track, in order, each once.
fn key_times<'t>(tracks: impl Iterator<Item = &'t super::anim::Track>) -> Vec<f32> {
    let mut times: Vec<f32> = tracks
        .flat_map(|track| track.keys.iter().map(|(time, _)| *time))
        .collect();
    times.sort_by(f32::total_cmp);
    times.dedup();
    times
}

fn narrow(matrix: &DMat4) -> Result<Matrix, UsdaError> {
    let matrix = matrix.as_mat4();
    if matrix.is_finite() {
        Ok(matrix.to_cols_array_2d())
    } else {
        Err(invalid("a joint transform is not a finite number"))
    }
}

fn invalid(detail: &str) -> UsdaError {
    UsdaError::new("usda_glb_invalid", detail)
}
