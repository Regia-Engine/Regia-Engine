// SPDX-License-Identifier: MPL-2.0
//! Undo in the focused document's own history (`docs/specs/19-editor.md` § 1, ADR-16776).
//!
//! The [`UndoStack`] holds every edit of the project in one list. Each command names the
//! histories it belongs to ([`EditorCommand::scopes`]); while a document editor (a graph, a
//! sequence, a camera asset) has the focus, undo and redo step the newest entry of that document,
//! also when edits of other documents are on top of it. In every other panel they step the newest
//! entry of the whole list.
//!
//! Stepping an entry from the middle is safe because a document edit restores only its own
//! document, and entries of one document never pass each other.

use std::collections::HashMap;
use std::path::Path;

use regia_ecs::prelude::{Entity, World};

use super::guard::{bookkeeping, step_command};
use super::{EditorCommand, Entry, HistoryDirection, StepFailure, UndoStack, resolve_entity};
use crate::shell::Panel;

/// A history a command belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum HistoryScope {
    /// The scene and the project: stepped in the order the edits were made.
    Project,
    /// One document of a document editor.
    Document {
        /// The editor's kind of document (`behavior_tree`, `sequence`).
        kind: &'static str,
        /// Which one.
        doc: ScopeDoc,
    },
}

/// How a document editor tells its documents apart.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ScopeDoc {
    /// The editor's number for the open document (it stays the same when the file is renamed).
    Session(u64),
    /// The document's file or asset name.
    Path(String),
    /// The entity that holds the document (bits, see [`resolve_entity`]).
    Entity(u64),
    /// The editor has one document at a time.
    Only,
}

impl HistoryScope {
    /// The scope of document `session` of an editor.
    #[must_use]
    pub fn session(kind: &'static str, session: u64) -> Self {
        Self::Document {
            kind,
            doc: ScopeDoc::Session(session),
        }
    }

    /// The scope of the document at `path`.
    #[must_use]
    pub fn path(kind: &'static str, path: impl Into<String>) -> Self {
        Self::Document {
            kind,
            doc: ScopeDoc::Path(path.into()),
        }
    }

    /// The scope of the document `entity` holds.
    #[must_use]
    pub fn entity(kind: &'static str, entity: u64) -> Self {
        Self::Document {
            kind,
            doc: ScopeDoc::Entity(entity),
        }
    }

    /// The scope of an editor that has one document at a time.
    #[must_use]
    pub fn only(kind: &'static str) -> Self {
        Self::Document {
            kind,
            doc: ScopeDoc::Only,
        }
    }

    fn same(&self, other: &Self, world: &World) -> bool {
        let entity = |scope: &Self| match scope {
            Self::Document {
                kind,
                doc: ScopeDoc::Entity(bits),
            } => resolve_entity(world, *bits).map(|entity| (*kind, entity)),
            _ => None,
        };
        self == other || entity(self).is_some_and(|found| entity(other) == Some(found))
    }
}

/// The scope of an edit of a sequencer player's sequence or shot list.
pub(crate) const SEQUENCE: &str = "sequence";
/// The scope of the shot player's own shot list.
pub(crate) const SHOTS: &str = "shots";
/// The scope of an animation graph.
pub(crate) const ANIM_GRAPH: &str = "anim_graph";
/// The scope of a clip edit list.
pub(crate) const ANIM_CLIP: &str = "anim_clip";
/// The scope of a behavior tree.
pub(crate) const BEHAVIOR_TREE: &str = "behavior_tree";
/// The scope of a state tree.
pub(crate) const STATE_TREE: &str = "state_tree";
/// The scope of a logic graph.
pub(crate) const LOGIC_GRAPH: &str = "logic_graph";
/// The scope of a material graph.
pub(crate) const MATERIAL_GRAPH: &str = "material_graph";
/// The scope of a visual effect.
pub(crate) const VFX: &str = "vfx";
/// The scope of a conversation.
pub(crate) const CONVERSATION: &str = "conversation";
/// The scope of a GOAP domain.
pub(crate) const GOAP: &str = "goap";
/// The scope of a utility AI document.
pub(crate) const UTILITY: &str = "utility";
/// The scope of a rig graph.
pub(crate) const RIG_GRAPH: &str = "rig_graph";
/// The scope of a motion database.
pub(crate) const MOTION_DATABASE: &str = "motion_database";
/// The scope of the audio graph.
pub(crate) const AUDIO_GRAPH: &str = "audio_graph";
/// The scope of a sound cue.
pub(crate) const SOUND_CUE: &str = "sound_cue";
/// The scope of a sprite clip.
pub(crate) const SPRITE_CLIP: &str = "sprite_clip";
/// The scope of a camera asset.
pub(crate) const CAMERA: &str = "camera";
/// The scope of a procedural graph.
pub(crate) const PROC_GRAPH: &str = "proc_graph";

