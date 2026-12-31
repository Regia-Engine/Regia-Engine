// SPDX-License-Identifier: MPL-2.0
//! The Tag Manager panel and the inspector widgets for [`TagContainer`] and [`Tag`].
//!
//! The tree is scanned on a worker ([`super::tree_cached`]); usage searches and the reference
//! scan of a rename run on a worker too, so a frame never walks the project. View state lives in
//! [`TagManagerPanel`] and stays off the undo stack.

use std::any::Any;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use regia_ecs::prelude::*;
use regia_framework::tags::{Tag, TagContainer};

use super::model::{self, FileChange, TagNode, TagTree, Usage};
use super::ops::{self, UnknownTags};
use crate::a11y_audit;
use crate::inspector::InspectorUi;

/// What a worker job computes.
enum JobOutput {
    Usages(Vec<Usage>),
    References(Vec<FileChange>),
}

/// A worker job and what to do with its result.
enum JobKind {
    /// Show the usages of `name`.
    Usages { name: String },
    /// Rename once the reference scan is done.
    Rename {
        old: String,
        new: String,
        redirect: bool,
    },
}

struct Job {
    kind: JobKind,
    rx: Mutex<Receiver<JobOutput>>,
}

/// A tag name, its file usages and its level-entity usages.
pub type TagUsages = (String, Vec<Usage>, Vec<(u64, Vec<String>)>);

/// The Tag Manager panel's view state (not undoable).
#[derive(Resource)]
pub struct TagManagerPanel {
    /// The tree filter.
    pub search: String,
    /// The selected tag.
    pub selected: Option<String>,
    /// Tags whose children are hidden.
    pub collapsed: BTreeSet<String>,
    /// The name of a new top-level tag.
    pub new_root: String,
    /// The last segment of a new child of the selected tag.
    pub new_child: String,
    /// The rename field (a full name).
    pub rename_to: String,
    /// Leave redirects from the old names when renaming.
    pub redirect: bool,
    /// Rewrite quoted references in data files when renaming.
    pub fix_references: bool,
    /// The comment field, and the tag it was loaded for.
    pub comment: String,
    comment_for: Option<String>,
    /// The last result or refusal, and whether it is an error.
    pub status: Option<(bool, String)>,
    /// The usages last found: tag, file usages, entity usages.
    pub usages: Option<TagUsages>,
    /// The unknown tags last found in the level.
    pub unknown: Option<Vec<UnknownTags>>,
    job: Option<Job>,
}

impl Default for TagManagerPanel {
    fn default() -> Self {
        Self {
            search: String::new(),
            selected: None,
            collapsed: BTreeSet::new(),
            new_root: String::new(),
            new_child: String::new(),
            rename_to: String::new(),
            redirect: true,
            fix_references: true,
            comment: String::new(),
            comment_for: None,
            status: None,
            usages: None,
            unknown: None,
            job: None,
        }
    }
}

impl TagManagerPanel {
    fn start(&mut self, kind: JobKind, work: impl FnOnce() -> JobOutput + Send + 'static) {
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("regia-tag-job".to_owned())
            .spawn(move || {
                let _ = tx.send(work());
            });
        match spawned {
            Ok(_) => {
                self.job = Some(Job {
                    kind,
                    rx: Mutex::new(rx),
                })
            }
            Err(e) => self.status = Some((true, e.to_string())),
        }
    }

    fn busy(&self) -> bool {
        self.job.is_some()
    }
}

/// A button press of the panel, applied after drawing.
enum Action {
    Rescan,
    Add { name: String, comment: String },
    Comment { name: String, comment: String },
    Rename { old: String, new: String },
    FindUsages { name: String },
    Delete { name: String },
    FindUnknown,
    Cleanup,
}

fn report<T>(panel: &mut TagManagerPanel, result: Result<T, ops::OpError>, done: String) {
    panel.status = Some(match result {
        Ok(_) => (false, done),
        Err(e) => (true, e.to_string()),
    });
}

