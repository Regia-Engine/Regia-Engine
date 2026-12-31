// SPDX-License-Identifier: MPL-2.0
//! The UI route of every editor agent method, for the presenter (`regia_presenter`, ADR-16767,
//! `book/agents/presenter.md`).
//!
//! While the presenter is on, an editor agent call is shown on the control a person would use: the
//! presenter presses the real menu titles, panel rows and tabs that lead there, points at the
//! control, and then lets the call run. This module says where that is:
//!
//! - The `table` module declares one [`Route`] per method, as data: the menu, dock panel or tool
//!   window it is done in and the controls there that do it, or a one-line caption for a call no
//!   control performs (a background step). `tests/presenter_routes.rs` fails for an editor method
//!   without a row.
//! - [`resolve`] turns a call into the control ids the presenter walks, outermost opener first,
//!   choosing between a method's controls by the call's parameters.
//! - The `note_*` functions register what the editor draws under those ids: every registered action
//!   (`crate::agent_parity`), menu title, View ▸ Panels row, dock tab and dock panel; and, by
//!   accessible name, the other controls of a panel or window ([`note_accessible`]).
//!
//! A caption names menus, panels and controls only. It never carries a parameter's value, so a
//! path, a name or a key in a call is not put on screen.

mod mount;
mod table;

use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

use egui::accesskit::{Node, NodeId, Role, TreeUpdate};
use regia_presenter::agent::Shown;
use regia_presenter::{Target, TargetKind, register_rect, register_response, register_target};
use serde_json::Value;

use crate::agent_parity::{self, ActionPath, EditorAction};
use crate::command_palette::CommandKeymap;
use crate::menus::{MenuItem, menu_title_text, menu_tree};
use crate::shell::Panel;

pub use mount::{ShellPresenter, begin_frame, mount, show, wants_accessibility_tree};

/// Where a method's controls are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// A menu of the menu bar, by its English title (`File`).
    Menu(&'static str),
    /// A dock panel, by its id (`terrain`).
    Panel(&'static str),
    /// A tool window, by the id of the registered action that opens it (`view.profiler`).
    Window(&'static str),
    /// The editor window itself: toolbars, status bar, dialogs and the project browser. Nothing
    /// opens it; a dialog control is on screen only while its dialog is.
    Shell,
}

/// The UI route of one agent method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// No control performs the call: it is shown as a background step with this caption.
    Background(&'static str),
    /// A person does it here.
    Ui {
        /// The menu, panel or window.
        place: Place,
        /// The controls that perform it: registered action ids (`terrain.sculpt`) or the English
        /// label of a control that is not a registered action. Empty when no single control stands
        /// for it (a field per property, a drag in the viewport): the panel is shown.
        controls: &'static [&'static str],
    },
}

const fn background(caption: &'static str) -> Route {
    Route::Background(caption)
}

const fn menu(title: &'static str, controls: &'static [&'static str]) -> Route {
    Route::Ui {
        place: Place::Menu(title),
        controls,
    }
}

const fn panel(id: &'static str, controls: &'static [&'static str]) -> Route {
    Route::Ui {
        place: Place::Panel(id),
        controls,
    }
}

const fn window(opener: &'static str, controls: &'static [&'static str]) -> Route {
    Route::Ui {
        place: Place::Window(opener),
        controls,
    }
}

const fn shell(controls: &'static [&'static str]) -> Route {
    Route::Ui {
        place: Place::Shell,
        controls,
    }
}

/// Every declared route, sorted by method name.
#[must_use]
pub fn routes() -> &'static [(&'static str, Route)] {
    table::ROUTES
}

/// The declared route of `method`.
#[must_use]
pub fn route(method: &str) -> Option<&'static Route> {
    table::ROUTES
        .binary_search_by_key(&method, |(name, _)| *name)
        .ok()
        .map(|index| &table::ROUTES[index].1)
}

