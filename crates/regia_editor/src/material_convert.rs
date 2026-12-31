// SPDX-License-Identifier: MPL-2.0
//! Convert to graph (MAT-16, ADR-13386): a preset `.material.ron` becomes an editable
//! `.matgraph.ron` that draws the same surface.
//!
//! [`graph_from_material`] rebuilds the standard surface out of graph nodes: the base color is
//! `base_color_map.rgb × base_color × vertex_color.rgb`, opacity is `base_color_map.a × opacity ×
//! vertex_color.a` (when the source supplies coverage or uses mask/blend), metallic and roughness are the factors
//! times the packed ORM map's B and G channels, occlusion is the ORM map's R channel, the normal is
//! the unpacked normal map in tangent space, and emissive is `emissive × emissive_strength ×
//! emissive_map.rgb`. The factors become graph parameters with the source's values, so an
//! instance of the new graph can override them. The clearcoat, anisotropy, multi-scatter and
//! specular-occlusion response and the alpha mode go to the graph's shading block.
//!
//! What the graph format has no place for is listed in [`Conversion::lost`] (and the agent
//! answer's `lost`): transmission, thin film, subsurface, weather response, overlay layers,
//! detail maps, parallax, edge wear, a clearcoat normal map, two-sided drawing, an index of
//! refraction other than 1.5, parent inheritance, front-face culling, depth-write and queue
//! overrides, a custom shader, and texture slots that name an imported asset
//! id rather than a path. The converted graph draws without those parts.
//!
//! The command writes a new file and opens it in the material graph editor. It edits no open
//! document, so it adds no entry to the undo stack (as Content ▸ New does); edits to the new
//! graph are undoable as usual. `editor.material_convert_to_graph` is the agent route
//! (`book/agents/material-analyzer-convert.md`).

use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset::{AlphaMode, CullMode, MaterialAssetRon, MaterialShaderRef, TextureSlot};
use regia_ecs::prelude::*;
use regia_matgraph::{
    ColorSpace, GraphAlphaMode, MaterialGraph, Node, ParamDecl, ParamValue, Shading, TextureDecl,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::viewport_agent::Handler;

/// Suffix of a preset material file.
pub const MATERIAL_SUFFIX: &str = ".material.ron";
/// Suffix of a graph material file.
pub const GRAPH_SUFFIX: &str = ".matgraph.ron";

/// A part of the source material the converted graph cannot carry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LostFeature {
    /// Stable key (`transmission`, `layers`, `texture_asset:normal_map`, …).
    pub key: String,
    /// What the converted graph does instead.
    pub detail: String,
}

/// A converted material.
#[derive(Clone, Debug, PartialEq)]
pub struct Conversion {
    /// The graph that draws the source's surface.
    pub graph: MaterialGraph,
    /// The source's parts the graph does not carry (empty: the conversion is exact).
    pub lost: Vec<LostFeature>,
}

fn lost(out: &mut Vec<LostFeature>, key: impl Into<String>, detail: &str) {
    out.push(LostFeature {
        key: key.into(),
        detail: detail.to_string(),
    });
}

/// The graph texture of slot `slot` (`base_color_map`, …) as a project-relative `assets/…`
/// path (a material slot path is relative to `assets/`; a graph path is relative to the project
/// and refuses absolute and `..` paths), or `None` with a lost entry when the graph cannot name
/// it: an imported asset id, or a path that leaves the project.
fn texture_path(slot: Option<&TextureSlot>, name: &str, lost_out: &mut Vec<LostFeature>) -> Option<String> {
    match slot? {
        TextureSlot::Path(path) if !path.trim().is_empty() => {
            let normalized = path.replace('\\', "/");
            let leaves = Path::new(&normalized).has_root()
                || normalized.contains(':')
                || normalized.split('/').any(|part| part == "..");
            if leaves {
                lost(
                    lost_out,
                    format!("texture_path:{name}"),
                    "the path leaves the project; the graph draws without this map",
                );
                return None;
            }
            let normalized = normalized.trim_start_matches("./");
            Some(if normalized.starts_with("assets/") {
                normalized.to_string()
            } else {
                format!("assets/{normalized}")
            })
        }
        TextureSlot::Path(_) => None,
        TextureSlot::Asset(_) => {
            lost(
                lost_out,
                format!("texture_asset:{name}"),
                "the slot names an imported asset id; the graph draws without this map",
            );
            None
        }
    }
}

