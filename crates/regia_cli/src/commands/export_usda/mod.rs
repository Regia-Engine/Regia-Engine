// SPDX-License-Identifier: MPL-2.0
//! `regia export usda`: read a glTF binary and write one USDA stage (ADR-4604).
//!
//! The stage is an exchange file. It is not a cooked Regia format, so it has no
//! `format_version` and `regia upgrade-project` does not migrate it.
//!
//! The prims follow the public OpenUSD documentation: `Xform` and `Mesh`, `UsdPreviewSurface`
//! materials with their textures beside the stage, UsdSkel skins, blend shapes and animation,
//! cameras and UsdLux lights. What a stage cannot hold is named in it and on standard output.
//! The glTF binary is read with the workspace `gltf` crate. See `docs/provenance.md`.

mod accessor;
mod anim;
mod camera_light;
mod files;
mod geometry;
mod material;
mod nodes;
mod notes;
mod skel;
mod text;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::{Args, FromArgMatches};
use regia_core::glam::DMat4;
use serde_json::Value;

use anim::Clip;
use files::OutFile;
use material::Textures;
use notes::{Notes, label};
use skel::Member;
use text::{push_f32, push_line, unique_name};

/// A refusal from `regia export usda`. `code` is the stable token.
#[derive(Debug)]
pub struct UsdaError {
    code: &'static str,
    detail: String,
}

impl UsdaError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    /// Stable refusal code: `usda_glb_missing`, `usda_glb_invalid`, `usda_empty`, or `usda_write`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl std::fmt::Display for UsdaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.detail)
    }
}

impl std::error::Error for UsdaError {}

/// `regia export usda`.
#[derive(Debug, Args)]
pub struct UsdaArgs {
    /// The glTF binary (`.glb`) to read.
    #[arg(long)]
    pub glb: PathBuf,
    /// The USDA stage to write.
    #[arg(long)]
    pub out: PathBuf,
}

/// What a successful export wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSummary {
    /// Bytes of the USDA stage.
    pub bytes: usize,
    /// glTF nodes written as `Xform` prims (the stage root `World` is not one of them).
    pub nodes: usize,
    /// Triangle primitives written as `Mesh` prims.
    pub meshes: usize,
    /// The texture files written beside the stage.
    pub textures: Vec<PathBuf>,
    /// One line for each thing in the glTF binary that the stage does not hold.
    pub notes: Vec<String>,
}

/// One mesh the stage writer emitted, as the test parser read it back.
///
/// This is the writer's own check, not a general USD parser. It understands the
/// attribute text this command writes (`points`, `faceVertexCounts`,
/// `faceVertexIndices`, and, when present, `normals` and `primvars:st`).
#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub struct StageMesh {
    /// Positions in the order written (the glTF position accessor order).
    pub points: Vec<[f32; 3]>,
    /// One count per face. Triangles are `3`.
    pub face_vertex_counts: Vec<i32>,
    /// Face corners in the order written (the glTF index order, or `0..n` when the primitive has no indices).
    pub face_vertex_indices: Vec<i32>,
    /// Per-vertex normals when the stage wrote them.
    pub normals: Option<Vec<[f32; 3]>>,
    /// The first UV set when the stage wrote `primvars:st`.
    pub uvs: Option<Vec<[f32; 2]>>,
}

/// Adds `usda` under the existing `export` command.
///
/// `export glb` stays in `commands/export.rs`. This only appends a subcommand so
/// that file can change beside this one.
pub fn attach(command: &mut clap::Command) {
    let export = command
        .find_subcommand_mut("export")
        .expect("regia export is a command");
    let usda = clap::Command::new("usda").about(
        "Write one USDA stage from a glTF binary: nodes, meshes, materials, skins, animation, cameras and lights",
    );
    *export = std::mem::take(export).subcommand(UsdaArgs::augment_args(usda));
}

/// Runs `export usda` when `matches` selected it.
///
/// Returns `None` for every other command so the caller can keep its own parser.
pub fn try_run(matches: &clap::ArgMatches) -> Option<std::process::ExitCode> {
    let export = matches.subcommand_matches("export")?;
    let (name, sub) = export.subcommand()?;
    if name != "usda" {
        return None;
    }
    let args = match UsdaArgs::from_arg_matches(sub) {
        Ok(args) => args,
        Err(err) => return Some(super::usage_error(&err)),
    };
    Some(finish(run(&args)))
}