/// The scopes of the commands of a group, each once.
pub(crate) fn of_all(commands: &[Box<dyn EditorCommand>]) -> Vec<HistoryScope> {
    let mut scopes = Vec::new();
    for scope in commands.iter().flat_map(|command| command.scopes()) {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    scopes
}

/// The history of the document the focused editor shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusedHistory {
    /// The scopes that make up the history (a sequence player has its tracks and the shot list).
    pub scopes: Vec<HistoryScope>,
    /// The document's file, to notice a project edit that rewrote it.
    pub path: Option<String>,
}

impl FocusedHistory {
    fn new(scope: HistoryScope, path: Option<&Path>) -> Self {
        Self {
            scopes: vec![scope],
            path: path.map(|path| path.to_string_lossy().into_owned()),
        }
    }
}

/// How an entry relates to a focused history.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Relation {
    /// It edits only that document.
    Own,
    /// It edits that document and something else.
    Shared,
    Other,
}

impl FocusedHistory {
    fn relation(&self, world: &World, command: &dyn EditorCommand) -> Relation {
        let scopes = command.scopes();
        let mine = |scope: &HistoryScope| self.scopes.iter().any(|own| own.same(scope, world));
        if !scopes.is_empty() && scopes.iter().all(mine) {
            return Relation::Own;
        }
        // Only a project edit is matched by file: an edit of an earlier session of the same file
        // has a document scope of its own and no longer changes what is open.
        if scopes.iter().any(mine) || (scopes.contains(&HistoryScope::Project) && self.names_file(command)) {
            Relation::Shared
        } else {
            Relation::Other
        }
    }

    fn names_file(&self, command: &dyn EditorCommand) -> bool {
        let Some(path) = self.path.as_deref().filter(|path| !path.is_empty()) else {
            return false;
        };
        // The open document may be known by its absolute path, an asset edit by the project's.
        let same = |other: &str| !other.is_empty() && Path::new(path).ends_with(other);
        command
            .touched()
            .iter()
            .any(|touch| touch.asset.as_deref().is_some_and(same))
    }
}

/// The history undo and redo step now: the focused document editor's, or `None` for the whole
/// project history (every other panel, or an editor with nothing open).
#[must_use]
pub fn focused_history(world: &mut World) -> Option<FocusedHistory> {
    let panel = world.get_resource::<crate::editor_keymap::FocusedPanel>()?.0?;
    panel_history(world, panel)
}

