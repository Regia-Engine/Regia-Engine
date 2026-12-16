// SPDX-License-Identifier: MPL-2.0
//! Material layer stack composition (MAT-10, `docs/specs/80-matgraph-remainder.md` § 14, ADR-14904).
//!
//! Resolves a [`MaterialGraph::layers`] stack of `.matlayer.ron` assets and optional blend
//! functions into a single flat [`MaterialGraph`] ready for [`crate::compile::compile`] and
//! cooking. Each layer's nodes, parameters, textures, switches, functions, and named reroutes
//! are scoped to their stack entry so two entries referencing the same `.matlayer.ron` asset
//! keep independent overrides and uniform slots.
//!
//! Stack evaluation walks entries from bottom (entry `0`, the fixed base) upward:
//! - Disabled entries are skipped without losing their stored overrides.
//! - Each layer may read shared surface inputs from the owning graph's [`SurfaceOutputs`] via
//!   `Node::Input("<slot>")`; layers that do not read them are unaffected.
//! - Upper entries with neither a blend function nor a mask node and with unit weight replace the
//!   accumulated surface channels; otherwise a scalar alpha clamped to `[0, 1]` mixes each active
//!   channel, with normals renormalized after linear blending.

use std::collections::{BTreeMap, BTreeSet};

use regia_render::surface_graph::GRAPH_TEXTURE_SLOTS;

use crate::compile::{MAX_PARAMS, MAX_STATIC_SWITCHES, fnv64, valid_name};
use crate::format::{
    FunctionSource, MATGRAPH_FORMAT_VERSION, MaterialFunction, MaterialGraph, Node, NormalSpace, ParamDecl,
    ParamValue, SurfaceOutputs, SwitchDecl, TextureDecl,
};
use crate::layer::{MaterialLayer, MaterialLayerSlot};

/// Maximum entries (base layer included) allowed in a single material's layer stack.
pub const MAX_MATERIAL_LAYERS: usize = 8;

/// Every [`LayerStackError::code`] value produced by layer-stack validation and composition.
pub const LAYER_STACK_ERROR_CODES: [&str; 10] = [
    "layer_limit",
    "layer_invalid",
    "layer_missing",
    "layer_empty_output",
    "layer_blend_invalid",
    "layer_override_invalid",
    "layer_texture_limit",
    "layer_param_limit",
    "layer_switch_limit",
    "layer_preview_invalid",
];

/// Failure returned by a layer or blend asset reader callback.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LayerReadError {
    /// The requested file does not exist.
    #[error("file not found: {0}")]
    NotFound(String),
    /// Reading the file failed (path rejected, permission denied, or IO error).
    #[error("{0}")]
    Io(String),
}

/// How [`compose_layer_stack`] reacts when an upper entry's `.matlayer.ron` file is missing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MissingLayerPolicy {
    /// Any missing layer asset fails composition with `layer_missing`.
    #[default]
    Error,
    /// Missing upper entries (`index >= 1`) are skipped with a warning and marked `missing: true`;
    /// a missing base entry (`index == 0`) still fails.
    SkipUpperWithWarning,
}

/// Which surface output [`compose_layer_stack`] produces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayerPreviewMode {
    /// Compose the entire enabled layer stack.
    #[default]
    Full,
    /// Output only stack entry `index`'s own surface channels (even if disabled in the stack).
    Solo(usize),
    /// Output stack entry `index`'s clamped blend factor as unlit grayscale (`vec3(alpha)`).
    Mask(usize),
}

/// Options controlling [`compose_layer_stack`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayerComposeOptions {
    /// Preview output selection (`Full`, `Solo`, or `Mask`).
    pub preview: LayerPreviewMode,
    /// Missing-file behavior for upper stack entries.
    pub missing_policy: MissingLayerPolicy,
}

/// A validation or composition error for a material layer stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerStackError {
    /// Stable lowercase error code (one of [`LAYER_STACK_ERROR_CODES`]).
    pub code: &'static str,
    /// Stack entry name when the problem belongs to a specific slot.
    pub entry: Option<String>,
    /// Asset path involved, if any.
    pub asset: Option<String>,
    /// Human-readable diagnostic message.
    pub message: String,
}

impl std::fmt::Display for LayerStackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.entry, &self.asset) {
            (Some(entry), Some(asset)) => write!(f, "layer `{entry}` ({asset}): {}", self.message),
            (Some(entry), None) => write!(f, "layer `{entry}`: {}", self.message),
            (None, Some(asset)) => write!(f, "{asset}: {}", self.message),
            (None, None) => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for LayerStackError {}

/// Per-entry metadata recorded during [`compose_layer_stack`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedLayerEntry {
    /// Bottom-to-top index in [`MaterialGraph::layers`] (`0` is the base layer).
    pub index: usize,
    /// Slot display name.
    pub name: String,
    /// Referenced `.matlayer.ron` path.
    pub layer: String,
    /// Optional blend function name or `.matfunc.ron` path.
    pub blend: Option<String>,
    /// Optional scalar mask node name in the owning graph.
    pub mask_node: Option<String>,
    /// Scalar weight in `0..=1`.
    pub weight: f32,
    /// Whether the entry is enabled in the stack.
    pub enabled: bool,
    /// True when the `.matlayer.ron` file was missing and skipped under
    /// [`MissingLayerPolicy::SkipUpperWithWarning`].
    pub missing: bool,
    /// Layer parameter name → composed graph parameter name (`layer_<slot>__<param>`).
    pub param_names: BTreeMap<String, String>,
    /// Layer texture name → composed graph texture name (`layer_<slot>__<texture>`).
    pub texture_names: BTreeMap<String, String>,
    /// Number of texture bindings contributed by this entry.
    pub texture_count: usize,
    /// Surface output slot names wired by this layer.
    pub output_slots: Vec<String>,
}

/// Summary report produced alongside a composed layer stack.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerStackReport {
    /// Total entries declared in [`MaterialGraph::layers`].
    pub entry_count: usize,
    /// Entries participating in the composed output.
    pub active_count: usize,
    /// Total texture bindings across the owning graph and active layers.
    pub texture_bindings: usize,
    /// Maximum allowed texture bindings (`GRAPH_TEXTURE_SLOTS`).
    pub texture_binding_limit: usize,
    /// Total parameter slots across the owning graph and active layers.
    pub param_slots: usize,
    /// Maximum allowed parameter slots (`MAX_PARAMS`).
    pub param_slot_limit: usize,
    /// Non-fatal warnings (for example, skipped missing upper layers).
    pub warnings: Vec<String>,
    /// Per-entry summaries in bottom-to-top order.
    pub entries: Vec<ResolvedLayerEntry>,
}