/// The tool windows a [`Place::Window`] can name: the opener's action id, the catalog key of the
/// window's title and its English text.
pub const WINDOWS: &[(&str, &str, &str)] = &[
    ("view.asset_jobs", "ed-asset-jobs-panel-asset-jobs", "Asset Jobs"),
    (
        "view.diagnostics",
        "ed-diagnostics-panel-diagnostics",
        "Diagnostics",
    ),
    (
        "view.rendering_debug",
        "ed-render-debug-panel-rendering-debug",
        "Rendering Debug",
    ),
    (
        "view.revision_control",
        "ed-vcs-revision-control",
        "Revision Control",
    ),
    (
        "window.nav_bake",
        "ed-nav-bake-panel-navigation-bake",
        "Navigation bake",
    ),
    (
        "window.generative_assets",
        "ed-generative-asset-title",
        "Generative assets",
    ),
    (
        "file.version_history",
        "ed-version-history-version-history",
        "Version History",
    ),
    ("file.screenshot", "ed-screenshot-screenshot", "Screenshot"),
    (
        "file.package",
        "ed-package-job-package-for-platform",
        "Package for platform",
    ),
    (
        "sequence.render_movie",
        "ed-render-out-job-render-movie",
        "Render movie",
    ),
    ("scene_stats.open", "ed-scene-stats-title", "Scene Statistics"),
    ("help.samples", "ed-samples-browser-samples", "Samples"),
    (
        "view.frame_debugger",
        "ed-frame-debugger-frame-debugger",
        "Frame Debugger",
    ),
    (
        "launch_profiles.open",
        "ed-launch-profiles-launch-profiles",
        "Launch Profiles",
    ),
    ("view.profiler", "ed-profiler-panel-profiler", "Profiler"),
    (
        "edit.prefab_overrides",
        "ed-prefab-overrides-panel-prefab-overrides",
        "Prefab overrides",
    ),
    (
        "help.first_hour",
        "ed-first-hour-guide-window-title",
        "Guided walk-through",
    ),
    ("file.new_level", "ed-level-templates-new-level", "New level"),
];

/// The menu items, built once: the tree does not change while the editor runs.
static MENU_ITEMS: LazyLock<Vec<MenuItem>> = LazyLock::new(menu_tree);

/// The control id of the menu or submenu `title`.
#[must_use]
pub fn menu_id(title: &str) -> String {
    format!("menu:{title}")
}

/// The control id of the View ▸ Panels row that opens `panel`.
#[must_use]
pub fn row_id(panel: &str) -> String {
    format!("row:{panel}")
}

/// The control id of the dock tab of `panel`.
#[must_use]
pub fn tab_id(panel: &str) -> String {
    format!("tab:{panel}")
}

/// The control id of the body of the dock panel `panel`.
#[must_use]
pub fn panel_id(panel: &str) -> String {
    format!("panel:{panel}")
}

/// The control id of the tool window that the action `opener` opens.
#[must_use]
pub fn window_id(opener: &str) -> String {
    format!("window:{opener}")
}

/// The control id a declared control has in `place`: an action id as it is, a label under its panel
/// or window.
#[must_use]
pub fn control_id(place: Place, control: &str) -> String {
    if agent_parity::find(control).is_some() {
        return control.to_owned();
    }
    match place {
        Place::Panel(id) => format!("{id}/{control}"),
        Place::Window(opener) => format!("{}/{control}", window_id(opener)),
        Place::Menu(_) | Place::Shell => format!("window/{control}"),
    }
}

/// The submenu titles of a menu item's label and the text of its own row: `Shape/Cuboid` is the row
/// `Cuboid` of the submenu `Shape`.
fn item_parts(item: &MenuItem) -> (Vec<&str>, &str) {
    if item.label == item.action.label {
        return (Vec::new(), &item.label);
    }
    let mut parts: Vec<&str> = item.label.split('/').collect();
    let row = parts.pop().unwrap_or_default();
    (parts, row)
}

/// The route to the menu item `item`: its menu, its submenus, then the item.
fn item_route(item: &MenuItem) -> Vec<String> {
    if let Some(panel) = panel_of_item(item) {
        return panel_route(panel);
    }
    let (submenus, row) = item_parts(item);
    let mut route = vec![menu_id(item.menu)];
    route.extend(submenus.into_iter().map(menu_id));
    // File ▸ Recent is a submenu with the action's own name: one row per level.
    if item.action.id == agent_parity::FILE_RECENT.id {
        route.push(menu_id(item.action.label));
    }
    // An action drawn once is found by its id; one drawn per choice (a shape, a player count) by
    // the text of the choice.
    let repeated = MENU_ITEMS
        .iter()
        .filter(|other| other.action.id == item.action.id)
        .count()
        > 1;
    route.push(if repeated {
        format!("{}/{row}", item.action.id)
    } else {
        item.action.id.to_owned()
    });
    route
}

