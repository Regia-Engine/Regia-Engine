// SPDX-License-Identifier: MPL-2.0
//! The behavior tree editor (`docs/specs/22-tier2.md` § T2.2, ADR-2408): a panel over `.bt.ron`
//! with a node palette (the node kinds plus the registered leaf tasks), add, remove, connect and
//! reorder, parameter editing, inline validation errors, undo and, while the game plays, a live
//! status and running highlight per node.
//!
//! State lives in the [`BtEditor`] world resource so the panel and the agent protocol
//! (`editor.bt_*`, [`agent`]) edit the same document. Every document edit is a [`BtEdit`]
//! snapshot command on the editor's shared [`UndoStack`], so `editor.undo` and Ctrl+Z revert tree
//! edits in order with level edits. The structural operations and the validator live in
//! `regia_ai::bt_edit` and are shared with the `ai.bt_*` file methods.

pub mod agent;
pub(crate) mod autosave;
mod canvas;
mod clipboard;
mod keys;
pub mod panel;

use std::path::{Path, PathBuf};

use regia_ai::bt_edit::{self, BtIssue, BtOp};
use regia_ai::{BehaviorTree, BehaviorTreeDef, BtDebugger, BtStatus, BtTaskRegistry};
use regia_ecs::prelude::*;

use crate::atomic_write::{CheckedSaveError, DiskBase, save_checked};
use crate::command::{EditorCommand, UndoStack};
use crate::pie::PieSession;

/// A copy of a watched tree's live state in the play world (see [`pump`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveView {
    /// The agent entity (bits) in the play world.
    pub entity: u64,
    /// Ticks recorded since the watch began.
    pub ticks: u64,
    /// The root's status from the latest tick.
    pub last_status: BtStatus,
    /// Each node's status, parallel to the running tree's definition.
    pub node_status: Vec<BtStatus>,
    /// The recorded tick on which each node's status last changed.
    pub changed_at: Vec<u64>,
    /// The running tree's definition equals the open document (so indices line up).
    pub matches_document: bool,
}

/// The behavior tree editor's world resource.
#[derive(Resource, Default)]
pub struct BtEditor {
    /// The file the tree saves to (`None` for a new tree not saved yet).
    pub path: Option<PathBuf>,
    /// The document.
    pub doc: BehaviorTreeDef,
    /// The document as last opened or saved (`None`: never saved).
    saved: Option<BehaviorTreeDef>,
    /// The file's bytes as last read or written here: a save refuses to replace any others.
    disk: Option<DiskBase>,
    /// Bumped by every document change.
    pub revision: u64,
    /// Which document is open: undo entries of another document do nothing.
    session: u64,
    /// Last action's status line.
    pub toast: String,
    /// The selected node.
    pub selected: Option<usize>,
    /// Agents with a tree in the play world (entity bits), refreshed by [`pump`].
    pub agents: Vec<u64>,
    /// The agent whose live state to show (entity bits). `None`: the first one.
    pub watch: Option<u64>,
    /// The watched tree's live state while the game plays.
    pub live: Option<LiveView>,
    /// The watched tree's recent ticks (node statuses per tick) for stepping back through them,
    /// jumping to a node's changes and breaking on a node starting or finishing (view state, off
    /// the undo stack).
    pub history: crate::ai_history::TickHistory<BtStatus>,
    /// Panel state (text fields, discard warning).
    pub ui: panel::PanelState,
    canvas: canvas::Cache,
    key_catalog: keys::KeyCatalog,
}

impl BtEditor {
    /// The open document's identity in the undo history ([`crate::command::HistoryScope`]).
    pub(crate) fn history_session(&self) -> u64 {
        self.session
    }

