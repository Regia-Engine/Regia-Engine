// SPDX-License-Identifier: MPL-2.0
//! The Rig Graph panel and its viewport (spec 104 § 7, ADR-10769): posing a
//! `.riggraph.ron` document over the animation editor's preview rig.
//!
//! The panel holds one open document, compiled against the preview rig's skeleton (the
//! Animation editor's rig when one is loaded, otherwise the built-in demo biped), and a working
//! pose that starts at the bind pose. The document is read by the format's own loader
//! (`RigGraphDocument::from_ron_str`) and written by its canonical writer
//! (`RigGraphDocument::to_ron_string`); the editor keeps no second parser. Every pose change runs
//! the runtime's solve pass (`regia_animation::rig_graph::solve_into`); the editor
//! keeps no second solver.
//!
//! Undo: one entry per gesture on the shared [`UndoStack`] (a viewport drag on release, a nudge, a
//! mode switch, a mirror or reset), each a snapshot of the document, the working pose and the
//! control targets, so `editor.undo` and Ctrl+Z restore the previous pose hash exactly.
//!
//! The working pose is never written into level entities (spec 104 § 7). Agent methods
//! (`riggraph.*`, [`agent`]) drive this same state headless. [`viewport`] places the
//! controls in the level as pickable gizmos; [`key`] keys the working pose into a clip.

pub mod agent;
#[cfg(test)]
mod agent_tests;
pub mod gesture;
#[cfg(test)]
mod gesture_tests;
pub mod key;
pub mod panel;
#[cfg(test)]
mod tests;
pub mod viewport;
#[cfg(test)]
mod viewport_tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_animation::pose::Pose;
use regia_animation::rig_graph::{
    CompiledBinding, CompiledRigGraph, ControlBinding, ControlInput, ControlMode, ControlShape, ControlSpace,
    MirrorAxis, MirrorSetup, ModeSwitch, PosePreset, PresetSource, RIGGRAPH_SUFFIX, RigChain, RigControl,
    RigGraphDocument, RigInputs, RigSolveReport, RigSolveScratch, RigSolverKind, pose_hash, solve_into,
};
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;

use crate::command::{EditorCommand, UndoStack};

/// The distance one nudge (a `±X/Y/Z` button or an arrow key on the viewport) moves a control,
/// meters.
pub const NUDGE_M: f32 = 0.05;

/// The angle one nudge turns an FK control, radians (10°).
pub const NUDGE_RAD: f32 = std::f32::consts::PI / 18.0;

/// Whether `path` names a `.riggraph.ron` (case-insensitive).
#[must_use]
pub fn is_riggraph_path(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(RIGGRAPH_SUFFIX)
}

/// The skeleton the panel poses: the Animation editor's preview rig when one is loaded, otherwise
/// the built-in demo biped (the same rig the Anim Graph preview falls back to).
#[must_use]
pub fn preview_skeleton(world: &World) -> (String, Arc<Skeleton>) {
    match world
        .get_resource::<crate::anim::AnimEditor>()
        .and_then(|editor| editor.rig.as_ref())
    {
        Some(rig) => (rig.name.clone(), rig.skeleton.clone()),
        None => ("Demo biped".to_string(), crate::anim::demo_rig::skeleton()),
    }
}

fn effector(name: &str, joint: &str, chain: &str) -> RigControl {
    RigControl {
        name: name.to_string(),
        shape: ControlShape::Box,
        size: 0.06,
        color: None,
        space: ControlSpace::Joint {
            joint: joint.to_string(),
            offset: LocalBind::default(),
        },
        binding: ControlBinding::IkEffector {
            chain: chain.to_string(),
        },
        mode: ControlMode::Ik,
        mirror_of: None,
    }
}

fn two_bone(name: &str, root: &str, tip: &str) -> RigChain {
    RigChain {
        name: name.to_string(),
        root: root.to_string(),
        tip: tip.to_string(),
        solver: RigSolverKind::TwoBone,
        iterations: None,
        tolerance: None,
        limits: None,
    }
}

/// The preview rig's clips with the Animation editor's authoring edits applied (the demo biped's
/// clips when no rig is loaded), as the Clip panel samples them.
#[must_use]
pub fn preview_clips(world: &World) -> Vec<Arc<regia_animation::clip::AnimationClip>> {
    match world.get_resource::<crate::anim::AnimEditor>() {
        Some(editor) if editor.rig.is_some() => editor
            .rig
            .iter()
            .flat_map(|rig| rig.clips.iter())
            .map(|clip| Arc::new(crate::anim::edited_clip(clip, &editor.docs.edits)))
            .collect(),
        _ => crate::anim::demo_rig::clips(),
    }
}

