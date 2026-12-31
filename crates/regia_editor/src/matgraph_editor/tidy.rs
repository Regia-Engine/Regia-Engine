// SPDX-License-Identifier: MPL-2.0
//! Graph cleanup, ignored surface outputs and texture-slot defaults
//! (`docs/specs/80-matgraph-remainder.md` § 13, ADR-13418).
//!
//! - `unreachable_nodes` and `cleanup`: the nodes no sink slot or layer mask reads, directly or
//!   through other nodes and named reroutes, removed as one undo step.
//! - `ignored_outputs`: the surface outputs the shading leaves unused (an unlit graph ignores
//!   the lighting inputs, an opaque one ignores alpha), so the sink can dim them.
//! - `texture_defaults` and `apply_texture_defaults`: a texture sample wired into a data
//!   slot (roughness, metallic, occlusion, normal) gets linear sampling and the slot's channel.
//!
//! Pure functions over `MatGraphDoc` except the two world commands, which go through
//! `edit` so each is one entry on the global undo stack.

use std::collections::BTreeSet;

use regia_ecs::prelude::*;
use regia_matgraph::{ColorSpace, GraphAlphaMode, Node, Shading};

use super::model::{DocMode, MatGraphDoc, READ_ONLY};

/// Every node some sink slot or layer mask reads, directly or through the inputs of other nodes
/// and named reroutes.
#[must_use]
pub fn reachable_nodes(doc: &MatGraphDoc) -> BTreeSet<String> {
    let slots = doc.sink_slots();
    let sinks = slots.iter().filter_map(|s| doc.sink_get(s));
    reachable_from(doc, sinks.chain(layer_masks(doc)))
}

/// The nodes the entries of the layer stack read as their masks.
fn layer_masks(doc: &MatGraphDoc) -> impl Iterator<Item = &str> {
    let masks = doc.graph.layers.iter().filter_map(|l| l.mask_node.as_deref());
    masks.filter(|m| !m.is_empty())
}

/// Every node reachable from `roots` through node inputs and from a named reroute's usage to its
/// declaration (missing names are skipped).
fn reachable_from<'a>(doc: &MatGraphDoc, roots: impl Iterator<Item = &'a str>) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut stack: Vec<String> = roots.map(str::to_string).collect();
    while let Some(name) = stack.pop() {
        let Some(node) = doc.graph.nodes.get(&name) else {
            continue;
        };
        if !seen.insert(name) {
            continue;
        }
        stack.extend(
            node.inputs()
                .into_iter()
                .filter(|i| !i.is_empty() && !seen.contains(*i))
                .map(str::to_string),
        );
        if let Node::NamedRerouteUse(reroute) = node {
            stack.extend(super::named_reroutes::declaration_node(doc, reroute));
        }
    }
    seen
}

/// The nodes no sink slot or layer mask reads, in name order. A function's `Input` nodes are kept: they show
/// the signature's inputs on the canvas even while nothing reads them.
#[must_use]
pub fn unreachable_nodes(doc: &MatGraphDoc) -> Vec<String> {
    let reachable = reachable_nodes(doc);
    let function = matches!(doc.mode, DocMode::Function(_));
    doc.graph
        .nodes
        .iter()
        .filter(|(name, node)| !reachable.contains(*name) && !(function && matches!(node, Node::Input(_))))
        .map(|(name, _)| name.clone())
        .collect()
}

/// Removes every node [`unreachable_nodes`] names (with its canvas position and reroutes) and
/// returns their names.
///
/// # Errors
///
/// An instance (read-only), or a document whose sink and layer masks read nothing (cleanup would
/// empty it).
pub fn cleanup_doc(doc: &mut MatGraphDoc) -> Result<Vec<String>, String> {
    if matches!(doc.mode, DocMode::Instance(_)) {
        return Err(format!(
            "{READ_ONLY}this is an instance: the graph belongs to its parent; open the parent to clean it up"
        ));
    }
    let slots = doc.sink_slots();
    let read = slots.iter().any(|s| doc.sink_get(s).is_some()) || layer_masks(doc).next().is_some();
    if !read && !doc.graph.nodes.is_empty() {
        return Err("nothing drives an output, so every node would go: wire an output first".into());
    }
    let gone = unreachable_nodes(doc);
    for name in &gone {
        doc.remove_node(name)?;
    }
    Ok(gone)
}

/// [`cleanup_doc`] on the open document as one undo step ("clean up graph"). A graph with
/// nothing to remove pushes no undo entry.
///
/// # Errors
///
/// As [`cleanup_doc`].
pub fn cleanup(world: &mut World) -> Result<Vec<String>, String> {
    super::edit(world, "clean up graph", None, cleanup_doc)
}

/// Why the shading leaves a surface output unused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoredBy {
    /// The graph is unlit: lighting inputs are not read.
    Unlit,
    /// The alpha mode is opaque: alpha is not read.
    Opaque,
}