/// The Tag Manager panel: the tree of declared tags with search, source tables, comment
/// tooltips and duplicate marks; add, rename, delete and comment edits; usages; and the unknown
/// tags of the open level with their clean-up.
pub fn tag_manager_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!(target: "regia_editor", "tag_manager_panel").entered();
    let mut panel = world.remove_resource::<TagManagerPanel>().unwrap_or_default();
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    let mut actions = Vec::new();
    match root.as_deref() {
        None => {
            ui.label(tr!(
                "ed-tag-manager-no-project",
                "Open a project to manage its tags."
            ));
        }
        Some(root) => {
            poll_job(world, root, &mut panel);
            match super::tree_cached(root, Some(ui.ctx())) {
                None => {
                    ui.horizontal(|ui| {
                        crate::brand_motion::working(ui, "tag_manager_tree", None);
                        ui.label(tr!("ed-tag-manager-loading", "Loading tags…"));
                    });
                }
                Some(tree) => {
                    ui.add_enabled_ui(super::tree_ready(root).is_some(), |ui| {
                        draw(ui, &tree, &mut panel, &mut actions);
                    });
                }
            }
        }
    }
    if let Some(root) = root {
        for action in actions {
            apply(world, &root, &mut panel, action);
        }
    }
    world.insert_resource(panel);
}

fn poll_job(world: &mut World, root: &Path, panel: &mut TagManagerPanel) {
    let Some(tree) = super::tree_ready(root) else {
        return;
    };
    let Some(job) = panel.job.take() else {
        return;
    };
    let received = match job.rx.lock() {
        Ok(rx) => rx.try_recv(),
        Err(_) => Err(TryRecvError::Disconnected),
    };
    match (received, job.kind) {
        (Err(TryRecvError::Empty), kind) => {
            panel.job = Some(Job { kind, rx: job.rx });
        }
        (Err(TryRecvError::Disconnected), _) => {
            panel.status = Some((
                true,
                tr!("ed-tag-manager-job-failed", "The background search stopped."),
            ));
        }
        (Ok(JobOutput::Usages(found)), JobKind::Usages { name }) => {
            let entities = ops::entity_usages(world, &name);
            panel.usages = Some((name, found, entities));
        }
        (Ok(JobOutput::References(references)), JobKind::Rename { old, new, redirect }) => {
            let result = ops::rename_tag(world, &tree, &old, &new, redirect, references);
            if result.is_ok() {
                panel.selected = Some(new.clone());
                panel.usages = None;
            }
            report(
                panel,
                result,
                tr!(
                    "ed-tag-manager-renamed",
                    "Renamed { $old } to { $new }.",
                    old = old,
                    new = new
                ),
            );
        }
        (Ok(_), _) => {}
    }
}

fn apply(world: &mut World, root: &Path, panel: &mut TagManagerPanel, action: Action) {
    if matches!(action, Action::Rescan) {
        super::command::bump_revision();
        return;
    }
    let Some(tree) = super::tree_ready(root) else {
        panel.status = Some((false, tr!("ed-tag-manager-loading", "Loading tags…")));
        return;
    };
    match action {
        Action::Rescan => super::command::bump_revision(),
        Action::Add { name, comment } => {
            let result = ops::add_tag(world, &tree, &name, None, &comment);
            if result.is_ok() {
                panel.selected = Some(name.clone());
                panel.new_root.clear();
                panel.new_child.clear();
            }
            report(
                panel,
                result,
                tr!("ed-tag-manager-added", "Added { $name }.", name = name),
            );
        }
        Action::Comment { name, comment } => {
            let result = ops::comment_tag(world, &tree, &name, None, &comment);
            report(
                panel,
                result,
                tr!(
                    "ed-tag-manager-commented",
                    "Saved the comment of { $name }.",
                    name = name
                ),
            );
        }
        Action::Rename { old, new } => {
            if let Err(e) = model::plan_rename(&tree, &old, &new, panel.redirect) {
                panel.status = Some((true, ops::OpError::from(e).to_string()));
                return;
            }
            let redirect = panel.redirect;
            if panel.fix_references {
                let scan_root = root.to_path_buf();
                let (from, to) = (old.clone(), new.clone());
                panel.start(JobKind::Rename { old, new, redirect }, move || {
                    JobOutput::References(model::plan_references(&scan_root, &from, &to))
                });
            } else {
                let result = ops::rename_tag(world, &tree, &old, &new, redirect, Vec::new());
                if result.is_ok() {
                    panel.selected = Some(new.clone());
                }
                report(
                    panel,
                    result,
                    tr!(
                        "ed-tag-manager-renamed",
                        "Renamed { $old } to { $new }.",
                        old = old,
                        new = new
                    ),
                );
            }
        }
        Action::FindUsages { name } => {
            let scan_root: PathBuf = root.to_path_buf();
            let search = name.clone();
            panel.start(JobKind::Usages { name }, move || {
                JobOutput::Usages(model::find_usages(&scan_root, &search))
            });
        }
        Action::Delete { name } => {
            let result = ops::delete_tag(world, &tree, &name);
            if result.is_ok() {
                panel.selected = model::parent_of(&name).map(str::to_owned);
                panel.usages = None;
            }
            report(
                panel,
                result,
                tr!("ed-tag-manager-deleted", "Deleted { $name }.", name = name),
            );
        }
        Action::FindUnknown => {
            panel.unknown = Some(ops::find_unknown(world, &tree));
        }
        Action::Cleanup => {
            let result = ops::cleanup_unknown(world, &tree);
            let count = result.as_ref().map_or(0, Vec::len);
            if result.is_ok() {
                panel.unknown = Some(Vec::new());
            }
            report(
                panel,
                result,
                tr!(
                    "ed-tag-manager-cleaned",
                    "Cleaned the tags of { $count } entities.",
                    count = count
                ),
            );
        }
    }
}