/// The result of composing a material's layer stack into a compilable flat graph.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposedLayerStack {
    /// Flat v7 graph with `layers` cleared and all active layer graphs and blends merged in.
    pub graph: MaterialGraph,
    /// Binding counts, warnings, and per-entry symbol mappings.
    pub report: LayerStackReport,
}

/// Sanitizes an arbitrary label to ASCII `[A-Za-z0-9_]` characters for identifier construction.
fn sanitize_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("entry");
    }
    out
}

/// Builds a valid `[A-Za-z0-9_]` identifier of length `1..=64` from `prefix` and `suffix`,
/// truncating and appending a deterministic 16-hex-char hash when needed.
fn bounded_ident(prefix: &str, suffix: &str, hash_seed: &str) -> String {
    let candidate = format!("{prefix}{suffix}");
    if candidate.len() <= 64 && valid_name(&candidate) {
        return candidate;
    }
    let digest = fnv64(hash_seed.as_bytes());
    let head_len = 64 - 17;
    let mut head: String = candidate.chars().take(head_len).collect();
    if head.is_empty() {
        head.push('l');
    }
    format!("{head}_{digest:016x}")
}

/// Deterministic composed parameter name for a layer parameter (`layer_<slot>__<param>`).
///
/// Material instances override per-layer parameters by naming this identifier in
/// [`crate::MaterialInstance::params`] without creating a new shader permutation.
#[must_use]
pub fn scoped_layer_param_name(slot_name: &str, param_name: &str) -> String {
    let prefix = format!("layer_{}__", sanitize_ident(slot_name));
    let suffix = sanitize_ident(param_name);
    bounded_ident(&prefix, &suffix, &format!("param:{slot_name}:{param_name}"))
}

/// Deterministic composed texture name for a layer texture (`layer_<slot>__<texture>`).
#[must_use]
pub fn scoped_layer_texture_name(slot_name: &str, texture_name: &str) -> String {
    let prefix = format!("layer_{}__", sanitize_ident(slot_name));
    let suffix = sanitize_ident(texture_name);
    bounded_ident(&prefix, &suffix, &format!("tex:{slot_name}:{texture_name}"))
}

/// Converts a standalone [`MaterialLayer`] into a compilable [`MaterialGraph`].
///
/// Any `Node::Input("<slot>")` nodes inside the layer are bound to the surface contract defaults
/// so the layer can be compiled and previewed on its own (matching solo preview with default
/// shared inputs).
#[must_use]
pub fn layer_to_standalone_graph(layer: &MaterialLayer) -> MaterialGraph {
    let mut graph = MaterialGraph::new(layer.name.clone());
    graph.format_version = MATGRAPH_FORMAT_VERSION;
    graph.params = layer.params.clone();
    graph.textures = layer.textures.clone();
    graph.switches = layer.switches.clone();
    graph.functions = layer.functions.clone();
    graph.output = layer.output.clone();
    let normal_space = layer.output.normal_space;
    for (name, node) in &layer.nodes {
        let resolved = match node {
            Node::Input(slot) => surface_default_node(slot, normal_space).unwrap_or_else(|| node.clone()),
            other => other.clone(),
        };
        graph.nodes.insert(name.clone(), resolved);
    }
    graph
}

/// The surface contract default node for one of the eight [`SurfaceOutputs::SLOTS`].
fn surface_default_node(slot: &str, normal_space: NormalSpace) -> Option<Node> {
    Some(match slot {
        "base_color" => Node::Vec3([0.8, 0.8, 0.8]),
        "alpha" => Node::Float(1.0),
        "metallic" => Node::Float(0.0),
        "roughness" => Node::Float(0.5),
        "normal" => match normal_space {
            NormalSpace::Tangent => Node::Vec3([0.0, 0.0, 1.0]),
            NormalSpace::World => Node::WorldNormal,
        },
        "occlusion" => Node::Float(1.0),
        "emissive" => Node::Vec3([0.0, 0.0, 0.0]),
        "world_position_offset" => Node::Vec3([0.0, 0.0, 0.0]),
        _ => return None,
    })
}

/// True when `output` wires at least one surface channel.
fn has_any_surface_output(output: &SurfaceOutputs) -> bool {
    SurfaceOutputs::SLOTS
        .iter()
        .any(|slot| output.get(slot).is_some())
}

/// Preserves `Color` vs `Vec3` variant when both have width 3.
fn coerce_param_variant(declared: ParamValue, value: ParamValue) -> ParamValue {
    match (declared, value) {
        (ParamValue::Color(_), ParamValue::Vec3(v)) => ParamValue::Color(v),
        (ParamValue::Vec3(_), ParamValue::Color(v)) => ParamValue::Vec3(v),
        _ => value,
    }
}

/// Allocates a unique node name in `nodes` starting from `preferred`.
fn alloc_node(nodes: &mut BTreeMap<String, Node>, preferred: &str, node: Node) -> String {
    let base = if preferred.len() <= 64 && valid_name(preferred) {
        preferred.to_string()
    } else {
        bounded_ident("ml_", preferred, preferred)
    };
    if !nodes.contains_key(&base) {
        nodes.insert(base.clone(), node);
        return base;
    }
    for n in 1u32.. {
        let suffix = format!("_{n}");
        let candidate = bounded_ident(&base, &suffix, &format!("{base}:{n}"));
        if !nodes.contains_key(&candidate) {
            nodes.insert(candidate.clone(), node);
            return candidate;
        }
    }
    unreachable!("u32 sequence exhausted")
}