/// The panel a View ▸ Panels item opens.
fn panel_of_item(item: &MenuItem) -> Option<&str> {
    (item.action.id == agent_parity::VIEW_PANELS.id)
        .then(|| item.params.get("open")?.as_str())
        .flatten()
}

/// The route to the registered action `id` when a menu has it, else the action alone.
fn action_route(id: &str) -> Vec<String> {
    MENU_ITEMS.iter().find(|item| item.action.id == id).map_or_else(
        || {
            let mut route = agent_parity::find(id)
                .and_then(|action| Panel::from_id(action.panel))
                .map_or_else(Vec::new, |panel| panel_route(panel.id()));
            route.push(id.to_owned());
            route
        },
        item_route,
    )
}

/// The ids that lead to `place`, outermost first (without a control in it).
fn place_route(place: Place) -> Vec<String> {
    match place {
        Place::Menu(title) => vec![menu_id(title)],
        Place::Panel(id) => panel_route(id),
        Place::Window(opener) => {
            let mut route = action_route(opener);
            route.push(window_id(opener));
            route
        }
        Place::Shell => Vec::new(),
    }
}

/// View ▸ Panels ▸ the panel's row, its tab, its body.
fn panel_route(id: &str) -> Vec<String> {
    vec![
        menu_id("View"),
        menu_id("Panels"),
        row_id(id),
        tab_id(id),
        panel_id(id),
    ]
}

/// The name of `place` in a caption, in the editor's language.
fn place_title(place: Place) -> String {
    match place {
        Place::Menu(title) => menu_title_text(title),
        Place::Panel(id) => Panel::from_id(id).map_or_else(|| words(id).join(" "), Panel::display_title),
        Place::Window(opener) => window_title(opener),
        Place::Shell => String::new(),
    }
}

/// The title of the tool window `opener` opens, in the editor's language.
fn window_title(opener: &str) -> String {
    WINDOWS
        .iter()
        .find(|(id, _, _)| *id == opener)
        .map(|(_, key, english)| crate::l10n::table_text(key, english))
        .unwrap_or_default()
}

/// The lower-case words of a method name, action id, label or parameter.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Parameter texts longer than this are data, not the name of an operation.
const OPERATION_TEXT_MAX: usize = 40;

/// The words a call's parameters say about which control it stands for: `(from values, from keys)`.
fn param_words(params: &Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut values = BTreeSet::new();
    let mut keys = BTreeSet::new();
    if let Some(map) = params.as_object() {
        for (key, value) in map {
            match value {
                Value::String(text) if text.len() <= OPERATION_TEXT_MAX => values.extend(words(text)),
                Value::Bool(false) | Value::Null => continue,
                _ => {}
            }
            keys.extend(words(key));
        }
    }
    (values, keys)
}

/// The control of `controls` that best matches the call, by the words it shares with the call's
/// parameter values, parameter names and method name. `None` when two match equally well or none
/// does: pointing at the wrong button is worse than showing the panel.
fn choose(method: &str, params: &Value, controls: &'static [&'static str]) -> Option<&'static str> {
    if let [only] = controls
        && agent_parity::find(only).is_some()
    {
        return Some(only);
    }
    let (values, keys) = param_words(params);
    let method: BTreeSet<String> = words(method.rsplit('.').next().unwrap_or(method))
        .into_iter()
        .collect();
    let score = |control: &str| {
        let action = agent_parity::find(control);
        let mut own: BTreeSet<String> = words(control.rsplit('.').next().unwrap_or(control))
            .into_iter()
            .collect();
        if let Some(action) = action {
            own.extend(words(action.label));
        }
        let shared = |set: &BTreeSet<String>| own.intersection(set).count() as i64;
        let matched = 4 * shared(&values) + 2 * shared(&keys) + shared(&method);
        let unmatched = own
            .iter()
            .filter(|word| !values.contains(*word) && !keys.contains(*word) && !method.contains(*word))
            .count() as i64;
        // The unmatched words only separate controls that match equally.
        (matched, -unmatched)
    };
    let mut best: Option<(&'static str, (i64, i64))> = None;
    let mut tied = false;
    for control in controls {
        let points = score(control);
        if points.0 == 0 {
            continue;
        }
        match best {
            Some((_, top)) if points < top => {}
            Some((_, top)) if points == top => tied = true,
            _ => {
                best = Some((control, points));
                tied = false;
            }
        }
    }
    best.filter(|_| !tied).map(|(control, _)| control)
}