/// A new document for `skeleton`: two-bone arm chains with IK hand effectors and an FK chest
/// control when the skeleton has the demo biped's joint names, otherwise an empty document.
#[must_use]
pub fn starter(skeleton: &Skeleton) -> RigGraphDocument {
    let has = |name: &str| skeleton.joint_index(name).is_some();
    let biped = ["upperarm_l", "hand_l", "upperarm_r", "hand_r", "chest"]
        .iter()
        .all(|j| has(j));
    if !biped {
        return RigGraphDocument::default();
    }
    RigGraphDocument {
        mirror: Some(MirrorSetup {
            axis: MirrorAxis::X,
            pairs: vec![("_l".to_string(), "_r".to_string())],
        }),
        chains: vec![
            two_bone("ArmL", "upperarm_l", "hand_l"),
            two_bone("ArmR", "upperarm_r", "hand_r"),
        ],
        controls: vec![
            effector("hand_l_ik", "hand_l", "ArmL"),
            effector("hand_r_ik", "hand_r", "ArmR"),
            RigControl {
                name: "chest_fk".to_string(),
                shape: ControlShape::Circle,
                size: 0.2,
                color: None,
                space: ControlSpace::Joint {
                    joint: "chest".to_string(),
                    offset: LocalBind::default(),
                },
                binding: ControlBinding::Fk {
                    joint: "chest".to_string(),
                    translate: false,
                },
                mode: ControlMode::Fk,
                mirror_of: None,
            },
        ],
        ..RigGraphDocument::default()
    }
}

/// What the undo stack restores: the document, the working pose and each control's target.
#[derive(Clone, Debug, PartialEq)]
pub struct RigSnapshot {
    /// The document.
    pub doc: RigGraphDocument,
    /// The working pose.
    pub pose: Pose,
    /// Per control: the target an IK effector or pole was last moved to (rig space).
    pub targets: Vec<Option<Vec3>>,
    /// What the working pose was seeded from (`None`: the bind pose).
    pub source: Option<PresetSource>,
}

/// An active viewport drag: the pose and target it started from. Every pointer move solves from
/// the start, so the pose after a move depends on the pointer position only.
#[derive(Clone, Debug)]
pub struct RigDrag {
    /// The dragged control.
    pub control: usize,
    /// The state before the drag (the undo entry's `before`).
    pub before: RigSnapshot,
    /// Where the control's widget was when the drag began (rig space).
    pub start: Vec3,
}

/// Why a panel operation was refused. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RigPanelError {
    /// A lowercase code: `rig_not_open`, `invalid_document`, a loader or compile code of spec 104
    /// § 9 (`duplicate_control`, `unknown_joint`, …), `unknown_control`, `bad_path`,
    /// `open_failed` or `save_failed`.
    pub code: String,
    /// What went wrong.
    pub message: String,
}

impl RigPanelError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RigPanelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// The Rig Graph panel's world resource: the open document, its compiled form, the working pose
/// and the panel's view state.
#[derive(Resource, Default)]
pub struct RigGraphEditor {
    /// The file the document saves to (`None` for a new document not saved yet).
    pub path: Option<PathBuf>,
    /// The open document (`None`: nothing open).
    pub doc: Option<RigGraphDocument>,
    /// The document as last opened or saved.
    saved: Option<RigGraphDocument>,
    /// The preview rig's display name.
    pub rig_name: String,
    /// The skeleton the document is compiled against.
    pub skeleton: Option<Arc<Skeleton>>,
    /// The compiled document (`None` when nothing is open or the compile failed).
    compiled: Option<CompiledRigGraph>,
    /// The compile refusal of the open document, `(code, message)`: the document opens so it can be
    /// read, but nothing poses until it compiles.
    pub compile_error: Option<(String, String)>,
    /// The working pose (spec 104 § 3), seeded from the skeleton's bind pose.
    pub pose: Pose,
    /// Per control: the target an IK effector or pole was last moved to (rig space).
    pub targets: Vec<Option<Vec3>>,
    /// What the working pose was seeded from (`None`: the bind pose); a saved preset records it.
    pub source: Option<PresetSource>,
    /// The preview rig's clip names (the Clip seed's choices).
    pub clips: Vec<String>,
    /// The selected control.
    pub selected: Option<usize>,
    /// Mirror-follow: a moved control's partner follows to the mirrored goal.
    pub mirror_follow: bool,
    /// The drag in progress.
    pub drag: Option<RigDrag>,
    /// What the last solve did.
    pub report: RigSolveReport,
    scratch: RigSolveScratch,
    /// Which document is open: undo entries of another document do nothing.
    session: u64,
    /// Bumped by every change.
    pub revision: u64,
    /// The last action's status line.
    pub toast: String,
    /// Panel view state (path field, view axis, last canvas mapping).
    pub ui: panel::PanelState,
    /// The level-viewport posing tool's view state (on/off, where the rig stands).
    pub viewport: viewport::ViewportPosing,
}

impl RigGraphEditor {
    /// The open document's identity in the undo history ([`crate::command::HistoryScope`]).
    pub(crate) fn history_session(&self) -> u64 {
        self.session
    }