fn row_height(ui: &egui::Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Body) + ui.spacing().item_spacing.y
}

/// The rows the tree shows: every match of the search, or the tree with collapsed branches
/// hidden.
fn visible_rows<'a>(tree: &'a TagTree, panel: &TagManagerPanel) -> Vec<&'a TagNode> {
    if !panel.search.trim().is_empty() {
        return tree.search(panel.search.trim());
    }
    tree.nodes
        .values()
        .filter(|node| !model::ancestors(&node.name).any(|a| panel.collapsed.contains(a)))
        .collect()
}

fn has_children(tree: &TagTree, name: &str) -> bool {
    let prefix = format!("{name}.");
    tree.nodes
        .range(prefix.clone()..)
        .next()
        .is_some_and(|(key, _)| key.starts_with(&prefix))
}

fn draw(ui: &mut egui::Ui, tree: &TagTree, panel: &mut TagManagerPanel, actions: &mut Vec<Action>) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-tag-manager-title", "Gameplay tags"));
        ui.weak(tr!(
            "ed-tag-manager-summary",
            "{ $tags } tags in { $tables } tables",
            tags = tree.nodes.len(),
            tables = tree.tables.len()
        ));
        if ui.button(tr!("ed-tag-manager-rescan", "Rescan")).clicked() {
            actions.push(Action::Rescan);
        }
    });
    for problem in &tree.problems {
        ui.colored_label(tokens.warn, format!("{}: {}", problem.file, problem.message));
    }
    if let Some((error, text)) = &panel.status {
        ui.colored_label(if *error { tokens.error } else { tokens.muted }, text);
    }
    ui.horizontal(|ui| {
        let search = ui.add(
            crate::controls::floor_singleline(ui, &mut panel.search)
                .hint_text(tr!("ed-tag-manager-search-hint", "Search tags")),
        );
        a11y_audit::name(
            search,
            egui::WidgetType::TextEdit,
            &tr!("ed-tag-manager-search", "Search tags"),
        );
    });
    ui.horizontal(|ui| {
        let field = ui.add(
            crate::controls::floor_singleline(ui, &mut panel.new_root)
                .hint_text(tr!("ed-tag-manager-new-tag-hint", "New.Tag.Name")),
        );
        a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-tag-manager-new-tag", "New tag name"),
        );
        let name = panel.new_root.trim().to_owned();
        if ui
            .add_enabled(
                !name.is_empty(),
                egui::Button::new(tr!("ed-tag-manager-add", "Add tag")),
            )
            .clicked()
        {
            actions.push(Action::Add {
                name,
                comment: String::new(),
            });
        }
    });
    ui.separator();
    let rows = visible_rows(tree, panel);
    let height = row_height(ui);
    let searching = !panel.search.trim().is_empty();
    egui::ScrollArea::vertical()
        .id_salt("tag-manager-tree")
        .max_height(ui.available_height() * 0.5)
        .auto_shrink([false, true])
        .show_rows(ui, height, rows.len(), |ui, range| {
            for node in &rows[range] {
                draw_row(ui, tree, node, searching, panel, &tokens);
            }
        });
    ui.separator();
    let selected = panel.selected.clone();
    match selected.as_deref().and_then(|name| tree.nodes.get(name)) {
        Some(node) => draw_details(ui, tree, node, panel, actions, &tokens),
        None => {
            ui.weak(tr!("ed-tag-manager-pick", "Select a tag to edit it."));
        }
    }
    ui.separator();
    draw_unknown(ui, panel, actions, &tokens);
}