/// The history of the document `panel` shows.
pub(super) fn panel_history(world: &mut World, panel: Panel) -> Option<FocusedHistory> {
    macro_rules! by_session {
        ($editor:ty, $kind:expr) => {{
            let editor = world.get_resource::<$editor>()?;
            Some(FocusedHistory::new(
                HistoryScope::session($kind, editor.history_session()),
                editor.path.as_deref(),
            ))
        }};
    }
    match panel {
        Panel::BehaviorTree => by_session!(crate::bt_editor::BtEditor, BEHAVIOR_TREE),
        Panel::StateTreeEditor => by_session!(crate::state_tree_editor::StEditor, STATE_TREE),
        Panel::LogicGraph => by_session!(crate::logic_graph_editor::LogicEditor, LOGIC_GRAPH),
        Panel::MaterialGraph => by_session!(crate::matgraph_editor::MatGraphEditor, MATERIAL_GRAPH),
        Panel::Conversation => by_session!(crate::conversation_panel::ConvEditor, CONVERSATION),
        Panel::Goap => by_session!(crate::goap_editor::GoapEditor, GOAP),
        Panel::UtilityAi => by_session!(crate::utility_editor::UtilityEditor, UTILITY),
        Panel::MotionMatching => {
            let editor = world.get_resource::<crate::mm_db_editor::MmDbEditor>()?;
            Some(FocusedHistory::new(
                HistoryScope::session(MOTION_DATABASE, editor.session()),
                editor.path.as_deref(),
            ))
        }
        Panel::RigGraph => by_session!(crate::rig_graph_panel::RigGraphEditor, RIG_GRAPH),
        Panel::VfxEditor => {
            let editor = world.get_resource::<crate::vfx_editor::VfxEditorPanel>()?;
            let doc = editor.doc()?;
            Some(FocusedHistory::new(
                HistoryScope::session(VFX, editor.history_session()),
                Some(Path::new(&doc.path)),
            ))
        }
        Panel::AnimGraph => {
            let editor = world.get_resource::<crate::anim::AnimEditor>()?;
            Some(FocusedHistory::new(
                HistoryScope::session(ANIM_GRAPH, editor.history_session()),
                editor.graph_path.as_deref(),
            ))
        }
        Panel::AnimClip => {
            let editor = world.get_resource::<crate::anim::AnimEditor>()?;
            let path = editor.edits_path.as_deref()?;
            Some(FocusedHistory::new(
                HistoryScope::path(ANIM_CLIP, path.to_string_lossy()),
                Some(path),
            ))
        }
        Panel::DspGraph => {
            let doc = world.get_resource::<crate::dsp::DspGraphPanel>()?.doc()?;
            Some(FocusedHistory::new(
                HistoryScope::only(AUDIO_GRAPH),
                Some(Path::new(&doc.path)),
            ))
        }
        Panel::CueEditor => {
            let doc = world
                .get_resource::<crate::cue_editor_panel::CueEditorPanel>()?
                .doc()?;
            Some(FocusedHistory::new(
                HistoryScope::only(SOUND_CUE),
                Some(Path::new(&doc.path)),
            ))
        }
        Panel::SpriteClip => {
            let path = world
                .get_resource::<crate::sprite_clip_editor::SpriteClipEditor>()?
                .active_path()?;
            Some(FocusedHistory::new(
                HistoryScope::path(SPRITE_CLIP, path),
                Some(Path::new(path)),
            ))
        }
        Panel::ProcGraph => {
            let path = world
                .get_resource::<crate::procgen::doc::ProcGraphDoc>()?
                .path
                .as_deref()?;
            Some(FocusedHistory::new(
                HistoryScope::path(PROC_GRAPH, path),
                Some(Path::new(path)),
            ))
        }
        Panel::Cameras => {
            let name = world
                .get_resource::<crate::camera_panel::CameraPanel>()?
                .selected_asset
                .as_deref()?;
            Some(FocusedHistory::new(HistoryScope::path(CAMERA, name), None))
        }
        Panel::SeqCurves => sequence_history(world),
        Panel::Theme => crate::shared_panel_history::focused::<crate::theme_panel::ThemeHistory>(world),
        Panel::UiDesigner => crate::shared_panel_history::focused::<crate::ui_designer::DesignHistory>(world),
        Panel::UiAnim => crate::shared_panel_history::focused::<crate::ui_anim_doc::UiAnimHistory>(world),
        _ => None,
    }
}

/// The sequencer edits the picked player's sequence, its shot list and the shot player's list.
fn sequence_history(world: &mut World) -> Option<FocusedHistory> {
    use crate::seq_curve_panel::{SeqCurvePanel, player_of};
    let panel = world.remove_resource::<SeqCurvePanel>()?;
    let player: Option<Entity> = player_of(world, &panel);
    let path = player.and_then(|player| panel.paths.get(&player).cloned());
    world.insert_resource(panel);
    let mut scopes: Vec<HistoryScope> = player
        .map(|player| HistoryScope::entity(SEQUENCE, player.to_bits()))
        .into_iter()
        .collect();
    scopes.push(HistoryScope::only(SHOTS));
    Some(FocusedHistory { scopes, path })
}

impl UndoStack {
    /// The entries `direction` steps, the next one last.
    fn side(&mut self, direction: HistoryDirection) -> &mut Vec<Entry> {
        match direction {
            HistoryDirection::Undo => &mut self.undo,
            HistoryDirection::Redo => &mut self.redo,
        }
    }

    /// Which entry `direction` steps: the last one, or the last one of `focus`.
    ///
    /// An edit that changed the focused document together with something else can only step when
    /// nothing is on top of it, since what is on top may build on its other part.
    pub(super) fn next_step(
        &self,
        world: &World,
        direction: HistoryDirection,
        focus: Option<&FocusedHistory>,
    ) -> Result<Option<usize>, StepFailure> {
        let list = match direction {
            HistoryDirection::Undo => &self.undo,
            HistoryDirection::Redo => &self.redo,
        };
        let last = list.len().checked_sub(1);
        let Some(focus) = focus else {
            return Ok(last);
        };
        for (at, entry) in list.iter().enumerate().rev() {
            match bookkeeping(|| focus.relation(world, entry.command.as_ref()))? {
                Relation::Own => return Ok(Some(at)),
                Relation::Shared if Some(at) == last => return Ok(Some(at)),
                Relation::Shared => {
                    return Err(StepFailure::new(format!(
                        "\"{}\" changed this document and others, and later edits are on top of it: {} \
                         those first, from the viewport or the Undo History panel",
                        bookkeeping(|| entry.command.description())?,
                        direction.name()
                    )));
                }
                Relation::Other => {}
            }
        }
        Ok(None)
    }

