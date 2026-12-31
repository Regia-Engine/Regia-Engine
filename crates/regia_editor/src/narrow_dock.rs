// SPDX-License-Identifier: MPL-2.0
//! A narrow main window shows its docked columns as one tab strip.
//!
//! Below [`COLLAPSE_BELOW`] points of dock width every tab of the main surface draws in a single
//! tab group; at [`RESTORE_AT`] or wider the columns come back. The gap between the two widths
//! keeps a window dragged across one edge from flipping every frame. The swap happens at draw
//! time only: the shell keeps the wide tree, so the saved layout and `editor.layout_get` never
//! see the strip. A panel the shell opens or brings forward while narrow becomes the strip's shown
//! tab. Tabs closed or opened while narrow are carried back into the wide tree, and
//! splits are refused while narrow because the strip has no columns to split into.

use egui_dock::{NodeIndex, TabIndex, Tree};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::shell::Panel;

/// A dock narrower than this (points) shows its columns as one tab strip.
pub const COLLAPSE_BELOW: f32 = 560.0;
/// A narrow dock at least this wide (points) gets its columns back.
pub const RESTORE_AT: f32 = 600.0;

/// What the main dock showed on the last frame, for `editor.dock_narrow`.
#[derive(Resource, Debug, Default, Clone)]
pub struct NarrowDock {
    narrow: bool,
    width: f32,
    groups: usize,
    tabs: Vec<Panel>,
    active: Option<Panel>,
}

impl NarrowDock {
    /// Whether the main dock drew as one tab strip on the last frame.
    #[must_use]
    pub fn is_narrow(&self) -> bool {
        self.narrow
    }

    /// The tab groups the main dock drew on the last frame (1 while narrow).
    #[must_use]
    pub fn groups(&self) -> usize {
        self.groups
    }
}

/// Whether a dock `width` points wide with `leaves` tab groups draws as one strip, given whether
/// it did last frame. A single group never needs the strip.
#[must_use]
pub fn should_be_narrow(was_narrow: bool, width: f32, leaves: usize) -> bool {
    if leaves < 2 {
        return false;
    }
    if was_narrow {
        width < RESTORE_AT
    } else {
        width < COLLAPSE_BELOW
    }
}

/// The tab groups of `tree`.
#[must_use]
pub fn leaf_count(tree: &Tree<Panel>) -> usize {
    tree.iter().filter(|node| node.is_leaf()).count()
}

/// Every tab of `tree`, group by group in node order (the outer columns first).
#[must_use]
pub fn tabs_in_order(tree: &Tree<Panel>) -> Vec<Panel> {
    tree.iter()
        .filter_map(|node| node.tabs())
        .flatten()
        .copied()
        .collect()
}

/// The active tab of the focused group, or of the first group when none is focused.
fn focused_active(tree: &Tree<Panel>) -> Option<Panel> {
    let node = tree
        .focused_leaf()
        .or_else(|| tree.iter().position(|node| node.is_leaf()).map(NodeIndex))?;
    let leaf = tree.leaf(node).ok()?;
    leaf.tabs().get(leaf.active.0).copied()
}

/// A tab `tree` shows in one of its groups that is not among `known`: a panel opened since.
fn newly_shown(tree: &Tree<Panel>, known: &[Panel]) -> Option<Panel> {
    tree.iter()
        .filter_map(|node| node.get_leaf())
        .filter_map(|leaf| leaf.tabs().get(leaf.active.0))
        .find(|tab| !known.contains(tab))
        .copied()
}

/// One tab group holding `tabs`, with `active` shown (the first tab when it is absent).
#[must_use]
pub fn strip(tabs: Vec<Panel>, active: Option<Panel>) -> Tree<Panel> {
    let index = active
        .and_then(|active| tabs.iter().position(|tab| *tab == active))
        .unwrap_or(0);
    let mut tree = Tree::new(tabs);
    if !tree.is_empty() {
        let _ = tree.set_active_tab(NodeIndex::root(), TabIndex(index));
        tree.set_focused_node(NodeIndex::root());
    }
    tree
}

/// Applies what happened in the strip to the wide tree: a tab missing from `after` is closed, and
/// a tab new in `after` opens in the focused group.
pub fn reconcile(wide: &mut Tree<Panel>, before: &[Panel], after: &[Panel]) {
    for tab in before.iter().filter(|tab| !after.contains(tab)) {
        if let Some(at) = wide.find_tab(tab) {
            let _ = wide.remove_tab(at);
        }
    }
    for tab in after.iter().filter(|tab| !before.contains(tab)) {
        if wide.find_tab(tab).is_none() {
            wide.push_to_focused_leaf(*tab);
        }
    }
}

