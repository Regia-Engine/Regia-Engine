// SPDX-License-Identifier: MPL-2.0
//! UI components in the designer (`docs/specs/111-ui-components.md` § 6, ADR-3147): make a
//! component from the selected subtree (one undo step), set an instance's parameters, list the
//! project's components for the palette and the read-only nodes an instance inherits, and copy the
//! generated children of an instance or a repeat host into the document as ordinary nodes
//! (SP-37, ADR-12124).
//!
//! Headless like [`crate::ui_designer`]: the panel and the `editor.ui_designer_*` agent methods
//! call the same functions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use regia_ui::authoring::{BindDef, UiNodeDef};
use regia_ui::ui_component::{
    ComponentDecl, ComponentDiagnostic, ComponentInfo, ParamDecl, ParamProperty, ParamTarget, ParamValue,
    check_component, check_use_path, parse_component,
};
use regia_ui::{UI_RON_VERSION, UiFile, UiMigrators, write_ui_ron};
use serde_json::Value;

use crate::ui_designer::{
    DesignOp, DesignerError, NodePath, UiDesign, node_at, path_string, resolve_node, walk, write_atomic,
};

/// One property of the selection exposed as a parameter of the new component.
#[derive(Debug, Clone, PartialEq)]
pub struct Exposed {
    /// Parameter name.
    pub name: String,
    /// The node it targets, as a path of the open document (inside the selection).
    pub node: NodePath,
    /// The property.
    pub property: ParamProperty,
}

/// What [`make_component`] wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct MadeComponent {
    /// The component's path under `assets/` (the instance's `use`).
    pub use_path: String,
    /// The file written.
    pub file: PathBuf,
    /// The new component document.
    pub component: UiFile,
    /// The instance node's path in the open document.
    pub instance: NodePath,
}

/// The project's `assets/` directory for the open document: the preview's root, else the nearest
/// ancestor of its path named `assets`.
pub fn assets_root(doc: &UiDesign) -> Option<PathBuf> {
    doc.preview
        .assets_root
        .clone()
        .or_else(|| doc.path.as_deref().and_then(crate::ui_designer::assets_root_of))
}

fn need_assets(doc: &UiDesign) -> Result<PathBuf, DesignerError> {
    assets_root(doc).ok_or_else(|| {
        DesignerError::new(
            "no_assets",
            "the document is not under a project's assets/ directory: save it there first",
        )
    })
}

/// Writes the subtree at `node` to the new component `use_path` (under the document's `assets/`)
/// with `exposed` as its parameters (their current values become the defaults), and replaces the
/// subtree with an instance of it, as one undo step. The component file is written before the
/// document changes; it is never overwritten (`exists`).
pub fn make_component(
    doc: &mut UiDesign,
    node: &[usize],
    use_path: &str,
    exposed: &[Exposed],
) -> Result<MadeComponent, DesignerError> {
    let _span = tracing::debug_span!("ui_designer_make_component").entered();
    doc.require_base()?;
    check_use_path(use_path).map_err(|why| DesignerError::new("bad_value", why))?;
    if node.is_empty() {
        return Err(DesignerError::new(
            "bad_node",
            "the root cannot become a component: select a node under it",
        ));
    }
    let subtree = node_at(&doc.file().root, node)
        .cloned()
        .ok_or_else(|| DesignerError::new("bad_node", format!("no node at {}", path_string(node))))?;
    if subtree.repeat.is_some() {
        return Err(DesignerError::new(
            "bad_node",
            "a repeat template cannot become a component itself: make its content one",
        ));
    }
    let assets = need_assets(doc)?;
    let file = assets.join(use_path);
    if file.exists() {
        return Err(DesignerError::new(
            "exists",
            format!("{} exists: pick another path", file.display()),
        ));
    }

    let mut root = subtree.clone();
    let mut params: Vec<ParamDecl> = Vec::new();
    for e in exposed {
        if e.name.is_empty() || params.iter().any(|p| p.name == e.name) {
            return Err(DesignerError::new(
                "bad_value",
                format!("parameter name {:?} is empty or used twice", e.name),
            ));
        }
        let Some(rel) = e.node.strip_prefix(node) else {
            return Err(DesignerError::new(
                "bad_node",
                format!("{} is outside the selection", path_string(&e.node)),
            ));
        };
        let target = node_at(&root, rel)
            .cloned()
            .ok_or_else(|| DesignerError::new("bad_node", format!("no node at {}", path_string(&e.node))))?;
        let target_name = if rel.is_empty() {
            String::new()
        } else if let Some(name) = &target.name {
            name.clone()
        } else {
            // An unnamed target gets a name the component's declaration can point at.
            let name = unique_name(&root, &e.name);
            if let Some(n) = node_at_mut(&mut root, rel) {
                n.name = Some(name.clone());
            }
            name
        };
        params.push(ParamDecl {
            name: e.name.clone(),
            ty: e.property.value_type(),
            default: e.property.current(&target),
            targets: vec![ParamTarget {
                node: target_name,
                property: e.property,
            }],
        });
    }
    let component = UiFile {
        version: UI_RON_VERSION,
        component: Some(ComponentDecl {
            params,
            slots: Vec::new(),
        }),
        root,
        variants: Vec::new(),
        back: None,
    };
    check_component(&component).map_err(|why| DesignerError::new("bad_value", why))?;
    let text = write_ui_ron(&component).map_err(|e| DesignerError::new("parse", e.to_string()))?;
    // The written text must load back as this component before anything is touched.
    parse_component(&text, use_path, &UiMigrators::default())
        .map_err(|e| DesignerError::new("parse", format!("written component does not load: {e:?}")))?;
    write_atomic(&file, &text)?;

    let instance = UiNodeDef {
        use_component: Some(use_path.to_owned()),
        name: subtree.name.clone(),
        ..UiNodeDef::default()
    };
    let mut next = doc.file().clone();
    if let Some(slot) = node_at_mut(&mut next.root, node) {
        *slot = instance;
    }
    doc.replace_as_step(next, node.to_vec());
    Ok(MadeComponent {
        use_path: use_path.to_owned(),
        file,
        component,
        instance: node.to_vec(),
    })
}

fn node_at_mut<'a>(root: &'a mut UiNodeDef, path: &[usize]) -> Option<&'a mut UiNodeDef> {
    path.iter().try_fold(root, |node, &i| node.children.get_mut(i))
}

/// `base`, or `base_2`, `base_3`, … : a node name not used under `root`.
fn unique_name(root: &UiNodeDef, base: &str) -> String {
    let mut taken = Vec::new();
    walk(root, &mut Vec::new(), &mut |n, _| taken.extend(n.name.clone()));
    if !taken.iter().any(|t| t == base) {
        return base.to_owned();
    }
    (2..)
        .map(|i| format!("{base}_{i}"))
        .find(|c| !taken.contains(c))
        .unwrap_or_else(|| base.to_owned())
}

/// The component an instance node uses, loaded and checked.
pub fn load_component(doc: &UiDesign, instance: &UiNodeDef) -> Result<(String, UiFile), DesignerError> {
    let use_path = instance
        .use_component
        .clone()
        .ok_or_else(|| DesignerError::new("not_instance", "the node is not a component instance"))?;
    check_use_path(&use_path).map_err(|why| DesignerError::new("bad_value", why))?;
    let assets = need_assets(doc)?;
    let text = std::fs::read_to_string(assets.join(&use_path))
        .map_err(|e| DesignerError::new("component_missing", format!("{use_path}: {e}")))?;
    let file = parse_component(&text, &use_path, &UiMigrators::default())
        .map_err(|e| DesignerError::new("component_invalid", format!("{e:?}")))?;
    Ok((use_path, file))
}

/// Sets instance parameter `name` of the instance at `node` to `value` (`null` resets it to the
/// component's default) as one undo step, checked against the component's declaration.
pub fn set_instance_param(
    doc: &mut UiDesign,
    node: &[usize],
    name: &str,
    value: Value,
) -> Result<NodePath, DesignerError> {
    let inst = node_at(&doc.file().root, node)
        .cloned()
        .ok_or_else(|| DesignerError::new("bad_node", format!("no node at {}", path_string(node))))?;
    let (use_path, comp) = load_component(doc, &inst)?;
    let decl = comp.component.unwrap_or_default();
    let Some(param) = decl.param(name) else {
        let known: Vec<&str> = decl.params.iter().map(|p| p.name.as_str()).collect();
        return Err(DesignerError::new(
            "unknown_param",
            format!("{use_path} declares no parameter {name:?} (declared: {known:?})"),
        ));
    };
    if !value.is_null() {
        let parsed: ParamValue = serde_json::from_value(value.clone())
            .map_err(|e| DesignerError::new("param_type", format!("{name}: {e}")))?;
        if !parsed.fits(param.ty) {
            return Err(DesignerError::new(
                "param_type",
                format!(
                    "parameter {name:?} is a {}, got a {}",
                    param.ty.name(),
                    parsed.kind()
                ),
            ));
        }
    }
    doc.apply(DesignOp::Set {
        node: node.to_vec(),
        key: format!("params.{name}"),
        value,
    })
}