/// Small builder that names nodes and keeps the graph's node map.
struct Nodes<'a> {
    graph: &'a mut MaterialGraph,
}

impl Nodes<'_> {
    fn add(&mut self, name: &str, node: Node) -> String {
        self.graph.nodes.insert(name.to_string(), node);
        name.to_string()
    }

    fn param(&mut self, name: &str, value: ParamValue, category: &str) -> String {
        let mut decl = ParamDecl::new(name, value);
        decl.category = category.to_string();
        self.graph.params.push(decl);
        self.add(name, Node::Param(name.to_string()))
    }

    fn texture(&mut self, name: &str, path: String, color_space: ColorSpace, uv: &str) -> String {
        self.graph.textures.push(TextureDecl {
            name: name.to_string(),
            path,
            color_space,
        });
        self.add(
            name,
            Node::Sample {
                texture: name.to_string(),
                uv: uv.to_string(),
                lod: None,
            },
        )
    }

    fn swizzle(&mut self, name: &str, input: &str, channels: &str) -> String {
        self.add(
            name,
            Node::Swizzle {
                input: input.to_string(),
                channels: channels.to_string(),
            },
        )
    }

    fn mul(&mut self, name: &str, a: &str, b: &str) -> String {
        self.add(name, Node::Mul(a.to_string(), b.to_string()))
    }
}