    /// Whether a document is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.doc.is_some()
    }

    /// Whether the document differs from the file.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.doc.is_some() && self.saved != self.doc
    }

    /// The compiled document, when the open document compiles against the skeleton.
    #[must_use]
    pub fn compiled(&self) -> Option<&CompiledRigGraph> {
        self.compiled.as_ref()
    }

    /// The 64-bit hash of the working pose (`rig_graph::pose_hash`, the recorder's function).
    #[must_use]
    pub fn pose_hash(&self) -> Option<u64> {
        self.doc.as_ref().map(|_| pose_hash(&self.pose))
    }

    /// The index of the control named `name`.
    #[must_use]
    pub fn control_index(&self, name: &str) -> Option<usize> {
        self.doc.as_ref()?.controls.iter().position(|c| c.name == name)
    }

    /// Where control `control`'s widget draws (rig space): an IK effector or pole at the target it
    /// was moved to, any other control at its world transform on the working pose.
    #[must_use]
    pub fn widget_position(&self, control: usize) -> Option<Vec3> {
        let compiled = self.compiled.as_ref()?;
        let c = compiled.controls().get(control)?;
        let targeted = matches!(
            c.binding,
            CompiledBinding::IkEffector { .. } | CompiledBinding::IkPole { .. }
        );
        if targeted && let Some(Some(target)) = self.targets.get(control) {
            return Some(*target);
        }
        compiled.control_world(control, &self.pose).ok().map(|(p, _)| p)
    }

    /// Whether control `control` moves by translation in the viewport (an IK-mode effector, or a
    /// pole); an FK control turns instead.
    #[must_use]
    pub fn translates(&self, control: usize) -> bool {
        self.compiled
            .as_ref()
            .and_then(|c| c.controls().get(control))
            .is_some_and(|c| match c.binding {
                CompiledBinding::IkEffector { .. } => c.mode == ControlMode::Ik,
                CompiledBinding::IkPole { .. } => true,
                CompiledBinding::Fk { .. } => false,
            })
    }

    /// Whether control `control` can be dragged to a position in the viewport: a translating
    /// control ([`Self::translates`]), or an FK control whose binding also moves its joint (the
    /// Both handle: a skeleton root, or `translate: true`), which otherwise turns.
    #[must_use]
    pub fn moves(&self, control: usize) -> bool {
        self.translates(control)
            || self
                .compiled
                .as_ref()
                .and_then(|c| c.controls().get(control))
                .is_some_and(|c| matches!(c.binding, CompiledBinding::Fk { translate: true, .. }))
    }

    fn snapshot(&self) -> Option<RigSnapshot> {
        Some(RigSnapshot {
            doc: self.doc.clone()?,
            pose: self.pose.clone(),
            targets: self.targets.clone(),
            source: self.source.clone(),
        })
    }

    fn recompile(&mut self) {
        self.compiled = None;
        self.compile_error = None;
        let (Some(doc), Some(skeleton)) = (self.doc.as_ref(), self.skeleton.as_ref()) else {
            return;
        };
        match doc.compile(skeleton) {
            Ok(compiled) => self.compiled = Some(compiled),
            Err(e) => self.compile_error = Some((e.code().to_string(), e.to_string())),
        }
    }

    /// Restores `snapshot` (an undo or redo step), recompiling only when the document changed.
    fn restore(&mut self, snapshot: &RigSnapshot) {
        let doc_changed = self.doc.as_ref() != Some(&snapshot.doc);
        self.doc = Some(snapshot.doc.clone());
        self.pose.clone_from(&snapshot.pose);
        self.targets.clone_from(&snapshot.targets);
        self.source.clone_from(&snapshot.source);
        self.drag = None;
        self.viewport.gesture = None;
        if doc_changed {
            self.recompile();
        }
        let n = snapshot.doc.controls.len();
        if self.selected.is_some_and(|s| s >= n) {
            self.selected = n.checked_sub(1);
        }
        self.revision += 1;
    }

    /// Installs `doc` (opened or new) against `skeleton` at the bind pose.
    fn install(&mut self, doc: RigGraphDocument, path: Option<PathBuf>, rig: (String, Arc<Skeleton>)) {
        let (rig_name, skeleton) = rig;
        self.pose = skeleton.bind_pose_pose();
        self.targets = vec![None; doc.controls.len()];
        self.source = None;
        self.ui.hidden.clear();
        self.selected = (!doc.controls.is_empty()).then_some(0);
        self.rig_name = rig_name;
        self.skeleton = Some(skeleton);
        self.doc = Some(doc);
        self.ui.path = path.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        self.path = path;
        self.drag = None;
        self.viewport.gesture = None;
        self.report = RigSolveReport::default();
        self.session += 1;
        self.revision += 1;
        self.recompile();
    }

    /// Opens `text` (a `.riggraph.ron`'s contents) through the format's loader
    /// (`RigGraphDocument::from_ron_str`) and compiles it against `rig`'s skeleton. A document
    /// the loader accepts but the skeleton refuses (an unknown joint, a chain that is not a parent
    /// chain) opens with [`RigGraphEditor::compile_error`] set.
    ///
    /// # Errors
    ///
    /// The loader's refusal: its code (`invalid_document`, `duplicate_control`, …) and message.
    pub fn open_text(
        &mut self,
        text: &str,
        path: Option<PathBuf>,
        rig: (String, Arc<Skeleton>),
    ) -> Result<(), RigPanelError> {
        let doc =
            RigGraphDocument::from_ron_str(text).map_err(|e| RigPanelError::new(e.code(), e.to_string()))?;
        self.saved = Some(doc.clone());
        self.install(doc, path, rig);
        self.toast = match &self.compile_error {
            Some((code, _)) => format!("opened; the rig does not compile ({code})"),
            None => "opened".to_string(),
        };
        Ok(())
    }

    /// Starts a new document ([`starter`]) for `rig`'s skeleton, saved to `path` later.
    pub fn new_document(&mut self, path: Option<PathBuf>, rig: (String, Arc<Skeleton>)) {
        let doc = starter(&rig.1);
        self.saved = None;
        self.install(doc, path, rig);
        self.toast = "new .riggraph.ron document".into();
    }

    /// Saves the canonical text (`RigGraphDocument::to_ron_string`) to `path` (or the open
    /// path) through the editor's atomic writer. Returns the path.
    ///
    /// # Errors
    ///
    /// `rig_not_open`; `bad_path` (no path, or not a `.riggraph.ron`); the document's own check
    /// code when it would not load again; `save_failed` for a failed write.
    pub fn save(&mut self, path: Option<&Path>) -> Result<PathBuf, RigPanelError> {
        let Some(doc) = self.doc.as_ref() else {
            return Err(RigPanelError::new(
                "rig_not_open",
                "no Rig Graph document is open",
            ));
        };
        let path = path
            .map(Path::to_path_buf)
            .or_else(|| self.path.clone())
            .ok_or_else(|| RigPanelError::new("bad_path", "no path: pass one to save as"))?;
        if !is_riggraph_path(&path.to_string_lossy()) {
            return Err(RigPanelError::new(
                "bad_path",
                format!("{} is not a {RIGGRAPH_SUFFIX} path", path.display()),
            ));
        }
        doc.validate()
            .map_err(|e| RigPanelError::new(e.code(), e.to_string()))?;
        let text = doc
            .to_ron_string()
            .map_err(|e| RigPanelError::new("save_failed", e.to_string()))?;
        crate::atomic_write::write_atomic(&path, text.as_bytes())
            .map_err(|e| RigPanelError::new("save_failed", e))?;
        self.saved = Some(doc.clone());
        self.path = Some(path.clone());
        self.toast = format!("saved {}", path.display());
        Ok(path)
    }

    /// One solve pass on the working pose with `inputs` (the runtime's `solve_into`).
    fn solve(&mut self, inputs: &RigInputs) {
        let Some(compiled) = self.compiled.as_ref() else {
            return;
        };
        solve_into(
            compiled,
            &mut self.pose,
            inputs,
            &mut self.scratch,
            &mut self.report,
        );
        for (control, target) in self.targets.iter_mut().enumerate() {
            if let Some(mirrored) = self.scratch.mirrored_target(control) {
                *target = Some(mirrored);
            }
        }
        self.revision += 1;
    }

    /// The solve input that moves `control` to `target` (rig space): a translation for a
    /// translating control, the rotation `turn` composed onto an FK control's world rotation.
    /// An FK control whose binding may move its joint (a skeleton root, or `translate: true`)
    /// moves to `target` when no `turn` is given.
    fn input(&self, control: usize, target: Vec3, turn: Option<Quat>) -> Option<ControlInput> {
        let compiled = self.compiled.as_ref()?;
        if self.translates(control) || (turn.is_none() && self.moves(control)) {
            return Some(ControlInput {
                control,
                translation: Some(target),
                rotation: None,
            });
        }
        let (_, rotation) = compiled.control_world(control, &self.pose).ok()?;
        Some(ControlInput {
            control,
            translation: None,
            rotation: Some((turn? * rotation).normalize()),
        })
    }

    /// Starts a viewport drag of `control`; `false` when nothing is open, the rig does not
    /// compile or the control cannot move ([`Self::moves`]: an FK control that only turns).
    pub fn begin_drag(&mut self, control: usize) -> bool {
        if !self.moves(control) {
            return false;
        }
        let (Some(before), Some(start)) = (self.snapshot(), self.widget_position(control)) else {
            return false;
        };
        self.selected = Some(control);
        self.drag = Some(RigDrag {
            control,
            before,
            start,
        });
        true
    }

    /// Moves the dragged control's widget to `target` (rig space) and solves once, from the pose
    /// the drag started at (spec 104 § 7: a solve per pointer move).
    pub fn drag_to(&mut self, target: Vec3) {
        let Some(drag) = self.drag.as_ref() else {
            return;
        };
        let control = drag.control;
        self.pose.clone_from(&drag.before.pose);
        self.targets.clone_from(&drag.before.targets);
        let Some(input) = self.input(control, target, None) else {
            return;
        };
        // Only an IK effector or pole keeps a target; an FK root's position is its joint's.
        if self.translates(control)
            && let Some(slot) = self.targets.get_mut(control)
        {
            *slot = Some(target);
        }
        let inputs = RigInputs {
            controls: vec![input],
            mirror_follow: self.mirror_follow,
        };
        self.solve(&inputs);
    }
}