/// The text a control shows, in the editor's language when it is a registered action.
fn control_title(control: &str) -> String {
    agent_parity::find(control).map_or_else(|| control.to_owned(), EditorAction::label_text)
}

/// `File: Save level`; the control alone when nothing contains it.
fn caption(place: &str, control: &str) -> String {
    if place.is_empty() {
        control.to_owned()
    } else {
        format!("{place}: {control}")
    }
}

/// The words of a method after its namespace, for a call shown on a whole panel.
fn method_text(method: &str) -> String {
    words(method.split_once('.').map_or(method, |(_, name)| name)).join(" ")
}

/// Agent methods that do what a palette command does, for the command's shortcut.
const METHOD_COMMANDS: &[(&str, &str)] = &[
    ("editor.delete", "outliner.delete"),
    ("editor.duplicate", "outliner.duplicate"),
    ("editor.group", "outliner.group"),
    ("editor.redo", "edit.redo"),
    ("editor.undo", "edit.undo"),
];

/// The palette command a call runs.
fn command_of<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    let text = |key: &str| params.get(key).and_then(Value::as_str);
    match method {
        "editor.command" => text("run"),
        "editor.menu_invoke" => {
            let item = MENU_ITEMS
                .iter()
                .find(|item| Some(item.path().as_str()) == text("path"))?;
            command_of(item.method, &item.params)
        }
        _ => METHOD_COMMANDS
            .iter()
            .find(|(name, _)| *name == method)
            .map(|(_, command)| *command),
    }
}

/// The chord that does by hand what the call does, written as this system's menus write it.
/// `None` when nothing is bound to it.
#[must_use]
pub fn keys_of(method: &str, params: &Value, keymap: &CommandKeymap) -> Option<String> {
    let keys = if method == "editor.save_level" && params.get("path").is_none() {
        // A fixed key, not a palette command (`editor_keymap::SAFETY_KEYS`).
        "Ctrl+S".to_owned()
    } else {
        keymap.shortcut_of(&crate::command_palette::find(command_of(method, params)?)?)
    };
    (!keys.is_empty()).then(|| crate::os_input::host_shortcut(&keys))
}

fn on_item(item: &MenuItem) -> Shown {
    let row = if item.label == item.action.label {
        item.action.label_text()
    } else {
        item_parts(item).1.to_owned()
    };
    Shown {
        what: Some(caption(&menu_title_text(item.menu), &row)),
        route: item_route(item),
        keys: None,
    }
}

fn on_panel(id: &str, method: &str) -> Shown {
    let title = Panel::from_id(id).map_or_else(|| id.to_owned(), Panel::display_title);
    Shown {
        what: Some(caption(&title, &method_text(method))),
        route: panel_route(id),
        keys: None,
    }
}

/// Whether every parameter the menu item sets is set the same by the call.
fn item_matches(item: &MenuItem, params: &Value) -> bool {
    item.params
        .as_object()
        .is_some_and(|set| set.iter().all(|(key, value)| params.get(key) == Some(value)))
}

/// The control that runs the palette command `id`: a menu item, a panel's row, or the registered
/// action with that command. `None` for a command only the palette offers.
fn on_command(id: &str) -> Option<Shown> {
    if let Some(path) = id.strip_prefix("menu:") {
        return MENU_ITEMS.iter().find(|item| item.path() == path).map(on_item);
    }
    if let Some(panel) = id
        .strip_prefix(crate::command_palette::OPEN_PANEL_PREFIX)
        .and_then(Panel::from_id)
    {
        return Some(on_panel(panel.id(), "editor.open"));
    }
    let runs_it = |item: &&MenuItem| {
        item.method == "editor.command" && item.params.get("run").and_then(Value::as_str) == Some(id)
    };
    if let Some(item) = MENU_ITEMS.iter().find(runs_it) {
        return Some(on_item(item));
    }
    let action = agent_parity::ACTIONS
        .iter()
        .find(|action| matches!(action.path, ActionPath::Command(run) if run == id))?;
    Some(Shown {
        what: Some(action.label_text()),
        route: action_route(action.id),
        keys: None,
    })
}