fn finish(result: Result<(), UsdaError>) -> std::process::ExitCode {
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Reads `args.glb` and atomically writes `args.out`.
pub fn run(args: &UsdaArgs) -> Result<(), UsdaError> {
    let summary = export_paths(&args.glb, &args.out)?;
    println!(
        "wrote {} ({} bytes, {} nodes, {} meshes)",
        args.out.display(),
        summary.bytes,
        summary.nodes,
        summary.meshes
    );
    for texture in &summary.textures {
        println!("wrote {}", texture.display());
    }
    for note in &summary.notes {
        println!("not copied: {note}");
    }
    Ok(())
}

/// Reads a `.glb` and writes one USDA stage with its textures beside it.
///
/// After an error the stage and every texture hold what they held before the run.
pub fn export_paths(glb: &Path, out: &Path) -> Result<ExportSummary, UsdaError> {
    let bytes = match std::fs::read(glb) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(UsdaError::new(
                "usda_glb_missing",
                format!("cannot read {}: {err}", glb.display()),
            ));
        }
        Err(err) => {
            return Err(UsdaError::new(
                "usda_glb_invalid",
                format!("cannot read {}: {err}", glb.display()),
            ));
        }
    };
    if !is_glb(&bytes) {
        return Err(UsdaError::new(
            "usda_glb_invalid",
            format!("{} is not a glTF binary", glb.display()),
        ));
    }
    let stage = stage_from_glb(&bytes, out)?;
    if stage.meshes == 0 {
        return Err(UsdaError::new(
            "usda_empty",
            "the glTF binary has no triangle mesh to write",
        ));
    }
    let file = OutFile {
        path: out.to_path_buf(),
        bytes: stage.text.into_bytes(),
    };
    files::commit(&stage.textures, &file)?;
    Ok(ExportSummary {
        bytes: file.bytes.len(),
        nodes: stage.nodes,
        meshes: stage.meshes,
        textures: stage.textures.into_iter().map(|file| file.path).collect(),
        notes: stage.notes,
    })
}

fn is_glb(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && bytes.starts_with(b"glTF")
        && u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) == 2
}

struct StageText {
    text: String,
    nodes: usize,
    meshes: usize,
    textures: Vec<OutFile>,
    notes: Vec<String>,
}

/// The stage while it is written, and what the writers must know about each other.
struct Stage<'a> {
    document: &'a gltf::Document,
    buffers: &'a [gltf::buffer::Data],
    /// The glTF JSON, for what the `gltf` crate does not keep.
    json: &'a Value,
    clips: &'a [Clip],
    /// The parent of each node that has one.
    parents: HashMap<usize, usize>,
    /// The prims below the stage root. The layer's header needs their notes, so it is written last.
    out: String,
    notes: Notes,
    meshes: usize,
    visited: HashSet<usize>,
    materials_path: String,
    /// A prim name for every glTF material.
    material_names: Vec<String>,
    textures: Textures,
    used_materials: BTreeSet<usize>,
    used_meshes: BTreeSet<usize>,
    used_cameras: BTreeSet<usize>,
    used_lights: BTreeSet<usize>,
    /// Meshes to write below their skin's `SkelRoot`, by glTF skin number.
    skinned: BTreeMap<usize, Vec<Member>>,
    /// Nodes whose motion a `SkelAnimation` holds.
    posed: HashSet<usize>,
    /// Nodes whose blend shape weights a `SkelAnimation` holds.
    shaped: HashSet<usize>,
}

impl Stage<'_> {
    /// The path of a material a mesh is bound to. glTF's default material has none.
    fn bind(&mut self, material: Option<usize>) -> Option<String> {
        let index = material?;
        let path = format!("{}/{}", self.materials_path, self.material_names.get(index)?);
        self.used_materials.insert(index);
        Some(path)
    }

    /// A node's own translation, rotation and scale.
    fn node_parts(&self, node: usize) -> ([f32; 3], [f32; 4], [f32; 3]) {
        match self.document.nodes().nth(node) {
            Some(node) => node.transform().decomposed(),
            None => ([0.0; 3], [0.0, 0.0, 0.0, 1.0], [1.0; 3]),
        }
    }

    fn node_matrix(&self, node: usize) -> DMat4 {
        match self.document.nodes().nth(node) {
            Some(node) => DMat4::from_cols_array_2d(&node.transform().matrix().map(|row| row.map(f64::from))),
            None => DMat4::IDENTITY,
        }
    }
}

fn unreadable(err: &dyn std::fmt::Display) -> UsdaError {
    UsdaError::new(
        "usda_glb_invalid",
        format!("the glTF binary could not be read: {err}"),
    )
}

/// The JSON chunk of a glTF binary: after the 12-byte header, its length, its type, then its bytes.
fn json_chunk(bytes: &[u8]) -> Result<Value, UsdaError> {
    let chunk = bytes.get(12..16).and_then(|length| {
        let length = u32::from_le_bytes(length.try_into().ok()?);
        let end = usize::try_from(length).ok()?.checked_add(20)?;
        bytes.get(20..end)
    });
    let chunk = chunk.ok_or_else(|| unreadable(&"the JSON chunk is cut short"))?;
    serde_json::from_slice(chunk).map_err(|err| unreadable(&err))
}

