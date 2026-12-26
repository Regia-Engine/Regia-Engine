// SPDX-License-Identifier: MPL-2.0
//! Material instance chains in the instance view (ADR-13194).
//!
//! An instance's parent may be another instance (`.matinst.ron` v3). The instance tab draws the
//! graph at the end of the chain with every parent level's overrides as its defaults
//! ([`super::hierarchy::chain_parent_graph`]), so a value the open instance does not override
//! shows what it inherits. This module adds:
//!
//! - the chain strip: the open instance, each parent instance and the graph, every level a
//!   button that opens it in a tab;
//! - which level sets each parameter, texture and switch ([`ValueOrigin`]), shown on each row
//!   and in its override checkbox's tooltip;
//! - the agent methods `editor.matgraph_instance_chain` (the chain and the origin of every
//!   value) and `editor.matgraph_instance_chain_open` (open one level).
//!
//! The chain is view state: it is cached per (tab, instance path, parent field, parent file) and
//! walked again only when that key moves, never per frame. Like the inherited defaults in the
//! tab's graph, it is read when the tab opens or reparents; a parent level saved elsewhere shows
//! in this tab once it is reopened.

use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_matgraph::MaterialInstance;
use serde_json::{Value, json};

use super::MatGraphEditor;
use super::agent::{code_error, open_editor};
use super::hierarchy::{ChainGraph, HierarchyAction, OverrideKind, ValueOrigin, chain_graph_file, overrides};

/// What the cached chain was walked for: (tab session, instance path, its `parent` field, the
/// tab's parent file).
pub type ChainKey = (u64, Option<PathBuf>, String, Option<PathBuf>);

/// The instance tab's cached chain: its key and the walk's answer.
pub type ChainCache = (ChainKey, Result<ChainGraph, String>);

/// The parent file of the open instance: its `parent` field resolved next to it (else under the
/// project), else the tab's parent file.
fn parent_file(editor: &MatGraphEditor, instance: &MaterialInstance) -> Option<PathBuf> {
    super::instance_parent_path(editor.path.as_deref(), editor.root.as_deref(), &instance.parent)
        .ok()
        .filter(|p| p.is_file())
        .or_else(|| editor.parent_path.clone())
}

/// Walks the open instance's chain again when its key moved; clears it on any other document.
pub fn refresh(editor: &mut MatGraphEditor) {
    let Some(instance) = editor.doc.instance_meta() else {
        editor.ui.parity.chain = None;
        return;
    };
    let key: ChainKey = (
        editor.session,
        editor.path.clone(),
        instance.parent.clone(),
        editor.parent_path.clone(),
    );
    if matches!(&editor.ui.parity.chain, Some((k, _)) if *k == key) {
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "matgraph_instance_chain").entered();
    let instance = instance.clone();
    let view = match parent_file(editor, &instance) {
        Some(parent) => chain_graph_file(&parent, editor.root.as_deref()),
        None => Err(format!(
            "the parent `{}` does not resolve to a file",
            instance.parent
        )),
    };
    editor.ui.parity.chain = Some((key, view));
}

/// The open instance's chain, walked when needed ([`refresh`]).
///
/// # Errors
///
/// No instance is open, or the chain cannot be walked.
pub fn chain(editor: &mut MatGraphEditor) -> Result<ChainGraph, String> {
    refresh(editor);
    match &editor.ui.parity.chain {
        Some((_, view)) => view.clone(),
        None => Err("the open document is not a material instance".into()),
    }
}

/// A path's file name, or the whole path when it has none.
fn file_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// The text a row shows for where its value comes from: `set here`, `from <file>` or
/// `graph default`.
#[must_use]
pub fn origin_text(
    chain: Option<&ChainGraph>,
    instance: &MaterialInstance,
    kind: OverrideKind,
    name: &str,
) -> String {
    // Without a walked chain, a value the instance does not set reads as the graph's.
    let origin = match chain {
        Some(chain) => chain.origin(instance, kind, name),
        None if overrides(instance, kind, name) => ValueOrigin::Here,
        None => ValueOrigin::Graph,
    };
    match origin {
        ValueOrigin::Here => tr!("ed-matgraph-editor-origin-here", "set here"),
        ValueOrigin::Level(i) => {
            let file = chain
                .and_then(|c| c.instances.get(i))
                .map(|p| file_label(p))
                .unwrap_or_default();
            tr!("ed-matgraph-editor-origin-level", "from { $file }", file = file)
        }
        ValueOrigin::Graph => tr!("ed-matgraph-editor-origin-graph", "graph default"),
    }
}