/// Sets the content of slot `slot` of the instance at `node` (ADR-7677, spec 111 § 2.2): `Some`
/// nodes replace the slot's content (they take the place of the outlet's default children),
/// `None` clears it so the component's defaults show again. One undo step, checked against the
/// component's declared slots. The inspector's slot rows and
/// `editor.ui_designer_set_instance_slot` both call this.
///
/// # Errors
///
/// `bad_node`, `not_instance`, `component_missing`, `component_invalid`, or `unknown_slot` when
/// the component declares no such slot.
pub fn set_instance_slot(
    doc: &mut UiDesign,
    node: &[usize],
    slot: &str,
    content: Option<Vec<UiNodeDef>>,
) -> Result<NodePath, DesignerError> {
    let inst = node_at(&doc.file().root, node)
        .cloned()
        .ok_or_else(|| DesignerError::new("bad_node", format!("no node at {}", path_string(node))))?;
    let (use_path, comp) = load_component(doc, &inst)?;
    let decl = comp.component.unwrap_or_default();
    if !decl.slots.iter().any(|s| s == slot) {
        return Err(DesignerError::new(
            "unknown_slot",
            format!(
                "{use_path} declares no slot {slot:?} (declared: {:?})",
                decl.slots
            ),
        ));
    }
    let value = match content {
        Some(nodes) => Value::Array(nodes.iter().map(crate::ui_designer::node_json).collect()),
        None => Value::Null,
    };
    doc.apply(DesignOp::Set {
        node: node.to_vec(),
        key: format!("slots.{slot}"),
        value,
    })
}

/// One parameter of an instance as the inspector shows it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct InstanceParam {
    /// The declaration (name, type, default, targets).
    #[serde(flatten)]
    pub decl: ParamDecl,
    /// The instance's value, when it sets one.
    pub value: Option<ParamValue>,
}

/// An instance of the open document with its expansion.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct InstanceInfo {
    /// Node path in the open document.
    pub node: String,
    /// The component path.
    #[serde(rename = "use")]
    pub use_path: String,
    /// `bind_root`, when set.
    pub bind_root: Option<String>,
    /// The component's parameters with this instance's values.
    pub params: Vec<InstanceParam>,
    /// The component's slots.
    pub slots: Vec<String>,
    /// The inherited nodes, read only: `(depth, label)` in tree order (the instance's own node first).
    pub inherited: Vec<(usize, String)>,
    /// Expansion problems.
    pub diagnostics: Vec<ComponentDiagnostic>,
}

/// Every instance of the open document (outer ones only: an instance inside slot content is listed
/// as part of its parent's expansion), expanded through the document's `assets/` directory.
pub fn instances(doc: &UiDesign) -> Vec<InstanceInfo> {
    let mut found: Vec<(NodePath, UiNodeDef)> = Vec::new();
    walk(&doc.file().root, &mut Vec::new(), &mut |n, p| {
        if n.use_component.is_some() {
            found.push((p.to_vec(), n.clone()));
        }
    });
    let assets = assets_root(doc);
    found
        .into_iter()
        .map(|(path, inst)| instance_info(doc, &path, &inst, assets.as_deref()))
        .collect()
}

fn instance_info(doc: &UiDesign, path: &[usize], inst: &UiNodeDef, assets: Option<&Path>) -> InstanceInfo {
    let expansion = crate::ui_designer_preview::expand_instance(inst, assets);
    let decl = load_component(doc, inst)
        .ok()
        .and_then(|(_, f)| f.component)
        .unwrap_or_default();
    let mut inherited = Vec::new();
    walk(&expansion.root, &mut Vec::new(), &mut |n, p| {
        inherited.push((p.len(), crate::ui_designer::node_label(n)));
    });
    InstanceInfo {
        node: path_string(path),
        use_path: inst.use_component.clone().unwrap_or_default(),
        bind_root: inst.bind_root.clone(),
        params: decl
            .params
            .iter()
            .map(|p| InstanceParam {
                decl: p.clone(),
                value: inst.params.get(&p.name).cloned(),
            })
            .collect(),
        slots: decl.slots,
        inherited,
        diagnostics: expansion.diagnostics,
    }
}

/// The instance node `text` (a path or `#name`) of the open document.
pub fn resolve_instance(doc: &UiDesign, text: &str) -> Result<(NodePath, UiNodeDef), DesignerError> {
    let path = resolve_node(&doc.file().root, text)?;
    let node = node_at(&doc.file().root, &path)
        .cloned()
        .ok_or_else(|| DesignerError::new("bad_node", format!("no node at {text}")))?;
    if node.use_component.is_none() {
        return Err(DesignerError::new(
            "not_instance",
            format!("{} is not a component instance", path_string(&path)),
        ));
    }
    Ok((path, node))
}

/// The palette's components: every `.ui.ron` under the document's `assets/` with a `component:`
/// declaration, sorted by path (empty when the document is not in a project).
pub fn palette_components(doc: &UiDesign) -> Vec<ComponentInfo> {
    assets_root(doc)
        .map(|a| regia_ui::ui_component::scan_components(&a))
        .unwrap_or_default()
}

/// A new instance node of the component `use_path` (the palette's "add").
pub fn instance_node(use_path: &str) -> UiNodeDef {
    let stem = use_path
        .rsplit('/')
        .next()
        .unwrap_or(use_path)
        .trim_end_matches(".ui.ron");
    UiNodeDef {
        use_component: Some(use_path.to_owned()),
        name: Some(stem.to_owned()),
        params: BTreeMap::new(),
        ..UiNodeDef::default()
    }
}

/// How [`copy_generated_to_document`] places generated nodes into the open document (SP-37).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CopyGeneratedMode {
    /// Replace the generator node (component instance or repeat host) in place with its
    /// materialized ordinary editable node(s). Undo restores the original generator state.
    #[default]
    Replace,
    /// Copy the targeted generated child (or full materialized subtree) as standalone ordinary
    /// editable node(s) inserted into the document, leaving the generator intact. Undo removes
    /// the copied node(s).
    Copy,
}

/// Request for [`copy_generated_to_document`].
#[derive(Debug, Clone, Default)]
pub struct CopyGeneratedRequest {
    /// Path of the generator node (component instance or repeat host) in the document.
    pub node: NodePath,
    /// Optional generated child selector inside the generator: a relative path (`"/0"`,
    /// `"/0/1"`) or `"#name"` inside the expanded component subtree or chosen repeat item.
    pub child: Option<String>,
    /// For a repeat host: 0-based generated sample item index to select (in `Replace` mode) or
    /// extract (in `Copy` mode).
    pub item: Option<usize>,
    /// Whether to replace the generator in place (`Replace`, default) or insert a copy (`Copy`).
    pub mode: CopyGeneratedMode,
    /// Destination parent in `Copy` mode (defaults to the generator's parent).
    pub parent: Option<NodePath>,
    /// Insertion index in `Copy` mode (defaults to right after the generator in its parent).
    pub index: Option<usize>,
}

/// What [`copy_generated_to_document`] wrote into the open document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopiedGenerated {
    /// Generator kind that was materialized: `"component"` or `"repeat"`.
    pub kind: &'static str,
    /// Path of the primary copied or materialized node (now selected in the document).
    pub node: NodePath,
    /// All top-level paths materialized or inserted by this operation.
    pub nodes: Vec<NodePath>,
    /// Total ordinary nodes in the copied subtree(s).
    pub count: usize,
    /// Non-fatal expansion warnings (for example `ui_component_no_bind_root`).
    pub warnings: Vec<String>,
}

/// Copies generated children of a component instance (`use`) or repeat host (`repeat`) into the
/// document as ordinary editable nodes in one undo step (SP-37).
///
/// In [`CopyGeneratedMode::Replace`] (the default), the generator is materialized in place so
/// undo restores the original component instance or repeat host and redo restores the editable
/// nodes. In [`CopyGeneratedMode::Copy`], the targeted generated child (or expanded subtree) is
/// inserted as ordinary editable node(s) while leaving the generator intact.
///
/// # Errors
///
/// Returns `variant_active`, `bad_node`, `not_generated`, `bad_value`, `bad_move`, `no_assets`,
/// `component_missing`, `component_invalid`, `unknown_param`, `param_type`, or `unknown_slot`.
/// A failed call leaves the document unchanged.
pub fn copy_generated_to_document(
    doc: &mut UiDesign,
    req: &CopyGeneratedRequest,
) -> Result<CopiedGenerated, DesignerError> {
    let _span = tracing::debug_span!("ui_designer_copy_generated_to_document").entered();
    doc.require_base()?;
    let target = node_at(&doc.file().root, &req.node)
        .cloned()
        .ok_or_else(|| DesignerError::new("bad_node", format!("no node at {}", path_string(&req.node))))?;
    if req.mode == CopyGeneratedMode::Replace && (req.parent.is_some() || req.index.is_some()) {
        return Err(DesignerError::new(
            "bad_value",
            "parent and index apply only in copy mode",
        ));
    }
    if target.use_component.is_some() {
        copy_component_to_document(doc, &target, req)
    } else if target.repeat.is_some() {
        copy_repeat_to_document(doc, &target, req)
    } else {
        Err(DesignerError::new(
            "not_generated",
            format!(
                "{} is neither a component instance nor a repeat host",
                path_string(&req.node)
            ),
        ))
    }
}