/// Allocates a unique identifier avoiding all names in `used`.
fn alloc_unique_ident(used: &mut BTreeSet<String>, preferred: String) -> String {
    if used.insert(preferred.clone()) {
        return preferred;
    }
    for n in 1u32.. {
        let candidate = bounded_ident(&preferred, &format!("_{n}"), &format!("{preferred}:{n}"));
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("u32 sequence exhausted")
}

/// Rewrites one node input string (plain `node` or multi-output `node.field`) through `map`.
fn rewrite_input(input: &mut String, map: &BTreeMap<String, String>) {
    if input.is_empty() {
        return;
    }
    if let Some(mapped) = map.get(input.as_str()) {
        *input = mapped.clone();
        return;
    }
    if let Some((base, field)) = input.rsplit_once('.')
        && let Some(mapped) = map.get(base)
    {
        *input = format!("{mapped}.{field}");
    }
}

/// Composed-graph name prefix (`ml<idx>_<kind>`) for the symbols stack entry `idx` contributes.
///
/// A soloed entry is the only entry in the composed graph, so it keeps its own node, function,
/// switch and reroute names: generated WGSL names nodes in its comments and the shader key hashes
/// that text, so prefixed names would give solo preview a different key from
/// [`layer_to_standalone_graph`] of the same layer.
fn entry_prefix(idx: usize, solo: bool, kind: &str) -> String {
    if solo {
        String::new()
    } else {
        format!("ml{idx}_{kind}")
    }
}

/// Rewrites every reference inside a layer's node to its composed-graph symbols.
fn rewrite_layer_node(
    mut node: Node,
    node_map: &BTreeMap<String, String>,
    param_map: &BTreeMap<String, String>,
    tex_map: &BTreeMap<String, String>,
    switch_map: &BTreeMap<String, String>,
    func_map: &BTreeMap<String, String>,
    reroute_prefix: &str,
) -> Node {
    node.map_inputs(|input| rewrite_input(input, node_map));
    match &mut node {
        Node::Param(name) => {
            if let Some(mapped) = param_map.get(name.as_str()) {
                *name = mapped.clone();
            }
        }
        Node::Sample { texture, .. } | Node::Triplanar { texture, .. } | Node::Parallax { texture, .. } => {
            if let Some(mapped) = tex_map.get(texture.as_str()) {
                *texture = mapped.clone();
            }
        }
        Node::Code { textures, .. } => {
            for texture in textures {
                if let Some(mapped) = tex_map.get(texture.as_str()) {
                    *texture = mapped.clone();
                }
            }
        }
        Node::Switch { switch, .. } => {
            if let Some(mapped) = switch_map.get(switch.as_str()) {
                *switch = mapped.clone();
            }
        }
        Node::Call { function, .. } => {
            if let Some(mapped) = func_map.get(function.as_str()) {
                *function = mapped.clone();
            }
        }
        Node::NamedRerouteDecl { name, .. } => {
            if !name.is_empty() {
                *name = bounded_ident(reroute_prefix, name, &format!("{reroute_prefix}{name}"));
            }
        }
        Node::NamedRerouteUse(name) => {
            if !name.is_empty() {
                *name = bounded_ident(reroute_prefix, name, &format!("{reroute_prefix}{name}"));
            }
        }
        Node::TexCoord
        | Node::TexCoord1
        | Node::ObjectPosition
        | Node::VertexColor
        | Node::WorldPosition
        | Node::WorldNormal
        | Node::ViewDirection
        | Node::CameraDistance
        | Node::Time
        | Node::Wind
        | Node::SharedParam { .. }
        | Node::Input(_)
        | Node::Float(_)
        | Node::Vec2(_)
        | Node::Vec3(_)
        | Node::Vec4(_)
        | Node::UvTransform { .. }
        | Node::Add(_, _)
        | Node::Sub(_, _)
        | Node::Mul(_, _)
        | Node::Div(_, _)
        | Node::Min(_, _)
        | Node::Max(_, _)
        | Node::Pow(_, _)
        | Node::Dot(_, _)
        | Node::Lerp { .. }
        | Node::Smoothstep { .. }
        | Node::Saturate(_)
        | Node::OneMinus(_)
        | Node::Abs(_)
        | Node::Normalize(_)
        | Node::Length(_)
        | Node::Sin(_)
        | Node::Cos(_)
        | Node::Frac(_)
        | Node::Swizzle { .. }
        | Node::Append(_, _)
        | Node::Fresnel { .. }
        | Node::HeightBlend { .. }
        | Node::UnpackNormal(_)
        | Node::NormalStrength { .. }
        | Node::BlendNormals { .. }
        | Node::Noise { .. } => {}
    }
    node
}

/// Resolves a blend reference: an inline/file function in `graph.functions` or a `.matfunc.ron` path.
fn load_blend_function(
    graph: &MaterialGraph,
    blend_ref: &str,
    read_file: &mut dyn FnMut(&str) -> Result<String, LayerReadError>,
) -> Result<MaterialFunction, String> {
    if let Some(source) = graph.functions.get(blend_ref) {
        return match source {
            FunctionSource::Inline(func) => Ok(func.clone()),
            FunctionSource::File(path) => {
                let text = read_file(path).map_err(|e| format!("{path}: {e}"))?;
                MaterialFunction::from_ron(&text).map_err(|e| format!("{path}: {e}"))
            }
        };
    }
    let text = read_file(blend_ref).map_err(|e| format!("{blend_ref}: {e}"))?;
    MaterialFunction::from_ron(&text).map_err(|e| format!("{blend_ref}: {e}"))
}

/// Rewrites `Param` references inside a blend function body for overrides declared on the slot.
fn rewrite_blend_params(
    func: &mut MaterialFunction,
    slot: &MaterialLayerSlot,
    used_params: &mut BTreeSet<String>,
    composed_params: &mut Vec<ParamDecl>,
    owner_params: &BTreeMap<String, ParamDecl>,
    consumed_overrides: &mut BTreeSet<String>,
    errors: &mut Vec<LayerStackError>,
) {
    let referenced: BTreeSet<String> = func
        .nodes
        .values()
        .filter_map(|n| match n {
            Node::Param(p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    let mut remap: BTreeMap<String, String> = BTreeMap::new();
    for pname in referenced {
        if let Some(&override_val) = slot.param_overrides.get(&pname) {
            if !override_val.is_finite() {
                errors.push(LayerStackError {
                    code: "layer_override_invalid",
                    entry: Some(slot.name.clone()),
                    asset: slot.blend.clone(),
                    message: format!("blend parameter override `{pname}` is not finite"),
                });
                continue;
            }
            let declared_val = owner_params
                .get(&pname)
                .map(|p| coerce_param_variant(p.value, override_val))
                .unwrap_or(override_val);
            if let Some(owner_decl) = owner_params.get(&pname)
                && owner_decl.value.value_type() != override_val.value_type()
            {
                errors.push(LayerStackError {
                    code: "layer_override_invalid",
                    entry: Some(slot.name.clone()),
                    asset: slot.blend.clone(),
                    message: format!(
                        "blend parameter `{pname}` expects {:?}, got {:?}",
                        owner_decl.value.value_type(),
                        override_val.value_type()
                    ),
                });
                continue;
            }
            let scoped = alloc_unique_ident(used_params, scoped_layer_param_name(&slot.name, &pname));
            if composed_params.len() >= MAX_PARAMS {
                errors.push(LayerStackError {
                    code: "layer_param_limit",
                    entry: Some(slot.name.clone()),
                    asset: slot.blend.clone(),
                    message: format!(
                        "parameter slot limit ({MAX_PARAMS}) exceeded by entry `{}`",
                        slot.name
                    ),
                });
                continue;
            }
            composed_params.push(ParamDecl::new(scoped.clone(), declared_val));
            remap.insert(pname.clone(), scoped);
            consumed_overrides.insert(pname);
        }
    }
    if !remap.is_empty() {
        for node in func.nodes.values_mut() {
            if let Node::Param(name) = node
                && let Some(scoped) = remap.get(name.as_str())
            {
                *name = scoped.clone();
            }
        }
    }
}

/// Composes `graph.layers` into a single flat [`MaterialGraph`] ready for compilation.
///
/// When `graph.layers` is empty and `options.preview` is [`LayerPreviewMode::Full`], returns a
/// clone of `graph` unchanged.
///
/// `read_file` loads `.matlayer.ron` and `.matfunc.ron` paths (project-relative).
///
/// # Errors
///
/// Returns every validation, resolution, or resource-limit error found.
pub fn compose_layer_stack(
    graph: &MaterialGraph,
    read_file: &mut dyn FnMut(&str) -> Result<String, LayerReadError>,
    options: &LayerComposeOptions,
) -> Result<ComposedLayerStack, Vec<LayerStackError>> {
    if graph.layers.is_empty() {
        if let LayerPreviewMode::Solo(idx) | LayerPreviewMode::Mask(idx) = options.preview {
            return Err(vec![LayerStackError {
                code: "layer_preview_invalid",
                entry: None,
                asset: None,
                message: format!("cannot preview layer entry {idx}: material has no layers"),
            }]);
        }
        return Ok(ComposedLayerStack {
            graph: graph.clone(),
            report: LayerStackReport {
                texture_binding_limit: GRAPH_TEXTURE_SLOTS,
                param_slot_limit: MAX_PARAMS,
                ..LayerStackReport::default()
            },
        });
    }

    let mut errors: Vec<LayerStackError> = Vec::new();
    if graph.layers.len() > MAX_MATERIAL_LAYERS {
        errors.push(LayerStackError {
            code: "layer_limit",
            entry: graph.layers.get(MAX_MATERIAL_LAYERS).map(|s| s.name.clone()),
            asset: None,
            message: format!(
                "layer stack has {} entries; at most {MAX_MATERIAL_LAYERS} (base included)",
                graph.layers.len()
            ),
        });
    }

    match options.preview {
        LayerPreviewMode::Full => {}
        LayerPreviewMode::Solo(idx) | LayerPreviewMode::Mask(idx) => {
            if idx >= graph.layers.len() {
                errors.push(LayerStackError {
                    code: "layer_preview_invalid",
                    entry: None,
                    asset: None,
                    message: format!(
                        "layer entry {idx} is out of range (stack has {} entries)",
                        graph.layers.len()
                    ),
                });
            }
        }
    }

    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    for (idx, slot) in graph.layers.iter().enumerate() {
        if slot.name.trim().is_empty() {
            errors.push(LayerStackError {
                code: "layer_invalid",
                entry: Some(format!("#{idx}")),
                asset: None,
                message: "layer entry name cannot be empty".to_string(),
            });
        } else if !seen_names.insert(slot.name.clone()) {
            errors.push(LayerStackError {
                code: "layer_invalid",
                entry: Some(slot.name.clone()),
                asset: None,
                message: format!("duplicate layer entry name `{}`", slot.name),
            });
        }
        if slot.layer.trim().is_empty() {
            errors.push(LayerStackError {
                code: "layer_invalid",
                entry: Some(slot.name.clone()),
                asset: None,
                message: "layer entry needs a `.matlayer.ron` asset path".to_string(),
            });
        }
        if !(slot.weight.is_finite() && (0.0..=1.0).contains(&slot.weight)) {
            errors.push(LayerStackError {
                code: "layer_invalid",
                entry: Some(slot.name.clone()),
                asset: Some(slot.layer.clone()),
                message: format!("layer weight {} must be finite and in 0..=1", slot.weight),
            });
        }
        if idx == 0 && !slot.enabled {
            errors.push(LayerStackError {
                code: "layer_invalid",
                entry: Some(slot.name.clone()),
                asset: Some(slot.layer.clone()),
                message: "the base layer (entry 0) cannot be disabled".to_string(),
            });
        }
        for (k, v) in &slot.param_overrides {
            if !v.is_finite() {
                errors.push(LayerStackError {
                    code: "layer_override_invalid",
                    entry: Some(slot.name.clone()),
                    asset: Some(slot.layer.clone()),
                    message: format!("parameter override `{k}` is not finite"),
                });
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    // Mask preview of entry 0 (the base layer) is uniformly 1.0 (white, unlit).
    if options.preview == LayerPreviewMode::Mask(0) {
        let mut mask_graph = MaterialGraph::new(graph.name.clone());
        mask_graph.shading = graph.shading;
        mask_graph.shading.unlit = true;
        mask_graph
            .nodes
            .insert("ml_mask_white".to_string(), Node::Vec3([1.0, 1.0, 1.0]));
        mask_graph.output.base_color = Some("ml_mask_white".to_string());
        let report = LayerStackReport {
            entry_count: graph.layers.len(),
            active_count: 1,
            texture_bindings: 0,
            texture_binding_limit: GRAPH_TEXTURE_SLOTS,
            param_slots: 0,
            param_slot_limit: MAX_PARAMS,
            warnings: Vec::new(),
            entries: Vec::new(),
        };
        return Ok(ComposedLayerStack {
            graph: mask_graph,
            report,
        });
    }

    // Start from the owning graph (retaining its nodes for mask_node and shared inputs).
    let shared_inputs = graph.output.clone();
    let owner_params: BTreeMap<String, ParamDecl> =
        graph.params.iter().map(|p| (p.name.clone(), p.clone())).collect();
    let mut composed = graph.clone();
    composed.layers.clear();
    composed.output = SurfaceOutputs::default();
    composed.output.normal_space = shared_inputs.normal_space;

    let mut used_params: BTreeSet<String> = composed.params.iter().map(|p| p.name.clone()).collect();
    let mut used_textures: BTreeSet<String> = composed.textures.iter().map(|t| t.name.clone()).collect();
    let mut used_switches: BTreeSet<String> = composed.switches.iter().map(|s| s.name.clone()).collect();
    let mut used_functions: BTreeSet<String> = composed.functions.keys().cloned().collect();

    let mut report = LayerStackReport {
        entry_count: graph.layers.len(),
        active_count: 0,
        texture_bindings: composed.textures.len(),
        texture_binding_limit: GRAPH_TEXTURE_SLOTS,
        param_slots: composed.params.len(),
        param_slot_limit: MAX_PARAMS,
        warnings: Vec::new(),
        entries: Vec::with_capacity(graph.layers.len()),
    };

    let solo_index = match options.preview {
        LayerPreviewMode::Solo(idx) => Some(idx),
        _ => None,
    };
    let mask_index = match options.preview {
        LayerPreviewMode::Mask(idx) => Some(idx),
        _ => None,
    };

    let mut accum = SurfaceOutputs {
        normal_space: shared_inputs.normal_space,
        ..SurfaceOutputs::default()
    };
    let mut mask_preview_alpha: Option<String> = None;

    for (idx, slot) in graph.layers.iter().enumerate() {
        let participates = match options.preview {
            LayerPreviewMode::Full => slot.enabled,
            LayerPreviewMode::Solo(target) => idx == target,
            LayerPreviewMode::Mask(target) => idx == target || (idx < target && slot.enabled),
        };

        let mut entry_summary = ResolvedLayerEntry {
            index: idx,
            name: slot.name.clone(),
            layer: slot.layer.clone(),
            blend: slot.blend.clone(),
            mask_node: slot.mask_node.clone(),
            weight: slot.weight,
            enabled: slot.enabled,
            missing: false,
            param_names: BTreeMap::new(),
            texture_names: BTreeMap::new(),
            texture_count: 0,
            output_slots: Vec::new(),
        };

        if !participates {
            report.entries.push(entry_summary);
            continue;
        }
        let solo_entry = solo_index == Some(idx);

        // Load and parse the `.matlayer.ron` asset.
        let layer_text = match read_file(&slot.layer) {
            Ok(text) => text,
            Err(LayerReadError::NotFound(_))
                if idx > 0
                    && solo_index != Some(idx)
                    && mask_index != Some(idx)
                    && options.missing_policy == MissingLayerPolicy::SkipUpperWithWarning =>
            {
                entry_summary.missing = true;
                report.warnings.push(format!(
                    "entry `{}` references missing layer `{}`; skipped",
                    slot.name, slot.layer
                ));
                report.entries.push(entry_summary);
                continue;
            }
            Err(err) => {
                errors.push(LayerStackError {
                    code: "layer_missing",
                    entry: Some(slot.name.clone()),
                    asset: Some(slot.layer.clone()),
                    message: format!("cannot read layer asset `{}`: {err}", slot.layer),
                });
                report.entries.push(entry_summary);
                continue;
            }
        };

        let mut layer = match MaterialLayer::from_ron(&layer_text) {
            Ok(layer) => layer,
            Err(err) => {
                errors.push(LayerStackError {
                    code: "layer_invalid",
                    entry: Some(slot.name.clone()),
                    asset: Some(slot.layer.clone()),
                    message: format!("failed to parse layer `{}`: {err}", slot.layer),
                });
                report.entries.push(entry_summary);
                continue;
            }
        };

        if !has_any_surface_output(&layer.output) {
            errors.push(LayerStackError {
                code: "layer_empty_output",
                entry: Some(slot.name.clone()),
                asset: Some(slot.layer.clone()),
                message: format!("layer asset `{}` has no surface outputs wired", slot.layer),
            });
            report.entries.push(entry_summary);
            continue;
        }

        // Resolve any external `.matfunc.ron` functions declared inside the layer.
        let mut func_load_failed = false;
        let mut resolved_layer_funcs: BTreeMap<String, FunctionSource> = BTreeMap::new();
        for (fname, source) in &layer.functions {
            match source {
                FunctionSource::Inline(f) => {
                    resolved_layer_funcs.insert(fname.clone(), FunctionSource::Inline(f.clone()));
                }
                FunctionSource::File(fpath) => match read_file(fpath) {
                    Ok(ftext) => match MaterialFunction::from_ron(&ftext) {
                        Ok(f) => {
                            resolved_layer_funcs.insert(fname.clone(), FunctionSource::Inline(f));
                        }
                        Err(err) => {
                            errors.push(LayerStackError {
                                code: "layer_invalid",
                                entry: Some(slot.name.clone()),
                                asset: Some(fpath.clone()),
                                message: format!("layer function `{fname}` ({fpath}): {err}"),
                            });
                            func_load_failed = true;
                        }
                    },
                    Err(err) => {
                        errors.push(LayerStackError {
                            code: "layer_invalid",
                            entry: Some(slot.name.clone()),
                            asset: Some(fpath.clone()),
                            message: format!("cannot read layer function `{fname}` ({fpath}): {err}"),
                        });
                        func_load_failed = true;
                    }
                },
            }
        }
        if func_load_failed {
            report.entries.push(entry_summary);
            continue;
        }
        layer.functions = resolved_layer_funcs;

        // Track overrides consumed by this layer or its blend function.
        let mut consumed_param_overrides: BTreeSet<String> = BTreeSet::new();

        // Merge layer parameters with per-slot overrides.
        let mut param_map: BTreeMap<String, String> = BTreeMap::new();
        for decl in &layer.params {
            let effective_value = match slot.param_overrides.get(&decl.name) {
                Some(&over) => {
                    if over.value_type() != decl.value.value_type() {
                        errors.push(LayerStackError {
                            code: "layer_override_invalid",
                            entry: Some(slot.name.clone()),
                            asset: Some(slot.layer.clone()),
                            message: format!(
                                "parameter `{}` expects {:?}, got {:?}",
                                decl.name,
                                decl.value.value_type(),
                                over.value_type()
                            ),
                        });
                        continue;
                    }
                    consumed_param_overrides.insert(decl.name.clone());
                    coerce_param_variant(decl.value, over)
                }
                None => decl.value,
            };
            if composed.params.len() >= MAX_PARAMS {
                errors.push(LayerStackError {
                    code: "layer_param_limit",
                    entry: Some(slot.name.clone()),
                    asset: Some(slot.layer.clone()),
                    message: format!(
                        "parameter slot limit ({MAX_PARAMS}) exceeded by entry `{}`",
                        slot.name
                    ),
                });
                break;
            }
            let scoped =
                alloc_unique_ident(&mut used_params, scoped_layer_param_name(&slot.name, &decl.name));
            let mut merged_decl = decl.clone();
            merged_decl.name = scoped.clone();
            merged_decl.value = effective_value;
            if merged_decl.category.is_empty() {
                merged_decl.category = slot.name.clone();
            }
            composed.params.push(merged_decl);
            param_map.insert(decl.name.clone(), scoped.clone());
            entry_summary.param_names.insert(decl.name.clone(), scoped);
        }

        // Merge layer textures with per-slot overrides and enforce GRAPH_TEXTURE_SLOTS.
        let mut tex_map: BTreeMap<String, String> = BTreeMap::new();
        let mut declared_tex_names: BTreeSet<&str> = BTreeSet::new();
        for decl in &layer.textures {
            declared_tex_names.insert(decl.name.as_str());
            if composed.textures.len() >= GRAPH_TEXTURE_SLOTS {
                errors.push(LayerStackError {
                    code: "layer_texture_limit",
                    entry: Some(slot.name.clone()),
                    asset: Some(slot.layer.clone()),
                    message: format!(
                        "texture binding limit ({GRAPH_TEXTURE_SLOTS}) exceeded by entry `{}` ({} total)",
                        slot.name,
                        composed.textures.len() + 1
                    ),
                });
                break;
            }
            let scoped = alloc_unique_ident(
                &mut used_textures,
                scoped_layer_texture_name(&slot.name, &decl.name),
            );
            let path = slot
                .texture_overrides
                .get(&decl.name)
                .cloned()
                .unwrap_or_else(|| decl.path.clone());
            composed.textures.push(TextureDecl {
                name: scoped.clone(),
                path,
                color_space: decl.color_space,
            });
            tex_map.insert(decl.name.clone(), scoped.clone());
            entry_summary.texture_names.insert(decl.name.clone(), scoped);
            entry_summary.texture_count += 1;
        }
        for over_tex in slot.texture_overrides.keys() {
            if !declared_tex_names.contains(over_tex.as_str()) {
                errors.push(LayerStackError {
                    code: "layer_override_invalid",
                    entry: Some(slot.name.clone()),
                    asset: Some(slot.layer.clone()),
                    message: format!(
                        "texture override `{over_tex}` is not declared by layer `{}`",
                        slot.layer
                    ),
                });
            }
        }

        // Merge layer static switches.
        let mut switch_map: BTreeMap<String, String> = BTreeMap::new();
        for decl in &layer.switches {
            if composed.switches.len() >= MAX_STATIC_SWITCHES {
                errors.push(LayerStackError {
                    code: "layer_switch_limit",
                    entry: Some(slot.name.clone()),
                    asset: Some(slot.layer.clone()),
                    message: format!(
                        "static switch limit ({MAX_STATIC_SWITCHES}) exceeded by entry `{}`",
                        slot.name
                    ),
                });
                break;
            }
            let scoped = alloc_unique_ident(
                &mut used_switches,
                bounded_ident(
                    &entry_prefix(idx, solo_entry, "sw_"),
                    &sanitize_ident(&decl.name),
                    &format!("sw:{idx}:{}", decl.name),
                ),
            );
            let mut merged = SwitchDecl::new(scoped.clone(), decl.default);
            merged.tiers = decl.tiers.clone();
            composed.switches.push(merged);
            switch_map.insert(decl.name.clone(), scoped);
        }

        // Merge layer functions, rewriting their internal param/texture/switch refs.
        let mut func_map: BTreeMap<String, String> = BTreeMap::new();
        let reroute_prefix = entry_prefix(idx, solo_entry, "rr_");
        for fname in layer.functions.keys() {
            let scoped = alloc_unique_ident(
                &mut used_functions,
                bounded_ident(
                    &entry_prefix(idx, solo_entry, "fn_"),
                    &sanitize_ident(fname),
                    &format!("fn:{idx}:{fname}"),
                ),
            );
            func_map.insert(fname.clone(), scoped);
        }
        for (fname, source) in layer.functions {
            if let FunctionSource::Inline(mut func) = source {
                let empty_nodes = BTreeMap::new();
                for node in func.nodes.values_mut() {
                    let old = node.clone();
                    *node = rewrite_layer_node(
                        old,
                        &empty_nodes,
                        &param_map,
                        &tex_map,
                        &switch_map,
                        &func_map,
                        &reroute_prefix,
                    );
                }
                if let Some(scoped) = func_map.get(&fname) {
                    composed
                        .functions
                        .insert(scoped.clone(), FunctionSource::Inline(func));
                }
            }
        }

        // Map layer nodes (handling shared inputs via `Node::Input("<slot>")`).
        let mut node_map: BTreeMap<String, String> = BTreeMap::new();
        let mut shared_input_nodes: BTreeMap<String, Node> = BTreeMap::new();
        let normal_space = if layer.output.normal.is_some() {
            layer.output.normal_space
        } else {
            accum.normal_space
        };
        for (nname, node) in &layer.nodes {
            if let Node::Input(input_slot) = node {
                if !SurfaceOutputs::SLOTS.contains(&input_slot.as_str()) {
                    errors.push(LayerStackError {
                        code: "layer_invalid",
                        entry: Some(slot.name.clone()),
                        asset: Some(slot.layer.clone()),
                        message: format!(
                            "layer `{}` has unknown shared input `{input_slot}` (expected one of {})",
                            slot.layer,
                            SurfaceOutputs::SLOTS.join(", ")
                        ),
                    });
                    continue;
                }
                if let Some(owner_node) = shared_inputs.get(input_slot) {
                    node_map.insert(nname.clone(), owner_node.to_string());
                } else if let Some(default_node) = surface_default_node(input_slot, normal_space) {
                    let preferred = format!(
                        "{}{}",
                        entry_prefix(idx, solo_entry, "in_"),
                        sanitize_ident(nname)
                    );
                    let allocated = alloc_node(&mut composed.nodes, &preferred, default_node);
                    node_map.insert(nname.clone(), allocated);
                }
            } else {
                let preferred = format!("{}{}", entry_prefix(idx, solo_entry, ""), sanitize_ident(nname));
                // Reserve the node name before inserting rewritten nodes so mutual references resolve.
                let placeholder = alloc_node(&mut composed.nodes, &preferred, Node::Float(0.0));
                node_map.insert(nname.clone(), placeholder);
                shared_input_nodes.insert(nname.clone(), node.clone());
            }
        }
        for (nname, node) in shared_input_nodes {
            if let Some(dest) = node_map.get(&nname) {
                let rewritten = rewrite_layer_node(
                    node,
                    &node_map,
                    &param_map,
                    &tex_map,
                    &switch_map,
                    &func_map,
                    &reroute_prefix,
                );
                composed.nodes.insert(dest.clone(), rewritten);
            }
        }

        // Resolve this layer's mapped surface outputs.
        let mut layer_out = SurfaceOutputs {
            normal_space: layer.output.normal_space,
            ..SurfaceOutputs::default()
        };
        for s in SurfaceOutputs::SLOTS {
            if let Some(raw_ref) = layer.output.get(s) {
                let mut mapped = raw_ref.to_string();
                rewrite_input(&mut mapped, &node_map);
                let _ = layer_out.set(s, Some(mapped));
                entry_summary.output_slots.push(s.to_string());
            }
        }

        // Load optional blend function (only used when idx > 0 and not in solo mode).
        let needs_blend = idx > 0 && solo_index.is_none();
        let mut blend_func = None;
        if needs_blend && let Some(blend_ref) = slot.blend.as_deref().filter(|s| !s.is_empty()) {
            match load_blend_function(graph, blend_ref, read_file) {
                Ok(mut func) => {
                    rewrite_blend_params(
                        &mut func,
                        slot,
                        &mut used_params,
                        &mut composed.params,
                        &owner_params,
                        &mut consumed_param_overrides,
                        &mut errors,
                    );
                    blend_func = Some((blend_ref.to_string(), func));
                }
                Err(why) => {
                    errors.push(LayerStackError {
                        code: "layer_blend_invalid",
                        entry: Some(slot.name.clone()),
                        asset: Some(blend_ref.to_string()),
                        message: format!("cannot load blend `{blend_ref}`: {why}"),
                    });
                }
            }
        }

        // Verify every param_override was declared by either the layer or its blend function.
        // In solo preview of an entry with a blend, skip rejecting overrides that belong to the blend.
        let check_unknown_overrides =
            solo_index != Some(idx) || slot.blend.as_deref().is_none_or(str::is_empty);
        if check_unknown_overrides {
            for over_param in slot.param_overrides.keys() {
                if !consumed_param_overrides.contains(over_param) {
                    errors.push(LayerStackError {
                        code: "layer_override_invalid",
                        entry: Some(slot.name.clone()),
                        asset: Some(slot.layer.clone()),
                        message: format!(
                            "parameter override `{over_param}` is not declared by layer `{}`",
                            slot.layer
                        ),
                    });
                }
            }
        }

        report.active_count += 1;
        report.entries.push(entry_summary);

        // If soloing this entry, its outputs become the composed graph's outputs directly.
        if solo_index == Some(idx) {
            accum = layer_out;
            break;
        }

        // Base layer initializes the surface state.
        if idx == 0 {
            accum = layer_out;
            continue;
        }

        // Compute effective clamped blend alpha for upper entry `idx`.
        let has_blend_fn = blend_func.is_some();
        let has_mask_node = slot.mask_node.as_deref().is_some_and(|m| !m.is_empty());
        let unit_weight = (slot.weight - 1.0).abs() <= f32::EPSILON;
        let wholesale_replace = !has_blend_fn && !has_mask_node && unit_weight;

        let alpha_node = if wholesale_replace {
            if mask_index == Some(idx) {
                Some(alloc_node(
                    &mut composed.nodes,
                    &format!("ml{idx}_alpha_one"),
                    Node::Float(1.0),
                ))
            } else {
                None
            }
        } else {
            let mut factor: Option<String> = None;
            let mut consumed_mask = false;
            let mut consumed_weight = false;

            if let Some((blend_ref, func)) = blend_func {
                let out_name = if func.outputs.contains_key("alpha") {
                    Some("alpha".to_string())
                } else if func.outputs.len() == 1 {
                    func.outputs.keys().next().cloned()
                } else {
                    errors.push(LayerStackError {
                        code: "layer_blend_invalid",
                        entry: Some(slot.name.clone()),
                        asset: Some(blend_ref.clone()),
                        message: format!(
                            "blend `{blend_ref}` has {} outputs; declare a single output or an `alpha` output",
                            func.outputs.len()
                        ),
                    });
                    None
                };

                if let Some(out_name) = out_name {
                    let mut args: BTreeMap<String, String> = BTreeMap::new();
                    let mut args_ok = true;
                    for input in &func.inputs {
                        if input.name == "mask" {
                            consumed_mask = true;
                            let mask_expr = match slot.mask_node.as_deref().filter(|m| !m.is_empty()) {
                                Some(m) => {
                                    if !composed.nodes.contains_key(m) {
                                        errors.push(LayerStackError {
                                            code: "layer_blend_invalid",
                                            entry: Some(slot.name.clone()),
                                            asset: None,
                                            message: format!("mask_node `{m}` does not exist in the graph"),
                                        });
                                        args_ok = false;
                                        continue;
                                    }
                                    alloc_node(
                                        &mut composed.nodes,
                                        &format!("ml{idx}_mask_sat"),
                                        Node::Saturate(m.to_string()),
                                    )
                                }
                                None => alloc_node(
                                    &mut composed.nodes,
                                    &format!("ml{idx}_mask_one"),
                                    Node::Float(1.0),
                                ),
                            };
                            args.insert(input.name.clone(), mask_expr);
                        } else if input.name == "weight" {
                            consumed_weight = true;
                            let w_node = alloc_node(
                                &mut composed.nodes,
                                &format!("ml{idx}_weight"),
                                Node::Float(slot.weight),
                            );
                            args.insert(input.name.clone(), w_node);
                        } else if let Some(ch) = input.name.strip_prefix("below_")
                            && SurfaceOutputs::SLOTS.contains(&ch)
                        {
                            let expr = match accum.get(ch) {
                                Some(n) => n.to_string(),
                                None => {
                                    let def = surface_default_node(ch, accum.normal_space)
                                        .unwrap_or(Node::Float(0.0));
                                    alloc_node(&mut composed.nodes, &format!("ml{idx}_below_{ch}"), def)
                                }
                            };
                            args.insert(input.name.clone(), expr);
                        } else if let Some(ch) = input.name.strip_prefix("layer_")
                            && SurfaceOutputs::SLOTS.contains(&ch)
                        {
                            let expr = match layer_out.get(ch) {
                                Some(n) => n.to_string(),
                                None => {
                                    let def = surface_default_node(ch, layer_out.normal_space)
                                        .unwrap_or(Node::Float(0.0));
                                    alloc_node(&mut composed.nodes, &format!("ml{idx}_layer_{ch}"), def)
                                }
                            };
                            args.insert(input.name.clone(), expr);
                        } else if input.optional {
                            // Leave omitted so lowering uses `input.default`.
                        } else {
                            errors.push(LayerStackError {
                                code: "layer_blend_invalid",
                                entry: Some(slot.name.clone()),
                                asset: Some(blend_ref.clone()),
                                message: format!(
                                    "blend `{blend_ref}` requires unsupported input `{}` (supported: below_<slot>, layer_<slot>, mask, weight)",
                                    input.name
                                ),
                            });
                            args_ok = false;
                        }
                    }

                    if args_ok {
                        let fn_name = alloc_unique_ident(
                            &mut used_functions,
                            bounded_ident(
                                &format!("ml{idx}_blend_"),
                                &sanitize_ident(&slot.name),
                                &format!("blend:{idx}:{}", slot.name),
                            ),
                        );
                        composed
                            .functions
                            .insert(fn_name.clone(), FunctionSource::Inline(func));
                        let call_node = alloc_node(
                            &mut composed.nodes,
                            &format!("ml{idx}_blend_call"),
                            Node::Call {
                                function: fn_name,
                                args,
                                output: Some(out_name),
                            },
                        );
                        let sat = alloc_node(
                            &mut composed.nodes,
                            &format!("ml{idx}_blend_sat"),
                            Node::Saturate(call_node),
                        );
                        factor = Some(sat);
                    }
                }
            }

            if !consumed_mask && let Some(mask_name) = slot.mask_node.as_deref().filter(|m| !m.is_empty()) {
                if !composed.nodes.contains_key(mask_name) {
                    errors.push(LayerStackError {
                        code: "layer_blend_invalid",
                        entry: Some(slot.name.clone()),
                        asset: None,
                        message: format!("mask_node `{mask_name}` does not exist in the graph"),
                    });
                } else {
                    let mask_sat = alloc_node(
                        &mut composed.nodes,
                        &format!("ml{idx}_mask_sat"),
                        Node::Saturate(mask_name.to_string()),
                    );
                    factor = Some(match factor {
                        Some(prev) => alloc_node(
                            &mut composed.nodes,
                            &format!("ml{idx}_alpha_mul"),
                            Node::Mul(prev, mask_sat),
                        ),
                        None => mask_sat,
                    });
                }
            }

            if !consumed_weight && (!unit_weight || factor.is_none()) {
                let w_node = alloc_node(
                    &mut composed.nodes,
                    &format!("ml{idx}_weight"),
                    Node::Float(slot.weight),
                );
                factor = Some(match factor {
                    Some(prev) => alloc_node(
                        &mut composed.nodes,
                        &format!("ml{idx}_alpha_w"),
                        Node::Mul(prev, w_node),
                    ),
                    None => w_node,
                });
            }

            factor.map(|raw| {
                alloc_node(
                    &mut composed.nodes,
                    &format!("ml{idx}_alpha"),
                    Node::Saturate(raw),
                )
            })
        };

        if mask_index == Some(idx) {
            mask_preview_alpha = alpha_node;
            break;
        }

        // Blend or replace each surface channel.
        if layer_out.normal.is_some() && accum.normal.is_none() {
            accum.normal_space = layer_out.normal_space;
        }
        for ch in SurfaceOutputs::SLOTS {
            let below = accum.get(ch).map(str::to_string);
            let upper = layer_out.get(ch).map(str::to_string);
            if below.is_none() && upper.is_none() {
                continue;
            }
            if wholesale_replace {
                match upper {
                    Some(u) => {
                        let out_node = if ch == "normal" {
                            alloc_node(&mut composed.nodes, &format!("ml{idx}_norm"), Node::Normalize(u))
                        } else {
                            u
                        };
                        let _ = accum.set(ch, Some(out_node));
                    }
                    None => {
                        let _ = accum.set(ch, None);
                    }
                }
            } else if let Some(ref alpha) = alpha_node {
                let below_node = match below {
                    Some(b) => b,
                    None => {
                        let def = surface_default_node(ch, accum.normal_space).unwrap_or(Node::Float(0.0));
                        alloc_node(&mut composed.nodes, &format!("ml{idx}_def_b_{ch}"), def)
                    }
                };
                let upper_node = match upper {
                    Some(u) => u,
                    None => {
                        let def = surface_default_node(ch, accum.normal_space).unwrap_or(Node::Float(0.0));
                        alloc_node(&mut composed.nodes, &format!("ml{idx}_def_u_{ch}"), def)
                    }
                };
                let mixed = alloc_node(
                    &mut composed.nodes,
                    &format!("ml{idx}_mix_{ch}"),
                    Node::Lerp {
                        a: below_node,
                        b: upper_node,
                        t: alpha.clone(),
                    },
                );
                let final_node = if ch == "normal" {
                    alloc_node(
                        &mut composed.nodes,
                        &format!("ml{idx}_norm"),
                        Node::Normalize(mixed),
                    )
                } else {
                    mixed
                };
                let _ = accum.set(ch, Some(final_node));
            }
        }
    }

    report.texture_bindings = composed.textures.len();
    report.param_slots = composed.params.len();

    if !errors.is_empty() {
        return Err(errors);
    }

    if let Some(alpha) = mask_preview_alpha {
        let rgb = alloc_node(
            &mut composed.nodes,
            "ml_mask_rgb",
            Node::Swizzle {
                input: alpha,
                channels: "xxx".to_string(),
            },
        );
        composed.output = SurfaceOutputs::default();
        composed.output.base_color = Some(rgb);
        composed.shading.unlit = true;
    } else {
        composed.output = accum;
    }

    Ok(ComposedLayerStack {
        graph: composed,
        report,
    })
}

/// Composes `graph.layers` for preview, falling back to entry `0` (base layer only) if an upper
/// layer fails with missing outputs or invalid content.
///
/// Returns `(composed, fallback_errors)` where `fallback_errors` is non-empty when the base
/// fallback was used.
///
/// # Errors
///
/// Fails if even the base layer cannot be composed.
pub fn compose_layer_stack_with_base_fallback(
    graph: &MaterialGraph,
    read_file: &mut dyn FnMut(&str) -> Result<String, LayerReadError>,
    options: &LayerComposeOptions,
) -> Result<(ComposedLayerStack, Vec<LayerStackError>), Vec<LayerStackError>> {
    match compose_layer_stack(graph, read_file, options) {
        Ok(composed) => Ok((composed, Vec::new())),
        Err(errs) if options.preview == LayerPreviewMode::Full && graph.layers.len() > 1 => {
            let solo_base = LayerComposeOptions {
                preview: LayerPreviewMode::Solo(0),
                missing_policy: MissingLayerPolicy::Error,
            };
            match compose_layer_stack(graph, read_file, &solo_base) {
                Ok(base_only) => Ok((base_only, errs)),
                Err(_) => Err(errs),
            }
        }
        Err(errs) => Err(errs),
    }
}