/// A snapshot step on the shared undo stack. It belongs to the document it was made in: once
/// another document is open it does nothing.
pub struct RigGraphEdit {
    label: String,
    session: u64,
    before: RigSnapshot,
    after: RigSnapshot,
}

impl RigGraphEdit {
    fn set(world: &mut World, session: u64, snapshot: &RigSnapshot) {
        let mut editor = world.get_resource_or_insert_with(RigGraphEditor::default);
        if editor.session != session {
            editor.toast = "that undo step belongs to a Rig Graph document that is no longer open".into();
            return;
        }
        editor.restore(snapshot);
    }
}

impl EditorCommand for RigGraphEdit {
    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::session(
            crate::command::scope::RIG_GRAPH,
            self.session,
        )]
    }
    fn apply(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.before);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        // One entry per gesture: a drag pushes once, on release.
        false
    }

    fn changes_level_state(&self) -> bool {
        // The working pose and the open `.riggraph.ron` are not the level.
        false
    }

    fn description(&self) -> String {
        format!("Rig Graph: {}", self.label)
    }
}

/// Pushes `before → current` as one undo entry when anything changed. Returns whether it pushed.
fn commit(world: &mut World, label: &str, before: RigSnapshot) -> bool {
    let (after, session) = {
        let editor = world.get_resource_or_insert_with(RigGraphEditor::default);
        match editor.snapshot() {
            Some(after) => (after, editor.session),
            None => return false,
        }
    };
    if after == before {
        return false;
    }
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(RigGraphEdit {
            label: label.to_string(),
            session,
            before,
            after,
        }));
    true
}