    /// What [`step_focused`](super::step_focused) would step (for the Edit menu).
    #[must_use]
    pub fn next_in(
        &self,
        world: &World,
        direction: HistoryDirection,
        focus: Option<&FocusedHistory>,
    ) -> Option<String> {
        if self.transaction.is_some() {
            return None;
        }
        let at = self.next_step(world, direction, focus).ok().flatten()?;
        let list = match direction {
            HistoryDirection::Undo => &self.undo,
            HistoryDirection::Redo => &self.redo,
        };
        list.get(at).map(|entry| entry.command.description())
    }

    /// Steps the entry at `at` of its side and moves it to the other side. On a failure nothing
    /// changed and the entry is where it was.
    pub(super) fn step_entry(
        &mut self,
        world: &mut World,
        direction: HistoryDirection,
        at: usize,
    ) -> Result<(), StepFailure> {
        let fed = self.fed_state == self.last_state;
        let middle = at + 1 < self.side(direction).len();
        let mut entry = self.side(direction).remove(at);
        let mark = self.activity.mark();
        let stepped = bookkeeping(|| self.activity.record(entry.command.as_ref(), direction.name()))
            .and_then(|()| step_command(entry.command.as_mut(), world, direction));
        if let Err(failure) = stepped {
            self.activity.forget_after(mark);
            self.side(direction).insert(at, entry);
            return Err(failure);
        }
        if middle {
            let renumbered = match direction {
                HistoryDirection::Undo => self.renumber_undone(&mut entry, at),
                HistoryDirection::Redo => self.renumber_redone(&mut entry, at),
            };
            // An open document this entry never changed is as saved as it was.
            for (document, saved) in &mut self.document_saved {
                if !entry.documents.contains(document)
                    && let Some(state) = renumbered.get(saved)
                {
                    *saved = *state;
                }
            }
            self.renumbered_state = self.last_state;
        }
        // The step is done: a panic while the note reads the command must not undo it.
        let _ = bookkeeping(|| {
            self.changes
                .note(entry.command.as_ref(), self.active_extension.as_ref(), false);
        });
        self.touch_history();
        self.side(direction.opposite()).push(entry);
        self.sealed = true;
        if fed {
            // New state numbers of old edits are not new edits.
            self.fed_state = self.last_state;
        }
        Ok(())
    }

    /// Gives the entries that sat on top of `undone` the states of a history without it. Returns
    /// old state to new state.
    fn renumber_undone(&mut self, undone: &mut Entry, at: usize) -> HashMap<u64, u64> {
        let mut map = HashMap::new();
        let current = self.current_state();
        let before = match at.checked_sub(1) {
            Some(below) => self.undo[below].state,
            None => self.base_state,
        };
        // An edit that leaves the level state alone shares its predecessor's state.
        if undone.state != before {
            map.insert(undone.state, before);
            for j in at..self.undo.len() {
                let old = self.undo[j].state;
                let new = match map.get(&old) {
                    Some(new) => *new,
                    None => self.fresh_state(),
                };
                map.insert(old, new);
                self.undo[j].state = new;
            }
        }
        // Redone, it goes on top of them all: the history as it was, in another order.
        undone.state = current;
        map
    }

    /// Gives the undone entries that would have been redone before `redone` the states of a
    /// history that already has it. Returns old state to new state.
    fn renumber_redone(&mut self, redone: &mut Entry, at: usize) -> HashMap<u64, u64> {
        let mut map = HashMap::new();
        let current = self.current_state();
        // The redo list is applied from its end: `redone` was to follow the entry now at `at`.
        let before = self.redo[at].state;
        let after = redone.state;
        if after == before {
            redone.state = current;
            return map;
        }
        redone.state = if before == current {
            after
        } else {
            self.fresh_state()
        };
        map.insert(before, after);
        map.insert(current, redone.state);
        for j in (at..self.redo.len()).rev() {
            let old = self.redo[j].state;
            let new = match map.get(&old) {
                Some(new) => *new,
                None => self.fresh_state(),
            };
            map.insert(old, new);
            self.redo[j].state = new;
        }
        // States of applied entries did not change.
        map.remove(&current);
        map
    }

    /// The last state number that a step from the middle of the history gave to an old edit: an
    /// entry with a state up to this one is not a new edit.
    pub(crate) fn renumbered_state(&self) -> u64 {
        self.renumbered_state
    }
}