/// The tooltip of a row's override checkbox: what checking it does and where the value comes
/// from now.
#[must_use]
pub fn override_hint(origin: &str) -> String {
    tr!(
        "ed-matgraph-editor-override-hint",
        "Override this value here (now: { $origin })",
        origin = origin
    )
}

/// The chain strip of an instance tab: the open instance, then each parent instance, then the
/// graph; every parent level is a button that opens it (keyboard reachable, named for
/// assistive technology).
pub fn chain_ui(ui: &mut egui::Ui, editor: &mut MatGraphEditor, out: &mut Vec<HierarchyAction>) {
    refresh(editor);
    let Some((_, view)) = &editor.ui.parity.chain else {
        return;
    };
    let chain = match view {
        Ok(chain) => chain,
        Err(e) => {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).accents.error_text,
                tr!(
                    "ed-matgraph-editor-chain-error",
                    "Parent chain: { $error }",
                    error = e
                ),
            );
            return;
        }
    };
    let here = editor.path.as_deref().map_or_else(
        || tr!("ed-matgraph-editor-chain-unsaved", "(unsaved)"),
        file_label,
    );
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-matgraph-editor-chain", "Chain:"));
        ui.strong(here);
        let levels = chain
            .instances
            .iter()
            .map(|p| (p, false))
            .chain(std::iter::once((&chain.graph, true)));
        for (level, (path, is_graph)) in levels.enumerate() {
            ui.weak(tr!("ed-matgraph-editor-chain-arrow", "<"));
            let name = if is_graph {
                tr!(
                    "ed-matgraph-editor-open-chain-graph",
                    "Open the graph { $path }",
                    path = path.display()
                )
            } else {
                tr!(
                    "ed-matgraph-editor-open-chain-level",
                    "Open parent level { $level }: { $path }",
                    level = level + 1,
                    path = path.display()
                )
            };
            let button = crate::a11y_audit::name(
                ui.add(crate::controls::floor_button(ui, file_label(path))),
                egui::WidgetType::Button,
                &name,
            )
            .on_hover_text(&name);
            if button.clicked() {
                out.push(HierarchyAction::Open(path.clone()));
            }
        }
    });
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

const fn p(name: &'static str, kind: &'static str, required: bool, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

const fn m(
    name: &'static str,
    tool: &'static str,
    description: &'static str,
    params: &'static [ParamSchema],
    result: &'static str,
    mutating: bool,
) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description,
        params,
        result,
        mutating,
        permission: if mutating {
            Permission::EditScene
        } else {
            Permission::Read
        },
    }
}

/// The instance chain methods with their handlers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.matgraph_instance_chain",
                "matgraph_instance_chain",
                "The open material instance's parent chain: the instance (level 0), each parent instance and the graph at the end, and for every parameter, texture and switch the value the instance draws with and the level that sets it (here, a parent instance, or the graph's default).",
                &[],
                "{ levels: [{ level, kind, path, parent }], values: [{ kind, name, value, origin, level, from }] }",
                false,
            ),
            matgraph_instance_chain as Handler,
        ),
        (
            m(
                "editor.matgraph_instance_chain_open",
                "matgraph_instance_chain_open",
                "Open one level of the open material instance's parent chain in a tab of its own (the instance stays open): a parent instance, or the graph at the end. Levels as editor.matgraph_instance_chain lists them.",
                &const {
                    [p(
                        "level",
                        "number",
                        true,
                        "The level: 1 is the direct parent; the last level is the graph.",
                    )]
                },
                "{ level, kind, path, tab }",
                false,
            ),
            matgraph_instance_chain_open as Handler,
        ),
    ]
}

fn chain_error(message: String) -> RpcError {
    code_error(
        "matgraph_chain_invalid",
        message,
        "open an instance with editor.matgraph_instance_open; editor.matgraph_instance_chain lists its levels",
    )
}