fn not_open() -> RigPanelError {
    RigPanelError::new("rig_not_open", "no Rig Graph document is open")
}

fn editor_mut(world: &mut World) -> Mut<'_, RigGraphEditor> {
    world.get_resource_or_insert_with(RigGraphEditor::default)
}

/// Opens the `.riggraph.ron` at `path` against the preview rig ([`preview_skeleton`]).
///
/// # Errors
///
/// `bad_path` (not a `.riggraph.ron`), `open_failed` (unreadable), or the loader's code.
pub fn open(world: &mut World, path: &Path) -> Result<(), RigPanelError> {
    if !is_riggraph_path(&path.to_string_lossy()) {
        return Err(RigPanelError::new(
            "bad_path",
            format!("{} is not a {RIGGRAPH_SUFFIX} file", path.display()),
        ));
    }
    let text = regia_agent::confined_fs::read_to_string(path)
        .map_err(|e| RigPanelError::new("open_failed", format!("cannot read {}: {e}", path.display())))?;
    let rig = preview_skeleton(world);
    let clips = preview_clips(world).iter().map(|c| c.name.clone()).collect();
    let mut editor = editor_mut(world);
    editor.open_text(&text, Some(path.to_path_buf()), rig)?;
    editor.clips = clips;
    editor.ui.path = path.display().to_string();
    Ok(())
}

/// Starts a new document for the preview rig ([`starter`]), to be saved at `path`.
pub fn new_document(world: &mut World, path: Option<PathBuf>) {
    let rig = preview_skeleton(world);
    let clips = preview_clips(world).iter().map(|c| c.name.clone()).collect();
    let mut editor = editor_mut(world);
    editor.new_document(path, rig);
    editor.clips = clips;
}

/// Begins a viewport drag of `control` ([`RigGraphEditor::begin_drag`]).
pub fn begin_drag(world: &mut World, control: usize) -> bool {
    editor_mut(world).begin_drag(control)
}

/// Moves the drag to `target` ([`RigGraphEditor::drag_to`]).
pub fn drag_to(world: &mut World, target: Vec3) {
    editor_mut(world).drag_to(target);
}

/// Ends the drag in progress: one undo entry when the pose or a target changed (spec 104 § 7: a
/// drag is one entry, pushed on release). Returns whether it pushed.
pub fn end_drag(world: &mut World) -> bool {
    let drag = {
        let mut editor = editor_mut(world);
        editor.viewport.gesture = None;
        editor.drag.take()
    };
    let Some(drag) = drag else {
        return false;
    };
    let name = control_name(world, drag.control);
    commit(world, &format!("drag {name}"), drag.before)
}