fn stage_from_glb(bytes: &[u8], out: &Path) -> Result<StageText, UsdaError> {
    let gltf::Gltf { document, blob } = gltf::Gltf::from_slice(bytes).map_err(|err| unreadable(&err))?;
    let buffers = gltf::import_buffers(&document, None, blob).map_err(|err| unreadable(&err))?;
    let json = json_chunk(bytes)?;
    let mut notes = Notes::default();
    let clips = anim::read_clips(&document, &buffers, &mut notes)?;
    let parents = document
        .nodes()
        .flat_map(|node| {
            let parent = node.index();
            node.children()
                .map(move |child| (child.index(), parent))
                .collect::<Vec<_>>()
        })
        .collect();

    let roots = nodes::scene_roots(&document);
    let mut used = HashSet::new();
    let root_names = nodes::node_names(&roots, &mut used);
    let materials_path = format!("/World/{}", unique_name("Materials", "Materials", &mut used));
    let skin_names: BTreeMap<usize, String> = document
        .skins()
        .map(|skin| {
            let fallback = format!("Skin{}", skin.index());
            (
                skin.index(),
                unique_name(skin.name().unwrap_or(""), &fallback, &mut used),
            )
        })
        .collect();
    let mut used = HashSet::new();
    let material_names = document
        .materials()
        .enumerate()
        .map(|(index, material)| {
            unique_name(
                material.name().unwrap_or(""),
                &format!("Material{index}"),
                &mut used,
            )
        })
        .collect();

    let mut stage = Stage {
        document: &document,
        buffers: &buffers,
        json: &json,
        clips: &clips,
        parents,
        out: String::new(),
        notes,
        meshes: 0,
        visited: HashSet::new(),
        materials_path,
        material_names,
        textures: Textures::beside(out),
        used_materials: BTreeSet::new(),
        used_meshes: BTreeSet::new(),
        used_cameras: BTreeSet::new(),
        used_lights: BTreeSet::new(),
        skinned: BTreeMap::new(),
        posed: HashSet::new(),
        shaped: HashSet::new(),
    };
    for (node, name) in roots.iter().zip(&root_names) {
        nodes::write_node(&mut stage, node, &format!("/World/{name}"), 1)?;
    }
    let skinned = std::mem::take(&mut stage.skinned);
    note_unused(&mut stage, &skinned);
    skel::write_skins(&mut stage, skinned, &skin_names)?;
    material::write_materials(&mut stage)?;
    note_unused_materials(&mut stage);
    note_other_clips(&mut stage);
    notes::scan(&json, &mut stage.notes);

    let mut text = header(&stage.notes, clips.first());
    text.push_str(&stage.out);
    text.push_str("}\n");
    Ok(StageText {
        text,
        nodes: stage.visited.len(),
        meshes: stage.meshes,
        textures: stage.textures.files,
        notes: stage.notes.into_lines(),
    })
}

/// The layer metadata and the opening of the root prim. One time code is one second, glTF's unit.
fn header(notes: &Notes, clip: Option<&Clip>) -> String {
    let mut out = String::from("#usda 1.0\n(\n");
    notes.write(&mut out);
    push_line(&mut out, 1, "defaultPrim = \"World\"");
    push_line(&mut out, 1, "metersPerUnit = 1.0");
    if let Some(clip) = clip {
        push_line(&mut out, 1, "startTimeCode = 0");
        out.push_str("    endTimeCode = ");
        push_f32(&mut out, clip.end);
        out.push('\n');
        push_line(&mut out, 1, "timeCodesPerSecond = 1");
    }
    push_line(&mut out, 1, "upAxis = \"Y\"");
    out.push_str(")\n\ndef Xform \"World\"\n{\n");
    out
}

/// Names the scenes, nodes and shared objects that no written node leads to.
fn note_unused(stage: &mut Stage<'_>, skinned: &BTreeMap<usize, Vec<Member>>) {
    let document = stage.document;
    let written = document.default_scene().or_else(|| document.scenes().next());
    for scene in document.scenes() {
        if written
            .as_ref()
            .is_some_and(|written| written.index() != scene.index())
        {
            let subject = label("scene", scene.name(), scene.index());
            stage.notes.add(&subject, "not written: a stage holds one scene");
        }
    }
    let hidden = document.nodes().len() - stage.visited.len();
    if hidden > 0 {
        stage
            .notes
            .add("file", &format!("{hidden} nodes are not in the written scene"));
    }
    let mut unused = Vec::new();
    for mesh in document.meshes() {
        if !stage.used_meshes.contains(&mesh.index()) {
            unused.push(label("mesh", mesh.name(), mesh.index()));
        }
    }
    for skin in document.skins() {
        if !skinned.contains_key(&skin.index()) {
            unused.push(label("skin", skin.name(), skin.index()));
        }
    }
    for camera in document.cameras() {
        if !stage.used_cameras.contains(&camera.index()) {
            unused.push(label("camera", camera.name(), camera.index()));
        }
    }
    for light in document.lights().into_iter().flatten() {
        if !stage.used_lights.contains(&light.index()) {
            unused.push(label("light", light.name(), light.index()));
        }
    }
    for subject in unused {
        stage
            .notes
            .add(&subject, "not written: nothing in the written scene uses it");
    }
}