/// The open instance and its chain.
fn open_chain(world: &mut World) -> Result<(MaterialInstance, ChainGraph), RpcError> {
    let root = crate::agent_ext::agent_root(world);
    let mut editor = open_editor(world)?;
    if editor.root.is_none() {
        editor.root = Some(root);
    }
    let Some(instance) = editor.doc.instance_meta().cloned() else {
        return Err(chain_error("the open document is not a material instance".into()));
    };
    let chain = chain(&mut editor).map_err(chain_error)?;
    Ok((instance, chain))
}

/// The chain's levels as protocol JSON: level 0 the open instance, then the parents, then the
/// graph.
fn levels_json(open: Option<&Path>, instance: &MaterialInstance, chain: &ChainGraph) -> Vec<Value> {
    let mut levels = vec![json!({
        "level": 0,
        "kind": "instance",
        "path": open.map(|p| p.display().to_string()),
        "parent": instance.parent,
    })];
    for (i, (path, level)) in chain.instances.iter().zip(&chain.levels).enumerate() {
        levels.push(json!({
            "level": i + 1,
            "kind": "instance",
            "path": path.display().to_string(),
            "parent": level.parent,
        }));
    }
    levels.push(json!({
        "level": chain.instances.len() + 1,
        "kind": "graph",
        "path": chain.graph.display().to_string(),
        "parent": Value::Null,
    }));
    levels
}

/// One value's origin as protocol JSON fields: (`origin`, `level`, `from`).
fn origin_json(origin: &ValueOrigin, open: Option<&Path>, chain: &ChainGraph) -> (Value, Value, Value) {
    match origin {
        ValueOrigin::Here => (
            json!("here"),
            json!(0),
            json!(open.map(|p| p.display().to_string())),
        ),
        ValueOrigin::Level(i) => (
            json!("parent"),
            json!(i + 1),
            json!(chain.instances.get(*i).map(|p| p.display().to_string())),
        ),
        ValueOrigin::Graph => (
            json!("graph"),
            json!(chain.instances.len() + 1),
            json!(chain.graph.display().to_string()),
        ),
    }
}

/// `editor.matgraph_instance_chain`.
fn matgraph_instance_chain(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let (instance, chain) = open_chain(world)?;
    let editor = world.resource::<MatGraphEditor>();
    let open = editor.path.as_deref();
    let view = editor.doc.view_graph();
    let mut values = Vec::new();
    let mut row = |kind: OverrideKind, name: &str, value: Value| {
        let (origin, level, from) = origin_json(&chain.origin(&instance, kind, name), open, &chain);
        values.push(json!({
            "kind": kind.as_str(),
            "name": name,
            "value": value,
            "origin": origin,
            "level": level,
            "from": from,
        }));
    };
    for decl in &view.params {
        row(
            OverrideKind::Param,
            &decl.name,
            serde_json::to_value(decl.value).unwrap_or(Value::Null),
        );
    }
    for decl in &view.textures {
        row(OverrideKind::Texture, &decl.name, json!(decl.path));
    }
    for decl in &view.switches {
        row(OverrideKind::Switch, &decl.name, json!(decl.default));
    }
    Ok(json!({
        "levels": levels_json(open, &instance, &chain),
        "values": values,
    }))
}