/// Rebuilds `source`'s standard surface as a graph named `name` (see the module docs for the
/// node layout and for what is lost).
#[must_use]
pub fn graph_from_material(source: &MaterialAssetRon, name: &str) -> Conversion {
    let mut lost_out = Vec::new();
    let mut graph = MaterialGraph::new(name);
    let base = &source.base;
    let base_map = texture_path(base.base_color_map.as_ref(), "base_color_map", &mut lost_out);
    let normal_map = texture_path(base.normal_map.as_ref(), "normal_map", &mut lost_out);
    let orm_map = texture_path(base.orm_map.as_ref(), "orm_map", &mut lost_out);
    let emissive_map = texture_path(base.emissive_map.as_ref(), "emissive_map", &mut lost_out);
    let alpha_mode = match source.render_state.alpha_mode {
        AlphaMode::Opaque => GraphAlphaMode::Opaque,
        AlphaMode::Mask => GraphAlphaMode::Mask(source.render_state.alpha_cutoff),
        AlphaMode::Blend => GraphAlphaMode::Blend,
    };
    let writes_alpha =
        alpha_mode != GraphAlphaMode::Opaque || base.base_color[3] != 1.0 || base_map.is_some();
    {
        let mut n = Nodes { graph: &mut graph };
        let any_map =
            base_map.is_some() || normal_map.is_some() || orm_map.is_some() || emissive_map.is_some();
        let uv = if any_map {
            n.add("uv", Node::TexCoord)
        } else {
            String::new()
        };
        let vertex = n.add("vertex_color", Node::VertexColor);
        let vertex_rgb = n.swizzle("vertex_rgb", &vertex, "rgb");

        // Base color and opacity.
        let tint = n.param(
            "base_color",
            ParamValue::Color([base.base_color[0], base.base_color[1], base.base_color[2]]),
            "Surface",
        );
        let opacity = n.param("opacity", ParamValue::Float(base.base_color[3]), "Surface");
        let mut color = tint;
        let mut alpha = opacity;
        if let Some(path) = base_map {
            let sample = n.texture("base_color_map", path, ColorSpace::Srgb, &uv);
            let rgb = n.swizzle("base_color_map_rgb", &sample, "rgb");
            let a = n.swizzle("base_color_map_a", &sample, "a");
            color = n.mul("base_color_mapped", &rgb, &color);
            alpha = n.mul("opacity_mapped", &a, &alpha);
        }
        color = n.mul("base_color_out", &color, &vertex_rgb);
        n.graph.output.base_color = Some(color);
        if writes_alpha {
            // Authored coverage is retained even with opaque blending: preview readback
            // carries the source alpha channel into its premultiplied UI pixels.
            let vertex_a = n.swizzle("vertex_alpha", &vertex, "a");
            alpha = n.mul("opacity_out", &alpha, &vertex_a);
            n.graph.output.alpha = Some(alpha);
        }

        // Metallic, roughness and occlusion (ORM: occlusion R, roughness G, metallic B).
        let mut metallic = n.param("metallic", ParamValue::Float(base.metallic), "Surface");
        let mut roughness = n.param("roughness", ParamValue::Float(base.roughness), "Surface");
        if let Some(path) = orm_map {
            let orm = n.texture("orm_map", path, ColorSpace::Linear, &uv);
            let occlusion = n.swizzle("orm_occlusion", &orm, "r");
            n.graph.output.occlusion = Some(occlusion);
            if base.orm_packed {
                let g = n.swizzle("orm_roughness", &orm, "g");
                let b = n.swizzle("orm_metallic", &orm, "b");
                roughness = n.mul("roughness_out", &roughness, &g);
                metallic = n.mul("metallic_out", &metallic, &b);
            }
        }
        n.graph.output.metallic = Some(metallic);
        n.graph.output.roughness = Some(roughness);

        if let Some(path) = normal_map {
            let sample = n.texture("normal_map", path, ColorSpace::Linear, &uv);
            let normal = n.add("normal_out", Node::UnpackNormal(sample));
            n.graph.output.normal = Some(normal);
        }

        // Emissive: color × strength × map.
        let emissive = n.param("emissive", ParamValue::Color(base.emissive), "Emissive");
        let strength = n.param(
            "emissive_strength",
            ParamValue::Float(base.emissive_strength.max(0.0)),
            "Emissive",
        );
        let mut glow = n.mul("emissive_scaled", &emissive, &strength);
        if let Some(path) = emissive_map {
            let sample = n.texture("emissive_map", path, ColorSpace::Srgb, &uv);
            let rgb = n.swizzle("emissive_map_rgb", &sample, "rgb");
            glow = n.mul("emissive_out", &glow, &rgb);
        }
        n.graph.output.emissive = Some(glow);
    }

    let mut shading = Shading {
        alpha_mode,
        unlit: false,
        ..Shading::default()
    };
    // The standard surface without a hard-surface block runs without either compensation.
    let hard = source.hard_surface.as_ref();
    shading.multi_scatter = hard.is_some_and(|h| h.multi_scatter);
    shading.specular_occlusion = hard.is_some_and(|h| h.specular_occlusion);
    if let Some(coat) = &source.clearcoat {
        shading.clearcoat = coat.factor;
        shading.clearcoat_roughness = coat.roughness;
        if coat.normal_map.is_some() {
            lost(
                &mut lost_out,
                "clearcoat_normal_map",
                "the clearcoat uses the base normal",
            );
        }
    }
    if let Some(aniso) = &source.anisotropy {
        shading.anisotropy = aniso.strength;
        shading.anisotropy_rotation = aniso.direction[1].atan2(aniso.direction[0]);
    }
    graph.shading = shading;

    if let Some(hs) = hard {
        if hs.detail.is_some() {
            lost(&mut lost_out, "detail", "drawn without detail maps");
        }
        if hs.parallax.is_some() {
            lost(&mut lost_out, "parallax", "drawn without parallax");
        }
        if hs.edge_wear.is_some() {
            lost(&mut lost_out, "edge_wear", "drawn without edge wear");
        }
    }
    if source.transmission.as_ref().is_some_and(|t| t.factor > 0.0) {
        lost(&mut lost_out, "transmission", "drawn opaque to what is behind it");
    }
    if source.thin_film.as_ref().is_some_and(|f| f.factor > 0.0) {
        lost(&mut lost_out, "thin_film", "drawn without the film");
    }
    if source.weathering.is_some() {
        lost(&mut lost_out, "weathering", "drawn without runtime weathering");
    }
    if source.bent_normal_map.is_some() {
        lost(
            &mut lost_out,
            "bent_normal_map",
            "specular occlusion uses the occlusion map alone",
        );
    }
    if source.subsurface.is_some() {
        lost(&mut lost_out, "subsurface", "drawn without scattering");
    }
    if source.weather.is_some() {
        lost(&mut lost_out, "weather", "uses the default weather response");
    }
    if !source.layers.is_empty() {
        lost(&mut lost_out, "layers", "drawn without the overlay layers");
    }
    if source.render_state.cull_mode == Some(CullMode::None) {
        lost(&mut lost_out, "double_sided", "back faces are culled");
    }
    if source.render_state.cull_mode == Some(CullMode::Front) {
        lost(
            &mut lost_out,
            "cull_front",
            "back faces are culled instead of front faces",
        );
    }
    if source.render_state.depth_write.is_some() {
        lost(
            &mut lost_out,
            "depth_write",
            "depth writing follows the graph's alpha mode",
        );
    }
    if source.render_state.queue_offset != 0 {
        lost(
            &mut lost_out,
            "queue_offset",
            "draw order uses the default queue offset",
        );
    }
    if source.parent.is_some() {
        lost(
            &mut lost_out,
            "parent",
            "only local values are converted; parent inheritance is not carried",
        );
    }
    if (base.ior - 1.5).abs() > 1e-4 {
        lost(
            &mut lost_out,
            "ior",
            "reflects with an index of refraction of 1.5",
        );
    }
    if let MaterialShaderRef::Custom(_) = source.shader {
        lost(
            &mut lost_out,
            "custom_shader",
            "drawn with the standard surface, not the custom shader",
        );
    }
    Conversion {
        graph,
        lost: lost_out,
    }
}