impl IgnoredBy {
    /// The protocol name: `unlit` or `opaque`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Unlit => "unlit",
            Self::Opaque => "opaque",
        }
    }

    /// The sink pin's tooltip: why the output is dimmed.
    #[must_use]
    pub fn reason(self) -> String {
        match self {
            Self::Unlit => tr!(
                "ed-matgraph-editor-ignored-unlit",
                "Unused: the material is unlit, so lighting inputs are not read."
            ),
            Self::Opaque => tr!(
                "ed-matgraph-editor-ignored-opaque",
                "Unused: the alpha mode is opaque. Use Mask or a blend mode to read alpha."
            ),
        }
    }
}

/// The surface outputs an unlit material does not read (base color, alpha and world position
/// offset still apply).
pub const UNLIT_IGNORES: [&str; 5] = ["metallic", "roughness", "normal", "occlusion", "emissive"];

/// The surface outputs `shading` leaves unused, in sink order, with the reason.
#[must_use]
pub fn ignored_outputs(shading: &Shading) -> Vec<(&'static str, IgnoredBy)> {
    regia_matgraph::SurfaceOutputs::SLOTS
        .iter()
        .filter_map(|slot| {
            if shading.unlit && UNLIT_IGNORES.contains(slot) {
                Some((*slot, IgnoredBy::Unlit))
            } else if *slot == "alpha" && shading.alpha_mode == GraphAlphaMode::Opaque {
                Some((*slot, IgnoredBy::Opaque))
            } else {
                None
            }
        })
        .collect()
}

/// [`ignored_outputs`] of the open document: none for a function (it has named outputs, not
/// surface ones); an instance uses its parent's shading.
#[must_use]
pub fn doc_ignored_outputs(doc: &MatGraphDoc) -> Vec<(&'static str, IgnoredBy)> {
    match doc.mode {
        DocMode::Function(_) => Vec::new(),
        _ => ignored_outputs(&doc.graph.shading),
    }
}

/// What a data slot reads from a texture sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotChannel {
    /// One component through a `Swizzle`, including a preserved manually selected channel.
    Channel(char),
    /// The decoded normal through `UnpackNormal`.
    Normal,
}

impl SlotChannel {
    /// The protocol name: the channel letter, or `normal`.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Channel(c) => c.to_string(),
            Self::Normal => "normal".into(),
        }
    }
}

/// The channel a data slot takes from a texture, by the packed occlusion-roughness-metallic
/// layout (R, G, B; a grayscale map has the same value in all three), or the normal decode.
/// `None` for color slots.
#[must_use]
pub fn slot_channel(slot: &str) -> Option<SlotChannel> {
    match slot {
        "occlusion" => Some(SlotChannel::Channel('r')),
        "roughness" => Some(SlotChannel::Channel('g')),
        "metallic" => Some(SlotChannel::Channel('b')),
        "normal" => Some(SlotChannel::Normal),
        _ => None,
    }
}

/// What [`apply_texture_defaults`] changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureDefaults {
    /// The surface output.
    pub slot: String,
    /// The texture declaration the slot samples.
    pub texture: String,
    /// The sample node.
    pub sample: String,
    /// The channel the slot reads.
    pub channel: SlotChannel,
    /// The texture's color space was switched to linear.
    pub linear: bool,
    /// The texture stays sRGB because this color output also samples it.
    pub kept_srgb_for: Option<String>,
    /// The `Swizzle` or `UnpackNormal` node inserted between the sample and the slot.
    pub adapter: Option<String>,
}

/// The texture a node samples (`Sample` or `Triplanar`).
fn sampled_texture(node: &Node) -> Option<&str> {
    match node {
        Node::Sample { texture, .. } | Node::Triplanar { texture, .. } => Some(texture),
        _ => None,
    }
}

/// The color output (base color or emissive) that also samples `texture`, if any.
fn color_reader(doc: &MatGraphDoc, texture: &str) -> Option<String> {
    ["base_color", "emissive"].into_iter().find_map(|slot| {
        let root = doc.sink_get(slot)?;
        reachable_from(doc, std::iter::once(root))
            .iter()
            .filter_map(|n| doc.graph.nodes.get(n))
            .any(|n| sampled_texture(n) == Some(texture))
            .then(|| slot.to_string())
    })
}