/// `editor.matgraph_instance_chain_open`.
fn matgraph_instance_chain_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let level = params
        .get("level")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`level` (a whole number, 1 or more) is required"))?;
    let (_, chain) = open_chain(world)?;
    let graph_level = chain.instances.len() as u64 + 1;
    let (path, kind) = match level {
        0 => {
            return Err(chain_error(
                "level 0 is the open instance itself: it is already open".into(),
            ));
        }
        n if n == graph_level => (chain.graph.clone(), "graph"),
        n => match usize::try_from(n - 1).ok().and_then(|i| chain.instances.get(i)) {
            Some(path) => (path.clone(), "instance"),
            None => {
                return Err(chain_error(format!(
                    "the chain has levels 1 to {graph_level} (the graph is level {graph_level})"
                )));
            }
        },
    };
    super::panel::open_path(world, &path.display().to_string()).map_err(chain_error)?;
    let editor = world.resource::<MatGraphEditor>();
    Ok(json!({
        "level": level,
        "kind": kind,
        "path": path.display().to_string(),
        "tab": editor.tabs().iter().position(|t| t.active),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).expect("dir");
        }
        std::fs::write(path, text).expect("write");
    }

    const GRAPH: &str = r#"(
        format_version: 4,
        name: "chained",
        params: [(name: "tint", value: Float(0.1)), (name: "rough", value: Float(0.2)), (name: "gloss", value: Float(0.3))],
        textures: [(name: "albedo", path: "a.png", color_space: Srgb)],
        switches: [(name: "wet", default: false)],
        nodes: { "t": Param("tint"), "r": Param("rough"), "g": Param("gloss") },
        output: (roughness: Some("r")),
    )"#;

    /// The graph declares `tint`, `rough`, `gloss` (Float 0.1, 0.2, 0.3), texture `albedo` and
    /// switch `wet`; `base.matinst.ron` sets tint, albedo and wet; `mid.matinst.ron` (parent
    /// base) sets rough and tint; `leaf.matinst.ron` (parent mid) sets gloss.
    fn chain_project() -> PathBuf {
        let root = regia_test_utils::unique_temp_dir("matgraph-instance-chain");
        write(&root.join("assets/base.matgraph.ron"), GRAPH);
        write(
            &root.join("assets/base.matinst.ron"),
            r#"(format_version: 3, parent: "base.matgraph.ron",
                params: { "tint": Float(0.5) }, textures: { "albedo": "b.png" }, switches: { "wet": true })"#,
        );
        write(
            &root.join("assets/mid.matinst.ron"),
            r#"(format_version: 3, parent: "base.matinst.ron",
                params: { "rough": Float(0.6), "tint": Float(0.7) })"#,
        );
        write(
            &root.join("assets/leaf.matinst.ron"),
            r#"(format_version: 3, parent: "mid.matinst.ron", params: { "gloss": Float(0.9) })"#,
        );
        root
    }

    fn open_leaf(root: &Path) -> MatGraphEditor {
        let mut editor = MatGraphEditor {
            root: Some(root.to_path_buf()),
            ..MatGraphEditor::default()
        };
        editor
            .open_instance(
                &root.join("assets/leaf.matinst.ron"),
                &root.join("assets/mid.matinst.ron"),
            )
            .expect("open leaf");
        editor
    }

    fn world_with_leaf(root: &Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::new());
        world.insert_resource(open_leaf(root));
        world
    }

    fn err_code(e: &RpcError) -> Option<&str> {
        e.data.as_ref()?.get("code")?.as_str()
    }

    fn param(graph: &regia_matgraph::MaterialGraph, name: &str) -> regia_matgraph::ParamValue {
        graph
            .params
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.value)
            .expect("declared")
    }

    #[test]
    fn a_chained_instance_draws_the_values_its_parent_levels_set() {
        let root = chain_project();
        let editor = open_leaf(&root);
        // The nearer level wins: mid's tint over base's; base's switch and texture come through.
        let base = &editor.doc.graph;
        assert_eq!(param(base, "tint"), regia_matgraph::ParamValue::Float(0.7));
        assert_eq!(param(base, "rough"), regia_matgraph::ParamValue::Float(0.6));
        assert_eq!(param(base, "gloss"), regia_matgraph::ParamValue::Float(0.3));
        assert!(base.switches[0].default, "base sets wet");
        assert_eq!(base.textures[0].path, "b.png");
        // The view (preview and compile) adds the leaf's own override.
        let view = editor.doc.view_graph();
        assert_eq!(param(&view, "gloss"), regia_matgraph::ParamValue::Float(0.9));
        assert_eq!(param(&view, "tint"), regia_matgraph::ParamValue::Float(0.7));
    }

    #[test]
    fn each_value_names_the_level_that_sets_it() {
        let root = chain_project();
        let mut editor = open_leaf(&root);
        let chain = chain(&mut editor).expect("chain");
        let leaf = editor.doc.instance_meta().cloned().expect("instance");
        assert_eq!(chain.instances.len(), 2, "mid, then base");
        assert_eq!(
            chain.origin(&leaf, OverrideKind::Param, "gloss"),
            ValueOrigin::Here
        );
        assert_eq!(
            chain.origin(&leaf, OverrideKind::Param, "tint"),
            ValueOrigin::Level(0)
        );
        assert_eq!(
            chain.origin(&leaf, OverrideKind::Param, "rough"),
            ValueOrigin::Level(0)
        );
        assert_eq!(
            chain.origin(&leaf, OverrideKind::Switch, "wet"),
            ValueOrigin::Level(1)
        );
        assert_eq!(
            chain.origin(&leaf, OverrideKind::Texture, "albedo"),
            ValueOrigin::Level(1)
        );
        assert!(chain.graph.ends_with("assets/base.matgraph.ron"));
        let tint = origin_text(Some(&chain), &leaf, OverrideKind::Param, "tint");
        assert!(
            tint.starts_with("from") && tint.contains("mid.matinst.ron"),
            "{tint}"
        );
        assert_eq!(
            origin_text(Some(&chain), &leaf, OverrideKind::Param, "gloss"),
            "set here"
        );
        assert_eq!(
            origin_text(Some(&chain), &leaf, OverrideKind::Param, "missing"),
            "graph default"
        );
    }

    #[test]
    fn turning_an_override_on_starts_from_the_inherited_value_and_undoes_in_one_step() {
        let root = chain_project();
        let mut world = world_with_leaf(&root);
        // The row's checkbox pushes the declaration's value: now the inherited one.
        let inherited = param(&world.resource::<MatGraphEditor>().doc.graph, "tint");
        super::super::edit(&mut world, "instance parameter", None, move |d| {
            d.set_param_override("tint", Some(inherited))
        })
        .expect("override");
        let editor = world.resource::<MatGraphEditor>();
        assert_eq!(
            editor
                .doc
                .instance_meta()
                .and_then(|i| i.params.get("tint"))
                .copied(),
            Some(regia_matgraph::ParamValue::Float(0.7))
        );
        crate::command::undo_world(&mut world);
        let editor = world.resource::<MatGraphEditor>();
        assert!(
            !editor
                .doc
                .instance_meta()
                .is_some_and(|i| i.params.contains_key("tint")),
            "one undo removes the override"
        );
        assert_eq!(
            param(&editor.doc.graph, "tint"),
            regia_matgraph::ParamValue::Float(0.7),
            "the inherited value stays"
        );
    }

    #[test]
    fn the_chain_strip_opens_a_parent_level_and_the_graph() {
        let root = chain_project();
        let mut world = world_with_leaf(&root);
        let ctx = egui::Context::default();
        let mut out = Vec::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut editor = world.resource_mut::<MatGraphEditor>();
            chain_ui(ui, &mut editor, &mut out);
        });
        output.textures_delta.clear();
        assert!(out.is_empty(), "nothing clicked");
        // The strip's buttons push Open with each level's path; run the graph's and base's.
        let chain = chain(&mut world.resource_mut::<MatGraphEditor>()).expect("chain");
        super::super::hierarchy::perform(
            &mut world,
            vec![
                HierarchyAction::Open(chain.instances[1].clone()),
                HierarchyAction::Open(chain.graph.clone()),
            ],
        );
        let editor = world.resource::<MatGraphEditor>();
        let mut kinds: Vec<&str> = editor.tabs().iter().map(|t| t.kind).collect();
        kinds.sort_unstable();
        assert_eq!(kinds, ["graph", "instance", "instance"], "{}", editor.toast);
        assert!(editor.doc.instance_meta().is_none(), "the graph tab is active");
    }

    #[test]
    fn the_agent_lists_the_chain_and_opens_a_level() {
        // Dispatch by name through the editor's method table, as the agent server does.
        fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
            let (_, handler) = super::super::agent::methods()
                .into_iter()
                .find(|(s, _)| s.name == method)
                .unwrap_or_else(|| panic!("no method {method}"));
            handler(world, &params)
        }
        let root = chain_project();
        let mut world = world_with_leaf(&root);
        let out = call(&mut world, "editor.matgraph_instance_chain", json!({})).expect("chain");
        let levels = out["levels"].as_array().expect("levels");
        assert_eq!(levels.len(), 4, "leaf, mid, base, graph: {out}");
        assert_eq!(levels[3]["kind"], "graph");
        assert_eq!(levels[1]["parent"], "base.matinst.ron");
        let tint = out["values"]
            .as_array()
            .and_then(|v| v.iter().find(|r| r["name"] == "tint"))
            .expect("tint");
        assert_eq!(tint["origin"], "parent");
        assert_eq!(tint["level"], 1);
        let tint_value = tint["value"]["Float"].as_f64().expect("a float");
        assert!((tint_value - 0.7).abs() < 1e-6, "mid's tint: {tint}");
        let wet = out["values"]
            .as_array()
            .and_then(|v| v.iter().find(|r| r["name"] == "wet"))
            .expect("wet");
        assert_eq!(
            (wet["origin"].clone(), wet["level"].clone()),
            (json!("parent"), json!(2))
        );
        let err = call(
            &mut world,
            "editor.matgraph_instance_chain_open",
            json!({ "level": 9 }),
        )
        .expect_err("out of range");
        assert_eq!(err_code(&err), Some("matgraph_chain_invalid"));
        let opened = call(
            &mut world,
            "editor.matgraph_instance_chain_open",
            json!({ "level": 2 }),
        )
        .expect("open base");
        assert_eq!(opened["kind"], "instance");
        let editor = world.resource::<MatGraphEditor>();
        assert_eq!(editor.tabs().len(), 2);
        assert!(
            editor
                .path
                .as_deref()
                .is_some_and(|p| p.ends_with("base.matinst.ron"))
        );
        // base's parent is the graph: its own values show base's overrides as "here".
        let err = call(
            &mut world,
            "editor.matgraph_instance_chain_open",
            json!({ "level": 0 }),
        )
        .expect_err("level 0");
        assert_eq!(err_code(&err), Some("matgraph_chain_invalid"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reparenting_onto_an_instance_shows_the_values_it_inherits_and_undoes_in_one_step() {
        let root = chain_project();
        write(
            &root.join("assets/solo.matinst.ron"),
            r#"(format_version: 3, parent: "base.matgraph.ron", params: { "gloss": Float(0.4) })"#,
        );
        let mut editor = MatGraphEditor {
            root: Some(root.clone()),
            ..MatGraphEditor::default()
        };
        editor
            .open_instance(
                &root.join("assets/solo.matinst.ron"),
                &root.join("assets/base.matgraph.ron"),
            )
            .expect("open solo");
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::new());
        world.insert_resource(editor);
        super::super::hierarchy::reparent_open(&mut world, &root.join("assets/mid.matinst.ron"))
            .expect("reparent onto mid");
        {
            let mut editor = world.resource_mut::<MatGraphEditor>();
            assert_eq!(
                param(&editor.doc.graph, "tint"),
                regia_matgraph::ParamValue::Float(0.7)
            );
            assert!(
                editor.doc.graph.switches[0].default,
                "base's wet comes through mid"
            );
            let solo = editor.doc.instance_meta().cloned().expect("instance");
            assert_eq!(solo.parent, "mid.matinst.ron");
            let chain = chain(&mut editor).expect("chain");
            assert_eq!(
                chain.origin(&solo, OverrideKind::Param, "gloss"),
                ValueOrigin::Here
            );
            assert_eq!(
                chain.origin(&solo, OverrideKind::Param, "tint"),
                ValueOrigin::Level(0)
            );
        }
        crate::command::undo_world(&mut world);
        let editor = world.resource::<MatGraphEditor>();
        assert_eq!(
            param(&editor.doc.graph, "tint"),
            regia_matgraph::ParamValue::Float(0.1),
            "one undo puts the graph parent back"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_autosaved_instance_of_an_instance_restores_with_what_it_inherits() {
        let root = chain_project();
        let mut world = world_with_leaf(&root);
        super::super::edit(&mut world, "instance parameter", None, |d| {
            d.set_param_override("rough", Some(regia_matgraph::ParamValue::Float(0.8)))
        })
        .expect("override");
        let provider = super::super::autosave::PROVIDER;
        let snapshots = (provider.snapshot)(&world);
        assert_eq!(snapshots.len(), 1, "the edited leaf is unsaved");
        let mut fresh = World::new();
        (provider.restore)(&mut fresh, &snapshots[0].key, &snapshots[0].bytes).expect("restore");
        let editor = fresh.resource::<MatGraphEditor>();
        let leaf = editor.doc.instance_meta().expect("instance");
        assert_eq!(leaf.parent, "mid.matinst.ron");
        assert_eq!(
            leaf.params.get("rough"),
            Some(&regia_matgraph::ParamValue::Float(0.8))
        );
        assert_eq!(
            param(&editor.doc.graph, "tint"),
            regia_matgraph::ParamValue::Float(0.7)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
