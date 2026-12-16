// SPDX-License-Identifier: MPL-2.0
//! Named reroutes (MAT-11, ADR-14967): a declaration node carries one value under a name, and
//! any number of usage nodes read it back without a wire across the canvas.
//!
//! A usage binds to its declaration by name (`Node::NamedRerouteUse(name)`), so every operation
//! that changes a name rewrites the declaration and all of its usages in the same document
//! edit, and names are unique case-insensitively so two declarations never differ only by case.
//! Lowering aliases a usage to the declaration's input, so a named reroute compiles to the same
//! shader as the direct wire it replaces.
//!
//! Everything here is a pure [`MatGraphDoc`] operation; the editor and the agent methods run
//! them through the editor's `edit` path so each is one undo step.

use std::collections::{BTreeMap, BTreeSet};

use regia_matgraph::{Node, SurfaceOutputs};

use super::model::{DocMode, MatGraphDoc, valid_node_name};

/// The longest reroute name.
pub const MAX_NAME: usize = 64;

/// How far right of its source a new declaration is placed, and left of its consumer a new
/// usage (canvas units).
const PLACE_GAP: f32 = 160.0;

/// Whether `name` is a valid reroute name: 1–64 characters of letters, digits and `_`.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME && valid_node_name(name)
}

/// One declaration and the usages that read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    /// The reroute name.
    pub name: String,
    /// The declaration node.
    pub node: String,
    /// The node the declaration carries (`""` when unwired).
    pub input: String,
    /// The usage nodes, sorted.
    pub usages: Vec<String>,
}

/// Every declaration of `doc` with its usages, sorted by name.
#[must_use]
pub fn declarations(doc: &MatGraphDoc) -> Vec<Declaration> {
    let mut out: Vec<Declaration> = doc
        .graph
        .nodes
        .iter()
        .filter_map(|(node, n)| match n {
            Node::NamedRerouteDecl { name, input } => Some(Declaration {
                name: name.clone(),
                node: node.clone(),
                input: input.clone(),
                usages: usages_of(doc, name),
            }),
            _ => None,
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.node.cmp(&b.node)));
    out
}

/// The declaration node named `name` (exact match, as lowering binds), if any.
#[must_use]
pub fn declaration_node(doc: &MatGraphDoc, name: &str) -> Option<String> {
    doc.graph.nodes.iter().find_map(|(node, n)| match n {
        Node::NamedRerouteDecl { name: d, .. } if d == name => Some(node.clone()),
        _ => None,
    })
}

/// The usage nodes that read reroute `name`, sorted.
#[must_use]
pub fn usages_of(doc: &MatGraphDoc, name: &str) -> Vec<String> {
    doc.graph
        .nodes
        .iter()
        .filter_map(|(node, n)| match n {
            Node::NamedRerouteUse(u) if u == name => Some(node.clone()),
            _ => None,
        })
        .collect()
}

/// The reroute name of node `node` when it is a declaration or a usage.
#[must_use]
pub fn reroute_name(doc: &MatGraphDoc, node: &str) -> Option<String> {
    match doc.graph.nodes.get(node)? {
        Node::NamedRerouteDecl { name, .. } | Node::NamedRerouteUse(name) => Some(name.clone()),
        _ => None,
    }
}

/// The declaration a usage node reads, or `None` (not a usage, or unbound).
#[must_use]
pub fn declaration_of_usage(doc: &MatGraphDoc, usage: &str) -> Option<String> {
    match doc.graph.nodes.get(usage)? {
        Node::NamedRerouteUse(name) => declaration_node(doc, name),
        _ => None,
    }
}

