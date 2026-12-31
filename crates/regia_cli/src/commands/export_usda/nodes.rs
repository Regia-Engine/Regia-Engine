// SPDX-License-Identifier: MPL-2.0
//! The glTF node tree as `Xform` prims, each with its transform, its animation and what it holds.

use std::collections::HashSet;

use super::anim::{NodeTracks, Track};
use super::camera_light::{write_camera, write_light};
use super::geometry::{read_prims, write_mesh};
use super::notes::label;
use super::skel::{Member, write_morphs};
use super::text::{
    IDENTITY, open_prim, push_line, push_matrix, push_quat, push_tuple, unique_name, write_samples,
    write_tokens, write_value,
};
use super::{Stage, UsdaError};

pub(super) fn scene_roots(document: &gltf::Document) -> Vec<gltf::Node<'_>> {
    if let Some(scene) = document.default_scene().or_else(|| document.scenes().next()) {
        return scene.nodes().collect();
    }
    let mut children = HashSet::new();
    for node in document.nodes() {
        for child in node.children() {
            children.insert(child.index());
        }
    }
    document
        .nodes()
        .filter(|node| !children.contains(&node.index()))
        .collect()
}

/// A name for each node, unique among its siblings.
pub(super) fn node_names(nodes: &[gltf::Node<'_>], used: &mut HashSet<String>) -> Vec<String> {
    nodes
        .iter()
        .map(|node| unique_name(node.name().unwrap_or(""), &format!("Node{}", node.index()), used))
        .collect()
}

pub(super) fn write_node(
    stage: &mut Stage<'_>,
    node: &gltf::Node<'_>,
    path: &str,
    indent: usize,
) -> Result<(), UsdaError> {
    if !stage.visited.insert(node.index()) {
        return Err(invalid(
            "a glTF node is reached twice, so the nodes are not a tree",
        ));
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    open_prim(&mut stage.out, indent, "Xform", name, &[]);
    let inner = indent + 1;
    let tracks = stage
        .clips
        .first()
        .and_then(|clip| clip.tracks.get(&node.index()));
    write_transform(&mut stage.out, inner, node.transform(), tracks)?;

    let children: Vec<gltf::Node<'_>> = node.children().collect();
    let mut used = HashSet::new();
    let child_names = node_names(&children, &mut used);
    if let Some(mesh) = node.mesh() {
        write_node_mesh(stage, node, &mesh, path, inner, &mut used)?;
    }
    if let Some(camera) = node.camera() {
        stage.used_cameras.insert(camera.index());
        let name = unique_name(camera.name().unwrap_or(""), "Camera", &mut used);
        write_camera(stage, inner, &name, &camera)?;
    }
    if let Some(light) = node.light() {
        stage.used_lights.insert(light.index());
        let name = unique_name(light.name().unwrap_or(""), "Light", &mut used);
        write_light(stage, inner, &name, &light)?;
    }
    for (child, name) in children.iter().zip(&child_names) {
        write_node(stage, child, &format!("{path}/{name}"), inner)?;
    }
    push_line(&mut stage.out, indent, "}");
    Ok(())
}

fn write_node_mesh(
    stage: &mut Stage<'_>,
    node: &gltf::Node<'_>,
    mesh: &gltf::Mesh<'_>,
    path: &str,
    indent: usize,
    used: &mut HashSet<String>,
) -> Result<(), UsdaError> {
    stage.used_meshes.insert(mesh.index());
    let mut prims = read_prims(stage, mesh, node.skin().is_some())?;
    if let Some(skin) = node.skin() {
        let (bound, loose): (Vec<_>, Vec<_>) = prims.into_iter().partition(|prim| prim.influences > 0);
        for prim in &loose {
            let skin = label("skin", skin.name(), skin.index());
            let reason = format!("it has no joint weights, so it is not bound to {skin}");
            stage.notes.add(&prim.label, &reason);
        }
        if !bound.is_empty() {
            let member = Member::new(stage, node, mesh, bound)?;
            stage.skinned.entry(skin.index()).or_default().push(member);
        }
        prims = loose;
    }
    if prims.iter().any(|prim| !prim.morphs.is_empty()) {
        let raw = format!("{}_Skel", mesh.name().unwrap_or("Mesh"));
        let name = unique_name(&raw, "Mesh_Skel", used);
        let member = Member::new(stage, node, mesh, prims)?;
        return write_morphs(stage, indent, &format!("{path}/{name}"), member);
    }
    for prim in &prims {
        let name = unique_name(&prim.name_hint, "Mesh", used);
        let material = stage.bind(prim.material);
        let path = format!("{path}/{name}");
        write_mesh(&mut stage.out, indent, &path, prim, material.as_deref(), None);
        stage.meshes += 1;
    }
    Ok(())
}

fn write_transform(
    out: &mut String,
    indent: usize,
    transform: gltf::scene::Transform,
    tracks: Option<&NodeTracks>,
) -> Result<(), UsdaError> {
    if transform
        .clone()
        .matrix()
        .iter()
        .flatten()
        .any(|value| !value.is_finite())
    {
        return Err(invalid("a node transform is not a finite number"));
    }
    let moves = tracks.is_some_and(|tracks| tracks.transform().next().is_some());
    if let gltf::scene::Transform::Matrix { matrix } = &transform
        && !moves
    {
        if *matrix != IDENTITY {
            let decl = "matrix4d xformOp:transform";
            write_value(out, indent, decl, |out| push_matrix(out, matrix));
            write_tokens(
                out,
                indent,
                "uniform token[] xformOpOrder",
                &["xformOp:transform"],
            );
        }
        return Ok(());
    }
    let (translation, rotation, scale) = transform.decomposed();
    let track = |pick: fn(&NodeTracks) -> &Option<Track>| tracks.and_then(|tracks| pick(tracks).as_ref());
    // `xformOpOrder` lists ops in the opposite order from application, so the last name is the most
    // local. Scale, then orientation, then translation matches glTF's T * R * S.
    let mut order: Vec<&str> = Vec::new();
    let track_of = track(|tracks| &tracks.translation);
    if write_op(
        out,
        indent,
        "double3 xformOp:translate",
        &translation,
        &[0.0; 3],
        track_of,
        push_tuple,
    ) {
        order.push("xformOp:translate");
    }
    let track_of = track(|tracks| &tracks.rotation);
    let still = [0.0, 0.0, 0.0, 1.0];
    if write_op(
        out,
        indent,
        "quatf xformOp:orient",
        &rotation,
        &still,
        track_of,
        push_quat,
    ) {
        order.push("xformOp:orient");
    }
    let track_of = track(|tracks| &tracks.scale);
    if write_op(
        out,
        indent,
        "float3 xformOp:scale",
        &scale,
        &[1.0; 3],
        track_of,
        push_tuple,
    ) {
        order.push("xformOp:scale");
    }
    if !order.is_empty() {
        write_tokens(out, indent, "uniform token[] xformOpOrder", &order);
    }
    Ok(())
}

/// Writes one op, unless it holds still at `none`, the value that changes nothing.
fn write_op(
    out: &mut String,
    indent: usize,
    decl: &str,
    rest: &[f32],
    none: &[f32],
    track: Option<&Track>,
    push: fn(&mut String, &[f32]),
) -> bool {
    if rest == none && track.is_none() {
        return false;
    }
    write_value(out, indent, decl, |out| push(out, rest));
    if let Some(track) = track {
        write_samples(out, indent, decl, &track.keys, |out, value| push(out, value));
    }
    true
}

fn invalid(detail: &str) -> UsdaError {
    UsdaError::new("usda_glb_invalid", detail)
}