fn expansion_error(diag: &ComponentDiagnostic) -> DesignerError {
    match diag.code {
        "ui_component_missing" => DesignerError::new("component_missing", diag.message.clone()),
        "ui_component_unknown_param" => DesignerError::new("unknown_param", diag.message.clone()),
        "ui_component_param_type" => DesignerError::new("param_type", diag.message.clone()),
        "ui_component_unknown_slot" => DesignerError::new("unknown_slot", diag.message.clone()),
        _ => DesignerError::new("component_invalid", format!("{}: {}", diag.code, diag.message)),
    }
}

fn expand_component_checked(
    inst: &UiNodeDef,
    assets: &Path,
) -> Result<(UiNodeDef, Vec<String>), DesignerError> {
    let expansion = crate::ui_designer_preview::expand_instance(inst, Some(assets));
    if let Some(err) = expansion.diagnostics.iter().find(|d| d.severity == "error") {
        return Err(expansion_error(err));
    }
    let warnings = expansion
        .diagnostics
        .iter()
        .filter(|d| d.severity != "error")
        .map(|d| format!("{}: {}", d.code, d.message))
        .collect();
    Ok((expansion.root, warnings))
}

fn copy_component_to_document(
    doc: &mut UiDesign,
    target: &UiNodeDef,
    req: &CopyGeneratedRequest,
) -> Result<CopiedGenerated, DesignerError> {
    if req.item.is_some() {
        return Err(DesignerError::new(
            "bad_value",
            "item index applies only to repeat hosts, not component instances",
        ));
    }
    let assets = need_assets(doc)?;
    let (mut expanded, warnings) = expand_component_checked(target, &assets)?;
    let rel_path = match &req.child {
        Some(child) => Some(resolve_node(&expanded, child)?),
        None => None,
    };

    match req.mode {
        CopyGeneratedMode::Replace => {
            let mut taken = collect_names_excluding(&doc.file().root, &req.node);
            deduplicate_subtree_names(&mut expanded, &mut taken);
            let count = subtree_count(&expanded);
            let mut next = doc.file().clone();
            let slot = node_at_mut(&mut next.root, &req.node).ok_or_else(|| {
                DesignerError::new("bad_node", format!("no node at {}", path_string(&req.node)))
            })?;
            *slot = expanded;
            let mut selected = req.node.clone();
            if let Some(rel) = rel_path {
                selected.extend(rel);
            }
            doc.replace_as_step(next, selected.clone());
            Ok(CopiedGenerated {
                kind: "component",
                node: selected,
                nodes: vec![req.node.clone()],
                count,
                warnings,
            })
        }
        CopyGeneratedMode::Copy => {
            let mut copied = match &rel_path {
                Some(rel) => node_at(&expanded, rel).cloned().ok_or_else(|| {
                    DesignerError::new("bad_node", format!("no generated child at {}", path_string(rel)))
                })?,
                None => expanded,
            };
            let (dest_parent, dest_index) = resolve_copy_destination(doc, req)?;
            let mut taken = collect_all_names(&doc.file().root);
            deduplicate_subtree_names(&mut copied, &mut taken);
            let count = subtree_count(&copied);
            let mut next = doc.file().clone();
            let parent_node = node_at_mut(&mut next.root, &dest_parent).ok_or_else(|| {
                DesignerError::new("bad_node", format!("no node at {}", path_string(&dest_parent)))
            })?;
            let at = dest_index.unwrap_or(parent_node.children.len());
            parent_node.children.insert(at, copied);
            let mut inserted = dest_parent;
            inserted.push(at);
            doc.replace_as_step(next, inserted.clone());
            Ok(CopiedGenerated {
                kind: "component",
                node: inserted.clone(),
                nodes: vec![inserted],
                count,
                warnings,
            })
        }
    }
}

fn copy_repeat_to_document(
    doc: &mut UiDesign,
    target: &UiNodeDef,
    req: &CopyGeneratedRequest,
) -> Result<CopiedGenerated, DesignerError> {
    let repeat = target
        .repeat
        .as_ref()
        .ok_or_else(|| DesignerError::new("not_generated", "node has no repeat"))?;
    if target.children.is_empty() {
        return Err(DesignerError::new(
            "bad_node",
            "repeat host has no template children to copy",
        ));
    }
    let count = crate::ui_designer_preview::repeat_sample_count(
        &repeat.source,
        &doc.preview.samples,
        doc.preview.repeat_count,
    );
    if count == 0 {
        return Err(DesignerError::new(
            "bad_value",
            "repeat produces 0 sample items; raise repeat_count or the #count sample first",
        ));
    }
    if let Some(idx) = req.item
        && idx >= count
    {
        return Err(DesignerError::new(
            "bad_value",
            format!("item {idx} is out of range (repeat produces {count} items)"),
        ));
    }

    let list = crate::ui_designer_preview::list_rows(target.widget.as_ref(), repeat, &target.children);
    let row_height = list.as_ref().map(|(_, h)| *h);
    let assets = assets_root(doc);
    let mut ctx = RepeatMaterializeCtx {
        samples: &doc.preview.samples,
        default_count: doc.preview.repeat_count,
        assets: assets.as_deref(),
        budget: crate::ui_designer_preview::MAX_PREVIEW_NODES,
        warnings: Vec::new(),
    };

    match req.mode {
        CopyGeneratedMode::Replace => {
            let mut items: Vec<Vec<UiNodeDef>> = Vec::with_capacity(count);
            for index in 0..count {
                let mut roots =
                    ctx.materialize_item(&target.children, &repeat.source, &repeat.source, index)?;
                if let Some(h) = row_height {
                    for root in &mut roots {
                        crate::ui_designer_preview::place_as_row(root, index, h);
                    }
                }
                items.push(roots);
            }
            let target_item = req.item.unwrap_or(0);
            let rel_path = match &req.child {
                Some(child) => {
                    let wrapper = UiNodeDef {
                        children: items[target_item].clone(),
                        ..UiNodeDef::default()
                    };
                    Some(resolve_node(&wrapper, child)?)
                }
                None => None,
            };
            let mut taken = collect_names_excluding_children(&doc.file().root, &req.node);
            let mut new_children = Vec::new();
            let mut item_starts = Vec::with_capacity(items.len());
            let mut total_nodes = 0usize;
            for mut roots in items {
                item_starts.push(new_children.len());
                deduplicate_nodes_names(&mut roots, &mut taken);
                for root in roots {
                    total_nodes += subtree_count(&root);
                    new_children.push(root);
                }
            }
            let child_paths: Vec<NodePath> = (0..new_children.len())
                .map(|i| {
                    let mut p = req.node.clone();
                    p.push(i);
                    p
                })
                .collect();
            let selected = if req.item.is_some() || req.child.is_some() {
                let base_idx = item_starts[target_item];
                match rel_path {
                    Some(rel) if !rel.is_empty() => {
                        let mut p = req.node.clone();
                        p.push(base_idx + rel[0]);
                        p.extend_from_slice(&rel[1..]);
                        p
                    }
                    _ => {
                        let mut p = req.node.clone();
                        p.push(base_idx);
                        p
                    }
                }
            } else {
                req.node.clone()
            };
            let warnings = ctx.warnings;
            let mut next = doc.file().clone();
            let host = node_at_mut(&mut next.root, &req.node).ok_or_else(|| {
                DesignerError::new("bad_node", format!("no node at {}", path_string(&req.node)))
            })?;
            host.repeat = None;
            host.children = new_children;
            if let Some((widget, _)) = list {
                host.widget = Some(widget);
            }
            doc.replace_as_step(next, selected.clone());
            Ok(CopiedGenerated {
                kind: "repeat",
                node: selected,
                nodes: child_paths,
                count: total_nodes,
                warnings,
            })
        }
        CopyGeneratedMode::Copy => {
            let indices: Vec<usize> = match (req.item, req.child.as_ref()) {
                (Some(idx), _) => vec![idx],
                (None, Some(_)) => vec![0],
                (None, None) => (0..count).collect(),
            };
            let (dest_parent, dest_index) = resolve_copy_destination(doc, req)?;
            // Grouped by item: an item's roots are renamed together so nav between them follows.
            let mut items: Vec<Vec<UiNodeDef>> = Vec::with_capacity(indices.len());
            for idx in indices {
                let roots = ctx.materialize_item(&target.children, &repeat.source, &repeat.source, idx)?;
                if let Some(child) = &req.child {
                    let wrapper = UiNodeDef {
                        children: roots,
                        ..UiNodeDef::default()
                    };
                    let rel = resolve_node(&wrapper, child)?;
                    if rel.is_empty() {
                        items.push(wrapper.children);
                    } else if let Some(found) = node_at(&wrapper, &rel) {
                        items.push(vec![found.clone()]);
                    }
                } else {
                    items.push(roots);
                }
            }
            let mut taken = collect_all_names(&doc.file().root);
            let mut copied_nodes = Vec::new();
            for mut roots in items {
                deduplicate_nodes_names(&mut roots, &mut taken);
                copied_nodes.extend(roots);
            }
            let total_nodes: usize = copied_nodes.iter().map(subtree_count).sum();
            let warnings = ctx.warnings;
            let mut next = doc.file().clone();
            let parent_node = node_at_mut(&mut next.root, &dest_parent).ok_or_else(|| {
                DesignerError::new("bad_node", format!("no node at {}", path_string(&dest_parent)))
            })?;
            let at = dest_index.unwrap_or(parent_node.children.len());
            let inserted_len = copied_nodes.len();
            for (i, node) in copied_nodes.into_iter().enumerate() {
                parent_node.children.insert(at + i, node);
            }
            let inserted_paths: Vec<NodePath> = (at..at + inserted_len)
                .map(|i| {
                    let mut p = dest_parent.clone();
                    p.push(i);
                    p
                })
                .collect();
            let primary = inserted_paths[0].clone();
            doc.replace_selecting(next, inserted_paths.clone());
            Ok(CopiedGenerated {
                kind: "repeat",
                node: primary,
                nodes: inserted_paths,
                count: total_nodes,
                warnings,
            })
        }
    }
}