    /// Whether the document differs from the file.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.doc)
    }

    /// Whether a tree is open (opened, or started with [`Self::new_tree`]).
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.path.is_some() || self.saved.is_some() || self.revision > 0
    }

    /// Whether opening or starting another tree would lose work.
    #[must_use]
    pub fn has_unsaved_work(&self) -> bool {
        self.is_open() && self.dirty() && (self.saved.is_some() || !self.doc.nodes.is_empty())
    }

    /// Starts a new, empty tree (saved to `path` later).
    pub fn new_tree(&mut self, path: Option<PathBuf>) {
        self.doc = BehaviorTreeDef::default();
        self.disk = path.as_deref().and_then(|path| DiskBase::read(path).ok());
        self.path = path;
        self.saved = None;
        self.session = crate::graph_kit::tabs::new_session();
        self.key_catalog = keys::KeyCatalog::default();
        self.ui.reset_document_state();
        self.revision += 1;
        self.selected = None;
        self.toast = "new tree".into();
    }

    /// Opens a `.bt.ron`.
    ///
    /// # Errors
    ///
    /// The file cannot be read or parsed.
    pub fn open(&mut self, path: &Path) -> Result<(), String> {
        let text = regia_agent::confined_fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let doc = bt_edit::parse_bt_ron(&text).map_err(|e| format!("cannot load {}: {e}", path.display()))?;
        self.doc = doc;
        self.saved = Some(self.doc.clone());
        self.disk = Some(DiskBase::new(path, text.into_bytes()));
        self.path = Some(path.to_path_buf());
        self.session = crate::graph_kit::tabs::new_session();
        self.key_catalog = keys::KeyCatalog::default();
        self.ui.reset_document_state();
        self.revision += 1;
        self.selected = None;
        self.toast = format!("opened {}", path.display());
        Ok(())
    }

    /// Saves the canonical text to `path` (or the open path), atomically. A tree with errors is
    /// saved too (the toast says so). Returns the path.
    ///
    /// # Errors
    ///
    /// No path, a path that is not a `.bt.ron`, the open file changed on disk since it was opened
    /// or saved here, a lock another user holds on it, or a failed write.
    pub fn save(&mut self, path: Option<&Path>, valid: bool) -> Result<PathBuf, String> {
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| self.path.clone())
            .ok_or_else(|| "no tree path: pass one to save as".to_string())?;
        if !path.to_string_lossy().ends_with(".bt.ron") {
            return Err(format!("{} is not a .bt.ron path", path.display()));
        }
        let text = bt_edit::to_canonical_ron(&self.doc)?;
        let written = save_checked(&path, self.disk.as_ref(), Some(text.as_bytes()), false).map_err(|e| match e {
            CheckedSaveError::Conflict { path } => format!(
                "{} changed on disk since it was opened or saved; nothing was written: open it again or save to \
                 another path",
                path.display()
            ),
            e => e.to_string(),
        })?;
        self.disk = Some(written.base);
        self.path = Some(path.clone());
        self.saved = Some(self.doc.clone());
        self.toast = if valid {
            format!("saved {}", path.display())
        } else {
            format!("saved {} (it does not compile yet)", path.display())
        };
        Ok(path)
    }
}

/// Every problem of the open tree, with leaf tasks checked against the world's registry when it
/// has any task registered.
#[must_use]
pub fn diagnose(world: &World) -> Vec<BtIssue> {
    let registry = world.get_resource::<BtTaskRegistry>().filter(|r| !r.is_empty());
    let doc = world
        .get_resource::<BtEditor>()
        .map(|e| &e.doc)
        .cloned()
        .unwrap_or_default();
    bt_edit::validate(&doc, registry)
}

/// The registered leaf task paths (the palette's leaf list).
#[must_use]
pub fn palette_tasks(world: &World) -> Vec<String> {
    world
        .get_resource::<BtTaskRegistry>()
        .map(|r| r.task_paths().map(str::to_string).collect())
        .unwrap_or_default()
}

/// The editor's project root, if a project is open.
#[must_use]
pub fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

/// Resolves a user path: absolute as given, otherwise under the project root.
#[must_use]
pub fn resolve_path(world: &World, path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    match project_root(world) {
        Some(root) if !p.is_absolute() => root.join(p),
        _ => p,
    }
}

/// A snapshot edit of the document on the shared undo stack. It belongs to the document it was
/// made in: once another tree is open it does nothing.
pub struct BtEdit {
    label: String,
    merge_key: Option<String>,
    session: u64,
    before: BehaviorTreeDef,
    after: BehaviorTreeDef,
    layout_before: ClipboardLayout,
    layout_after: ClipboardLayout,
}

