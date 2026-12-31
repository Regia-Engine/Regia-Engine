// SPDX-License-Identifier: MPL-2.0
//! The panel side of named reroutes and the function library (ADR-14967): the add-node
//! search's grouped list with its all / nodes / functions filter, the reroute entries of the
//! node menu, the shared reroute tint and the function tab's library fields.

use egui::Color32;
use regia_matgraph::Node;

use super::function_library::{self as lib, MetaChange, PaletteFilter};
use super::model::{DocMode, MatGraphDoc};
use super::named_reroutes::{self as nr, DeleteMode, WireEnd};
use super::search::WireFrom;
use super::{MatGraphEditor, PendingEdit};
use crate::graph_kit::search::{fuzzy_score, opened_this_frame};

/// The most built-in node kinds the search lists.
const MAX_NODE_HITS: usize = 12;
/// The most reroute names the search lists.
const MAX_USAGE_HITS: usize = 6;
/// The most library functions the search lists, over every group.
const MAX_FUNCTION_HITS: usize = 24;
/// The search list's height in points (egui scales points by the UI scale).
const LIST_HEIGHT: f32 = 360.0;
/// How far right of its declaration the menu's "add usage" places a usage, in canvas units.
const USAGE_GAP: f32 = 160.0;

/// What the add-node search picked.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum SearchPick {
    /// A built-in node kind.
    Kind(&'static str),
    /// A usage of the named reroute.
    Usage(String),
    /// A call of the library function at this project-relative path.
    Function(String),
}

/// What a reroute entry of the node menu asks for.
pub(super) enum MenuPick {
    /// A document edit (one undo step).
    Edit(PendingEdit),
    /// Select exactly these nodes.
    Select(Vec<String>),
    /// Select this node and frame the canvas on it.
    Frame(String),
}

/// The tint a declaration and its usages share: one of the theme's accent colors, picked by the
/// name's hash so the pair matches without a stored color.
#[must_use]
pub(super) fn reroute_tint(accents: &crate::theme::AccentTokens, node: &Node) -> Option<Color32> {
    let name = match node {
        Node::NamedRerouteDecl { name, .. } | Node::NamedRerouteUse(name) => name,
        _ => return None,
    };
    let palette = [
        accents.active,
        accents.select,
        accents.ok,
        accents.log_info,
        accents.log_warn,
        accents.play_clients[0],
        accents.play_clients[1],
        accents.play_clients[2],
        accents.play_clients[3],
    ];
    Some(palette[nr::color_index(name, palette.len())])
}