fn draw_row(
    ui: &mut egui::Ui,
    tree: &TagTree,
    node: &TagNode,
    searching: bool,
    panel: &mut TagManagerPanel,
    tokens: &crate::theme::ThemeTokens,
) {
    ui.horizontal(|ui| {
        if !searching {
            ui.add_space(ui.spacing().indent * (node.depth().saturating_sub(1)) as f32);
            if has_children(tree, &node.name) {
                let open = !panel.collapsed.contains(&node.name);
                let (glyph, spoken) = if open {
                    (
                        "\u{25be}",
                        tr!("ed-tag-manager-collapse", "Collapse { $name }", name = node.name),
                    )
                } else {
                    (
                        "\u{25b8}",
                        tr!("ed-tag-manager-expand", "Expand { $name }", name = node.name),
                    )
                };
                if a11y_audit::glyph_button(ui, glyph, &spoken).clicked() {
                    if open {
                        panel.collapsed.insert(node.name.clone());
                    } else {
                        panel.collapsed.remove(&node.name);
                    }
                }
            } else {
                ui.add_space(ui.spacing().icon_width);
            }
        }
        let label = if searching {
            node.name.as_str()
        } else {
            node.leaf()
        };
        let selected = panel.selected.as_deref() == Some(node.name.as_str());
        let mut response = ui.selectable_label(selected, label);
        let comment = node.comment();
        if !comment.is_empty() {
            response = response.on_hover_text(comment);
        }
        if response.clicked() {
            panel.selected = Some(node.name.clone());
        }
        if node.duplicate() {
            let files: Vec<&str> = node.sources.iter().map(|s| s.file.as_str()).collect();
            a11y_audit::warning_glyph(
                ui,
                tokens.warn,
                &tr!(
                    "ed-tag-manager-duplicate",
                    "Declared in more than one table: { $files }",
                    files = files.join(", ")
                ),
            );
        }
        match node.sources.first() {
            Some(source) => {
                ui.colored_label(tokens.muted, source.file.as_str());
            }
            None => {
                ui.colored_label(tokens.muted, tr!("ed-tag-manager-implicit", "(parent)"));
            }
        }
    });
}

