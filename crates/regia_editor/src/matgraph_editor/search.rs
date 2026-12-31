// SPDX-License-Identifier: MPL-2.0
//! The canvas's fuzzy node search (spec 80 § 12, ADR-9700): Space or Tab on the canvas opens
//! it; dropping a wire from a pin into empty space opens it filtered to the kinds that can take
//! that wire, and the picked node is added already wired.

use regia_matgraph::Node;

use super::model::{DocMode, MatGraphDoc};

/// The pin a wire was dragged from when the search opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireFrom {
    /// The output of node `0`: the new node reads it on its first input.
    Output(String),
    /// Input `slot` of node `node`: the new node drives it.
    Input {
        /// The node whose input it is.
        node: String,
        /// The input slot.
        slot: String,
    },
    /// Surface output (or a function's output) `0`: the new node drives it.
    Surface(String),
}

/// The toolkit's fuzzy scorer (`crate::graph_kit::search::fuzzy_score`), under its material
/// graph name.
pub use crate::graph_kit::search::fuzzy_score;

/// Whether a node of `kind` can take a wire dragged from `from`: from an output it needs an
/// input slot (a `Call` takes arguments only once it has a function, so it is left out); into
/// an input or a surface output any kind works (every node has an output).
#[must_use]
pub fn accepts(kind: &str, from: Option<&WireFrom>) -> bool {
    match from {
        Some(WireFrom::Output(_)) => Node::default_of(kind).is_some_and(|n| !n.input_slots().is_empty()),
        _ => true,
    }
}

/// The node kinds matching `query`, best first (ties by the add menu's order), filtered to the
/// kinds that can take the wire `from` (see [`accepts`]). `Input` is offered only in a material
/// function (`function_doc`).
#[must_use]
pub fn search_kinds(query: &str, from: Option<&WireFrom>, function_doc: bool) -> Vec<&'static str> {
    crate::graph_kit::search::rank(
        Node::KINDS.iter().copied(),
        query,
        |k| (function_doc || *k != "Input") && accepts(k, from),
        |k| {
            let mut labels = vec![(*k).to_string()];
            if *k == "SharedParam" {
                labels.push(tr!("ed-matgraph-editor-shared-value", "Shared value"));
            }
            labels
        },
    )
}

/// Adds a node of `kind` at `pos` and wires it to `from` (one change of `doc`). Returns its
/// name.
///
/// # Errors
///
/// Unknown kind, a kind that cannot take the wire, `Input` outside a function, or a wire the
/// document refuses (no such node or slot).
pub fn add_wired(
    doc: &mut MatGraphDoc,
    kind: &str,
    pos: [f32; 2],
    from: Option<&WireFrom>,
) -> Result<String, String> {
    let node = Node::default_of(kind).ok_or_else(|| format!("unknown node kind `{kind}`"))?;
    if kind == "Input" && !matches!(doc.mode, DocMode::Function(_)) {
        return Err("an `Input` node only exists inside a material function".into());
    }
    if !accepts(kind, from) {
        return Err(format!("a `{kind}` node has no input to take the wire"));
    }
    let first_slot = node.input_slots().first().map(|(slot, _)| slot.clone());
    let name = doc.add_node(None, node, Some(pos))?;
    match from {
        None => {}
        Some(WireFrom::Output(source)) => {
            let slot = first_slot.unwrap_or_default();
            doc.connect(source, &name, &slot)?;
        }
        Some(WireFrom::Input { node, slot }) => doc.connect(&name, node, slot)?,
        Some(WireFrom::Surface(slot)) => doc.set_output(slot, Some(&name))?,
    }
    Ok(name)
}

/// Splices `kind` into the wire from `source` into `slot` of `target` (one change of `doc`).
///
/// `target` `None` is the surface sink. The new node takes `source` on its first input and
/// drives `slot`. The old wire is removed in the same change.
///
/// # Errors
///
/// Unknown kind, a kind with no input, `Input` outside a function, or a wire the document refuses.
pub fn splice_wired(
    doc: &mut MatGraphDoc,
    kind: &str,
    pos: [f32; 2],
    source: &str,
    target: Option<&str>,
    slot: &str,
) -> Result<String, String> {
    let from = WireFrom::Output(source.to_string());
    if !accepts(kind, Some(&from)) {
        return Err(format!("a `{kind}` node has no input to take the wire"));
    }
    let node = Node::default_of(kind).ok_or_else(|| format!("unknown node kind `{kind}`"))?;
    if kind == "Input" && !matches!(doc.mode, DocMode::Function(_)) {
        return Err("an `Input` node only exists inside a material function".into());
    }
    let first = node
        .input_slots()
        .first()
        .map(|(name, _)| name.clone())
        .ok_or_else(|| format!("a `{kind}` node has no input to take the wire"))?;
    let name = doc.add_node(None, node, Some(pos))?;
    match target {
        Some(to) => {
            doc.set_reroute(to, slot, Vec::new())?;
            doc.disconnect(to, slot)?;
            doc.connect(source, &name, &first)?;
            doc.connect(&name, to, slot)?;
        }
        None => {
            doc.set_output(slot, None)?;
            doc.connect(source, &name, &first)?;
            doc.set_output(slot, Some(&name))?;
        }
    }
    Ok(name)
}

/// Moves the wire into `old_slot` of `old_target` onto `new_slot` of `new_target`, driven by
/// `new_source` (one change of `doc`). `None` is the surface sink.
///
/// # Errors
///
/// A missing node or slot, or a wire the document refuses.
pub fn relink_wired(
    doc: &mut MatGraphDoc,
    old_target: Option<&str>,
    old_slot: &str,
    new_source: &str,
    new_target: Option<&str>,
    new_slot: &str,
) -> Result<(), String> {
    match old_target {
        Some(to) => {
            doc.set_reroute(to, old_slot, Vec::new())?;
            doc.disconnect(to, old_slot)?;
        }
        None => doc.set_output(old_slot, None)?,
    }
    match new_target {
        Some(to) => doc.connect(new_source, to, new_slot)?,
        None => doc.set_output(new_slot, Some(new_source))?,
    }
    Ok(())
}