/// The add-node search's body: the query field, the filter toggle and the hits (built-in nodes,
/// reroute usages, then library functions under their category headers with the description as
/// tooltip). Enter in the field picks the first hit.
pub(super) fn search_list(
    ui: &mut egui::Ui,
    editor: &mut MatGraphEditor,
    query: &mut String,
    from: Option<&WireFrom>,
) -> Option<SearchPick> {
    let _span = tracing::info_span!("matgraph_add_search").entered();
    let field = ui.add(crate::controls::floor_singleline(ui, query).hint_text(tr!(
        "ed-matgraph-editor-library-search-hint",
        "search nodes and functions…"
    )));
    let field = crate::a11y_audit::name(
        field,
        egui::WidgetType::TextEdit,
        &tr!(
            "ed-matgraph-editor-library-search-name",
            "Search nodes and functions"
        ),
    );
    if opened_this_frame(ui.ctx(), field.id) {
        field.request_focus();
    }
    let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let filter_id = egui::Id::new("matgraph-palette-filter");
    let mut filter: PaletteFilter = ui.data(|d| d.get_temp(filter_id)).unwrap_or_default();
    ui.horizontal(|ui| {
        for (value, label) in [
            (
                PaletteFilter::All,
                tr!("ed-matgraph-editor-library-filter-all", "All"),
            ),
            (
                PaletteFilter::Nodes,
                tr!("ed-matgraph-editor-library-filter-nodes", "Nodes"),
            ),
            (
                PaletteFilter::Functions,
                tr!("ed-matgraph-editor-library-filter-functions", "Functions"),
            ),
        ] {
            ui.selectable_value(&mut filter, value, label);
        }
    });
    ui.data_mut(|d| d.insert_temp(filter_id, filter));

    let function_doc = matches!(editor.doc.mode, DocMode::Function(_));
    let mut kinds = if filter.nodes() {
        super::search::search_kinds(query, from, function_doc)
    } else {
        Vec::new()
    };
    kinds.truncate(MAX_NODE_HITS);
    let mut usages: Vec<(i32, String)> = if filter.nodes() && from.is_none() {
        nr::declarations(&editor.doc)
            .into_iter()
            .filter_map(|d| fuzzy_score(query, &d.name).map(|s| (s, d.name)))
            .collect()
    } else {
        Vec::new()
    };
    usages.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    usages.truncate(MAX_USAGE_HITS);
    let graph_doc = matches!(editor.doc.mode, DocMode::Graph);
    let root = editor.root.clone();
    let entries: &[lib::LibraryEntry] = if filter.functions() && graph_doc {
        editor.library(root, false)
    } else {
        &[]
    };
    let groups = lib::search(entries, query);

    let mut first = kinds
        .first()
        .copied()
        .map(SearchPick::Kind)
        .or_else(|| usages.first().map(|(_, n)| SearchPick::Usage(n.clone())));
    let mut picked = None;
    egui::ScrollArea::vertical()
        .max_height(LIST_HEIGHT)
        .show(ui, |ui| {
            if !kinds.is_empty() && !groups.is_empty() {
                ui.label(
                    egui::RichText::new(tr!("ed-matgraph-editor-library-nodes-header", "Nodes")).strong(),
                );
            }
            for &kind in &kinds {
                if ui.button(kind).clicked() {
                    picked = Some(SearchPick::Kind(kind));
                }
            }
            if !usages.is_empty() {
                ui.label(
                    egui::RichText::new(tr!(
                        "ed-matgraph-editor-library-reroutes-header",
                        "Named reroutes"
                    ))
                    .strong(),
                );
            }
            for (_, name) in &usages {
                if ui
                    .button(tr!(
                        "ed-matgraph-editor-library-use-reroute",
                        "Use { $name }",
                        name = name
                    ))
                    .clicked()
                {
                    picked = Some(SearchPick::Usage(name.clone()));
                }
            }
            let mut shown = 0;
            for group in &groups {
                if shown >= MAX_FUNCTION_HITS {
                    break;
                }
                let header = if group.category.is_empty() {
                    tr!("ed-matgraph-editor-library-uncategorized", "Uncategorized")
                } else {
                    group.category.replace('/', " › ")
                };
                ui.label(egui::RichText::new(header).strong());
                for index in group.entries.iter().take(MAX_FUNCTION_HITS - shown) {
                    let entry = &entries[*index];
                    shown += 1;
                    if first.is_none() {
                        first = Some(SearchPick::Function(entry.path.clone()));
                    }
                    let button = ui.button(entry.name.as_str());
                    let button = if entry.description.is_empty() {
                        button.on_hover_text(entry.path.as_str())
                    } else {
                        button.on_hover_text(entry.description.as_str())
                    };
                    if button.clicked() {
                        picked = Some(SearchPick::Function(entry.path.clone()));
                    }
                }
            }
            if kinds.is_empty() && usages.is_empty() && groups.is_empty() {
                ui.weak(tr!(
                    "ed-matgraph-editor-library-nothing-matches",
                    "nothing matches"
                ));
            }
        });
    if picked.is_none() && enter {
        picked = first;
    }
    if picked.is_some() {
        query.clear();
    }
    picked
}