/// Makes the tab the strip shows the wide tree's focused tab and gives its column the strip's
/// rectangle; the columns not drawn have none. The shell reads both from the wide tree: the
/// focused tab picks the shortcut scope, the rectangles the pane under the pointer.
fn carry_shown(wide: &mut Tree<Panel>, strip: &Tree<Panel>) {
    let shown = focused_active(strip);
    if let Some(shown) = shown
        && focused_active(wide) != Some(shown)
        && let Some((node, tab)) = wide.find_tab(&shown)
    {
        let _ = wide.set_active_tab(node, tab);
        wide.set_focused_node(node);
    }
    let strip_rect = strip
        .iter()
        .find_map(|node| node.get_leaf())
        .map_or(egui::Rect::NOTHING, |leaf| leaf.rect);
    for leaf in wide.iter_mut().filter_map(|node| node.get_leaf_mut()) {
        let drawn = shown.is_some_and(|shown| leaf.tabs().get(leaf.active.0) == Some(&shown));
        leaf.rect = if drawn { strip_rect } else { egui::Rect::NOTHING };
    }
}

/// The wide tree set aside while the strip draws.
#[derive(Debug)]
pub struct Swap {
    before: Vec<Panel>,
    wide: Tree<Panel>,
}

fn store(world: &mut World, state: NarrowDock) {
    match world.get_resource_mut::<NarrowDock>() {
        Some(mut slot) => *slot = state,
        None => world.insert_resource(state),
    }
}

/// Before the main dock draws `tree` in a `width`-point area: swaps in the strip when the dock is
/// narrow and returns the wide tree to give back to [`end`]. `asked` is the panel the shell brought
/// forward since the last frame: the strip shows it, as the wide tree's active tabs cannot say
/// which of several columns was meant.
pub fn begin(world: &mut World, tree: &mut Tree<Panel>, width: f32, asked: Option<Panel>) -> Option<Swap> {
    let _span = tracing::trace_span!("narrow_dock_begin").entered();
    let mut state = world.get_resource::<NarrowDock>().cloned().unwrap_or_default();
    let leaves = leaf_count(tree);
    let narrow = should_be_narrow(state.narrow, width, leaves);
    let tabs = tabs_in_order(tree);
    state.narrow = narrow;
    state.width = width;
    if !narrow {
        state.groups = leaves;
        state.active = focused_active(tree);
        state.tabs = tabs;
        store(world, state);
        return None;
    }
    // The strip shows the panel asked for, else one opened since the last frame, else the tab it
    // showed last, else what the focused column shows.
    let opened = if state.tabs.is_empty() {
        None
    } else {
        newly_shown(tree, &state.tabs)
    };
    let active = asked
        .filter(|asked| tabs.contains(asked))
        .or(opened)
        .or(state.active.filter(|active| tabs.contains(active)))
        .or_else(|| focused_active(tree));
    let wide = std::mem::replace(tree, strip(tabs.clone(), active));
    state.groups = 1;
    state.active = active;
    state.tabs = tabs.clone();
    store(world, state);
    Some(Swap { before: tabs, wide })
}

/// After the main dock drew: puts the wide tree back into `tree` with the strip's closes and opens
/// applied and the strip's shown tab focused, and remembers that tab.
pub fn end(world: &mut World, tree: &mut Tree<Panel>, swap: Swap) {
    let _span = tracing::trace_span!("narrow_dock_end").entered();
    let strip = std::mem::replace(tree, swap.wide);
    let after = tabs_in_order(&strip);
    reconcile(tree, &swap.before, &after);
    carry_shown(tree, &strip);
    let active = focused_active(&strip);
    if let Some(mut state) = world.get_resource_mut::<NarrowDock>() {
        state.active = active;
        state.tabs = after;
    }
}

/// `editor.dock_narrow`: whether the main dock draws as one tab strip and what it shows.
fn editor_dock_narrow(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let state = world.get_resource::<NarrowDock>().cloned().unwrap_or_default();
    Ok(json!({
        "narrow": state.narrow,
        "width": state.width,
        "collapse_below": COLLAPSE_BELOW,
        "restore_at": RESTORE_AT,
        "groups": state.groups,
        "tabs": state.tabs.iter().map(|tab| tab.id()).collect::<Vec<_>>(),
        "active": state.active.map(Panel::id),
    }))
}