/// How the presenter shows a call: its caption, the control ids to walk and the keys that do the
/// same in `keymap`.
#[must_use]
pub fn resolve_with(method: &str, params: &Value, keymap: &CommandKeymap) -> Shown {
    Shown {
        keys: keys_of(method, params, keymap),
        ..resolve(method, params)
    }
}

/// [`resolve_with`] without the keys.
#[must_use]
pub fn resolve(method: &str, params: &Value) -> Shown {
    let text = |key: &str| params.get(key).and_then(Value::as_str);
    let dynamic = match method {
        "editor.command" => text("run").and_then(on_command),
        "editor.menu_invoke" => text("path")
            .and_then(|path| MENU_ITEMS.iter().find(|item| item.path() == path))
            .map(on_item),
        // Opening one panel is its View ▸ Panels row.
        "editor.layout_apply" => text("open")
            .filter(|id| Panel::from_id(id).is_some())
            .map(|id| on_panel(id, "editor.open")),
        _ => None,
    };
    if let Some(shown) = dynamic {
        return shown;
    }
    match route(method) {
        // A runtime method no editor control performs, or one an extension added: named as it is.
        None => Shown::default(),
        Some(Route::Background(caption)) => Shown {
            what: Some((*caption).to_owned()),
            route: Vec::new(),
            keys: None,
        },
        Some(Route::Ui { place, controls }) => {
            if let Place::Menu(title) = place {
                // The item whose parameters are the call's (Create ▸ Shape ▸ Cuboid).
                let exact = MENU_ITEMS
                    .iter()
                    .filter(|item| item.menu == *title && item.method == method)
                    .filter(|item| item_matches(item, params))
                    .max_by_key(|item| item.params.as_object().map_or(0, serde_json::Map::len))
                    .filter(|item| item.params.as_object().is_some_and(|set| !set.is_empty()));
                if let Some(item) = exact {
                    return on_item(item);
                }
            }
            let Some(control) = choose(method, params, controls) else {
                return Shown {
                    what: Some(caption(&place_title(*place), &method_text(method))),
                    route: place_route(*place),
                    keys: None,
                };
            };
            let route = match place {
                Place::Menu(_) => action_route(control),
                place => {
                    let mut route = place_route(*place);
                    route.push(control_id(*place, control));
                    route
                }
            };
            Shown {
                what: Some(caption(&place_title(*place), &control_title(control))),
                route,
                keys: None,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// What the editor draws, registered under the ids above
// ---------------------------------------------------------------------------------------------

/// Whether what `ctx` draws now is registered: the presenter is on and this is the main window. A
/// panel floating in its own OS window has its own coordinates, and the pointer is drawn in the
/// main window only.
pub(crate) fn collecting(ctx: &egui::Context) -> bool {
    regia_presenter::collecting(ctx) && ctx.viewport_id() == egui::ViewportId::ROOT
}

/// Registers the widget of the registered action `id`, also under the text it shows when one
/// action is drawn once per choice.
pub(crate) fn note_action(id: &str, text: &str, response: &egui::Response) {
    if !collecting(&response.ctx) {
        return;
    }
    register_response(id, response);
    if !text.is_empty() {
        register_response(&format!("{id}/{text}"), response);
    }
}

/// Registers the button of the menu or submenu `title`.
pub(crate) fn note_menu(title: &str, response: &egui::Response) {
    if collecting(&response.ctx) {
        register_response(&menu_id(title), response);
    }
}

/// Registers the View ▸ Panels row of `panel`.
pub(crate) fn note_row(panel: Panel, response: &egui::Response) {
    if collecting(&response.ctx) {
        register_response(&row_id(panel.id()), response);
    }
}

/// Registers the dock tab of `panel` while it is inside its tab bar. A crowded bar scrolls by its
/// own offset and ignores a request to scroll a tab into view, so a tab beyond its edge is left
/// out: the route then leads through the View ▸ Panels row, which brings the tab forward.
pub(crate) fn note_tab(panel: Panel, response: &egui::Response) {
    let shown = response.interact_rect.intersect(response.rect);
    if collecting(&response.ctx) && regia_presenter::shows_enough(response.rect, shown) {
        register_response(&tab_id(panel.id()), response);
    }
}

/// Registers the body of the dock panel `panel`, drawn in `ui`.
pub(crate) fn note_panel(panel: Panel, ui: &egui::Ui) {
    if collecting(ui.ctx()) {
        register_rect(
            ui.ctx(),
            &panel_id(panel.id()),
            ui.max_rect().intersect(ui.clip_rect()),
            ui.layer_id(),
            TargetKind::Panel,
        );
    }
}

fn node_rect(node: &Node) -> Option<egui::Rect> {
    let bounds = node.bounds()?;
    let rect = egui::Rect::from_min_max(
        egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
        egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
    );
    (rect.is_finite() && rect.is_positive()).then_some(rect)
}

/// Registers the controls of dock panels and windows by accessible name, from the frame's
/// accessibility tree: `<panel>/<name>` in a dock panel, `window:<opener>/<name>` in a tool window
/// and `window/<name>` elsewhere. A name two controls of one area share is left out, so the pointer
/// never rests on the wrong one. Does nothing while the presenter is off.
pub fn note_accessible(ctx: &egui::Context, update: &TreeUpdate) {
    if !collecting(ctx) {
        return;
    }
    let _span = tracing::trace_span!("presenter_accessible_names").entered();
    let nodes: HashMap<NodeId, &Node> = update.nodes.iter().map(|(id, node)| (*id, node)).collect();
    let panels: HashMap<String, &'static str> = crate::editor_layout::BUILT_IN_PANELS
        .iter()
        .map(|panel| (panel.display_title(), panel.id()))
        .collect();
    let windows: HashMap<String, &'static str> = WINDOWS
        .iter()
        .map(|(opener, key, english)| (crate::l10n::table_text(key, english), *opener))
        .collect();
    let Some(root) = update.tree.as_ref().map(|tree| tree.root) else {
        return;
    };
    // The area each node belongs to is the nearest pane or known window above it.
    let mut stack: Vec<(NodeId, usize)> = vec![(root, 0)];
    let mut areas: Vec<(String, egui::Rect)> = vec![("window".to_owned(), ctx.content_rect())];
    let mut seen = std::collections::HashSet::new();
    let mut found: HashMap<String, Option<(NodeId, egui::Rect, usize)>> = HashMap::new();
    while let Some((id, area)) = stack.pop() {
        let Some(node) = nodes.get(&id).copied().filter(|_| seen.insert(id)) else {
            continue;
        };
        let mut inside = area;
        let rect = node_rect(node);
        let name = node.label().unwrap_or_default();
        let opened = match node.role() {
            Role::Pane => panels.get(name).map(|id| (*id).to_owned()),
            Role::Window => windows.get(name).map(|opener| window_id(opener)),
            _ => None,
        };
        if let (Some(area_id), Some(rect)) = (opened, rect) {
            if node.role() == Role::Window {
                register_node(ctx, &area_id, id, rect, rect, TargetKind::Panel);
            }
            inside = areas.len();
            areas.push((area_id, rect));
        } else if crate::a11y_bridge::operable(node.role())
            && let Some(rect) = rect
        {
            let spoken = crate::a11y_bridge::os_name(node, |id| nodes.get(&id).copied());
            if !spoken.is_empty() {
                found
                    .entry(format!("{}/{spoken}", areas[area].0))
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some((id, rect, area)));
            }
        }
        stack.extend(node.children().iter().map(|child| (*child, inside)));
    }
    for (control, entry) in found {
        if let Some((node, rect, area)) = entry {
            register_node(ctx, &control, node, rect, areas[area].1, TargetKind::Control);
        }
    }
}

/// Registers one accessibility node, `rect` clipped to its `area`.
fn register_node(
    ctx: &egui::Context,
    id: &str,
    node: NodeId,
    rect: egui::Rect,
    area: egui::Rect,
    kind: TargetKind,
) {
    let shown = rect.intersect(area);
    let visible = regia_presenter::shows_enough(rect, shown);
    let rect = if visible { shown } else { rect };
    let layer = ctx
        .layer_id_at(rect.center())
        .unwrap_or_else(egui::LayerId::background);
    register_target(
        ctx,
        id,
        Target {
            rect,
            layer,
            kind,
            widget: Some(node),
            visible,
        },
    );
}

#[cfg(test)]
mod tests;