/// The reroute entries of a node's menu: navigation on a declaration or usage, and (unless
/// `read_only`) rename, convert to wires, delete, create declaration, add usage, declare, and
/// convert an input wire to a named reroute. Returns the entry picked.
pub(super) fn reroute_menu(
    ui: &mut egui::Ui,
    doc: &MatGraphDoc,
    node: &str,
    read_only: bool,
) -> Option<MenuPick> {
    match doc.graph.nodes.get(node)? {
        Node::NamedRerouteUse(name) => {
            let declaration = nr::declaration_node(doc, name);
            let mut pick = None;
            if ui
                .add_enabled(
                    declaration.is_some(),
                    egui::Button::new(tr!(
                        "ed-matgraph-editor-reroute-go-to-declaration",
                        "Go to declaration"
                    )),
                )
                .on_disabled_hover_text(tr!(
                    "ed-matgraph-editor-reroute-unbound",
                    "No declaration has this name"
                ))
                .clicked()
            {
                pick = declaration.map(MenuPick::Frame);
            }
            if ui
                .button(tr!("ed-matgraph-editor-reroute-select-usages", "Select usages"))
                .clicked()
            {
                pick = Some(MenuPick::Select(nr::usages_of(doc, name)));
            }
            if nr::declaration_node(doc, name).is_none()
                && !read_only
                && ui
                    .button(tr!(
                        "ed-matgraph-editor-reroute-create-declaration",
                        "Create declaration"
                    ))
                    .clicked()
            {
                let name = name.clone();
                pick = edit("Create named reroute declaration", move |d| {
                    nr::create_declaration(d, &name, None, None).map(|_| ())
                });
            }
            pick
        }
        Node::NamedRerouteDecl { name, .. } => {
            let mut pick = None;
            if ui
                .button(tr!("ed-matgraph-editor-reroute-select-usages", "Select usages"))
                .clicked()
            {
                pick = Some(MenuPick::Select(nr::usages_of(doc, name)));
            }
            if read_only {
                return pick;
            }
            if ui
                .button(tr!("ed-matgraph-editor-reroute-add-usage", "Add usage"))
                .clicked()
            {
                let at = doc.positions().get(node).map(|p| [p[0] + USAGE_GAP, p[1]]);
                let name = name.clone();
                pick = edit("Add named reroute usage", move |d| {
                    nr::add_usage(d, &name, at).map(|_| ())
                });
            }
            if let Some(renamed) = rename_row(ui, name) {
                let old = name.clone();
                pick = edit("Rename named reroute", move |d| {
                    nr::rename(d, &old, &renamed).map(|_| ())
                });
            }
            if ui
                .button(tr!("ed-matgraph-editor-reroute-to-wires", "Convert to wires"))
                .clicked()
            {
                let name = name.clone();
                pick = edit("Convert named reroute to wires", move |d| {
                    nr::to_wires(d, &name).map(|_| ())
                });
            }
            ui.menu_button(
                tr!("ed-matgraph-editor-reroute-delete", "Delete declaration"),
                |ui| {
                    for (mode, label) in [
                        (
                            DeleteMode::WithUsages,
                            tr!(
                                "ed-matgraph-editor-reroute-delete-with-usages",
                                "Delete its usages too"
                            ),
                        ),
                        (
                            DeleteMode::ToWires,
                            tr!(
                                "ed-matgraph-editor-reroute-delete-to-wires",
                                "Convert the usages to wires"
                            ),
                        ),
                        (
                            DeleteMode::KeepUsages,
                            tr!(
                                "ed-matgraph-editor-reroute-delete-keep-usages",
                                "Keep the usages (unbound)"
                            ),
                        ),
                    ] {
                        if ui.button(label).clicked() {
                            let name = name.clone();
                            pick = edit("Delete named reroute", move |d| {
                                nr::delete_declaration(d, &name, mode).map(|_| ())
                            });
                        }
                    }
                },
            );
            pick
        }
        other if !read_only => {
            let mut pick = None;
            if ui
                .button(tr!("ed-matgraph-editor-reroute-declare", "Declare named reroute"))
                .clicked()
            {
                let from = node.to_string();
                pick = edit("Declare named reroute", move |d| {
                    nr::declare(d, &from, None, None).map(|_| ())
                });
            }
            let wired: Vec<String> = other
                .input_slots()
                .into_iter()
                .filter(|(_, from)| from.is_some_and(|f| !nr_node(doc, f)))
                .map(|(slot, _)| slot)
                .collect();
            if !wired.is_empty() {
                ui.menu_button(
                    tr!(
                        "ed-matgraph-editor-reroute-convert-input",
                        "Convert input to named reroute"
                    ),
                    |ui| {
                        for slot in wired {
                            if ui.button(slot.as_str()).clicked() {
                                let end = WireEnd::Input {
                                    to: node.to_string(),
                                    slot,
                                };
                                pick = edit("Convert to named reroute", move |d| {
                                    nr::convert_wire(d, &end, None).map(|_| ())
                                });
                            }
                        }
                    },
                );
            }
            pick
        }
        _ => None,
    }
}

/// A menu pick that applies `change` as one undo step labelled `label`.
fn edit(
    label: &str,
    change: impl FnOnce(&mut MatGraphDoc) -> Result<(), String> + Send + 'static,
) -> Option<MenuPick> {
    Some(MenuPick::Edit(PendingEdit::new(label, None, change)))
}