fn note_unused_materials(stage: &mut Stage<'_>) {
    for (index, material) in stage.document.materials().enumerate() {
        if !stage.used_materials.contains(&index) {
            let subject = label("material", material.name(), index);
            stage.notes.add(&subject, "not written: no written mesh uses it");
        }
    }
    for image in stage.document.images() {
        if !stage.textures.by_image.contains_key(&image.index()) {
            let subject = label("image", image.name(), image.index());
            stage
                .notes
                .add(&subject, "not written: no written material uses it");
        }
    }
}

/// Names the motion that only a later animation has: a stage plays one timeline.
fn note_other_clips(stage: &mut Stage<'_>) {
    let Some((first, others)) = stage.clips.split_first() else {
        return;
    };
    for clip in others {
        let left_out = clip
            .tracks
            .iter()
            .filter(|(node, tracks)| {
                let moves = tracks.transform().next().is_some();
                (moves && !stage.posed.contains(node))
                    || (tracks.weights.is_some() && !stage.shaped.contains(node))
            })
            .count();
        let rest = if left_out > 0 {
            format!("the motion of {left_out} nodes is left out")
        } else {
            "its SkelAnimation prims are written but not bound".to_string()
        };
        let reason = format!("a stage has one timeline, which plays {}; {rest}", first.label);
        stage.notes.add(&clip.label, &reason);
    }
}

/// Reads `Mesh` prims back from a stage this command wrote.
///
/// Not a general USD parser: it looks only for the attribute lines of those
/// prims and ignores everything else in the file.
#[cfg(test)]
pub fn parse_stage_meshes(text: &str) -> Result<Vec<StageMesh>, String> {
    let mut meshes = Vec::new();
    let mut rest = text;
    const MARK: &str = "def Mesh ";
    while let Some(at) = rest.find(MARK) {
        rest = &rest[at + MARK.len()..];
        let start = rest
            .find('{')
            .ok_or_else(|| "a Mesh prim has no body".to_string())?;
        let end_rel = rest[start + 1..]
            .find('}')
            .ok_or_else(|| "a Mesh prim body does not close".to_string())?;
        let body = &rest[start + 1..start + 1 + end_rel];
        meshes.push(StageMesh {
            points: group3(&parse_floats(array_inner(body, "point3f[] points")?)?)?,
            face_vertex_counts: parse_ints(array_inner(body, "int[] faceVertexCounts")?)?,
            face_vertex_indices: parse_ints(array_inner(body, "int[] faceVertexIndices")?)?,
            normals: optional_vec3(body, "normal3f[] normals")?,
            uvs: optional_vec2(body, "texCoord2f[] primvars:st")?,
        });
        rest = &rest[start + 1 + end_rel + 1..];
    }
    Ok(meshes)
}

#[cfg(test)]
fn optional_vec3(body: &str, key: &str) -> Result<Option<Vec<[f32; 3]>>, String> {
    if !body.contains(key) {
        return Ok(None);
    }
    Ok(Some(group3(&parse_floats(array_inner(body, key)?)?)?))
}

#[cfg(test)]
fn optional_vec2(body: &str, key: &str) -> Result<Option<Vec<[f32; 2]>>, String> {
    if !body.contains(key) {
        return Ok(None);
    }
    let values = parse_floats(array_inner(body, key)?)?;
    let (groups, rest) = values.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(format!("{key} has a trailing component"));
    }
    Ok(Some(groups.to_vec()))
}

#[cfg(test)]
fn array_inner<'a>(body: &'a str, key: &str) -> Result<&'a str, String> {
    let at = body.find(key).ok_or_else(|| format!("missing {key}"))?;
    let after = body[at + key.len()..].trim_start();
    let after = after
        .strip_prefix('=')
        .ok_or_else(|| format!("{key} has no value"))?
        .trim_start();
    let inner = after
        .strip_prefix('[')
        .ok_or_else(|| format!("{key} is not an array"))?;
    let end = inner
        .find(']')
        .ok_or_else(|| format!("{key} array does not close"))?;
    Ok(&inner[..end])
}

#[cfg(test)]
fn group3(values: &[f32]) -> Result<Vec<[f32; 3]>, String> {
    let (groups, rest) = values.as_chunks::<3>();
    if !rest.is_empty() {
        return Err("a float3 array has a trailing component".to_string());
    }
    Ok(groups.to_vec())
}