fn draw_details(
    ui: &mut egui::Ui,
    tree: &TagTree,
    node: &TagNode,
    panel: &mut TagManagerPanel,
    actions: &mut Vec<Action>,
    tokens: &crate::theme::ThemeTokens,
) {
    if panel.comment_for.as_deref() != Some(node.name.as_str()) {
        panel.comment = node.comment().to_owned();
        panel.rename_to = node.name.clone();
        panel.comment_for = Some(node.name.clone());
    }
    ui.strong(node.name.as_str());
    for source in &node.sources {
        ui.colored_label(tokens.muted, source.file.as_str());
    }
    if let Some(redirect) = tree.redirects.values().find(|r| r.to == node.name) {
        ui.colored_label(
            tokens.muted,
            tr!(
                "ed-tag-manager-redirected-from",
                "Renamed from { $old }",
                old = redirect.from
            ),
        );
    }
    ui.horizontal(|ui| {
        let field = ui.add(
            crate::controls::floor_singleline(ui, &mut panel.comment)
                .hint_text(tr!("ed-tag-manager-comment-hint", "What the tag means")),
        );
        a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-tag-manager-comment", "Tag comment"),
        );
        if ui
            .button(tr!("ed-tag-manager-save-comment", "Save comment"))
            .clicked()
        {
            actions.push(Action::Comment {
                name: node.name.clone(),
                comment: panel.comment.clone(),
            });
        }
    });
    ui.horizontal(|ui| {
        let field = ui.add(
            crate::controls::floor_singleline(ui, &mut panel.new_child)
                .hint_text(tr!("ed-tag-manager-child-hint", "Child")),
        );
        a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-tag-manager-child", "New child name"),
        );
        let child = panel.new_child.trim();
        if ui
            .add_enabled(
                !child.is_empty(),
                egui::Button::new(tr!("ed-tag-manager-add-child", "Add child")),
            )
            .clicked()
        {
            actions.push(Action::Add {
                name: format!("{}.{child}", node.name),
                comment: String::new(),
            });
        }
    });
    let busy = panel.busy();
    ui.horizontal(|ui| {
        let field = ui.add(crate::controls::floor_singleline(ui, &mut panel.rename_to));
        a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-tag-manager-rename-to", "New name"),
        );
        let new = panel.rename_to.trim().to_owned();
        if ui
            .add_enabled(
                !busy && !new.is_empty() && new != node.name,
                egui::Button::new(tr!("ed-tag-manager-rename", "Rename")),
            )
            .clicked()
        {
            actions.push(Action::Rename {
                old: node.name.clone(),
                new,
            });
        }
    });
    ui.horizontal(|ui| {
        ui.checkbox(
            &mut panel.redirect,
            tr!("ed-tag-manager-keep-redirect", "Keep the old name as a redirect"),
        );
        ui.checkbox(
            &mut panel.fix_references,
            tr!("ed-tag-manager-fix-references", "Fix references in data files"),
        );
    });
    let usages = panel
        .usages
        .as_ref()
        .filter(|(name, _, _)| *name == node.name)
        .map(|(_, files, entities)| (files.len(), entities.len()));
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                !busy,
                egui::Button::new(tr!("ed-tag-manager-find-usages", "Find usages")),
            )
            .clicked()
        {
            actions.push(Action::FindUsages {
                name: node.name.clone(),
            });
        }
        if busy {
            crate::brand_motion::working(ui, "tag_manager_usages", None);
        }
        match usages {
            Some((0, 0)) => {
                if ui.button(tr!("ed-tag-manager-delete", "Delete")).clicked() {
                    actions.push(Action::Delete {
                        name: node.name.clone(),
                    });
                }
            }
            Some(_) => {
                if ui
                    .button(tr!("ed-tag-manager-delete-anyway", "Delete anyway"))
                    .on_hover_text(tr!(
                        "ed-tag-manager-delete-anyway-tip",
                        "Level entities lose the tag; data files keep it and load it as an unknown tag."
                    ))
                    .clicked()
                {
                    actions.push(Action::Delete {
                        name: node.name.clone(),
                    });
                }
            }
            None => {
                ui.add_enabled(false, egui::Button::new(tr!("ed-tag-manager-delete", "Delete")))
                    .on_disabled_hover_text(tr!(
                        "ed-tag-manager-delete-needs-usages",
                        "Find the usages first."
                    ));
            }
        }
    });
    if let Some((name, files, entities)) = &panel.usages
        && *name == node.name
    {
        ui.label(tr!(
            "ed-tag-manager-usage-count",
            "{ $files } uses in data files, { $entities } level entities",
            files = files.len(),
            entities = entities.len()
        ));
        let height = row_height(ui);
        egui::ScrollArea::vertical()
            .id_salt("tag-manager-usages")
            .max_height(height * 8.0)
            .show_rows(ui, height, files.len(), |ui, range| {
                for usage in &files[range] {
                    ui.colored_label(
                        tokens.muted,
                        format!("{}:{}  {}", usage.file, usage.line, usage.name),
                    );
                }
            });
    }
}

fn draw_unknown(
    ui: &mut egui::Ui,
    panel: &mut TagManagerPanel,
    actions: &mut Vec<Action>,
    tokens: &crate::theme::ThemeTokens,
) {
    ui.horizontal(|ui| {
        if ui
            .button(tr!("ed-tag-manager-find-unknown", "Find unknown tags"))
            .clicked()
        {
            actions.push(Action::FindUnknown);
        }
        let any = panel.unknown.as_ref().is_some_and(|found| !found.is_empty());
        if ui
            .add_enabled(any, egui::Button::new(tr!("ed-tag-manager-cleanup", "Clean up")))
            .clicked()
        {
            actions.push(Action::Cleanup);
        }
    });
    let Some(found) = &panel.unknown else {
        return;
    };
    if found.is_empty() {
        ui.weak(tr!(
            "ed-tag-manager-no-unknown",
            "The level holds no unknown tags."
        ));
        return;
    }
    let height = row_height(ui);
    egui::ScrollArea::vertical()
        .id_salt("tag-manager-unknown")
        .max_height(height * 8.0)
        .show_rows(ui, height, found.len(), |ui, range| {
            for item in &found[range] {
                let mut parts: Vec<String> = item.unknown.clone();
                parts.extend(
                    item.redirected
                        .iter()
                        .map(|(from, to)| format!("{from} \u{2192} {to}")),
                );
                ui.colored_label(
                    tokens.warn,
                    tr!(
                        "ed-tag-manager-unknown-row",
                        "Entity { $entity }: { $tags }",
                        entity = item.entity,
                        tags = parts.join(", ")
                    ),
                );
            }
        });
}