struct RepeatMaterializeCtx<'a> {
    samples: &'a BTreeMap<String, String>,
    default_count: usize,
    assets: Option<&'a Path>,
    budget: usize,
    warnings: Vec<String>,
}

impl RepeatMaterializeCtx<'_> {
    fn materialize_item(
        &mut self,
        template: &[UiNodeDef],
        exact_source: &str,
        any_source: &str,
        index: usize,
    ) -> Result<Vec<UiNodeDef>, DesignerError> {
        let exact = format!("{exact_source}[{index}]");
        let any = format!("{any_source}[]");
        let mut out = Vec::with_capacity(template.len());
        for child in template {
            out.push(self.materialize_node(child, &exact, &any)?);
        }
        Ok(out)
    }

    fn materialize_node(
        &mut self,
        def: &UiNodeDef,
        exact: &str,
        any: &str,
    ) -> Result<UiNodeDef, DesignerError> {
        if def.use_component.is_some() {
            let root_dir = self.assets.ok_or_else(|| {
                DesignerError::new(
                    "no_assets",
                    "the document is not under a project's assets/ directory: save it there first",
                )
            })?;
            let (expanded, mut comp_warnings) = expand_component_checked(def, root_dir)?;
            self.warnings.append(&mut comp_warnings);
            return self.materialize_node(&expanded, exact, any);
        }
        if self.budget == 0 {
            return Err(DesignerError::new(
                "bad_value",
                format!(
                    "generated subtree exceeds the {} node limit",
                    crate::ui_designer_preview::MAX_PREVIEW_NODES
                ),
            ));
        }
        self.budget -= 1;

        let mut node = def.clone();
        node.repeat = None;
        node.children = Vec::new();
        let binds: Vec<BindDef> = def.bind.iter().chain(&def.bindings).cloned().collect();
        for bind in &binds {
            if bind.theme.is_some() || bind.animation.is_some() {
                continue;
            }
            if let Some(rel) = bind.source.strip_prefix('.') {
                let suffix = if rel.is_empty() {
                    String::new()
                } else {
                    format!(".{rel}")
                };
                if let Some(raw) = self
                    .samples
                    .get(&format!("{exact}{suffix}"))
                    .or_else(|| self.samples.get(&format!("{any}{suffix}")))
                {
                    crate::ui_designer_preview::apply_sample(&mut node, bind, raw);
                }
            }
        }
        // Strip item-relative bindings so materialized ordinary nodes pass lint without an enclosing repeat.
        if node.bind.as_ref().is_some_and(is_item_binding) {
            node.bind = None;
        }
        node.bindings.retain(|b| !is_item_binding(b));

        if let Some(nested) = &def.repeat {
            let (nested_exact, nested_any) = match nested.source.strip_prefix('.') {
                Some(rel) => {
                    let suffix = if rel.is_empty() {
                        String::new()
                    } else {
                        format!(".{rel}")
                    };
                    (format!("{exact}{suffix}"), format!("{any}{suffix}"))
                }
                None => (nested.source.clone(), nested.source.clone()),
            };
            let nested_count = crate::ui_designer_preview::repeat_sample_count(
                &nested_any,
                self.samples,
                self.default_count,
            );
            let list = crate::ui_designer_preview::list_rows(def.widget.as_ref(), nested, &def.children);
            // Each item is renamed before it joins its siblings, so a later item's renames never
            // retarget an earlier item's nav.
            let mut taken = HashSet::new();
            for nested_idx in 0..nested_count {
                let mut nested_roots =
                    self.materialize_item(&def.children, &nested_exact, &nested_any, nested_idx)?;
                deduplicate_nodes_names(&mut nested_roots, &mut taken);
                if let Some((_, h)) = &list {
                    for root in &mut nested_roots {
                        crate::ui_designer_preview::place_as_row(root, nested_idx, *h);
                    }
                }
                node.children.extend(nested_roots);
            }
            if let Some((widget, _)) = list {
                node.widget = Some(widget);
            }
        } else {
            for child in &def.children {
                node.children.push(self.materialize_node(child, exact, any)?);
            }
        }
        Ok(node)
    }
}

fn is_item_binding(bind: &BindDef) -> bool {
    bind.theme.is_none() && bind.animation.is_none() && bind.source.starts_with('.')
}

fn resolve_copy_destination(
    doc: &UiDesign,
    req: &CopyGeneratedRequest,
) -> Result<(NodePath, Option<usize>), DesignerError> {
    let dest_parent = match &req.parent {
        Some(p) => p.clone(),
        None => req
            .node
            .split_last()
            .map(|(_, parent)| parent.to_vec())
            .unwrap_or_default(),
    };
    // Copies inside the generator would become part of what it generates (a repeat spawns its
    // template's children once per item), so they would no longer be standalone nodes.
    if dest_parent.starts_with(&req.node) {
        return Err(DesignerError::new(
            "bad_move",
            format!(
                "cannot insert copied nodes into the generator {} or its children; pick a parent outside it",
                path_string(&req.node)
            ),
        ));
    }
    let parent_node = node_at(&doc.file().root, &dest_parent)
        .ok_or_else(|| DesignerError::new("bad_node", format!("no node at {}", path_string(&dest_parent))))?;
    if parent_node.use_component.is_some() {
        return Err(DesignerError::new(
            "bad_move",
            format!(
                "cannot insert copied nodes directly under component instance {}",
                path_string(&dest_parent)
            ),
        ));
    }
    let dest_index = match req.index {
        Some(i) => {
            if i > parent_node.children.len() {
                return Err(DesignerError::new(
                    "bad_value",
                    format!(
                        "index {i} is past the {} children of {}",
                        parent_node.children.len(),
                        path_string(&dest_parent)
                    ),
                ));
            }
            Some(i)
        }
        None if req.parent.is_none() => req.node.last().map(|&last| last + 1),
        None => None,
    };
    Ok((dest_parent, dest_index))
}

fn subtree_count(node: &UiNodeDef) -> usize {
    1 + node.children.iter().map(subtree_count).sum::<usize>()
}

fn collect_all_names(root: &UiNodeDef) -> HashSet<String> {
    let mut out = HashSet::new();
    walk(root, &mut Vec::new(), &mut |n, _| {
        if let Some(name) = &n.name {
            out.insert(name.clone());
        }
    });
    out
}

fn collect_names_excluding(root: &UiNodeDef, exclude_prefix: &[usize]) -> HashSet<String> {
    let mut out = HashSet::new();
    walk(root, &mut Vec::new(), &mut |n, p| {
        if p.starts_with(exclude_prefix) {
            return;
        }
        if let Some(name) = &n.name {
            out.insert(name.clone());
        }
    });
    out
}

fn collect_names_excluding_children(root: &UiNodeDef, host_path: &[usize]) -> HashSet<String> {
    let mut out = HashSet::new();
    walk(root, &mut Vec::new(), &mut |n, p| {
        if p.len() > host_path.len() && p.starts_with(host_path) {
            return;
        }
        if let Some(name) = &n.name {
            out.insert(name.clone());
        }
    });
    out
}

fn next_unique_name(base: &str, taken: &mut HashSet<String>) -> String {
    if taken.insert(base.to_owned()) {
        return base.to_owned();
    }
    for i in 2.. {
        let candidate = format!("{base}_{i}");
        if taken.insert(candidate.clone()) {
            return candidate;
        }
    }
    base.to_owned()
}

fn deduplicate_subtree_names(node: &mut UiNodeDef, taken: &mut HashSet<String>) {
    let mut renamed = HashMap::new();
    rename_walk(node, taken, &mut renamed);
    if !renamed.is_empty() {
        fix_nav_walk(node, &renamed);
    }
}