#[cfg(test)]
fn parse_ints(text: &str) -> Result<Vec<i32>, String> {
    let mut out = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        out.push(part.parse::<i32>().map_err(|_| format!("not an int: {part}"))?);
    }
    Ok(out)
}

#[cfg(test)]
fn parse_floats(text: &str) -> Result<Vec<f32>, String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let start_byte = bytes[index];
        if start_byte == b'+' || start_byte == b'-' || start_byte.is_ascii_digit() || start_byte == b'.' {
            let start = index;
            index += 1;
            while index < bytes.len() {
                let byte = bytes[index];
                if byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-') {
                    index += 1;
                } else {
                    break;
                }
            }
            let token = &text[start..index];
            let value = token
                .parse::<f32>()
                .map_err(|_| format!("not a float: {token}"))?;
            if !value.is_finite() {
                return Err(format!("not a finite float: {token}"));
            }
            out.push(value);
        } else {
            index += 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use serde_json::{Value, json};

    use super::geometry::extent;
    use super::*;

    struct PrimSpec {
        points: Vec<[f32; 3]>,
        indices: Option<Vec<u16>>,
        normals: Option<Vec<[f32; 3]>>,
        uvs: Option<Vec<[f32; 2]>>,
        mode: u32,
    }

    struct NodeSpec {
        name: &'static str,
        translation: Option<[f32; 3]>,
        matrix: Option<[f32; 16]>,
        prims: Vec<PrimSpec>,
        children: Vec<usize>,
    }

    fn triangle() -> PrimSpec {
        PrimSpec {
            points: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.1]],
            indices: Some(vec![0, 2, 1]),
            normals: Some(vec![[0.0, 0.0, 1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]]),
            uvs: Some(vec![[0.0, 0.0], [1.0, 0.0], [0.1, 1.0]]),
            mode: 4,
        }
    }

    fn pack_glb(json_text: &[u8], bin: &[u8]) -> Vec<u8> {
        let mut json_bytes = json_text.to_vec();
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }
        let mut bin_bytes = bin.to_vec();
        while !bin_bytes.is_empty() && !bin_bytes.len().is_multiple_of(4) {
            bin_bytes.push(0);
        }
        let mut total = 12 + 8 + json_bytes.len();
        if !bin_bytes.is_empty() {
            total += 8 + bin_bytes.len();
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&u32::try_from(total).expect("glb fits").to_le_bytes());
        out.extend_from_slice(&u32::try_from(json_bytes.len()).expect("json fits").to_le_bytes());
        out.extend_from_slice(b"JSON");
        out.extend_from_slice(&json_bytes);
        if !bin_bytes.is_empty() {
            out.extend_from_slice(&u32::try_from(bin_bytes.len()).expect("bin fits").to_le_bytes());
            out.extend_from_slice(b"BIN\0");
            out.extend_from_slice(&bin_bytes);
        }
        out
    }

    fn scene_glb(nodes: &[NodeSpec]) -> Vec<u8> {
        let mut bin = Vec::new();
        let mut views = Vec::new();
        let mut accessors = Vec::new();
        let mut meshes = Vec::new();
        let mut mesh_of_node = Vec::new();

        for node in nodes {
            if node.prims.is_empty() {
                mesh_of_node.push(None);
                continue;
            }
            let mut prim_json = Vec::new();
            for prim in &node.prims {
                let mut attributes = serde_json::Map::new();
                let position = push_vec3(&mut bin, &mut views, &mut accessors, &prim.points, true);
                attributes.insert("POSITION".to_string(), json!(position));
                if let Some(normals) = &prim.normals {
                    let id = push_vec3(&mut bin, &mut views, &mut accessors, normals, false);
                    attributes.insert("NORMAL".to_string(), json!(id));
                }
                if let Some(uvs) = &prim.uvs {
                    let id = push_vec2(&mut bin, &mut views, &mut accessors, uvs);
                    attributes.insert("TEXCOORD_0".to_string(), json!(id));
                }
                let mut value = json!({
                    "attributes": Value::Object(attributes),
                    "mode": prim.mode,
                });
                if let Some(indices) = &prim.indices {
                    let id = push_u16(&mut bin, &mut views, &mut accessors, indices);
                    value["indices"] = json!(id);
                }
                prim_json.push(value);
            }
            mesh_of_node.push(Some(meshes.len()));
            meshes.push(json!({"name": node.name, "primitives": prim_json}));
        }

        let mut node_json = Vec::new();
        for (index, node) in nodes.iter().enumerate() {
            let mut value = json!({"name": node.name});
            if let Some(mesh) = mesh_of_node[index] {
                value["mesh"] = json!(mesh);
            }
            if let Some(translation) = node.translation {
                value["translation"] = json!(translation);
            }
            if let Some(matrix) = node.matrix {
                value["matrix"] = json!(matrix);
            }
            if !node.children.is_empty() {
                value["children"] = json!(node.children);
            }
            node_json.push(value);
        }
        let mut children = HashSet::new();
        for node in nodes {
            for child in &node.children {
                children.insert(*child);
            }
        }
        let roots: Vec<usize> = (0..nodes.len())
            .filter(|index| !children.contains(index))
            .collect();
        let mut root = json!({
            "asset": {"version": "2.0"},
            "scene": 0,
            "scenes": [{"nodes": roots}],
            "nodes": node_json,
        });
        if !meshes.is_empty() {
            root["meshes"] = json!(meshes);
            root["accessors"] = json!(accessors);
            root["bufferViews"] = json!(views);
            root["buffers"] = json!([{"byteLength": bin.len()}]);
        }
        let json_bytes = serde_json::to_vec(&root).expect("json");
        pack_glb(&json_bytes, &bin)
    }

    fn align4(bin: &mut Vec<u8>) {
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
    }

    fn push_view(bin: &mut Vec<u8>, views: &mut Vec<Value>, payload: &[u8]) -> usize {
        align4(bin);
        let offset = bin.len();
        bin.extend_from_slice(payload);
        let id = views.len();
        views.push(json!({"buffer": 0, "byteOffset": offset, "byteLength": payload.len()}));
        id
    }

    fn push_vec3(
        bin: &mut Vec<u8>,
        views: &mut Vec<Value>,
        accessors: &mut Vec<Value>,
        points: &[[f32; 3]],
        with_bounds: bool,
    ) -> usize {
        let mut payload = Vec::new();
        for point in points {
            for component in point {
                payload.extend_from_slice(&component.to_le_bytes());
            }
        }
        let view = push_view(bin, views, &payload);
        let mut accessor = json!({
            "bufferView": view,
            "componentType": 5126,
            "count": points.len(),
            "type": "VEC3",
        });
        if with_bounds && !points.is_empty() {
            let (min, max) = extent(points);
            accessor["min"] = json!(min);
            accessor["max"] = json!(max);
        }
        let id = accessors.len();
        accessors.push(accessor);
        id
    }

    fn push_vec2(
        bin: &mut Vec<u8>,
        views: &mut Vec<Value>,
        accessors: &mut Vec<Value>,
        uvs: &[[f32; 2]],
    ) -> usize {
        let mut payload = Vec::new();
        for uv in uvs {
            payload.extend_from_slice(&uv[0].to_le_bytes());
            payload.extend_from_slice(&uv[1].to_le_bytes());
        }
        let view = push_view(bin, views, &payload);
        let id = accessors.len();
        accessors.push(json!({
            "bufferView": view,
            "componentType": 5126,
            "count": uvs.len(),
            "type": "VEC2",
        }));
        id
    }

    fn push_u16(
        bin: &mut Vec<u8>,
        views: &mut Vec<Value>,
        accessors: &mut Vec<Value>,
        indices: &[u16],
    ) -> usize {
        let mut payload = Vec::new();
        for index in indices {
            payload.extend_from_slice(&index.to_le_bytes());
        }
        let view = push_view(bin, views, &payload);
        let id = accessors.len();
        accessors.push(json!({
            "bufferView": view,
            "componentType": 5123,
            "count": indices.len(),
            "type": "SCALAR",
        }));
        id
    }

    fn write_glb(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("write glb");
        path
    }

    fn temps(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            if entry.file_name().to_string_lossy().contains(".tmp") {
                found.push(entry.path());
            }
        }
        found
    }

    #[test]
    fn triangle_round_trip_keeps_points_counts_indices_normals_and_uvs() {
        let dir = regia_test_utils::unique_temp_dir("usda-tri");
        let glb = write_glb(
            &dir,
            "tri.glb",
            &scene_glb(&[NodeSpec {
                name: "Tri Node",
                translation: Some([1.0, 2.0, 3.0]),
                matrix: None,
                prims: vec![triangle()],
                children: Vec::new(),
            }]),
        );
        let out = dir.join("tri.usda");
        let summary = export_paths(&glb, &out).expect("export");
        assert_eq!(summary.meshes, 1);
        assert_eq!(summary.nodes, 1);
        assert!(temps(&dir).is_empty(), "the temp file is renamed away");
        let text = std::fs::read_to_string(&out).expect("read usda");
        assert!(text.contains("defaultPrim = \"World\""));
        assert!(text.contains("metersPerUnit = 1.0"));
        assert!(text.contains("upAxis = \"Y\""));
        assert!(text.contains("def Xform \"Tri_Node\""));
        assert!(text.contains("double3 xformOp:translate = (1, 2, 3)"));
        assert!(text.contains("subdivisionScheme = \"none\""));
        let meshes = parse_stage_meshes(&text).expect("parse");
        assert_eq!(meshes.len(), 1);
        assert_eq!(
            meshes[0].points,
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.1]]
        );
        assert_eq!(meshes[0].face_vertex_counts, vec![3]);
        assert_eq!(meshes[0].face_vertex_indices, vec![0, 2, 1]);
        assert_eq!(
            meshes[0].normals.as_deref(),
            Some([[0.0, 0.0, 1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]].as_slice())
        );
        assert_eq!(
            meshes[0].uvs.as_deref(),
            // `st` counts t up from the image's bottom edge, glTF counts v down from its top edge.
            Some([[0.0, 1.0], [1.0, 1.0], [0.1, 0.0]].as_slice())
        );
    }

    #[test]
    fn two_meshes_round_trip_and_a_mesh_without_normals_omits_them() {
        let dir = regia_test_utils::unique_temp_dir("usda-two");
        let child = PrimSpec {
            points: vec![[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 2.0]],
            indices: Some(vec![2, 0, 1]),
            normals: None,
            uvs: None,
            mode: 4,
        };
        let glb = write_glb(
            &dir,
            "two.glb",
            &scene_glb(&[
                NodeSpec {
                    name: "Parent",
                    translation: Some([1.0, 2.0, 3.0]),
                    matrix: None,
                    prims: vec![triangle()],
                    children: vec![1],
                },
                NodeSpec {
                    name: "Child",
                    translation: None,
                    matrix: Some([
                        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 4.0, 5.0, 6.0, 1.0,
                    ]),
                    prims: vec![child],
                    children: Vec::new(),
                },
            ]),
        );
        let out = dir.join("two.usda");
        let summary = export_paths(&glb, &out).expect("export");
        assert_eq!(summary.meshes, 2);
        assert_eq!(summary.nodes, 2);
        let text = std::fs::read_to_string(&out).expect("read usda");
        assert!(text.contains(
            "matrix4d xformOp:transform = ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (4, 5, 6, 1) )"
        ));
        let meshes = parse_stage_meshes(&text).expect("parse");
        assert_eq!(meshes.len(), 2);
        assert_eq!(meshes[0].face_vertex_indices, vec![0, 2, 1]);
        assert_eq!(meshes[0].points, triangle().points);
        assert_eq!(meshes[0].face_vertex_counts, vec![3]);
        assert!(meshes[0].normals.is_some());
        assert_eq!(
            meshes[1].points,
            vec![[2.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 2.0]]
        );
        assert_eq!(meshes[1].face_vertex_counts, vec![3]);
        assert_eq!(meshes[1].face_vertex_indices, vec![2, 0, 1]);
        assert_eq!(meshes[1].normals, None);
        assert_eq!(meshes[1].uvs, None);
    }

    #[test]
    fn two_primitives_keep_their_own_indices() {
        let dir = regia_test_utils::unique_temp_dir("usda-prims");
        let second = PrimSpec {
            points: vec![[5.0, 0.0, 0.0], [6.0, 0.0, 0.0], [5.0, 1.0, 0.0]],
            indices: Some(vec![0, 1, 2]),
            normals: None,
            uvs: None,
            mode: 4,
        };
        let glb = write_glb(
            &dir,
            "prims.glb",
            &scene_glb(&[NodeSpec {
                name: "Multi",
                translation: None,
                matrix: None,
                prims: vec![triangle(), second],
                children: Vec::new(),
            }]),
        );
        let out = dir.join("prims.usda");
        export_paths(&glb, &out).expect("export");
        let meshes = parse_stage_meshes(&std::fs::read_to_string(&out).expect("read")).expect("parse");
        assert_eq!(meshes.len(), 2);
        assert_eq!(meshes[0].face_vertex_indices, vec![0, 2, 1]);
        assert_eq!(meshes[1].points[0], [5.0, 0.0, 0.0]);
        assert_eq!(meshes[1].face_vertex_indices, vec![0, 1, 2]);
    }

    #[test]
    fn no_mesh_is_empty_and_does_not_touch_the_output() {
        let dir = regia_test_utils::unique_temp_dir("usda-empty");
        let glb = write_glb(
            &dir,
            "empty.glb",
            &scene_glb(&[NodeSpec {
                name: "Empty",
                translation: Some([1.0, 0.0, 0.0]),
                matrix: None,
                prims: Vec::new(),
                children: Vec::new(),
            }]),
        );
        let absent = dir.join("absent.usda");
        let err = export_paths(&glb, &absent).expect_err("empty");
        assert_eq!(err.code(), "usda_empty");
        assert!(!absent.exists());
        let out = dir.join("kept.usda");
        std::fs::write(&out, b"keep").expect("seed");
        let err = export_paths(&glb, &out).expect_err("empty");
        assert_eq!(err.code(), "usda_empty");
        assert_eq!(std::fs::read(&out).expect("still there"), b"keep");
        assert!(temps(&dir).is_empty());
    }

    #[test]
    fn lines_are_not_meshes_so_the_stage_is_empty() {
        let dir = regia_test_utils::unique_temp_dir("usda-lines");
        let mut line = triangle();
        line.mode = 1;
        let glb = write_glb(
            &dir,
            "lines.glb",
            &scene_glb(&[NodeSpec {
                name: "Lines",
                translation: None,
                matrix: None,
                prims: vec![line],
                children: Vec::new(),
            }]),
        );
        let err = export_paths(&glb, &dir.join("lines.usda")).expect_err("lines");
        assert_eq!(err.code(), "usda_empty");
        assert!(!dir.join("lines.usda").exists());
    }

    #[test]
    fn missing_invalid_and_write_errors_use_stable_codes() {
        let dir = regia_test_utils::unique_temp_dir("usda-err");
        let out = dir.join("out.usda");
        let missing = export_paths(&dir.join("nope.glb"), &out).expect_err("missing");
        assert_eq!(missing.code(), "usda_glb_missing");
        assert!(!out.exists());

        let bad = dir.join("bad.glb");
        std::fs::write(&bad, b"not a glb").expect("bad");
        let invalid = export_paths(&bad, &out).expect_err("invalid");
        assert_eq!(invalid.code(), "usda_glb_invalid");
        assert!(!out.exists());

        let glb = write_glb(
            &dir,
            "ok.glb",
            &scene_glb(&[NodeSpec {
                name: "Tri",
                translation: None,
                matrix: None,
                prims: vec![triangle()],
                children: Vec::new(),
            }]),
        );
        let blocked = dir.join("blocked");
        std::fs::write(&blocked, b"file").expect("blocker");
        let write = export_paths(&glb, &blocked.join("stage.usda")).expect_err("write");
        assert_eq!(write.code(), "usda_write");
        assert!(temps(&dir).is_empty(), "a failed write removes its temp file");

        let as_dir = dir.join("out-dir");
        std::fs::create_dir(&as_dir).expect("dir");
        let write_dir = export_paths(&glb, &as_dir).expect_err("dir out");
        assert_eq!(write_dir.code(), "usda_write");
        assert!(temps(&dir).is_empty());
    }

    #[test]
    fn a_non_finite_position_is_invalid_and_writes_nothing() {
        let dir = regia_test_utils::unique_temp_dir("usda-nan");
        let mut prim = triangle();
        prim.points[0][0] = f32::NAN;
        let glb = write_glb(
            &dir,
            "nan.glb",
            &scene_glb(&[NodeSpec {
                name: "Nan",
                translation: None,
                matrix: None,
                prims: vec![prim],
                children: Vec::new(),
            }]),
        );
        let out = dir.join("nan.usda");
        let err = export_paths(&glb, &out).expect_err("nan");
        assert_eq!(err.code(), "usda_glb_invalid");
        assert!(!out.exists());
    }

    #[test]
    fn invalid_triangle_topology_leaves_the_destination_untouched() {
        for indices in [vec![0, 3, 1], vec![0, 1]] {
            let dir = regia_test_utils::unique_temp_dir("usda-topology");
            let mut prim = triangle();
            prim.indices = Some(indices);
            let glb = write_glb(
                &dir,
                "invalid.glb",
                &scene_glb(&[NodeSpec {
                    name: "Invalid",
                    translation: None,
                    matrix: None,
                    prims: vec![prim],
                    children: Vec::new(),
                }]),
            );
            let out = dir.join("kept.usda");
            std::fs::write(&out, b"keep").expect("seed");
            let err = export_paths(&glb, &out).expect_err("invalid topology");
            assert_eq!(err.code(), "usda_glb_invalid");
            assert_eq!(std::fs::read(&out).expect("kept"), b"keep");
            assert!(temps(&dir).is_empty());
        }
    }

    #[test]
    fn an_unindexed_triangle_uses_sequential_indices() {
        let dir = regia_test_utils::unique_temp_dir("usda-seq");
        let mut prim = triangle();
        prim.indices = None;
        let glb = write_glb(
            &dir,
            "seq.glb",
            &scene_glb(&[NodeSpec {
                name: "Seq",
                translation: None,
                matrix: None,
                prims: vec![prim],
                children: Vec::new(),
            }]),
        );
        let out = dir.join("seq.usda");
        export_paths(&glb, &out).expect("export");
        let meshes = parse_stage_meshes(&std::fs::read_to_string(&out).expect("read")).expect("parse");
        assert_eq!(meshes[0].face_vertex_indices, vec![0, 1, 2]);
        assert_eq!(meshes[0].points.len(), 3);
    }
}