// ---------------------------------------------------------------------------------------------
// Inspector widgets

/// Whether a held name is a declared tag or a redirect to one. A redirect is not itself
/// declared, and the chip must not mark it unknown.
fn held_name_is_known(tree: &TagTree, name: &str) -> bool {
    tree.resolve(name).is_some()
}

/// The declared tags the picker offers for `search`, at most `limit`.
fn picker_rows<'a>(tree: &'a TagTree, search: &str, limit: usize) -> Vec<&'a TagNode> {
    let mut rows = tree.search(search.trim());
    rows.truncate(limit);
    rows
}

/// The most tags a picker popup lists at once (the search narrows the rest).
const PICKER_ROWS: usize = 500;

/// The picker popup body: a search field and the matching declared tags. Returns the picked
/// name. A typed name is taken on Enter only when a table declares it (or a redirect leads to a
/// declared tag).
fn picker_popup(ui: &mut egui::Ui, id: egui::Id, tree: Option<&TagTree>) -> Option<String> {
    let Some(tree) = tree else {
        ui.label(tr!("ed-tag-manager-loading", "Loading tags…"));
        return None;
    };
    let search_id = id.with("tag-picker-search");
    let mut search: String = ui.data_mut(|d| d.get_temp::<String>(search_id).unwrap_or_default());
    let field = ui.add(
        crate::controls::floor_singleline(ui, &mut search)
            .hint_text(tr!("ed-tag-manager-search-hint", "Search tags")),
    );
    let field = a11y_audit::name(
        field,
        egui::WidgetType::TextEdit,
        &tr!("ed-tag-manager-search", "Search tags"),
    );
    let mut picked = None;
    if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        match ops::check_pick(tree, search.trim()) {
            Ok(name) => picked = Some(name.to_owned()),
            Err(e) => {
                ui.data_mut(|d| d.insert_temp(id.with("tag-picker-error"), e.to_string()));
            }
        }
    }
    if let Some(error) = ui.data(|d| d.get_temp::<String>(id.with("tag-picker-error"))) {
        ui.colored_label(crate::theme::ui_tokens(ui.ctx()).error, error);
    }
    let rows = picker_rows(tree, &search, PICKER_ROWS);
    let height = row_height(ui);
    egui::ScrollArea::vertical()
        .id_salt(id.with("tag-picker-list"))
        .max_height(height * 12.0)
        .show_rows(ui, height, rows.len(), |ui, range| {
            for node in &rows[range] {
                let mut response = ui.selectable_label(false, node.name.as_str());
                let comment = node.comment();
                if !comment.is_empty() {
                    response = response.on_hover_text(comment);
                }
                if response.clicked() {
                    picked = Some(node.name.clone());
                }
            }
        });
    if picked.is_some() {
        ui.data_mut(|d| {
            d.remove::<String>(search_id);
            d.remove::<String>(id.with("tag-picker-error"));
        });
        ui.close();
    } else {
        ui.data_mut(|d| d.insert_temp(search_id, search));
    }
    picked
}

fn project_tree(root: Option<&Path>, ctx: &egui::Context) -> Option<std::sync::Arc<TagTree>> {
    root.and_then(|root| {
        let _ = super::tree_cached(root, Some(ctx));
        super::tree_ready(root)
    })
}