/// Whether `node` is a named reroute declaration or usage.
fn nr_node(doc: &MatGraphDoc, node: &str) -> bool {
    matches!(
        doc.graph.nodes.get(node),
        Some(Node::NamedRerouteDecl { .. } | Node::NamedRerouteUse(_))
    )
}

/// The rename field of a declaration's menu: Enter or the button returns the new name. The
/// text lives in egui's memory while the menu is open.
fn rename_row(ui: &mut egui::Ui, name: &str) -> Option<String> {
    let id = egui::Id::new(("matgraph-reroute-rename", name));
    let mut text: String = ui.data(|d| d.get_temp(id)).unwrap_or_else(|| name.to_string());
    let mut done = None;
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-matgraph-editor-reroute-rename-label", "Name"));
        let field = ui
            .add(crate::controls::floor_singleline(ui, &mut text).desired_width(140.0))
            .labelled_by(label.id);
        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if (ui
            .button(tr!("ed-matgraph-editor-reroute-rename", "Rename"))
            .clicked()
            || enter)
            && text != name
        {
            done = Some(text.trim().to_string());
        }
    });
    if done.is_some() {
        ui.data_mut(|d| d.remove::<String>(id));
    } else {
        ui.data_mut(|d| d.insert_temp(id, text));
    }
    done
}

/// The function tab's library fields: listed in the add-node search, categories, description,
/// and which inputs are optional (their preview defaults are in the inputs above). Each change
/// is one undo step.
pub(super) fn function_library_ui(
    ui: &mut egui::Ui,
    editor: &mut MatGraphEditor,
    pending: &mut Vec<PendingEdit>,
) {
    let revision = editor.graph_revision();
    let Some(meta) = editor.doc.function_meta().cloned() else {
        return;
    };
    ui.separator();
    ui.strong(tr!("ed-matgraph-editor-library-heading", "Library"));
    let mut expose = meta.expose_to_library;
    if ui
        .checkbox(
            &mut expose,
            tr!("ed-matgraph-editor-library-expose", "List in the add-node search"),
        )
        .changed()
    {
        let change = MetaChange {
            expose: Some(expose),
            ..MetaChange::default()
        };
        pending.push(PendingEdit::new("Function library metadata", None, move |d| {
            lib::set_meta(d, &change)
        }));
    }
    let id = egui::Id::new("matgraph-library-fields");
    let mut texts: (u64, String, String) = ui
        .data(|d| d.get_temp::<(u64, String, String)>(id))
        .filter(|t| t.0 == revision)
        .unwrap_or_else(|| {
            (
                revision,
                lib::format_categories(&lib::parse_categories(&meta.category)),
                meta.description.clone(),
            )
        });
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-matgraph-editor-library-categories", "Categories"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut texts.1)
                .hint_text(tr!(
                    "ed-matgraph-editor-library-categories-hint",
                    "Texturing/Noise; Utility"
                ))
                .desired_width(f32::INFINITY),
        )
        .labelled_by(label.id);
    });
    let label = ui.label(tr!("ed-matgraph-editor-library-description", "Description"));
    ui.add(
        egui::TextEdit::multiline(&mut texts.2)
            .desired_rows(2)
            .desired_width(f32::INFINITY),
    )
    .labelled_by(label.id);
    if ui
        .button(tr!("ed-matgraph-editor-library-apply", "Apply library fields"))
        .clicked()
    {
        let change = MetaChange {
            categories: Some(lib::parse_categories(&texts.1)),
            description: Some(texts.2.clone()),
            ..MetaChange::default()
        };
        pending.push(PendingEdit::new("Function library metadata", None, move |d| {
            lib::set_meta(d, &change)
        }));
    }
    ui.data_mut(|d| d.insert_temp(id, texts));
    for input in &meta.inputs {
        let mut optional = input.optional;
        let text = match input.default {
            Some(value) => tr!(
                "ed-matgraph-editor-library-optional-default",
                "{ $name } optional (preview { $value })",
                name = input.name,
                value = format!("{value:?}")
            ),
            None => tr!(
                "ed-matgraph-editor-library-optional",
                "{ $name } optional",
                name = input.name
            ),
        };
        if ui.checkbox(&mut optional, text).changed() {
            let change = MetaChange {
                inputs: vec![(input.name.clone(), optional, input.default)],
                ..MetaChange::default()
            };
            pending.push(PendingEdit::new("Function library metadata", None, move |d| {
                lib::set_meta(d, &change)
            }));
        }
    }
}