/// Cancels the drag in progress: the pose and the targets go back to where the drag began and
/// nothing is pushed on the undo stack (Esc during a viewport drag). Returns whether a drag was
/// in progress.
pub fn cancel_drag(world: &mut World) -> bool {
    let mut editor = editor_mut(world);
    editor.viewport.gesture = None;
    let Some(drag) = editor.drag.take() else {
        return false;
    };
    editor.pose = drag.before.pose;
    editor.targets = drag.before.targets;
    editor.revision += 1;
    true
}

fn control_name(world: &World, control: usize) -> String {
    world
        .get_resource::<RigGraphEditor>()
        .and_then(|e| e.doc.as_ref())
        .and_then(|d| d.controls.get(control))
        .map_or_else(|| format!("#{control}"), |c| c.name.clone())
}

/// Moves `control`'s widget to `target` (rig space) and solves: one undo entry (the keyboard
/// path of a viewport drag).
///
/// # Errors
///
/// `rig_not_open`; `invalid_document` when the rig does not compile; `unknown_control`;
/// `bad_setting` when the control turns instead of moving (an FK control: use [`turn_control`]).
pub fn move_control(world: &mut World, control: usize, target: Vec3) -> Result<(), RigPanelError> {
    check_control(world, control)?;
    if !begin_drag(world, control) {
        return Err(RigPanelError::new(
            "bad_setting",
            "this control turns (FK); it does not move",
        ));
    }
    drag_to(world, target);
    end_drag(world);
    Ok(())
}

/// Moves `control` by `delta` from where its widget is: a translating control moves, an FK
/// control turns by [`NUDGE_RAD`] about the axis of `delta` (its sign giving the direction). One
/// undo entry.
///
/// # Errors
///
/// As [`move_control`] (an FK control is turned, never refused).
pub fn nudge(world: &mut World, control: usize, delta: Vec3) -> Result<(), RigPanelError> {
    check_control(world, control)?;
    let (translates, at) = {
        let editor = editor_mut(world);
        (editor.translates(control), editor.widget_position(control))
    };
    if translates {
        let at = at.ok_or_else(not_open)?;
        return move_control(world, control, at + delta);
    }
    let axis = delta.normalize_or_zero();
    if axis == Vec3::ZERO {
        return Ok(());
    }
    turn_control(world, control, Quat::from_axis_angle(axis, NUDGE_RAD))
}

/// Turns an FK control by `turn` (rig space, composed onto its current world rotation) and
/// solves. One undo entry.
///
/// # Errors
///
/// `rig_not_open`; `invalid_document`; `unknown_control`; `bad_setting` for a control that
/// moves rather than turns.
pub fn turn_control(world: &mut World, control: usize, turn: Quat) -> Result<(), RigPanelError> {
    check_control(world, control)?;
    let before = {
        let mut editor = editor_mut(world);
        if editor.translates(control) {
            return Err(RigPanelError::new(
                "bad_setting",
                "this control moves (IK); it does not turn",
            ));
        }
        let before = editor.snapshot().ok_or_else(not_open)?;
        let at = editor.widget_position(control).unwrap_or(Vec3::ZERO);
        let Some(input) = editor.input(control, at, Some(turn)) else {
            return Err(RigPanelError::new("bad_setting", "this control has no rotation"));
        };
        let inputs = RigInputs {
            controls: vec![input],
            mirror_follow: editor.mirror_follow,
        };
        editor.selected = Some(control);
        editor.solve(&inputs);
        before
    };
    let name = control_name(world, control);
    commit(world, &format!("turn {name}"), before);
    Ok(())
}

fn check_control(world: &mut World, control: usize) -> Result<(), RigPanelError> {
    let editor = editor_mut(world);
    let doc = editor.doc.as_ref().ok_or_else(not_open)?;
    if control >= doc.controls.len() {
        return Err(RigPanelError::new(
            "unknown_control",
            format!(
                "control {control} does not exist ({} declared)",
                doc.controls.len()
            ),
        ));
    }
    if let Some((code, message)) = &editor.compile_error {
        return Err(RigPanelError::new(
            "invalid_document",
            format!("the rig does not compile ({code}): {message}"),
        ));
    }
    Ok(())
}