/// Usages whose name has no declaration: reroute name → usage nodes.
#[must_use]
pub fn unbound_usages(doc: &MatGraphDoc) -> BTreeMap<String, Vec<String>> {
    let declared: BTreeSet<&str> = doc
        .graph
        .nodes
        .values()
        .filter_map(|n| match n {
            Node::NamedRerouteDecl { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (node, n) in &doc.graph.nodes {
        if let Node::NamedRerouteUse(name) = n
            && !declared.contains(name.as_str())
        {
            out.entry(name.clone()).or_default().push(node.clone());
        }
    }
    out
}

/// Whether a declaration other than node `except` already uses `name`, ignoring case.
#[must_use]
pub fn name_taken(doc: &MatGraphDoc, name: &str, except: Option<&str>) -> bool {
    doc.graph.nodes.iter().any(|(node, n)| {
        matches!(n, Node::NamedRerouteDecl { name: d, .. } if d.eq_ignore_ascii_case(name))
            && Some(node.as_str()) != except
    })
}

/// A free reroute name derived from `base` (`base`, `base_2`, `base_3`, …), unique ignoring
/// case. A base that is not a valid name falls back to `value`.
#[must_use]
pub fn free_name(doc: &MatGraphDoc, base: &str) -> String {
    let base: String = base.chars().take(MAX_NAME - 4).collect();
    let base = if valid_name(&base) {
        base
    } else {
        "value".to_string()
    };
    if !name_taken(doc, &base, None) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}_{n}"))
        .find(|n| !name_taken(doc, n, None))
        .unwrap_or(base)
}

fn check_new_name(doc: &MatGraphDoc, name: &str, except: Option<&str>) -> Result<(), String> {
    if !valid_name(name) {
        return Err(format!(
            "bad reroute name `{name}` (1–{MAX_NAME} characters of A-Z, a-z, 0-9, _)"
        ));
    }
    if name_taken(doc, name, except) {
        return Err(format!(
            "the reroute name `{name}` is taken (names are unique ignoring case)"
        ));
    }
    Ok(())
}

fn pos_of(doc: &MatGraphDoc, node: &str) -> [f32; 2] {
    doc.positions().get(node).copied().unwrap_or([0.0, 0.0])
}

/// Adds a declaration of `from` named `name` (default: [`free_name`] of `from`) at `pos`
/// (default: right of `from`). Returns the declaration node.
///
/// # Errors
///
/// No node `from`, or the name is bad or taken.
pub fn declare(
    doc: &mut MatGraphDoc,
    from: &str,
    name: Option<&str>,
    pos: Option<[f32; 2]>,
) -> Result<String, String> {
    if !from.is_empty() && !doc.graph.nodes.contains_key(from) {
        return Err(format!("no node `{from}`"));
    }
    let name = match name {
        Some(name) => name.to_string(),
        None => free_name(doc, from),
    };
    check_new_name(doc, &name, None)?;
    let pos = pos.unwrap_or_else(|| {
        let at = pos_of(doc, from);
        [at[0] + PLACE_GAP, at[1]]
    });
    let node = doc.fresh_name("NamedRerouteDecl");
    doc.add_node(
        Some(&node),
        Node::NamedRerouteDecl {
            name,
            input: from.to_string(),
        },
        Some(pos),
    )
}

/// Adds a usage of reroute `name` at `pos`. Returns the usage node.
///
/// # Errors
///
/// No declaration named `name`.
pub fn add_usage(doc: &mut MatGraphDoc, name: &str, pos: Option<[f32; 2]>) -> Result<String, String> {
    if declaration_node(doc, name).is_none() {
        return Err(format!("no named reroute `{name}` is declared"));
    }
    let node = doc.fresh_name("NamedRerouteUse");
    doc.add_node(Some(&node), Node::NamedRerouteUse(name.to_string()), pos)
}

/// The end of a wire: a node input or a sink output (a surface or function output).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireEnd {
    /// Input `slot` of node `to`.
    Input {
        /// The reading node.
        to: String,
        /// Its input.
        slot: String,
    },
    /// The sink output `slot`.
    Output(String),
}

impl WireEnd {
    fn source(&self, doc: &MatGraphDoc) -> Result<String, String> {
        let found = match self {
            Self::Input { to, slot } => {
                let node = doc.graph.nodes.get(to).ok_or_else(|| format!("no node `{to}`"))?;
                node.input_slots()
                    .into_iter()
                    .find(|(name, _)| name == slot)
                    .ok_or_else(|| format!("`{to}` has no input `{slot}`"))?
                    .1
                    .unwrap_or_default()
                    .to_string()
            }
            Self::Output(slot) => doc.sink_get(slot).unwrap_or_default().to_string(),
        };
        if found.is_empty() {
            return Err("that input is not wired".into());
        }
        Ok(found)
    }

    fn rewire(&self, doc: &mut MatGraphDoc, from: &str) -> Result<(), String> {
        match self {
            Self::Input { to, slot } => {
                doc.set_reroute(to, slot, Vec::new())?;
                doc.connect(from, to, slot)
            }
            Self::Output(slot) => doc.set_output(slot, Some(from)),
        }
    }

    fn anchor(&self, doc: &MatGraphDoc) -> [f32; 2] {
        match self {
            Self::Input { to, .. } => pos_of(doc, to),
            Self::Output(_) => {
                let max_x = doc.positions().values().map(|p| p[0]).fold(0.0, f32::max);
                [max_x + PLACE_GAP, 0.0]
            }
        }
    }
}

/// What converting a wire made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    /// The reroute name.
    pub name: String,
    /// The declaration node (new, or the one that already carried the source).
    pub declaration: String,
    /// Whether the declaration is new.
    pub declared: bool,
    /// The usage node now feeding the wire's end.
    pub usage: String,
}