type ClipboardLayout = std::collections::BTreeMap<usize, [f32; 2]>;

impl BtEdit {
    fn set(world: &mut World, session: u64, doc: &BehaviorTreeDef, layout: &ClipboardLayout) {
        if !crate::graph_kit::tabs::update::<BtEditor>(world, session, |editor| {
            editor.doc = doc.clone();
            editor.revision += 1;
            let count = editor.doc.nodes.len();
            if editor.selected.is_some_and(|s| s >= count) {
                editor.selected = None;
            }
            editor.ui.clipboard_layout.clone_from(layout);
            editor.ui.clipboard_selection.clear();
        }) && let Some(mut editor) = world.get_resource_mut::<BtEditor>()
        {
            editor.toast = "that undo step belongs to a tree that is no longer open".into();
        }
    }
}

impl EditorCommand for BtEdit {
    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::session(
            crate::command::scope::BEHAVIOR_TREE,
            self.session,
        )]
    }
    fn apply(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.after, &self.layout_after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.before, &self.layout_before);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<BtEdit>() else {
            return false;
        };
        if self.merge_key.is_some() && self.merge_key == next.merge_key && self.session == next.session {
            self.layout_after.clone_from(&next.layout_after);
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn description(&self) -> String {
        format!("Behavior tree: {}", self.label)
    }
}