/// One FK/IK switch on the open document without an undo entry (the caller commits): the
/// runtime's `CompiledRigGraph::set_mode`, the control's target seeded or dropped and its `mode`
/// field written. Returns whether anything changed.
fn switch_mode(
    editor: &mut RigGraphEditor,
    control: usize,
    mode: ControlMode,
) -> Result<bool, RigPanelError> {
    let pose = editor.pose.clone();
    let switch = {
        let Some(compiled) = editor.compiled.as_mut() else {
            return Err(not_open());
        };
        compiled
            .set_mode(control, mode, &pose)
            .map_err(|e| RigPanelError::new(e.code(), e.to_string()))?
    };
    match switch {
        ModeSwitch::Unchanged => return Ok(false),
        ModeSwitch::ToIk { translation, .. } => {
            if let Some(slot) = editor.targets.get_mut(control) {
                *slot = Some(translation);
            }
        }
        ModeSwitch::ToFk { .. } => {
            if let Some(slot) = editor.targets.get_mut(control) {
                *slot = None;
            }
        }
    }
    if let Some(c) = editor.doc.as_mut().and_then(|d| d.controls.get_mut(control)) {
        c.mode = mode;
    }
    editor.selected = Some(control);
    editor.revision += 1;
    Ok(true)
}

/// Switches `control` between FK and IK without moving the pose (spec 104 § 6, the runtime's
/// `CompiledRigGraph::set_mode`): FK → IK seeds the effector's target at its current place, IK →
/// FK drops the target. One undo entry; the pose hash does not change.
///
/// # Errors
///
/// `rig_not_open`; `invalid_document`; `unknown_control`.
pub fn set_mode(world: &mut World, control: usize, mode: ControlMode) -> Result<(), RigPanelError> {
    check_control(world, control)?;
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let before = editor.snapshot().ok_or_else(not_open)?;
        if !switch_mode(editor, control, mode)? {
            return Ok(());
        }
        before
    };
    let label = match mode {
        ControlMode::Fk => "switch to FK",
        ControlMode::Ik => "switch to IK",
    };
    commit(world, label, before);
    Ok(())
}

/// Resets the working pose to the skeleton's bind pose (the Bind source) and clears the targets.
/// One undo entry.
///
/// # Errors
///
/// `rig_not_open`.
pub fn reset_pose(world: &mut World) -> Result<(), RigPanelError> {
    let before = {
        let mut editor = editor_mut(world);
        let before = editor.snapshot().ok_or_else(not_open)?;
        if let Some(skeleton) = editor.skeleton.clone() {
            editor.pose = skeleton.bind_pose_pose();
        }
        let n = editor.targets.len();
        editor.targets = vec![None; n];
        editor.source = None;
        editor.revision += 1;
        before
    };
    commit(world, "reset to bind", before);
    Ok(())
}

/// Mirrors the whole working pose through the document's mirror setup (the runtime's
/// `JointMirror`, sign flips only). One undo entry.
///
/// # Errors
///
/// `rig_not_open`; `invalid_document`; `bad_mirror` when the document has no mirror setup.
pub fn mirror_pose(world: &mut World) -> Result<(), RigPanelError> {
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let before = editor.snapshot().ok_or_else(not_open)?;
        if let Some((code, message)) = &editor.compile_error {
            return Err(RigPanelError::new(
                "invalid_document",
                format!("the rig does not compile ({code}): {message}"),
            ));
        }
        let Some(mirror) = editor.compiled.as_ref().and_then(|c| c.mirror()) else {
            return Err(RigPanelError::new(
                "bad_mirror",
                "the document has no mirror setup",
            ));
        };
        let mirrored = mirror.mirror_pose(&editor.pose);
        editor.pose = mirrored;
        let n = editor.targets.len();
        editor.targets = vec![None; n];
        editor.revision += 1;
        before
    };
    commit(world, "mirror pose", before);
    Ok(())
}

/// Seeds the working pose from clip `clip` of the preview rig at `time` seconds (spec 104 § 3's
/// `Clip` source): the bind pose with the clip sampled over it. The targets clear. One undo entry.
///
/// # Errors
///
/// `rig_not_open`; `bad_setting` for a time that is not finite or below 0; `unknown_clip` when
/// the preview rig has no clip of that name.
pub fn seed_clip(world: &mut World, clip: &str, time: f32) -> Result<(), RigPanelError> {
    if !(time.is_finite() && time >= 0.0) {
        return Err(RigPanelError::new(
            "bad_setting",
            format!("clip time {time} is not a finite number of seconds >= 0"),
        ));
    }
    let found = preview_clips(world).into_iter().find(|c| c.name == clip);
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let before = editor.snapshot().ok_or_else(not_open)?;
        let Some(found) = found else {
            return Err(RigPanelError::new(
                "unknown_clip",
                format!("the preview rig has no clip {clip:?}"),
            ));
        };
        let Some(skeleton) = editor.skeleton.clone() else {
            return Err(not_open());
        };
        let mut pose = skeleton.bind_pose_pose();
        found.sample_pose(time, &mut pose);
        editor.pose = pose;
        let n = editor.targets.len();
        editor.targets = vec![None; n];
        editor.source = Some(PresetSource::Clip {
            clip: clip.to_string(),
            time,
        });
        editor.revision += 1;
        before
    };
    commit(world, &format!("seed from {clip} at {time} s"), before);
    Ok(())
}