/// The default target of `source`: `<stem>.matgraph.ron` beside it.
#[must_use]
pub fn default_target(source: &Path) -> PathBuf {
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let stem = name.strip_suffix(MATERIAL_SUFFIX).unwrap_or(&name);
    source.with_file_name(format!("{stem}{GRAPH_SUFFIX}"))
}

/// The graph name of a target file (`stone.matgraph.ron` → `stone`).
fn graph_name(target: &Path) -> String {
    target
        .file_name()
        .map(|n| n.to_string_lossy().trim_end_matches(GRAPH_SUFFIX).to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "converted".into())
}

/// What a conversion wrote.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Converted {
    /// The written `.matgraph.ron`.
    pub path: PathBuf,
    /// Nodes in the graph.
    pub nodes: usize,
    /// Parameter names.
    pub params: Vec<String>,
    /// Texture names.
    pub textures: Vec<String>,
    /// What the graph does not carry.
    pub lost: Vec<LostFeature>,
}

fn refuse(code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

/// Converts `material` (read from `source`, or the Material panel's copy of it) and writes the
/// graph to `target` atomically. An existing target is refused unless `overwrite`.
///
/// # Errors
///
/// `material_convert_exists` (the target exists), `material_convert_bad_target` (not a
/// `.matgraph.ron`), `material_convert_failed` (the graph did not serialize or the write failed).
pub fn write_conversion(
    material: &MaterialAssetRon,
    target: &Path,
    overwrite: bool,
) -> Result<Converted, RpcError> {
    let target_name = target.to_string_lossy();
    if !target_name.ends_with(GRAPH_SUFFIX) {
        return Err(refuse(
            "material_convert_bad_target",
            format!("{target_name} is not a {GRAPH_SUFFIX} path"),
            "name the target <name>.matgraph.ron",
        ));
    }
    if target.exists() && !overwrite {
        return Err(refuse(
            "material_convert_exists",
            format!("{target_name} exists"),
            "pass overwrite: true, or another target",
        ));
    }
    let conversion = graph_from_material(material, &graph_name(target));
    let text = conversion.graph.to_ron().map_err(|e| {
        refuse(
            "material_convert_failed",
            format!("the graph did not serialize: {e}"),
            "",
        )
    })?;
    crate::atomic_write::write_atomic(target, text.as_bytes())
        .map_err(|e| refuse("material_convert_failed", e, "check the folder is writable"))?;
    Ok(Converted {
        path: target.to_path_buf(),
        nodes: conversion.graph.nodes.len(),
        params: conversion.graph.params.iter().map(|p| p.name.clone()).collect(),
        textures: conversion.graph.textures.iter().map(|t| t.name.clone()).collect(),
        lost: conversion.lost,
    })
}

/// `full` as the project-relative `assets/…` form, when it lies under `root`.
fn relative_to(root: &Path, full: &Path) -> Option<String> {
    full.strip_prefix(root)
        .ok()
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
}

/// Converts and opens: writes the graph of `material` to `target` and opens it in the material
/// graph editor (through the asset-open dispatcher, so the panel comes forward). Answers the
/// agent result.
///
/// # Errors
///
/// [`write_conversion`]'s codes, and the open's.
pub fn convert_and_open(
    world: &mut World,
    material: &MaterialAssetRon,
    source: &Path,
    target: &Path,
    overwrite: bool,
) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "material_convert_to_graph").entered();
    let converted = write_conversion(material, target, overwrite)?;
    let root = crate::agent_ext::agent_root(world);
    let rel = relative_to(&root, target);
    // A target outside the project is written but not opened (the editor opens project files).
    let opened = match &rel {
        Some(rel) => {
            crate::asset_open::open(world, rel)?;
            true
        }
        None => false,
    };
    Ok(json!({
        "source": relative_to(&root, source).unwrap_or_else(|| source.display().to_string()),
        "path": rel.unwrap_or_else(|| target.display().to_string()),
        "nodes": converted.nodes,
        "params": converted.params,
        "textures": converted.textures,
        "lost": converted.lost,
        "exact": converted.lost.is_empty(),
        "opened": opened,
    }))
}