/// Applies `ops` to a copy of the document as one undo step (merged with the previous step when
/// both carry the same `merge_key`, e.g. typing in one field). Returns the index each op created.
/// On error, or when nothing changed, the document and the stack stay.
///
/// # Errors
///
/// The first operation that does not fit the tree: its position, code and message.
pub fn edit(
    world: &mut World,
    label: &str,
    merge_key: Option<String>,
    ops: &[BtOp],
) -> Result<Vec<Option<usize>>, bt_edit::BtBatchError> {
    let (before, layout_before, session) = {
        let editor = world.get_resource_or_insert_with(BtEditor::default);
        (
            editor.doc.clone(),
            editor.ui.clipboard_layout.clone(),
            editor.session,
        )
    };
    let mut after = before.clone();
    let created = bt_edit::apply_ops(&mut after, ops)?;
    if after == before {
        return Ok(created);
    }
    let layout_after = if ops.iter().any(|op| matches!(op, BtOp::RemoveNode { .. })) {
        ClipboardLayout::new()
    } else {
        layout_before.clone()
    };
    let mut command = BtEdit {
        label: label.to_string(),
        merge_key,
        session,
        before,
        after,
        layout_before,
        layout_after,
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
    Ok(created)
}

fn commit_clipboard(world: &mut World, label: &str, after: BehaviorTreeDef, layout_after: ClipboardLayout) {
    let editor = world.resource::<BtEditor>();
    let mut command = BtEdit {
        label: label.to_owned(),
        merge_key: None,
        session: editor.session,
        before: editor.doc.clone(),
        after,
        layout_before: editor.ui.clipboard_layout.clone(),
        layout_after,
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
}

/// Editor-loop hook, once per frame: while the game plays, finds the agents with a behavior tree
/// in the play world, attaches the read-only debugger to the watched one and copies its snapshot
/// into [`BtEditor::live`]; with no play session it clears them. Does nothing until the editor
/// resource exists (the panel was opened).
pub fn pump(edit: &mut World, session: Option<&mut PieSession>) {
    pump_world(edit, session.map(|s| s.app.world_mut()));
}

/// [`pump`] against any play world (the headless tests drive one directly).
pub fn pump_world(edit: &mut World, play: Option<&mut World>) {
    let Some(mut editor) = edit.get_resource_mut::<BtEditor>() else {
        return;
    };
    let Some(play) = play else {
        editor.agents.clear();
        editor.live = None;
        editor.history.go_live();
        return;
    };
    let _span = tracing::debug_span!(target: "regia_editor", "bt_editor_pump").entered();
    let mut agents: Vec<u64> = {
        let mut query = play.query::<(Entity, &BehaviorTree)>();
        query.iter(play).map(|(e, _)| e.to_bits()).collect()
    };
    agents.sort_unstable();
    let watch = editor
        .watch
        .filter(|w| agents.contains(w))
        .or_else(|| agents.first().copied());
    editor.agents = agents;
    let Some(bits) = watch else {
        editor.live = None;
        return;
    };
    let Some(entity) = Entity::try_from_bits(bits) else {
        editor.live = None;
        return;
    };
    BtDebugger::attach(play, entity);
    let running = play.get::<BehaviorTree>(entity).map(|t| t.def.clone());
    let snapshot = play.resource::<BtDebugger>().snapshot(entity).cloned();
    editor.live = match (running, snapshot) {
        (Some(def), Some(snap)) => Some(LiveView {
            entity: bits,
            ticks: snap.ticks,
            last_status: snap.last_status,
            node_status: snap.node_status,
            changed_at: snap.changed_at,
            matches_document: def == editor.doc,
        }),
        _ => None,
    };
    let hit = record_history(&mut editor);
    if hit.is_some() {
        edit.get_resource_or_insert_with::<crate::pie::PieRequests>(Default::default)
            .push(crate::pie::PieRequest::Pause);
    }
}

/// Records the live view's tick into [`BtEditor::history`]; a node counts as active while it is
/// running. Returns the breakpoint that fired, if any.
fn record_history(editor: &mut BtEditor) -> Option<crate::ai_history::BreakHit> {
    let live = editor.live.take()?;
    if live.ticks == 0 {
        editor.live = Some(live);
        return None;
    }
    // The node count is the layout key: a resized tree starts a new ring, and breakpoints past
    // the new length are dropped. The status slice already lives on the live view, so a repeated
    // editor frame of the same tick does not allocate.
    let nodes = live.node_status.len();
    editor.history.retain_breaks_below(nodes);
    let hit = editor
        .history
        .record(live.entity, nodes as u64, live.ticks, &live.node_status, |s| {
            *s == BtStatus::Running
        });
    editor.live = Some(live);
    hit
}

/// The node statuses the outline shows: the pinned history frame while stepping through history,
/// else the live statuses when the running tree is the open document.
#[must_use]
pub fn shown_statuses(editor: &BtEditor) -> Option<&[BtStatus]> {
    statuses_shown(editor.live.as_ref(), &editor.history)
}

/// [`shown_statuses`] from the two fields it reads, so a caller holding a borrow of another
/// field (the canvas projection) can still ask.
#[must_use]
pub(crate) fn statuses_shown<'a>(
    live: Option<&'a LiveView>,
    history: &'a crate::ai_history::TickHistory<BtStatus>,
) -> Option<&'a [BtStatus]> {
    let live = live.filter(|l| l.matches_document)?;
    Some(crate::ai_history::pinned_nodes(history).unwrap_or(&live.node_status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ai::DefKind;

    fn add(kind: DefKind, parent: Option<usize>) -> BtOp {
        BtOp::AddNode {
            kind,
            name: None,
            parent,
            index: None,
            task: None,
            key: None,
            seconds: None,
            times: None,
            policy: None,
            abort: None,
            op: None,
            value_kind: None,
            literal: None,
            literal_hi: None,
            rhs_key: None,
        }
    }

    /// Runs two ticks, succeeds on the third, and repeats.
    #[derive(Default)]
    struct Pulse(u32);

    impl regia_ai::BtTask for Pulse {
        fn tick(&mut self, _ctx: &mut regia_ai::BtContext<'_>) -> BtStatus {
            self.0 += 1;
            if self.0.is_multiple_of(3) {
                BtStatus::Success
            } else {
                BtStatus::Running
            }
        }
    }

    impl regia_ai::BtTaskRegistration for Pulse {
        fn construct() -> Box<dyn regia_ai::BtTask> {
            Box::new(Pulse::default())
        }
        fn task_type_path() -> &'static str {
            "editor_test::Pulse"
        }
    }

    fn call(world: &mut World, method: &str, params: serde_json::Value) -> serde_json::Value {
        let (_, handler) = agent::methods()
            .into_iter()
            .find(|(s, _)| s.name == method)
            .unwrap_or_else(|| panic!("no method {method}"));
        handler(world, &params).unwrap_or_else(|e| panic!("{method}: {e:?}"))
    }

    fn pause_requested(edit: &World) -> bool {
        edit.get_resource::<crate::pie::PieRequests>()
            .is_some_and(|r| r.queue.contains(&crate::pie::PieRequest::Pause))
    }

    #[test]
    fn prf_17_bt_history_steps_back_jumps_to_changes_and_breaks_on_exit() {
        let mut registry = BtTaskRegistry::default();
        registry.register::<Pulse>();
        let mut builder = regia_ai::BehaviorTreeBuilder::new();
        let leaf = builder.leaf("pulse", "editor_test::Pulse");
        let root = builder.sequence("seq", vec![leaf]);
        let def = builder.build(root);
        let tree = BehaviorTree::compile(&def, &registry).expect("compiles");
        let mut play = regia_app::prelude::App::new();
        play.add_plugins((regia_app::prelude::MinimalPlugins, regia_ai::AiPlugin));
        regia_app::enable_fixed_step(&mut play, 60.0);
        play.world_mut().spawn(tree);
        let mut edit_w = World::new();
        edit_w.insert_resource(UndoStack::new());
        edit_w.get_resource_or_insert_with(BtEditor::default).doc = def;
        for _ in 0..12 {
            play.update();
            pump_world(&mut edit_w, Some(play.world_mut()));
        }
        let state = call(
            &mut edit_w,
            "editor.bt_history",
            serde_json::json!({ "node": leaf }),
        );
        assert!(
            state["frames"].as_u64().unwrap_or(0) >= 6,
            "ticks recorded: {state}"
        );
        assert_eq!(state["live"], true);
        let changes: Vec<u64> = serde_json::from_value(state["node_changes"].clone()).expect("ticks");
        assert!(changes.len() >= 2, "the leaf finished and restarted: {state}");
        // Step back one tick: the outline shows that tick's statuses, not the live ones.
        let newest = state["newest_tick"].as_u64().expect("newest");
        let back = call(
            &mut edit_w,
            "editor.bt_history_control",
            serde_json::json!({ "step": -1 }),
        );
        assert_eq!(back["live"], false);
        let shown_tick = back["moved_to"].as_u64().expect("moved");
        assert!(shown_tick < newest);
        {
            let editor = edit_w.resource::<BtEditor>();
            let frame = editor.history.view().expect("a frame").clone();
            assert_eq!(frame.tick, shown_tick);
            assert_eq!(shown_statuses(editor), Some(frame.nodes.as_slice()));
        }
        // Jump to the leaf's previous change: the frame where its status flipped.
        let jumped = call(
            &mut edit_w,
            "editor.bt_history_control",
            serde_json::json!({ "change": "previous", "node": leaf }),
        );
        let at = jumped["moved_to"].as_u64().expect("a change");
        assert!(changes.contains(&at) && at < shown_tick, "{jumped}");
        // Break when the leaf finishes: play is asked to pause on that tick and the cursor pins it.
        call(
            &mut edit_w,
            "editor.bt_history_control",
            serde_json::json!({ "break": "exit", "node": leaf }),
        );
        call(
            &mut edit_w,
            "editor.bt_history_control",
            serde_json::json!({ "live": true }),
        );
        assert!(!pause_requested(&edit_w));
        for _ in 0..6 {
            play.update();
            pump_world(&mut edit_w, Some(play.world_mut()));
            if pause_requested(&edit_w) {
                break;
            }
        }
        assert!(
            pause_requested(&edit_w),
            "the exit breakpoint asked play to pause"
        );
        let state = call(&mut edit_w, "editor.bt_history", serde_json::json!({}));
        assert_eq!(state["last_hit"]["edge"], "exit");
        assert_eq!(state["last_hit"]["node"], leaf);
        assert_eq!(state["cursor"], state["last_hit"]["tick"]);
        assert_eq!(state["shown"]["statuses"][leaf], "success");
        // Bad controls name their reason.
        let (_, handler) = agent::methods()
            .into_iter()
            .find(|(s, _)| s.name == "editor.bt_history_control")
            .expect("method");
        let reason = |params: serde_json::Value, world: &mut World| {
            handler(world, &params)
                .expect_err("refused")
                .data
                .and_then(|d| d["reason"].as_str().map(str::to_owned))
                .unwrap_or_default()
        };
        assert_eq!(reason(serde_json::json!({}), &mut edit_w), "bad_params");
        assert_eq!(
            reason(serde_json::json!({ "step": 1, "live": true }), &mut edit_w),
            "bad_params"
        );
        assert_eq!(
            reason(serde_json::json!({ "break": "enter", "node": 99 }), &mut edit_w),
            "bad_node"
        );
        assert_eq!(
            reason(serde_json::json!({ "break": "sideways", "node": 0 }), &mut edit_w),
            "bad_edge"
        );
    }

    #[test]
    fn edits_undo_redo_through_the_shared_stack() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(BtEditor::default)
            .new_tree(None);
        edit(&mut world, "add root", None, &[add(DefKind::Selector, None)]).expect("adds");
        edit(&mut world, "add child", None, &[add(DefKind::Sequence, Some(0))]).expect("adds");
        assert_eq!(world.resource::<BtEditor>().doc.nodes.len(), 2);
        crate::command::undo_world(&mut world);
        assert_eq!(world.resource::<BtEditor>().doc.nodes.len(), 1);
        crate::command::undo_world(&mut world);
        assert!(world.resource::<BtEditor>().doc.nodes.is_empty());
        crate::command::redo_world(&mut world);
        crate::command::redo_world(&mut world);
        assert_eq!(world.resource::<BtEditor>().doc.nodes.len(), 2);
    }

    #[test]
    fn a_refused_batch_adds_no_undo_step() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(BtEditor::default)
            .new_tree(None);
        let err = edit(&mut world, "bad", None, &[add(DefKind::Leaf, Some(3))]).expect_err("refused");
        assert_eq!(err.error.code, "bad_node");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    }

    #[test]
    fn behavior_tree_canvas_keeps_declarations_with_their_tab_during_global_undo() {
        use crate::graph_kit::tabs::{self, Action};

        let mut world = World::new();
        let mut first = BtEditor::default();
        first.new_tree(None);
        let first_id = first.session;
        first
            .key_catalog
            .replace(vec!["alert".into()])
            .expect("declare key");
        world.insert_resource(first);
        edit(
            &mut world,
            "add condition",
            None,
            &[add(DefKind::Condition, None)],
        )
        .expect("add condition");
        keys::set_key(&mut world, 0, keys::KeyField::Key, "alert").expect("choose key");

        tabs::run::<BtEditor>(&mut world, Action::New).expect("open second tab");
        assert!(world.resource::<BtEditor>().key_catalog.names().is_empty());
        world
            .resource_mut::<BtEditor>()
            .key_catalog
            .replace(vec!["ready".into()])
            .expect("declare second key");
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(world.resource::<BtEditor>().key_catalog.names(), ["ready"]);

        tabs::run::<BtEditor>(&mut world, Action::Switch(first_id)).expect("switch to first tab");
        let editor = world.resource::<BtEditor>();
        assert_eq!(editor.key_catalog.names(), ["alert"]);
        assert!(editor.doc.nodes[0].key.is_empty());
    }

    #[test]
    fn same_key_edits_merge_into_one_step_and_an_old_session_does_nothing() {
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(BtEditor::default)
            .new_tree(None);
        edit(&mut world, "add", None, &[add(DefKind::Cooldown, None)]).expect("adds");
        let set = |s: f32| BtOp::SetNode {
            node: 0,
            name: None,
            kind: None,
            key: None,
            seconds: Some(s),
            times: None,
            clear_times: false,
            task: None,
            policy: None,
            abort: None,
            op: None,
            value_kind: None,
            literal: None,
            literal_hi: None,
            clear_literal: false,
            clear_literal_hi: false,
            rhs_key: None,
        };
        for s in [1.0, 1.5, 2.0] {
            edit(&mut world, "seconds", Some("sec:0".into()), &[set(s)]).expect("sets");
        }
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            2,
            "three drags, one step"
        );
        world.resource_mut::<BtEditor>().new_tree(None);
        crate::command::undo_world(&mut world);
        assert!(
            world.resource::<BtEditor>().doc.nodes.is_empty(),
            "the old tree's undo is ignored"
        );
    }

    #[test]
    fn save_writes_canonical_text_and_open_reads_it_back() {
        let dir = regia_test_utils::unique_temp_dir("bt-editor-save");
        let path = dir.join("ai").join("guard.bt.ron");
        let mut world = World::new();
        world.insert_resource(UndoStack::new());
        world
            .get_resource_or_insert_with(BtEditor::default)
            .new_tree(Some(path.clone()));
        edit(
            &mut world,
            "build",
            None,
            &[
                add(DefKind::Selector, None),
                add(DefKind::Sequence, Some(0)),
                add(DefKind::Sequence, Some(0)),
            ],
        )
        .expect("builds");
        let saved_doc = world.resource::<BtEditor>().doc.clone();
        assert!(world.resource::<BtEditor>().dirty());
        world.resource_mut::<BtEditor>().save(None, true).expect("saves");
        assert!(!world.resource::<BtEditor>().dirty());
        let mut reopened = BtEditor::default();
        reopened.open(&path).expect("opens");
        assert_eq!(reopened.doc, saved_doc);
        let err = reopened
            .save(Some(&dir.join("x.ron")), true)
            .expect_err("wrong extension");
        assert!(err.contains(".bt.ron"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A link planted beside the tree is never written through.
    #[cfg(unix)]
    #[test]
    fn save_does_not_write_through_a_link_beside_the_tree() {
        let dir = regia_test_utils::unique_temp_dir("bt-editor-link");
        let outside = regia_test_utils::unique_temp_dir("bt-editor-link-outside");
        let victim = outside.join("victim.txt");
        std::fs::write(&victim, "keep").expect("victim");
        std::os::unix::fs::symlink(&victim, dir.join("guard.bt.ron.new")).expect("link");
        let path = dir.join("guard.bt.ron");
        let mut editor = BtEditor::default();
        editor.new_tree(Some(path.clone()));
        editor.save(None, true).expect("saves");
        assert_eq!(std::fs::read_to_string(&victim).expect("victim"), "keep");
        let meta = std::fs::symlink_metadata(&path).expect("tree");
        assert!(meta.file_type().is_file(), "{meta:?}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn save_refuses_a_tree_another_user_locked() {
        let dir = regia_test_utils::unique_temp_dir("bt-editor-locked");
        let path = dir.join("guard.bt.ron");
        let mut editor = BtEditor::default();
        editor.new_tree(Some(path.clone()));
        let locks = [("guard.bt.ron".to_string(), "someone".to_string())];
        crate::atomic_write::set_locked_by_others(&dir, locks.into());
        let err = editor.save(None, true).expect_err("locked");
        crate::atomic_write::set_locked_by_others(&dir, Default::default());
        assert!(err.contains("locked_by_other"), "{err}");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_refuses_a_file_that_changed_on_disk_since_it_was_opened() {
        let dir = regia_test_utils::unique_temp_dir("bt-editor-changed");
        let path = dir.join("guard.bt.ron");
        let mut editor = BtEditor::default();
        editor.new_tree(Some(path.clone()));
        editor.save(None, true).expect("saves");
        editor.save(None, true).expect("saves over its own file");
        editor.open(&path).expect("opens");
        std::fs::write(&path, "external").expect("external edit");
        let err = editor.save(None, true).expect_err("changed on disk");
        assert!(err.contains("changed on disk"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).expect("disk"), "external");
        let copy = dir.join("copy.bt.ron");
        editor.save(Some(&copy), true).expect("save as another path");
        assert!(copy.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