/// Saves the working pose as preset `name` (every joint's local TRS, over the pose's source).
/// One undo entry; the document becomes dirty.
///
/// # Errors
///
/// `rig_not_open`; `invalid_document`; `bad_setting` for an empty name; `duplicate_pose` when a
/// preset of that name exists.
pub fn save_preset(world: &mut World, name: &str) -> Result<(), RigPanelError> {
    let name = name.trim();
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let before = editor.snapshot().ok_or_else(not_open)?;
        if let Some((code, message)) = &editor.compile_error {
            return Err(RigPanelError::new(
                "invalid_document",
                format!("the rig does not compile ({code}): {message}"),
            ));
        }
        if name.is_empty() {
            return Err(RigPanelError::new("bad_setting", "a preset needs a name"));
        }
        if before.doc.poses.iter().any(|p| p.name == name) {
            return Err(RigPanelError::new(
                "duplicate_pose",
                format!("a preset named {name:?} exists"),
            ));
        }
        let Some(skeleton) = editor.skeleton.clone() else {
            return Err(not_open());
        };
        let source = editor.source.clone().unwrap_or(PresetSource::Bind);
        let preset = PosePreset::capture(name, source, &skeleton, &editor.pose);
        if let Some(doc) = editor.doc.as_mut() {
            doc.poses.push(preset);
        }
        editor.recompile();
        editor.revision += 1;
        before
    };
    commit(world, &format!("save preset {name}"), before);
    Ok(())
}

/// Adds `preset` (captured elsewhere, e.g. from a clip by the pose library) to the open
/// document's presets. One undo entry; the document becomes dirty.
///
/// # Errors
///
/// `rig_not_open`; `bad_setting` for an empty name; `duplicate_pose` when a preset of that name
/// exists; a Rig Graph compile error (such as `unknown_joint`) when the preset breaks compilation
/// against the open document's skeleton.
pub fn add_preset(world: &mut World, mut preset: PosePreset) -> Result<(), RigPanelError> {
    preset.name = preset.name.trim().to_string();
    let name = preset.name.clone();
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let before = editor.snapshot().ok_or_else(not_open)?;
        if name.is_empty() {
            return Err(RigPanelError::new("bad_setting", "a preset needs a name"));
        }
        if before.doc.poses.iter().any(|p| p.name == name) {
            return Err(RigPanelError::new(
                "duplicate_pose",
                format!("a preset named {name:?} exists"),
            ));
        }
        let had_error = editor.compile_error.is_some();
        if let Some(doc) = editor.doc.as_mut() {
            doc.poses.push(preset);
        }
        editor.recompile();
        if !had_error && let Some((code, message)) = editor.compile_error.clone() {
            if let Some(doc) = editor.doc.as_mut() {
                doc.poses.pop();
            }
            editor.recompile();
            return Err(RigPanelError::new(&code, message));
        }
        editor.revision += 1;
        before
    };
    commit(world, &format!("save preset {name}"), before);
    Ok(())
}

/// Writes preset `name`'s joints into the working pose (the runtime's
/// `CompiledRigGraph::apply_preset`). One undo entry.
///
/// # Errors
///
/// `rig_not_open`; `invalid_document`; `unknown_preset`.
pub fn apply_preset(world: &mut World, name: &str) -> Result<(), RigPanelError> {
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let before = editor.snapshot().ok_or_else(not_open)?;
        if let Some((code, message)) = &editor.compile_error {
            return Err(RigPanelError::new(
                "invalid_document",
                format!("the rig does not compile ({code}): {message}"),
            ));
        }
        let Some(compiled) = editor.compiled.as_ref() else {
            return Err(not_open());
        };
        let index = compiled
            .preset_index(name)
            .map_err(|e| RigPanelError::new(e.code(), e.to_string()))?;
        compiled
            .apply_preset(index, &mut editor.pose)
            .map_err(|e| RigPanelError::new(e.code(), e.to_string()))?;
        let n = editor.targets.len();
        editor.targets = vec![None; n];
        editor.source = before.doc.poses.get(index).map(|p| p.source.clone());
        editor.revision += 1;
        before
    };
    commit(world, &format!("apply preset {name}"), before);
    Ok(())
}

/// Removes preset `name` from the document. One undo entry.
///
/// # Errors
///
/// `rig_not_open`; `unknown_preset`.
pub fn delete_preset(world: &mut World, name: &str) -> Result<(), RigPanelError> {
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let before = editor.snapshot().ok_or_else(not_open)?;
        let Some(index) = before.doc.poses.iter().position(|p| p.name == name) else {
            return Err(RigPanelError::new(
                "unknown_preset",
                format!("no preset named {name:?}"),
            ));
        };
        if let Some(doc) = editor.doc.as_mut() {
            doc.poses.remove(index);
        }
        editor.recompile();
        editor.revision += 1;
        before
    };
    commit(world, &format!("delete preset {name}"), before);
    Ok(())
}