/// Gives the texture sample wired into data slot `slot` linear sampling and the slot's channel:
/// a sample wired straight in gets a `Swizzle` (or `UnpackNormal`) between it and the slot, and
/// its texture declaration becomes linear unless a color output samples the same texture. A slot
/// already reading one channel (or the decode) of a sample only gets the color space.
///
/// Returns `None` when there is nothing to set: a color slot, a slot not fed by a texture
/// sample, a function or an instance, or a slot already set up.
///
/// # Errors
///
/// A node cannot be added (never for a valid document).
pub fn apply_texture_defaults(doc: &mut MatGraphDoc, slot: &str) -> Result<Option<TextureDefaults>, String> {
    if !matches!(doc.mode, DocMode::Graph) {
        return Ok(None);
    }
    let Some(channel) = slot_channel(slot) else {
        return Ok(None);
    };
    let Some(driver) = doc.sink_get(slot).map(str::to_string) else {
        return Ok(None);
    };
    let Some(node) = doc.graph.nodes.get(&driver) else {
        return Ok(None);
    };
    // The sample, and whether the slot reads it through an adapter already.
    let (sample, wired_raw, channel) = match node {
        Node::Swizzle { input, channels } if channels.len() == 1 => {
            let Some(component) = channels.chars().next() else {
                return Ok(None);
            };
            (input.clone(), false, SlotChannel::Channel(component))
        }
        Node::UnpackNormal(input) => (input.clone(), false, SlotChannel::Normal),
        n if sampled_texture(n).is_some() => (driver.clone(), true, channel),
        _ => return Ok(None),
    };
    let Some(texture) = doc
        .graph
        .nodes
        .get(&sample)
        .and_then(sampled_texture)
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let kept_srgb_for = doc
        .graph
        .textures
        .iter()
        .find(|decl| decl.name == texture)
        .filter(|decl| decl.color_space == ColorSpace::Srgb)
        .and_then(|_| color_reader(doc, &texture));
    let mut linear = false;
    if kept_srgb_for.is_none()
        && let Some(decl) = doc.graph.textures.iter_mut().find(|t| t.name == texture)
        && decl.color_space != ColorSpace::Linear
    {
        decl.color_space = ColorSpace::Linear;
        linear = true;
    }
    let mut adapter = None;
    if wired_raw {
        let node = match channel {
            SlotChannel::Channel(c) => Node::Swizzle {
                input: sample.clone(),
                channels: c.to_string(),
            },
            SlotChannel::Normal => Node::UnpackNormal(sample.clone()),
        };
        let pos = doc.layout.get(&sample).map(|p| [p[0] + 180.0, p[1]]);
        let name = doc.add_node(None, node, pos)?;
        doc.set_output(slot, Some(&name))?;
        adapter = Some(name);
    }
    if !linear && adapter.is_none() {
        return Ok(None);
    }
    Ok(Some(TextureDefaults {
        slot: slot.to_string(),
        texture,
        sample,
        channel,
        linear,
        kept_srgb_for,
        adapter,
    }))
}

/// [`apply_texture_defaults`] on the open document as one undo step ("texture defaults"), so
/// one undo after wiring a sample into a data slot keeps the wire and drops the defaults.
///
/// # Errors
///
/// An instance (read-only), or as [`apply_texture_defaults`].
pub fn texture_defaults(world: &mut World, slot: &str) -> Result<Option<TextureDefaults>, String> {
    let instance = world
        .get_resource::<super::MatGraphEditor>()
        .is_some_and(|e| matches!(e.doc.mode, DocMode::Instance(_)));
    if instance {
        return Err(format!(
            "{READ_ONLY}this is an instance: the graph belongs to its parent; override its textures instead"
        ));
    }
    super::edit(world, "texture defaults", None, |d| {
        apply_texture_defaults(d, slot)
    })
}

/// Drives sink slot `slot` with `from` (or clears it) as one undo step ("set output"), then
/// applies [`texture_defaults`] as a second one, so one undo keeps the wire and drops the
/// defaults. Returns what the defaults changed.
///
/// # Errors
///
/// An unknown slot or node, or a change the document's mode refuses.
pub fn set_output(
    world: &mut World,
    slot: &str,
    from: Option<&str>,
) -> Result<Option<TextureDefaults>, String> {
    super::edit(world, "set output", None, |d| d.set_output(slot, from))?;
    if from.is_none() {
        return Ok(None);
    }
    texture_defaults(world, slot)
}

/// The status line after [`apply_texture_defaults`] changed something.
#[must_use]
pub fn defaults_toast(done: &TextureDefaults) -> String {
    let channel = done.channel.name();
    let mut out = tr!(
        "ed-matgraph-editor-texture-defaults-done",
        "{ $slot } reads { $channel } of { $texture } (undo to keep the raw sample)",
        slot = done.slot,
        channel = channel,
        texture = done.texture
    );
    if done.linear {
        out.push_str(&tr!(
            "ed-matgraph-editor-texture-defaults-linear",
            "; { $texture } now samples linear",
            texture = done.texture
        ));
    }
    if let Some(color) = &done.kept_srgb_for {
        out.push_str(&tr!(
            "ed-matgraph-editor-texture-defaults-kept",
            "; { $texture } stays sRGB because { $color } also samples it",
            texture = done.texture,
            color = color
        ));
    }
    out
}

/// The status line after [`cleanup`].
#[must_use]
pub fn cleanup_toast(removed: usize) -> String {
    tr!(
        "ed-matgraph-editor-cleanup-done",
        "{ $count ->\n    [one] Removed { $count } unused node\n   *[other] Removed { $count } unused nodes\n}",
        count = removed
    )
}