/// The narrow-dock agent method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.dock_narrow",
            tool: "dock_narrow",
            description: "Whether the main window is narrow enough that its docked columns draw as \
                          one tab strip (below collapse_below points; columns return at restore_at), \
                          the tab groups drawn, the panel ids in the strip and the shown one. The \
                          saved layout keeps its columns either way.",
            params: &[],
            result: "{ narrow, width, collapse_below, restore_at, groups, tabs, active }",
            mutating: false,
            permission: Permission::Read,
        },
        editor_dock_narrow as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns() -> Tree<Panel> {
        let mut tree = Tree::new(vec![Panel::Viewport, Panel::Content]);
        let [_, right] = tree.split_right(NodeIndex::root(), 0.7, vec![Panel::Inspector]);
        let _ = tree.split_above(right, 0.5, vec![Panel::Outliner]);
        tree
    }

    #[test]
    fn the_strip_appears_below_the_collapse_width_and_leaves_at_the_restore_width() {
        assert!(!should_be_narrow(false, COLLAPSE_BELOW + 10.0, 3));
        assert!(should_be_narrow(false, COLLAPSE_BELOW - 1.0, 3));
        // Between the two widths the dock keeps what it had.
        let between = (COLLAPSE_BELOW + RESTORE_AT) / 2.0;
        assert!(should_be_narrow(true, between, 3));
        assert!(!should_be_narrow(false, between, 3));
        assert!(!should_be_narrow(true, RESTORE_AT, 3));
        // One group has nothing to fold.
        assert!(!should_be_narrow(false, 100.0, 1));
    }

    #[test]
    fn the_wide_tree_survives_the_strip_and_takes_its_closes_and_opens() {
        let mut world = World::new();
        let mut tree = columns();
        let groups = leaf_count(&tree);
        assert_eq!(groups, 3);
        let swap = begin(&mut world, &mut tree, 400.0, None).expect("narrow");
        assert_eq!(leaf_count(&tree), 1);
        assert_eq!(tree.num_tabs(), 4);
        // The strip closes the Content Browser and opens the Output Log.
        let at = tree.find_tab(&Panel::Content).expect("content in the strip");
        let _ = tree.remove_tab(at);
        tree.push_to_focused_leaf(Panel::OutputLog);
        end(&mut world, &mut tree, swap);
        assert_eq!(leaf_count(&tree), groups, "the columns are kept");
        assert!(tree.find_tab(&Panel::Content).is_none());
        assert!(tree.find_tab(&Panel::OutputLog).is_some());
        assert!(world.resource::<NarrowDock>().is_narrow());
        assert!(begin(&mut world, &mut tree, 1200.0, None).is_none());
        assert!(!world.resource::<NarrowDock>().is_narrow());
        assert_eq!(world.resource::<NarrowDock>().groups(), groups);
    }

    #[test]
    fn the_strip_opens_on_the_focused_columns_tab() {
        let mut tree = columns();
        let inspector = tree.find_tab(&Panel::Inspector).expect("inspector");
        tree.set_focused_node(inspector.0);
        let shown = strip(tabs_in_order(&tree), focused_active(&tree));
        assert_eq!(focused_active(&shown), Some(Panel::Inspector));
    }

    /// The shell reads the wide tree for the shortcut scope and the pane under the pointer, so
    /// after a narrow frame it must say what the strip showed and where.
    #[test]
    fn the_tab_shown_in_the_strip_is_the_wide_trees_focused_tab_and_the_only_one_with_a_rectangle() {
        let mut world = World::new();
        let mut tree = columns();
        let wide_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 300.0));
        for leaf in tree.iter_mut().filter_map(|node| node.get_leaf_mut()) {
            leaf.rect = wide_rect;
        }
        let swap = begin(&mut world, &mut tree, 400.0, None).expect("narrow");
        let strip_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 700.0));
        let (node, tab) = tree.find_tab(&Panel::Inspector).expect("inspector in the strip");
        let _ = tree.set_active_tab(node, tab);
        for leaf in tree.iter_mut().filter_map(|node| node.get_leaf_mut()) {
            leaf.rect = strip_rect;
        }
        end(&mut world, &mut tree, swap);
        assert_eq!(leaf_count(&tree), 3);
        assert_eq!(focused_active(&tree), Some(Panel::Inspector));
        let drawn: Vec<_> = tree
            .iter()
            .filter_map(|node| node.get_leaf())
            .filter(|leaf| leaf.rect.is_finite())
            .map(|leaf| (leaf.tabs()[leaf.active.0], leaf.rect))
            .collect();
        assert_eq!(drawn, [(Panel::Inspector, strip_rect)]);
    }
}