/// Replaces the wire into `end` with a named reroute: a declaration of the wire's source (or
/// the existing declaration that already carries it) and a usage feeding `end`.
///
/// # Errors
///
/// The end does not exist or is unwired, the wire already comes from a named reroute, or
/// `name` is bad or taken.
pub fn convert_wire(doc: &mut MatGraphDoc, end: &WireEnd, name: Option<&str>) -> Result<Converted, String> {
    let from = end.source(doc)?;
    if matches!(
        doc.graph.nodes.get(&from),
        Some(Node::NamedRerouteDecl { .. } | Node::NamedRerouteUse(_))
    ) {
        return Err(format!(
            "the wire already comes from the named reroute node `{from}`"
        ));
    }
    let existing = name.is_none().then(|| {
        doc.graph.nodes.iter().find_map(|(node, n)| match n {
            Node::NamedRerouteDecl { name, input } if *input == from => Some((node.clone(), name.clone())),
            _ => None,
        })
    });
    let (declaration, rname, declared) = match existing.flatten() {
        Some((node, rname)) => (node, rname, false),
        None => {
            let node = declare(doc, &from, name, None)?;
            let rname = reroute_name(doc, &node).unwrap_or_default();
            (node, rname, true)
        }
    };
    let at = end.anchor(doc);
    let usage = add_usage(doc, &rname, Some([at[0] - PLACE_GAP, at[1]]))?;
    end.rewire(doc, &usage)?;
    Ok(Converted {
        name: rname,
        declaration,
        declared,
        usage,
    })
}

/// Renames reroute `old` to `new`: the declaration and every usage, in one change. Returns the
/// number of usages renamed. A case-only change of the same declaration is allowed.
///
/// # Errors
///
/// No declaration `old`, or `new` is bad or taken.
pub fn rename(doc: &mut MatGraphDoc, old: &str, new: &str) -> Result<usize, String> {
    let decl = declaration_node(doc, old).ok_or_else(|| format!("no named reroute `{old}` is declared"))?;
    if old == new {
        return Ok(0);
    }
    check_new_name(doc, new, Some(&decl))?;
    let mut count = 0;
    for node in doc.graph.nodes.values_mut() {
        match node {
            Node::NamedRerouteDecl { name, .. } if name == old => *name = new.to_string(),
            Node::NamedRerouteUse(name) if name == old => {
                *name = new.to_string();
                count += 1;
            }
            _ => {}
        }
    }
    Ok(count)
}

/// What converting a named reroute back to wires rewired.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unrouted {
    /// The node the declaration carried (`""` when it was unwired).
    pub source: String,
    /// Each rewired node input as (node, slot).
    pub inputs: Vec<(String, String)>,
    /// Each rewired sink output.
    pub outputs: Vec<String>,
    /// The usage nodes removed.
    pub usages: Vec<String>,
}