fn deduplicate_nodes_names(nodes: &mut [UiNodeDef], taken: &mut HashSet<String>) {
    let mut renamed = HashMap::new();
    for node in nodes.iter_mut() {
        rename_walk(node, taken, &mut renamed);
    }
    if !renamed.is_empty() {
        for node in nodes.iter_mut() {
            fix_nav_walk(node, &renamed);
        }
    }
}

fn rename_walk(node: &mut UiNodeDef, taken: &mut HashSet<String>, renamed: &mut HashMap<String, String>) {
    if let Some(name) = &mut node.name {
        let unique = next_unique_name(name, taken);
        if unique != *name {
            renamed.entry(name.clone()).or_insert_with(|| unique.clone());
            *name = unique;
        }
    }
    for child in &mut node.children {
        rename_walk(child, taken, renamed);
    }
}

fn fix_nav_walk(node: &mut UiNodeDef, renamed: &HashMap<String, String>) {
    for target in [
        &mut node.nav.up,
        &mut node.nav.down,
        &mut node.nav.left,
        &mut node.nav.right,
    ] {
        if let Some(name) = target
            && let Some(new_name) = renamed.get(name.as_str())
        {
            *name = new_name.clone();
        }
    }
    for child in &mut node.children {
        fix_nav_walk(child, renamed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_designer::UiDesigner;
    use crate::ui_designer_preview::preview;
    use regia_ui::authoring::WidgetDef;

    const BAR: &str = r##"(
    version: 11,
    component: (
        params: [(name: "label", type: string, default: "HP", targets: [(node: "Label", property: text)])],
    ),
    root: (name: "Bar", children: [(name: "Label", text: (spans: ["HP"]))]),
)
"##;

    fn project(hud: &str) -> (PathBuf, PathBuf) {
        let dir = regia_test_utils::unique_temp_dir("ui-designer-component");
        let ui = dir.join("assets/ui");
        std::fs::create_dir_all(&ui).expect("mkdir");
        std::fs::write(ui.join("bar.ui.ron"), BAR).expect("write");
        let path = ui.join("hud.ui.ron");
        std::fs::write(&path, hud).expect("write");
        (dir, path)
    }

    /// A save writes instances as references (`use` + parameters), never their expansion; the
    /// previews draw them expanded.
    #[test]
    fn a_save_keeps_instances_as_references_and_the_preview_expands_them() {
        let (dir, path) = project(
            "(\n    version: 11,\n    root: (name: \"Hud\", children: [(use: \"ui/bar.ui.ron\", name: \"P1\")]),\n)\n",
        );
        let mut designer = UiDesigner::default();
        designer.open(&path).expect("open");
        let doc = designer.doc_mut().expect("doc");
        set_instance_param(doc, &[0], "label", serde_json::json!("One")).expect("param");
        doc.save(None).expect("save");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("use: \"ui/bar.ui.ron\""), "{text}");
        assert!(text.contains("\"label\": \"One\""), "{text}");
        assert!(
            !text.contains("Label"),
            "the component's nodes stay in the component: {text}"
        );

        let frame = preview(doc.file(), &doc.preview, None).expect("preview");
        let label = frame
            .nodes
            .iter()
            .find(|n| n.name.as_deref() == Some("Label"))
            .expect("the instance draws its component's nodes");
        assert_eq!(label.text.as_deref(), Some("One"));
        assert_eq!(
            label.path, "/0",
            "inherited nodes report the instance as their origin"
        );
        let info = instances(doc);
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].inherited.len(), 2);
        assert!(info[0].diagnostics.is_empty(), "{:?}", info[0].diagnostics);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Make component names an unnamed target, writes a loadable component and is one undo step
    /// that restores the document text byte for byte.
    #[test]
    fn make_component_is_one_undo_step_and_names_unnamed_targets() {
        let hud = "(\n    version: 13,\n    // kept\n    root: (name: \"Hud\", children: [\n        (name: \"Box\", children: [(text: (spans: [\"Ammo\"]))]),\n    ]),\n)\n";
        let (dir, path) = project(hud);
        let mut designer = UiDesigner::default();
        designer.open(&path).expect("open");
        let doc = designer.doc_mut().expect("doc");
        let undo_before = doc.undo_len();
        let made = make_component(
            doc,
            &[0],
            "ui/ammo.ui.ron",
            &[Exposed {
                name: "caption".into(),
                node: vec![0, 0],
                property: ParamProperty::Text,
            }],
        )
        .expect("make");
        assert_eq!(doc.undo_len(), undo_before + 1);
        let comp = std::fs::read_to_string(&made.file).expect("component written");
        let parsed = parse_component(&comp, "ui/ammo.ui.ron", &UiMigrators::default()).expect("loads");
        let decl = parsed.component.expect("declared");
        assert_eq!(
            decl.params[0].targets[0].node, "caption",
            "the unnamed text node got a name"
        );
        assert_eq!(decl.params[0].default, ParamValue::Text("Ammo".into()));
        assert_eq!(
            doc.file().root.children[0].use_component.as_deref(),
            Some("ui/ammo.ui.ron")
        );
        assert_eq!(doc.file().root.children[0].name.as_deref(), Some("Box"));
        assert!(
            make_component(doc, &[0], "ui/ammo.ui.ron", &[]).is_err(),
            "the component path is taken now"
        );
        doc.undo().expect("undo");
        assert_eq!(doc.save_text().expect("text").0, hud);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_generated_component_deduplicates_names_and_fixes_internal_nav() {
        let dir = regia_test_utils::unique_temp_dir("ui-designer-copy-nav");
        let ui = dir.join("assets/ui");
        std::fs::create_dir_all(&ui).expect("mkdir");
        std::fs::write(
            ui.join("pair.ui.ron"),
            r##"(
    version: 13,
    component: (),
    root: (
        name: "Pair",
        children: [
            (name: "Top", widget: button, nav: (down: "Bottom")),
            (name: "Bottom", widget: button, nav: (up: "Top")),
        ],
    ),
)
"##,
        )
        .expect("write component");
        let hud_text = "(\n    version: 13,\n    // keep comment\n    root: (name: \"Hud\", children: [\n        (use: \"ui/pair.ui.ron\", name: \"First\"),\n        (use: \"ui/pair.ui.ron\", name: \"Second\"),\n    ]),\n)\n";
        let hud = ui.join("hud.ui.ron");
        std::fs::write(&hud, hud_text).expect("write hud");

        let mut designer = UiDesigner::default();
        designer.open(&hud).expect("open");
        let doc = designer.doc_mut().expect("doc");

        let first = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![0],
                child: Some("#Bottom".into()),
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("first copy");
        assert_eq!(first.kind, "component");
        assert_eq!(first.node, vec![0, 1]);
        assert_eq!(
            doc.file().root.children[0].children[0].name.as_deref(),
            Some("Top")
        );
        assert_eq!(
            doc.file().root.children[0].children[1].name.as_deref(),
            Some("Bottom")
        );

        let second = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![1],
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("second copy");
        assert_eq!(second.node, vec![1]);
        let second_node = &doc.file().root.children[1];
        assert_eq!(second_node.children[0].name.as_deref(), Some("Top_2"));
        assert_eq!(second_node.children[1].name.as_deref(), Some("Bottom_2"));
        assert_eq!(
            second_node.children[0].nav.down.as_deref(),
            Some("Bottom_2"),
            "internal nav target follows renamed sibling"
        );
        assert_eq!(
            second_node.children[1].nav.up.as_deref(),
            Some("Top_2"),
            "reverse internal nav target follows renamed sibling"
        );

        // Two undos restore the exact original text including comments.
        doc.undo().expect("undo 2");
        doc.undo().expect("undo 1");
        assert_eq!(doc.save_text().expect("text").0, hud_text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_generated_repeat_preserves_resource_bindings_and_rejects_invalid_states() {
        let dir = regia_test_utils::unique_temp_dir("ui-designer-copy-repeat");
        let ui = dir.join("assets/ui");
        std::fs::create_dir_all(&ui).expect("mkdir");
        let hud = ui.join("hud.ui.ron");
        std::fs::write(
            &hud,
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (
                name: "Feed",
                widget: list(0, 40.0),
                repeat: (source: "FeedVm.items", key: "id"),
                children: [
                    (
                        name: "Row",
                        children: [
                            (name: "Title", text: (spans: ["-"]), bindings: [(source: ".name")]),
                            (name: "Gold", text: (spans: ["0"]), bindings: [(source: "HudVm.gold")]),
                        ],
                    ),
                ],
            ),
            (name: "EmptyRepeat", repeat: (source: "FeedVm.items")),
            (use: "ui/missing.ui.ron", name: "Broken"),
        ],
    ),
)
"##,
        )
        .expect("write hud");

        let mut designer = UiDesigner::default();
        designer.open(&hud).expect("open");
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        doc.preview
            .samples
            .insert("FeedVm.items[0].name".into(), "Alpha".into());
        doc.preview
            .samples
            .insert("FeedVm.items[1].name".into(), "Beta".into());

        // Broken component and empty repeat are refused cleanly without changing revision.
        let rev = doc.revision();
        assert_eq!(
            copy_generated_to_document(
                doc,
                &CopyGeneratedRequest {
                    node: vec![2],
                    ..CopyGeneratedRequest::default()
                },
            )
            .expect_err("missing component")
            .code,
            "component_missing"
        );
        assert_eq!(
            copy_generated_to_document(
                doc,
                &CopyGeneratedRequest {
                    node: vec![1],
                    ..CopyGeneratedRequest::default()
                },
            )
            .expect_err("empty template")
            .code,
            "bad_node"
        );
        assert_eq!(doc.revision(), rev);

        // Copy mode extracts a single generated repeat item as a standalone sibling.
        let extracted = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![0],
                item: Some(1),
                mode: CopyGeneratedMode::Copy,
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("copy single repeat item");
        assert_eq!(extracted.node, vec![1]);
        assert!(doc.file().root.children[0].repeat.is_some());
        let standalone = &doc.file().root.children[1];
        assert_eq!(
            standalone.children[0].text.as_ref().expect("text").spans,
            vec![regia_ui::authoring::TextSpanDef::Lit("Beta".into())]
        );
        assert!(standalone.children[0].bindings.is_empty());
        assert_eq!(standalone.children[1].bindings.len(), 1);
        assert_eq!(standalone.children[1].bindings[0].source, "HudVm.gold");
        doc.undo().expect("undo extract");

        // Replace mode materializes all items in place with list row placement.
        let mat = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![0],
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("replace repeat");
        assert_eq!(mat.nodes, vec![vec![0, 0], vec![0, 1]]);
        let feed = &doc.file().root.children[0];
        assert!(feed.repeat.is_none());
        assert_eq!(feed.children.len(), 2);
        assert_eq!(feed.children[1].style.position, regia_ui::PositionType::Absolute);
        assert_eq!(
            feed.children[1].style.inset.top,
            regia_ui::Dimension::Points(40.0)
        );
        assert_eq!(
            feed.children[0].children[1].bindings[0].source, "HudVm.gold",
            "ordinary resource binding survives"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Opens `text` as `assets/ui/hud.ui.ron` of a fresh project that also holds a `pair` component.
    fn open_text(tag: &str, text: &str) -> (PathBuf, UiDesigner) {
        let dir = regia_test_utils::unique_temp_dir(tag);
        let ui = dir.join("assets/ui");
        std::fs::create_dir_all(&ui).expect("mkdir");
        std::fs::write(
            ui.join("pair.ui.ron"),
            r##"(
    version: 13,
    component: (),
    root: (
        name: "Pair",
        children: [
            (name: "Top", widget: button, nav: (down: "Bottom")),
            (name: "Bottom", widget: button, nav: (up: "Top")),
        ],
    ),
)
"##,
        )
        .expect("write component");
        let hud = ui.join("hud.ui.ron");
        std::fs::write(&hud, text).expect("write hud");
        let mut designer = UiDesigner::default();
        designer.open(&hud).expect("open");
        (dir, designer)
    }

    /// A `#count` sample decides the item count, a nested repeat expands through its own relative
    /// source, and no `repeat` survives anywhere in the materialized subtree.
    #[test]
    fn copy_generated_repeat_uses_the_count_sample_and_expands_nested_repeats() {
        let (dir, mut designer) = open_text(
            "ui-designer-copy-nested",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (
                name: "Feed",
                repeat: (source: "FeedVm.items", key: "id"),
                children: [
                    (
                        name: "Row",
                        children: [
                            (name: "Title", text: (spans: ["-"]), bindings: [(source: ".name")]),
                            (
                                name: "Tags",
                                repeat: (source: ".tags", key: "id"),
                                children: [
                                    (name: "Tag", text: (spans: ["-"]), bindings: [(source: ".label")]),
                                ],
                            ),
                        ],
                    ),
                ],
            ),
        ],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        doc.preview
            .samples
            .insert("FeedVm.items[]#count".into(), "1".into());
        doc.preview
            .samples
            .insert("FeedVm.items[0].name".into(), "Alpha".into());
        doc.preview
            .samples
            .insert("FeedVm.items[0].tags[0].label".into(), "rare".into());
        doc.preview
            .samples
            .insert("FeedVm.items[0].tags[1].label".into(), "new".into());

        let copied = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![0],
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("materialize nested repeat");
        assert_eq!(copied.kind, "repeat");
        assert_eq!(copied.nodes, vec![vec![0, 0]]);
        assert_eq!(
            copied.count, 5,
            "Row, Title, Tags and the two materialized Tag nodes"
        );
        let feed = &doc.file().root.children[0];
        assert!(feed.repeat.is_none());
        assert_eq!(feed.children.len(), 1, "the #count sample decides one item");
        let row = &feed.children[0];
        assert_eq!(row.name.as_deref(), Some("Row"));
        assert_eq!(
            row.children[0].text.as_ref().expect("text").spans,
            vec![regia_ui::authoring::TextSpanDef::Lit("Alpha".into())]
        );
        let tags = &row.children[1];
        assert!(tags.repeat.is_none(), "the nested repeat is materialized too");
        assert_eq!(
            tags.children.len(),
            2,
            "the nested repeat keeps the default item count"
        );
        assert_eq!(tags.children[0].name.as_deref(), Some("Tag"));
        assert_eq!(
            tags.children[0].text.as_ref().expect("text").spans,
            vec![regia_ui::authoring::TextSpanDef::Lit("rare".into())]
        );
        assert_eq!(tags.children[1].name.as_deref(), Some("Tag_2"));
        assert_eq!(
            tags.children[1].text.as_ref().expect("text").spans,
            vec![regia_ui::authoring::TextSpanDef::Lit("new".into())]
        );
        let mut leftovers: Vec<String> = Vec::new();
        walk(&doc.file().root, &mut Vec::new(), &mut |n, p| {
            if n.repeat.is_some() {
                leftovers.push(path_string(p));
            }
        });
        assert!(leftovers.is_empty(), "no repeat survives: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Names stay unique across every materialized item and the document around them, and each
    /// item's focus neighbours follow only that item's renames.
    #[test]
    fn copy_generated_repeat_deduplicates_names_across_items_and_fixes_nav_per_item() {
        let (dir, mut designer) = open_text(
            "ui-designer-copy-items",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (name: "Up", widget: button),
            (
                name: "Pairs",
                repeat: (source: "Vm.items"),
                children: [
                    (name: "Up", widget: button, nav: (down: "Down")),
                    (name: "Down", widget: button, nav: (up: "Up")),
                ],
            ),
        ],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        let copied = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![1],
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("materialize two items");
        assert_eq!(copied.nodes, vec![vec![1, 0], vec![1, 1], vec![1, 2], vec![1, 3]]);
        assert_eq!(copied.count, 4);
        let host = &doc.file().root.children[1];
        let names: Vec<&str> = host
            .children
            .iter()
            .map(|c| c.name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(names, ["Up_2", "Down", "Up_3", "Down_2"]);
        assert_eq!(host.children[0].nav.down.as_deref(), Some("Down"));
        assert_eq!(host.children[1].nav.up.as_deref(), Some("Up_2"));
        assert_eq!(
            host.children[2].nav.down.as_deref(),
            Some("Down_2"),
            "the second item's nav target follows the second item's rename"
        );
        assert_eq!(host.children[3].nav.up.as_deref(), Some("Up_3"));
        let mut seen: HashSet<String> = HashSet::new();
        walk(&doc.file().root, &mut Vec::new(), &mut |n, _| {
            if let Some(name) = &n.name {
                assert!(seen.insert(name.clone()), "{name} is unique in the document");
            }
        });
        assert_eq!(seen.len(), 7, "Hud, Up, Pairs and the four materialized nodes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every malformed request is refused with its named code, and the document does not move.
    #[test]
    fn copy_generated_rejects_malformed_requests_without_touching_the_document() {
        let (dir, mut designer) = open_text(
            "ui-designer-copy-bad",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (use: "ui/pair.ui.ron", name: "First"),
            (
                name: "Rows",
                repeat: (source: "Vm.items"),
                children: [
                    (
                        name: "Row",
                        children: [(name: "Title", text: (spans: ["-"]), bindings: [(source: ".name")])],
                    ),
                ],
            ),
            (name: "Box", children: [(name: "A"), (name: "B")]),
        ],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        let before = doc.file().clone();
        let revision = doc.revision();
        let cases: Vec<(&str, CopyGeneratedRequest)> = vec![
            // No such generator.
            (
                "bad_node",
                CopyGeneratedRequest {
                    node: vec![9],
                    ..Default::default()
                },
            ),
            // `item` names a repeat item, not a component's child.
            (
                "bad_value",
                CopyGeneratedRequest {
                    node: vec![0],
                    item: Some(0),
                    ..Default::default()
                },
            ),
            // `parent` and `index` only apply in copy mode.
            (
                "bad_value",
                CopyGeneratedRequest {
                    node: vec![1],
                    parent: Some(vec![2]),
                    ..Default::default()
                },
            ),
            (
                "bad_value",
                CopyGeneratedRequest {
                    node: vec![1],
                    index: Some(0),
                    ..Default::default()
                },
            ),
            // Item and insertion index past what exists.
            (
                "bad_value",
                CopyGeneratedRequest {
                    node: vec![1],
                    mode: CopyGeneratedMode::Copy,
                    item: Some(2),
                    ..Default::default()
                },
            ),
            (
                "bad_value",
                CopyGeneratedRequest {
                    node: vec![1],
                    mode: CopyGeneratedMode::Copy,
                    item: Some(0),
                    index: Some(9),
                    ..Default::default()
                },
            ),
            // Copies never land directly under a component instance, nor under a missing node.
            (
                "bad_move",
                CopyGeneratedRequest {
                    node: vec![1],
                    mode: CopyGeneratedMode::Copy,
                    item: Some(0),
                    parent: Some(vec![0]),
                    ..Default::default()
                },
            ),
            (
                "bad_node",
                CopyGeneratedRequest {
                    node: vec![1],
                    mode: CopyGeneratedMode::Copy,
                    item: Some(0),
                    parent: Some(vec![7]),
                    ..Default::default()
                },
            ),
            // A generated child nobody generated, by name and by relative path.
            (
                "bad_node",
                CopyGeneratedRequest {
                    node: vec![1],
                    child: Some("#Nope".into()),
                    ..Default::default()
                },
            ),
            (
                "bad_node",
                CopyGeneratedRequest {
                    node: vec![0],
                    child: Some("/7".into()),
                    ..Default::default()
                },
            ),
        ];
        for (want, request) in &cases {
            let err = copy_generated_to_document(doc, request).expect_err("refused");
            assert_eq!(err.code, *want, "{request:?}: {}", err.message);
        }
        // A repeat whose #count sample is zero has nothing to copy.
        doc.preview.samples.insert("Vm.items[]#count".into(), "0".into());
        assert_eq!(
            copy_generated_to_document(
                doc,
                &CopyGeneratedRequest {
                    node: vec![1],
                    ..Default::default()
                }
            )
            .expect_err("zero items")
            .code,
            "bad_value"
        );
        assert_eq!(doc.revision(), revision, "a refused request adds no undo step");
        assert_eq!(doc.file(), &before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// In copy mode the copies land at `parent` / `index`: right after the generator by default, at
    /// the given index of the given parent, and at the end of a parent that names no index.
    #[test]
    fn copy_generated_copy_mode_honours_parent_and_index() {
        let (dir, mut designer) = open_text(
            "ui-designer-copy-dest",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (
                name: "Feed",
                repeat: (source: "Vm.items"),
                children: [
                    (
                        name: "Row",
                        children: [(name: "Title", text: (spans: ["-"]), bindings: [(source: ".name")])],
                    ),
                ],
            ),
            (name: "Box", children: [(name: "A"), (name: "B")]),
        ],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        let copy = |parent: Option<Vec<usize>>, index: Option<usize>| CopyGeneratedRequest {
            node: vec![0],
            item: Some(0),
            mode: CopyGeneratedMode::Copy,
            parent,
            index,
            child: None,
        };

        // Default: right after the generator, beside it under the same parent.
        let beside = copy_generated_to_document(doc, &copy(None, None)).expect("beside");
        assert_eq!(beside.node, vec![1]);
        assert_eq!(doc.selection.as_deref(), Some(&[1][..]));
        let names: Vec<&str> = doc
            .file()
            .root
            .children
            .iter()
            .map(|c| c.name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            names,
            ["Feed", "Row_2", "Box"],
            "the copy is renamed against the template"
        );
        assert!(
            doc.file().root.children[0].repeat.is_some(),
            "the generator stays"
        );
        doc.undo().expect("undo beside");

        // An explicit parent and index.
        let inside = copy_generated_to_document(doc, &copy(Some(vec![1]), Some(1))).expect("inside");
        assert_eq!(inside.node, vec![1, 1]);
        assert_eq!(inside.nodes, vec![vec![1, 1]]);
        assert_eq!(doc.selection.as_deref(), Some(&[1, 1][..]));
        let names: Vec<&str> = doc.file().root.children[1]
            .children
            .iter()
            .map(|c| c.name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(names, ["A", "Row_2", "B"]);
        doc.undo().expect("undo inside");

        // An explicit parent without an index appends.
        let appended = copy_generated_to_document(doc, &copy(Some(Vec::new()), None)).expect("appended");
        assert_eq!(appended.node, vec![2]);
        assert_eq!(doc.file().root.children.len(), 3);
        doc.undo().expect("undo appended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The materializer keeps to the preview's node budget: 256 items of 32 nodes copy, and one
    /// node more per item is refused with the document untouched.
    #[test]
    fn copy_generated_repeat_stops_at_the_preview_node_budget() {
        let document = |per_item: usize| {
            let mut row = String::from(r#"(name: "Row", children: ["#);
            for i in 0..per_item.saturating_sub(1) {
                row.push_str(&format!(r#"(name: "C{i}"),"#));
            }
            row.push_str("])");
            format!(
                r##"(version: 13, root: (name: "Hud", children: [(name: "Feed", repeat: (source: "Vm.items"), children: [{row}])]))"##
            )
        };
        let request = || CopyGeneratedRequest {
            node: vec![0],
            ..CopyGeneratedRequest::default()
        };

        let (dir, mut designer) = open_text("ui-designer-copy-budget", &document(32));
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = crate::ui_designer_preview::MAX_REPEAT_COUNT;
        let copied = copy_generated_to_document(doc, &request()).expect("256 items of 32 nodes");
        assert_eq!(
            copied.count,
            crate::ui_designer_preview::MAX_PREVIEW_NODES,
            "exactly the budget copies"
        );
        assert_eq!(copied.nodes.len(), 256);
        assert_eq!(
            subtree_count(&doc.file().root),
            2 + crate::ui_designer_preview::MAX_PREVIEW_NODES,
            "Hud, Feed and the materialized nodes"
        );
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, mut designer) = open_text("ui-designer-copy-budget", &document(33));
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = crate::ui_designer_preview::MAX_REPEAT_COUNT;
        let before = doc.file().clone();
        assert_eq!(
            copy_generated_to_document(doc, &request())
                .expect_err("over the budget")
                .code,
            "bad_value"
        );
        assert_eq!(doc.file(), &before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A component instance inside a repeat template is expanded in every materialized item with
    /// its own name and its parameters, and nothing of the instance survives; one undo restores
    /// the text byte for byte. A broken instance inside the template refuses with
    /// `component_missing` and leaves the document untouched.
    #[test]
    fn copy_generated_repeat_expands_component_instances_inside_the_template() {
        let (dir, mut designer) = open_text(
            "ui-designer-copy-component-in-repeat",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (
                name: "Feed",
                repeat: (source: "Vm.items"),
                children: [
                    (use: "ui/tag.ui.ron", name: "Tag", params: {"label": "hot"}),
                    (name: "Title", text: (spans: ["-"]), bindings: [(source: ".name")]),
                ],
            ),
            (
                name: "Broken",
                repeat: (source: "Vm.items"),
                children: [(use: "ui/missing.ui.ron", name: "Nope")],
            ),
        ],
    ),
)
"##,
        );
        std::fs::write(
            dir.join("assets/ui/tag.ui.ron"),
            r##"(
    version: 13,
    component: (
        params: [(name: "label", type: string, default: "none", targets: [(node: "Label", property: text)])],
    ),
    root: (
        name: "TagBody",
        style: (padding: (2, 6, 2, 6)),
        children: [(name: "Label", text: (spans: ["none"]))],
    ),
)
"##,
        )
        .expect("write tag component");
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        doc.preview
            .samples
            .insert("Vm.items[1].name".into(), "Beta".into());
        let original = doc.save_text().expect("text").0;

        let copied = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![0],
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("materialize items holding a component instance");
        assert_eq!(copied.nodes, vec![vec![0, 0], vec![0, 1], vec![0, 2], vec![0, 3]]);
        assert_eq!(
            copied.count, 6,
            "two Tag nodes with their Label, and two Title nodes"
        );
        let feed = &doc.file().root.children[0];
        assert!(feed.repeat.is_none());
        let names: Vec<&str> = feed
            .children
            .iter()
            .map(|c| c.name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(names, ["Tag", "Title", "Tag_2", "Title_2"]);
        let span = |node: &UiNodeDef| {
            node.text
                .as_ref()
                .expect("text")
                .spans
                .iter()
                .map(|s| match s {
                    regia_ui::authoring::TextSpanDef::Lit(lit) => lit.clone(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        for (tag_at, label_name, title_at, title_name, title_text) in [
            (0usize, "Label", 1usize, "Title", "-"),
            (2, "Label_2", 3, "Title_2", "Beta"),
        ] {
            let tag = &feed.children[tag_at];
            let label = &tag.children[0];
            let title = &feed.children[title_at];
            assert!(tag.use_component.is_none(), "the instance is ordinary nodes");
            assert_eq!(tag.children.len(), 1, "the component's root children");
            assert_eq!(label.name.as_deref(), Some(label_name));
            assert_eq!(
                span(label),
                ["hot"],
                "the instance's parameter is applied in every item"
            );
            assert_eq!(title.name.as_deref(), Some(title_name));
            assert_eq!(span(title), [title_text], "the item's sample is baked");
        }
        let mut leftovers: Vec<String> = Vec::new();
        walk(feed, &mut Vec::new(), &mut |n, p| {
            if n.use_component.is_some() || n.repeat.is_some() {
                leftovers.push(path_string(p));
            }
        });
        assert!(
            leftovers.is_empty(),
            "no instance or repeat survives: {leftovers:?}"
        );
        doc.undo().expect("undo");
        assert_eq!(doc.save_text().expect("text").0, original);

        let before = doc.file().clone();
        let revision = doc.revision();
        assert_eq!(
            copy_generated_to_document(
                doc,
                &CopyGeneratedRequest {
                    node: vec![1],
                    ..CopyGeneratedRequest::default()
                },
            )
            .expect_err("broken instance inside the template")
            .code,
            "component_missing"
        );
        assert_eq!(doc.revision(), revision, "a refused request adds no undo step");
        assert_eq!(doc.file(), &before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn names_of(node: &UiNodeDef) -> Vec<&str> {
        node.children
            .iter()
            .map(|c| c.name.as_deref().unwrap_or_default())
            .collect()
    }

    /// Each item of a nested repeat is renamed on its own before the items share a parent: the
    /// first copy keeps its names and its focus neighbours, and the second copy's neighbours follow
    /// the second copy's renames.
    #[test]
    fn copy_generated_nested_repeat_keeps_each_items_nav_inside_that_item() {
        let (dir, mut designer) = open_text(
            "ui-designer-copy-nested-nav",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (
                name: "Feed",
                repeat: (source: "Vm.items"),
                children: [
                    (
                        name: "Row",
                        children: [
                            (
                                name: "Pairs",
                                repeat: (source: ".pairs"),
                                children: [
                                    (name: "Up", widget: button, nav: (down: "Down")),
                                    (name: "Down", widget: button, nav: (up: "Up")),
                                ],
                            ),
                        ],
                    ),
                ],
            ),
        ],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        doc.preview.samples.insert("Vm.items[]#count".into(), "1".into());
        copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![0],
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("materialize the nested repeat");
        let pairs = &doc.file().root.children[0].children[0].children[0];
        assert_eq!(names_of(pairs), ["Up", "Down", "Up_2", "Down_2"]);
        assert_eq!(
            pairs.children[0].nav.down.as_deref(),
            Some("Down"),
            "the first copy's Down still focuses the first copy's sibling"
        );
        assert_eq!(pairs.children[1].nav.up.as_deref(), Some("Up"));
        assert_eq!(pairs.children[2].nav.down.as_deref(), Some("Down_2"));
        assert_eq!(pairs.children[3].nav.up.as_deref(), Some("Up_2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Copy mode never inserts into the generator it copies from: not into a repeat host, not into
    /// a template node, and not by default when the generator is the document root.
    #[test]
    fn copy_generated_copy_mode_refuses_a_destination_inside_the_generator() {
        let (dir, mut designer) = open_text(
            "ui-designer-copy-into-generator",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (
                name: "Feed",
                repeat: (source: "Vm.items"),
                children: [(name: "Row", children: [(name: "Title")])],
            ),
            (name: "Box"),
        ],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        let before = doc.file().clone();
        let revision = doc.revision();
        for parent in [vec![0], vec![0, 0], vec![0, 0, 0]] {
            let err = copy_generated_to_document(
                doc,
                &CopyGeneratedRequest {
                    node: vec![0],
                    mode: CopyGeneratedMode::Copy,
                    item: Some(0),
                    parent: Some(parent.clone()),
                    ..CopyGeneratedRequest::default()
                },
            )
            .expect_err("a destination inside the generator is refused");
            assert_eq!(err.code, "bad_move", "parent {parent:?}: {}", err.message);
        }
        assert_eq!(doc.revision(), revision, "a refused request adds no undo step");
        assert_eq!(doc.file(), &before);
        // A non-root generator keeps its default destination beside it.
        let beside = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![0],
                mode: CopyGeneratedMode::Copy,
                item: Some(0),
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("beside the generator");
        assert_eq!(beside.node, vec![1]);
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, mut designer) = open_text(
            "ui-designer-copy-root-generator",
            r##"(
    version: 13,
    root: (
        name: "Feed",
        repeat: (source: "Vm.items"),
        children: [(name: "Row")],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        let before = doc.file().clone();
        let err = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: Vec::new(),
                mode: CopyGeneratedMode::Copy,
                ..CopyGeneratedRequest::default()
            },
        )
        .expect_err("the root generator has no sibling slot");
        assert_eq!(err.code, "bad_move", "{}", err.message);
        assert_eq!(doc.file(), &before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Copy mode renames all template roots of one item together, so a focus neighbour between
    /// two roots follows the rename instead of pointing at a node outside the copy.
    #[test]
    fn copy_generated_copy_mode_renames_an_items_roots_together() {
        let (dir, mut designer) = open_text(
            "ui-designer-copy-two-roots",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (name: "Body", widget: button),
            (
                name: "Pairs",
                repeat: (source: "Vm.items"),
                children: [
                    (name: "Title", widget: button, nav: (down: "Body")),
                    (name: "Body", widget: button, nav: (up: "Title")),
                ],
            ),
        ],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        let one = copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![1],
                mode: CopyGeneratedMode::Copy,
                item: Some(0),
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("copy one item");
        assert_eq!(one.nodes, vec![vec![2], vec![3]]);
        let root = &doc.file().root;
        assert_eq!(names_of(root), ["Body", "Pairs", "Title_2", "Body_2"]);
        assert_eq!(
            root.children[2].nav.down.as_deref(),
            Some("Body_2"),
            "the copied Title focuses the copied Body, not the Body outside the copy"
        );
        assert_eq!(root.children[3].nav.up.as_deref(), Some("Title_2"));
        doc.undo().expect("undo");

        copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![1],
                mode: CopyGeneratedMode::Copy,
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("copy every item");
        let root = &doc.file().root;
        assert_eq!(
            names_of(root),
            ["Body", "Pairs", "Title_2", "Body_2", "Title_3", "Body_3"]
        );
        assert_eq!(root.children[2].nav.down.as_deref(), Some("Body_2"));
        assert_eq!(root.children[3].nav.up.as_deref(), Some("Title_2"));
        assert_eq!(root.children[4].nav.down.as_deref(), Some("Body_3"));
        assert_eq!(root.children[5].nav.up.as_deref(), Some("Title_3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A list repeat materializes as the preview draws it: every item root of the outer and of a
    /// nested list repeat sits at `index * row_height`, and a `row_height: template` list keeps the
    /// template's height as its row height once the repeat is gone.
    #[test]
    fn copy_generated_list_repeats_place_rows_like_the_preview_at_every_depth() {
        use regia_ui::{Dimension, PositionType};
        let (dir, mut designer) = open_text(
            "ui-designer-copy-nested-list",
            r##"(
    version: 13,
    root: (
        name: "Hud",
        children: [
            (
                name: "Feed",
                widget: list(0, 40.0),
                repeat: (source: "Vm.items", row_height: template),
                children: [
                    (
                        name: "Row",
                        style: (size: (Percent(100), 60)),
                        children: [
                            (
                                name: "Tags",
                                widget: list(0, 40.0),
                                repeat: (source: ".tags", row_height: template),
                                children: [(name: "Tag", style: (size: (Percent(100), 24)))],
                            ),
                        ],
                    ),
                ],
            ),
        ],
    ),
)
"##,
        );
        let doc = designer.doc_mut().expect("doc");
        doc.preview.repeat_count = 2;
        copy_generated_to_document(
            doc,
            &CopyGeneratedRequest {
                node: vec![0],
                ..CopyGeneratedRequest::default()
            },
        )
        .expect("materialize the list repeats");
        let feed = &doc.file().root.children[0];
        assert_eq!(
            feed.widget,
            Some(WidgetDef::List(0, 60.0, Default::default())),
            "outer row height"
        );
        assert_eq!(feed.children.len(), 2);
        for (index, row) in feed.children.iter().enumerate() {
            assert_eq!(row.style.position, PositionType::Absolute);
            assert_eq!(row.style.inset.top, Dimension::Points(index as f32 * 60.0));
            let tags = &row.children[0];
            assert_eq!(
                tags.widget,
                Some(WidgetDef::List(0, 24.0, Default::default())),
                "nested row height"
            );
            assert_eq!(tags.children.len(), 2);
            for (tag_index, tag) in tags.children.iter().enumerate() {
                assert_eq!(
                    tag.style.position,
                    PositionType::Absolute,
                    "nested row {tag_index} of item {index} is a list row"
                );
                assert_eq!(tag.style.inset.top, Dimension::Points(tag_index as f32 * 24.0));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