/// The inspector widget of a [`TagContainer`]: the held tags as chips with a remove button
/// (unknown tags marked), and an add button whose popup lists the project's declared tags with a
/// search. Only declared tags can be added.
pub fn tag_container_ui(
    value: &mut dyn Any,
    ui: &mut egui::Ui,
    _: &dyn Any,
    id: egui::Id,
    env: InspectorUi<'_>,
) -> bool {
    let Some(container) = value.downcast_mut::<TagContainer>() else {
        return false;
    };
    if env.context.is_mixed() {
        ui.label("\u{2014}");
    }
    let tree = project_tree(env.context.project_root.as_deref(), ui.ctx());
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let mut changed = false;
    let mut remove = None;
    ui.horizontal_wrapped(|ui| {
        for tag in container.iter() {
            let known = tree.as_ref().is_none_or(|t| held_name_is_known(t, tag.name()));
            ui.group(|ui| {
                if known {
                    ui.label(tag.name());
                } else {
                    a11y_audit::warning_glyph(
                        ui,
                        tokens.warn,
                        &tr!(
                            "ed-tag-manager-unknown-tag",
                            "{ $name } is not declared",
                            name = tag.name()
                        ),
                    );
                    ui.colored_label(tokens.warn, tag.name());
                }
                let spoken = tr!("ed-tag-manager-remove-tag", "Remove { $name }", name = tag.name());
                if a11y_audit::glyph_button(ui, "\u{00d7}", &spoken).clicked() {
                    remove = Some(tag);
                }
            });
        }
        let add = tr!("ed-tag-manager-add-tag", "Add tag");
        let response = ui.menu_button("+", |ui| picker_popup(ui, id, tree.as_deref()));
        let response_inner = response.inner;
        a11y_audit::name(response.response, egui::WidgetType::Button, &add);
        if let Some(Some(name)) = response_inner
            && let Ok(tag) = Tag::new(&name)
        {
            changed |= container.add(tag);
        }
    });
    if let Some(tag) = remove {
        changed |= container.remove(tag);
    }
    changed
}

/// The inspector widget of a single [`Tag`]: its name, and a button whose popup lists the
/// project's declared tags with a search. Only a declared tag can be picked.
pub fn tag_ui(
    value: &mut dyn Any,
    ui: &mut egui::Ui,
    _: &dyn Any,
    id: egui::Id,
    env: InspectorUi<'_>,
) -> bool {
    let Some(tag) = value.downcast_mut::<Tag>() else {
        return false;
    };
    if env.context.is_mixed() {
        ui.label("\u{2014}");
    }
    let tree = project_tree(env.context.project_root.as_deref(), ui.ctx());
    let spoken = env.field_name();
    let response = ui.menu_button(tag.name(), |ui| picker_popup(ui, id, tree.as_deref()));
    a11y_audit::name(response.response, egui::WidgetType::ComboBox, &spoken);
    if let Some(Some(name)) = response.inner
        && let Ok(next) = Tag::new(&name)
        && next != *tag
    {
        *tag = next;
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn tag_picker_preserves_keyboard_focus_on_other_controls() {
        let ctx = egui::Context::default();
        let tree = super::TagTree::default();
        let mut other_id = None;
        let mut focused = None;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let other = ui.button("Another control");
            other.request_focus();
            other_id = Some(other.id);
            let _ = super::picker_popup(ui, egui::Id::new("tag-picker-focus"), Some(&tree));
            focused = ui.ctx().memory(|memory| memory.focused());
        });
        output.textures_delta.clear();
        assert_eq!(focused, Some(other_id.expect("button was drawn")));
    }

    #[test]
    fn a_redirected_held_name_is_not_an_unknown_tag() {
        use regia_framework::tags::TagTable;
        let table = TagTable::from_ron(
            r#"(version: 1, tags: [
                (name: "Status.Burning"),
                (name: "Old.Burn", description: "redirect:Status.Burning"),
            ])"#,
        )
        .expect("table");
        let tree = super::TagTree::build(
            std::path::Path::new("/p"),
            vec![super::model::TableFile {
                file: "a.tags.ron".into(),
                path: std::path::PathBuf::from("/p/a.tags.ron"),
                text: String::new(),
                table: Ok(table),
            }],
        );
        assert!(tree.is_declared("Status.Burning"));
        assert!(!tree.is_declared("Old.Burn"));
        assert!(super::held_name_is_known(&tree, "Status.Burning"));
        assert!(super::held_name_is_known(&tree, "Old.Burn"));
        assert!(!super::held_name_is_known(&tree, "Gone.Tag"));
    }
}