/// Rewires everything a usage of `name` fed straight to the declaration's source, with a plain
/// reroute point where each usage sat, and removes the usages and the declaration.
///
/// # Errors
///
/// No declaration `name`.
pub fn to_wires(doc: &mut MatGraphDoc, name: &str) -> Result<Unrouted, String> {
    let decl = declaration_node(doc, name).ok_or_else(|| format!("no named reroute `{name}` is declared"))?;
    let source = match doc.graph.nodes.get(&decl) {
        Some(Node::NamedRerouteDecl { input, .. }) => input.clone(),
        _ => String::new(),
    };
    let usages = usages_of(doc, name);
    let mut out = Unrouted {
        source: source.clone(),
        usages: usages.clone(),
        ..Unrouted::default()
    };
    let positions = doc.positions();
    let readers = |doc: &MatGraphDoc, node: &str| -> Vec<(String, String)> {
        doc.graph
            .nodes
            .iter()
            .flat_map(|(reader, n)| {
                n.input_slots()
                    .into_iter()
                    .filter(|(_, from)| *from == Some(node))
                    .map(|(slot, _)| (reader.clone(), slot))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    for usage in &usages {
        let at = positions.get(usage).copied();
        for (reader, slot) in readers(doc, usage) {
            if source.is_empty() {
                doc.disconnect(&reader, &slot)?;
            } else {
                doc.connect(&source, &reader, &slot)?;
                if let Some(at) = at {
                    doc.set_reroute(&reader, &slot, vec![at])?;
                }
            }
            out.inputs.push((reader, slot));
        }
        for slot in doc.sink_slots() {
            if doc.sink_get(&slot) == Some(usage.as_str()) {
                let to = (!source.is_empty()).then_some(source.as_str());
                doc.set_output(&slot, to)?;
                out.outputs.push(slot);
            }
        }
    }
    for usage in &usages {
        doc.remove_node(usage)?;
    }
    doc.remove_node(&decl)?;
    out.inputs.sort();
    out.outputs.sort();
    Ok(out)
}

/// What deleting a declaration does with its usages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteMode {
    /// Delete the usages too (what they fed is left unwired).
    WithUsages,
    /// Convert the reroute back to wires ([`to_wires`]).
    ToWires,
    /// Keep the usages; they become unbound (a compile error naming them).
    KeepUsages,
}

impl DeleteMode {
    /// Every mode with its protocol name.
    pub const ALL: [(Self, &'static str); 3] = [
        (Self::WithUsages, "with_usages"),
        (Self::ToWires, "to_wires"),
        (Self::KeepUsages, "keep_usages"),
    ];

    /// Parses a protocol name.
    ///
    /// # Errors
    ///
    /// Unknown name (the message lists the valid ones).
    pub fn parse(name: &str) -> Result<Self, String> {
        Self::ALL
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(mode, _)| *mode)
            .ok_or_else(|| format!("unknown delete mode `{name}` (with_usages, to_wires, keep_usages)"))
    }
}

/// Deletes the declaration of `name`, doing `mode` with its usages. Returns the nodes removed.
///
/// # Errors
///
/// No declaration `name`.
pub fn delete_declaration(
    doc: &mut MatGraphDoc,
    name: &str,
    mode: DeleteMode,
) -> Result<Vec<String>, String> {
    let decl = declaration_node(doc, name).ok_or_else(|| format!("no named reroute `{name}` is declared"))?;
    match mode {
        DeleteMode::ToWires => {
            let done = to_wires(doc, name)?;
            let mut removed = done.usages;
            removed.push(decl);
            Ok(removed)
        }
        DeleteMode::WithUsages => {
            let mut removed = usages_of(doc, name);
            for usage in &removed {
                doc.remove_node(usage)?;
            }
            doc.remove_node(&decl)?;
            removed.push(decl);
            Ok(removed)
        }
        DeleteMode::KeepUsages => {
            doc.remove_node(&decl)?;
            Ok(vec![decl])
        }
    }
}

/// Declares `name` for usages that have none, carrying `from` (or unwired) at `pos` (default:
/// left of the first usage). Returns the declaration node.
///
/// # Errors
///
/// The name is bad or already declared, or `from` is not a node.
pub fn create_declaration(
    doc: &mut MatGraphDoc,
    name: &str,
    from: Option<&str>,
    pos: Option<[f32; 2]>,
) -> Result<String, String> {
    let pos = pos.or_else(|| {
        usages_of(doc, name).first().map(|u| {
            let at = pos_of(doc, u);
            [at[0] - PLACE_GAP, at[1]]
        })
    });
    declare(doc, from.unwrap_or(""), Some(name), pos)
}

/// The reroute name of a declaration whose value depends on one of its own usages (a loop the
/// canvas cannot show as a wire), if any.
#[must_use]
pub fn reroute_cycle(doc: &MatGraphDoc) -> Option<String> {
    let nodes = &doc.graph.nodes;
    for decls in declarations(doc) {
        let mut stack = vec![decls.input.clone()];
        let mut seen = BTreeSet::new();
        while let Some(node) = stack.pop() {
            if node.is_empty() || !seen.insert(node.clone()) {
                continue;
            }
            match nodes.get(&node) {
                Some(Node::NamedRerouteUse(name)) if *name == decls.name => return Some(decls.name),
                Some(Node::NamedRerouteUse(name)) => {
                    if let Some(d) = declaration_node(doc, name) {
                        stack.push(d);
                    }
                }
                Some(n) => stack.extend(n.inputs().into_iter().map(str::to_string)),
                None => {}
            }
        }
    }
    None
}

/// Renames declarations pasted as `pasted` (old → new node names) whose reroute name an
/// existing declaration (`before`, lowercased) already had, and points the pasted usages of
/// that name at the pasted copy. Pasted usages whose declaration was not pasted keep their
/// name, so they read the target's declaration of that name or stay unbound.
pub fn fix_pasted(doc: &mut MatGraphDoc, before: &BTreeSet<String>, pasted: &BTreeMap<String, String>) {
    let pasted_nodes: BTreeSet<&String> = pasted.values().collect();
    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    for node in &pasted_nodes {
        if let Some(Node::NamedRerouteDecl { name, .. }) = doc.graph.nodes.get(*node)
            && before.contains(&name.to_ascii_lowercase())
        {
            let old = name.clone();
            let new = free_name(doc, &old);
            if let Some(Node::NamedRerouteDecl { name, .. }) = doc.graph.nodes.get_mut(*node) {
                name.clone_from(&new);
            }
            renames.insert(old, new);
        }
    }
    for node in pasted_nodes {
        if let Some(Node::NamedRerouteUse(name)) = doc.graph.nodes.get_mut(node)
            && let Some(new) = renames.get(name.as_str())
        {
            name.clone_from(new);
        }
    }
}

/// The lowercased reroute names `doc` declares.
#[must_use]
pub fn declared_names(doc: &MatGraphDoc) -> BTreeSet<String> {
    doc.graph
        .nodes
        .values()
        .filter_map(|n| match n {
            Node::NamedRerouteDecl { name, .. } => Some(name.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

/// A stable color index (0..`count`) for reroute `name`, so a declaration and its usages share
/// a tint (FNV-1a of the lowercased name).
#[must_use]
pub fn color_index(name: &str, count: usize) -> usize {
    let mut hash: u32 = 0x811c_9dc5;
    for b in name.bytes() {
        hash ^= u32::from(b.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0100_0193);
    }
    if count == 0 { 0 } else { hash as usize % count }
}

/// The sink outputs of `doc` that read node `node`.
#[must_use]
pub fn outputs_reading(doc: &MatGraphDoc, node: &str) -> Vec<String> {
    match &doc.mode {
        DocMode::Function(meta) => meta
            .outputs
            .iter()
            .filter(|(_, n)| *n == node)
            .map(|(slot, _)| slot.clone())
            .collect(),
        _ => SurfaceOutputs::SLOTS
            .iter()
            .filter(|slot| doc.graph.output.get(slot) == Some(node))
            .map(|slot| (*slot).to_string())
            .collect(),
    }
}