/// `editor.material_convert_to_graph { path, target?, overwrite? }`.
fn convert_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`path` (a .material.ron, assets/…) is required"))?;
    let overwrite = match params.get("overwrite") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(RpcError::invalid_params("`overwrite` must be a boolean")),
    };
    if !path.ends_with(MATERIAL_SUFFIX) {
        return Err(refuse(
            "material_convert_not_material",
            format!("{path} is not a {MATERIAL_SUFFIX}"),
            "convert a preset material; a .matgraph.ron is already a graph",
        ));
    }
    let root = crate::agent_ext::agent_root(world);
    let rel = crate::asset_open::project_relative(path);
    let source = regia_agent::req_path::project_file_in(&root, "path", &rel)?;
    let bytes = regia_agent::confined_fs::read(&source).map_err(|e| {
        RpcError::not_found(
            format!("cannot read {rel}: {e}"),
            "the path is project-relative (assets/…); see editor.list_assets",
        )
    })?;
    let material = MaterialAssetRon::from_ron(&bytes).map_err(|e| {
        refuse(
            "material_convert_unreadable",
            format!("{rel} does not parse: {e}"),
            "fix the file in the Material panel first",
        )
    })?;
    let target = match params.get("target") {
        None | Some(Value::Null) => default_target(&source),
        Some(Value::String(t)) if !t.is_empty() => {
            regia_agent::req_path::project_path_in(&root, "target", &crate::asset_open::project_relative(t))?
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`target` must be a project-relative .matgraph.ron path",
            ));
        }
    };
    convert_and_open(world, &material, &source, &target, overwrite)
}

/// The Material panel's Convert to graph request, set by its button and finished by the shell
/// with world access ([`finish_panel_request`]).
#[derive(Clone, Debug, PartialEq)]
pub struct PanelConvertRequest {
    /// The panel's material as shown (unsaved edits included).
    pub material: MaterialAssetRon,
    /// The panel's file.
    pub source: PathBuf,
}

/// Finishes the Material panel's Convert to graph: writes `<stem>.matgraph.ron` beside the
/// material (refused when it exists) and opens it. Answers the panel's status line.
pub fn finish_panel_request(world: &mut World, request: &PanelConvertRequest) -> String {
    let target = default_target(&request.source);
    match convert_and_open(world, &request.material, &request.source, &target, false) {
        Ok(answer) => {
            let lost = answer["lost"].as_array().map_or(0, Vec::len);
            if lost == 0 {
                tr!(
                    "ed-material-convert-converted",
                    "Converted to { $path }",
                    path = target.display()
                )
            } else {
                tr!(
                    "ed-material-convert-converted-lossy",
                    "Converted to { $path }; { $n } unsupported parts were omitted",
                    path = target.display(),
                    n = lost
                )
            }
        }
        Err(err) => tr!(
            "ed-material-convert-failed",
            "Convert to graph failed: { $message }",
            message = err.message
        ),
    }
}

/// The conversion's agent method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.material_convert_to_graph",
            tool: "material_convert_to_graph",
            description: "Convert a preset .material.ron into an editable .matgraph.ron that draws the same surface (factors become parameters, maps become texture samples), write it atomically and open it in the material graph editor. lost lists what the graph cannot carry. Errors: material_convert_not_material, material_convert_unreadable, material_convert_exists, material_convert_bad_target, material_convert_failed.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "The source .material.ron (project-relative, assets/…).",
                },
                ParamSchema {
                    name: "target",
                    kind: "string",
                    required: false,
                    description: "The .matgraph.ron to write (default: <stem>.matgraph.ron beside the source).",
                },
                ParamSchema {
                    name: "overwrite",
                    kind: "boolean",
                    required: false,
                    description: "Replace an existing target (default false: refused).",
                },
            ],
            result: "{ source, path, nodes, params, textures, lost: [{ key, detail }], exact, opened }",
            mutating: true,
            permission: Permission::EditScene,
        },
        convert_method as Handler,
    )]
}

#[cfg(test)]
mod tests;
