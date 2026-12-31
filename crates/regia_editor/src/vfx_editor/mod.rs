// SPDX-License-Identifier: MPL-2.0
//! The VFX editor (`docs/specs/26-terrain-vfx-highend.md` § 3, ADR-3171): a `.vfx.ron` effect's
//! module stack per emitter, the curve and gradient editors, a live preview through
//! `regia_vfx`'s offscreen harness and per-emitter cost rows. Agent surface: `editor.vfx_open`,
//! `editor.vfx_state`, `editor.vfx_edit`, `editor.vfx_preview`, `editor.vfx_inputs`,
//! `editor.vfx_input_set`, `editor.vfx_input_clear` (`book/agents/vfx.md`).
//!
//! The document is edited through `regia_vfx`'s own types (`VfxSystemDef` and the module structs),
//! checked after every change by the format's validator (`VfxSystemDef::validate`) and written with
//! `VfxSystemDef::to_ron`, the serializer the loader reads, atomically. Every change is one
//! [`VfxEdit`] on the editor's undo stack. An effect nobody edited is never rewritten, and an edit
//! undone back to the opened state saves the opened bytes again.
//!
//! Disabling a module (the A/B toggle) takes its values out of the effect into the document's stash
//! (`.vfx.ron` has no "enabled" field and stays frozen at v7): the preview, the simulation hash and a
//! save see the effect without it; enabling puts the exact values back.

pub mod agent;
pub(crate) mod autosave;
pub mod curves;
pub mod debug;
pub mod input_agent;
mod input_ui;
mod mesh_drop;
pub mod modules;
pub mod panel;
pub mod preview;
pub mod sim;

use std::sync::atomic::{AtomicU64, Ordering};

use regia_ecs::prelude::*;
use regia_vfx::format::{
    EmitterDef, InitModule, RangeDef, RenderModule, SpawnMode, SpawnModule, UpdateModule, VFX_FORMAT_VERSION,
    VfxSystemDef,
};

use crate::command::{EditorCommand, UndoStack};
use crate::data_panels::{PanelError, confined, write_atomic};

use curves::{CurveRef, GradientRef, KeyEdit, KeyError, apply_key_edit};
use modules::{ModuleData, ModuleKind, ParamError, ParamValue};
use serde::{Deserialize, Serialize};

/// The book page of the agent surface (error hints point here).
pub const HINT: &str = "see book/agents/vfx.md";

/// The suffix of an effect file.
pub const SUFFIX: &str = ".vfx.ron";

/// Most emitters one effect may hold in the editor.
pub const MAX_EMITTERS: usize = 64;

/// Every error code the editor returns (`data.reason` of an agent error), documented in
/// `book/agents/vfx.md`.
pub const ERROR_CODES: &[&str] = &[
    "vfx_editor_no_project",
    "vfx_editor_bad_path",
    "vfx_editor_io_failed",
    "vfx_editor_parse_failed",
    "vfx_editor_no_effect",
    "vfx_editor_unknown_emitter",
    "vfx_editor_unknown_module",
    "vfx_editor_unknown_param",
    "vfx_editor_unknown_curve",
    "vfx_editor_bad_value",
    "vfx_editor_bad_index",
    "vfx_editor_too_many",
    "vfx_editor_required_module",
    "vfx_editor_not_addable",
    "vfx_editor_already_present",
    "vfx_editor_not_present",
    "vfx_editor_module_disabled",
    "vfx_editor_invalid",
    "vfx_editor_serialize_failed",
    "vfx_editor_no_gpu",
    "vfx_editor_preview_failed",
    "vfx_editor_empty_bounds",
    "vfx_editor_clipboard_empty",
    "vfx_editor_shape_handles_not_shown",
    "vfx_editor_shape_handle_unknown",
    "vfx_editor_unknown_input",
    "vfx_editor_kind_mismatch",
    "vfx_editor_non_finite",
    "vfx_editor_bad_name",
    "vfx_editor_bad_target",
    "vfx_editor_bad_layer",
];

pub(crate) fn err(code: &str, message: impl Into<String>) -> PanelError {
    PanelError::new(&format!("vfx_editor_{code}"), message)
}

/// A module the user disabled: its values, out of the effect until it is enabled again. Part of
/// the editor-only autosave envelope (never written to `.vfx.ron`, which has no "enabled" field).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Disabled {
    /// The emitter it belongs to (by name; names are unique in an effect).
    pub emitter: String,
    /// The module's values.
    pub data: ModuleData,
}

/// What one undo step swaps: the effect and the stash of disabled modules.
#[derive(Clone, Debug, PartialEq)]
pub struct DocState {
    /// The effect as the preview, the simulation and a save see it.
    pub def: VfxSystemDef,
    /// Disabled modules.
    pub disabled: Vec<Disabled>,
}

/// The open effect.
#[derive(Clone, Debug)]
pub struct VfxDoc {
    /// Project-relative path of the `.vfx.ron`.
    pub path: String,
    /// The file's text when it was opened (byte-exact).
    pub opened_text: String,
    /// The definition that text parses to.
    pub opened_def: VfxSystemDef,
    /// The text of the last save (the opened text before any save).
    pub saved_text: String,
    /// The definition of the last save.
    pub saved_def: VfxSystemDef,
    /// The state being edited.
    pub state: DocState,
    /// Bumped on every change (and undo/redo): the preview restarts when it moves.
    pub revision: u64,
}

impl VfxDoc {
    /// Whether the effect differs from the file as last saved.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.state.def != self.saved_def
    }

    /// The modules of emitter `index` in stack order: `(kind, enabled)`, present and disabled ones.
    #[must_use]
    pub fn stack(&self, index: usize) -> Vec<(ModuleKind, bool)> {
        let Some(e) = self.state.def.emitters.get(index) else {
            return Vec::new();
        };
        modules::ALL_KINDS
            .into_iter()
            .filter_map(|k| {
                if modules::present(e, k) {
                    Some((k, true))
                } else if self.is_disabled(&e.name, k) {
                    Some((k, false))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Whether module `kind` of emitter `emitter` is disabled.
    #[must_use]
    pub fn is_disabled(&self, emitter: &str, kind: ModuleKind) -> bool {
        self.state
            .disabled
            .iter()
            .any(|d| d.emitter == emitter && d.data.kind() == kind)
    }

    /// The text a save writes now: the opened bytes when the effect is back at its opened state,
    /// the last saved bytes when it is back at that, else the canonical serialization.
    ///
    /// # Errors
    ///
    /// `vfx_editor_serialize_failed`.
    pub fn text_to_save(&self) -> Result<String, PanelError> {
        if self.state.def == self.opened_def {
            return Ok(self.opened_text.clone());
        }
        if self.state.def == self.saved_def {
            return Ok(self.saved_text.clone());
        }
        self.state
            .def
            .to_ron()
            .map_err(|e| err("serialize_failed", e.to_string()))
    }
}

/// Process-unique session id for opened effects so reopening the same path starts a fresh session.
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

fn next_session() -> u64 {
    NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
}

/// The VFX editor's state (a resource of the edit world).
#[derive(Resource, Debug, Default)]
pub struct VfxEditorPanel {
    doc: Option<VfxDoc>,
    session: u64,
    next_revision: u64,
    /// The preview session (GPU), rebuilt when the effect changes.
    pub(crate) preview: Option<preview::PreviewSession>,
    /// Preview controls.
    pub(crate) ui: panel::PanelUi,
    last_error: Option<String>,
    /// The copied module: kept when another effect opens, so a module pastes across effects.
    clipboard: Option<ModuleClip>,
    meshes: std::collections::BTreeMap<String, regia_vfx::mesh_shape::VfxMesh>,
    /// Runtime, placed and orphan layers of the open effect. Placed values are saved on the
    /// level (`LevelEffectInputs`), not in `.vfx.ron`. Runtime values are not saved.
    inputs: regia_vfx::inputs::EffectInputState,
}

impl VfxEditorPanel {
    /// The open document's identity in the undo history ([`crate::command::HistoryScope`]).
    pub(crate) fn history_session(&self) -> u64 {
        self.session
    }

    /// The open effect.
    #[must_use]
    pub fn doc(&self) -> Option<&VfxDoc> {
        self.doc.as_ref()
    }

    /// The copied module.
    #[must_use]
    pub fn clipboard(&self) -> Option<&ModuleClip> {
        self.clipboard.as_ref()
    }

    fn bump(&mut self) -> u64 {
        self.next_revision += 1;
        self.next_revision
    }
}

/// One change to the open effect: what a widget or `editor.vfx_edit` asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum VfxChange {
    /// Assigns a project mesh to an emitter and switches its renderer to mesh mode.
    AssignMesh(usize, String),
    /// Clears the mesh asset, keeping mesh mode with the built-in geometry.
    ClearMesh(usize),
    /// Adds module `kind` (palette defaults) to emitter `emitter`.
    AddModule(usize, ModuleKind),
    /// Removes module `kind` (enabled or disabled) from emitter `emitter`.
    RemoveModule(usize, ModuleKind),
    /// Enables or disables module `kind` of emitter `emitter` (the A/B toggle).
    SetEnabled(usize, ModuleKind, bool),
    /// Sets one parameter of module `kind` of emitter `emitter`.
    SetParam(usize, ModuleKind, String, ParamValue),
    /// A curve or gradient key edit on emitter `emitter`.
    Key(usize, KeyEdit),
    /// Appends a new emitter with this name (a 20/s point fountain).
    AddEmitter(String),
    /// Removes emitter `index` (its disabled modules go with it).
    RemoveEmitter(usize),
    /// Moves emitter `from` to position `to`.
    MoveEmitter(usize, usize),
    /// The system's particle budget per instance.
    Budget(u32),
    /// The system's authored fixed bounds (`.vfx.ron` v8 `system.bounds`, P-225); `None` clears
    /// them (the computed bounds cull again).
    FixedBounds(Option<regia_vfx::format::FixedBoundsDef>),
    /// Inserts a copy of emitter `index` right after it, named [`duplicate_name`] (its disabled
    /// modules are copied too). A copy of an event child gets the source's parent links, so it
    /// fires with it.
    DuplicateEmitter(usize),
    /// Writes a copied module into emitter `emitter`, replacing that module's values (see
    /// [`paste_into`]).
    PasteModule(usize, Box<ModuleClip>),
    /// Declares `name` from the literal of `field` on `emitter` and binds it.
    PromoteInput {
        /// Emitter name. Empty binds every emitter and reads the first.
        emitter: String,
        /// Bindable field path, such as `spawn.rate`.
        field: String,
        /// Input name.
        name: String,
    },
    /// Renames an input and every binding that names it.
    RenameInput {
        /// Current name.
        from: String,
        /// New name.
        to: String,
    },
    /// Removes an input and writes its default back onto each bound field.
    DeleteInput {
        /// Input name.
        name: String,
    },
    /// Replaces the asset default of an input. A float is clamped to the saved range.
    SetInputDefault {
        /// Input name.
        name: String,
        /// The new default. The kind must match.
        value: regia_vfx::format::VfxParamValue,
    },
}

/// A copied module's values.
#[derive(Clone, Debug, PartialEq)]
pub enum ClipValues {
    /// An optional module.
    Optional(ModuleData),
    /// The spawn module.
    Spawn(SpawnModule),
    /// The init module (its color gradient is the `init_color` module and is not part of it).
    Init(InitModule),
    /// The render module (its flipbook, softness, light and heat haze are modules of their own and
    /// are not part of it).
    Render(Box<RenderModule>),
}

impl ClipValues {
    /// The module kind.
    #[must_use]
    pub fn kind(&self) -> ModuleKind {
        match self {
            Self::Optional(data) => data.kind(),
            Self::Spawn(_) => ModuleKind::Spawn,
            Self::Init(_) => ModuleKind::Init,
            Self::Render(_) => ModuleKind::Render,
        }
    }
}

/// A copied module: what Copy took and where from. The clipboard is view state, not an edit, so
/// copying is not on the undo stack; pasting is one undo step.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleClip {
    /// Project-relative path of the effect it was copied from.
    pub path: String,
    /// The emitter it was copied from.
    pub emitter: String,
    /// The values.
    pub values: ClipValues,
}

/// The values of module `kind` of `emitter` in `state` (a disabled module's stashed values).
///
/// # Errors
///
/// `vfx_editor_unknown_emitter`, `vfx_editor_not_addable` (events name child emitters of their own
/// effect; write the link in the file) or `vfx_editor_not_present`.
pub fn clip_of(state: &DocState, emitter: usize, kind: ModuleKind) -> Result<ClipValues, PanelError> {
    let name = emitter_name(state, emitter)?;
    let e = &state.def.emitters[emitter];
    match kind {
        ModuleKind::Spawn => return Ok(ClipValues::Spawn(e.spawn.clone())),
        ModuleKind::Init => return Ok(ClipValues::Init(e.init.clone())),
        ModuleKind::Render => return Ok(ClipValues::Render(Box::new(e.render.clone()))),
        ModuleKind::Events => {
            return Err(err(
                "not_addable",
                "`events` name child emitters: write the link in the .vfx.ron",
            ));
        }
        _ => {}
    }
    if let Some(data) = modules::take(&mut e.clone(), kind) {
        return Ok(ClipValues::Optional(data));
    }
    state
        .disabled
        .iter()
        .find(|d| d.emitter == name && d.data.kind() == kind)
        .map(|d| ClipValues::Optional(d.data.clone()))
        .ok_or_else(|| {
            err(
                "not_present",
                format!("emitter `{name}` has no `{}`", kind.name()),
            )
        })
}

/// Writes `values` into `e`. An optional module replaces the target's values of that module (or
/// adds it). A required module replaces the target's values but keeps the fields that are modules
/// of their own: the init color gradient, and the render flipbook, softness, light and heat haze.
pub fn paste_into(e: &mut EmitterDef, values: &ClipValues) {
    match values {
        ClipValues::Optional(data) => modules::put(e, data.clone()),
        ClipValues::Spawn(spawn) => e.spawn = spawn.clone(),
        ClipValues::Init(init) => {
            let color = std::mem::take(&mut e.init.color);
            e.init = init.clone();
            e.init.color = color;
        }
        ClipValues::Render(render) => {
            let keep = e.render.clone();
            e.render = (**render).clone();
            e.render.flipbook = keep.flipbook;
            e.render.softness = keep.softness;
            e.render.light = keep.light;
            e.render.heat_haze = keep.heat_haze;
            // The kept flipbook may have no frames to blend.
            if !modules::takes_motion_vectors(&e.render) {
                e.render.motion_vectors = None;
            }
        }
    }
}

/// The name a duplicate of `name` gets in `def`: `<name>_copy`, else `<name>_copy2`, `_copy3`, ...,
/// the first one no emitter uses.
#[must_use]
pub fn duplicate_name(def: &VfxSystemDef, name: &str) -> String {
    let taken = |n: &str| def.emitters.iter().any(|e| e.name == n);
    let first = format!("{name}_copy");
    if !taken(&first) {
        return first;
    }
    // At most `MAX_EMITTERS` names are taken, so a free suffix is found within that many tries.
    (2..=MAX_EMITTERS + 2)
        .map(|k| format!("{name}_copy{k}"))
        .find(|n| !taken(n))
        .unwrap_or_else(|| format!("{name}_copy{}", MAX_EMITTERS + 3))
}

impl VfxChange {
    /// Coalescing key: consecutive changes with one key (a slider or key drag) are one undo step.
    fn key(&self) -> Option<String> {
        match self {
            Self::SetParam(e, k, p, _) => Some(format!("param:{e}:{}:{p}", k.name())),
            Self::Key(e, KeyEdit::MoveKey(c, ..)) => Some(format!("key:{e}:{}", c.name())),
            Self::Key(e, KeyEdit::MoveColor(g, ..)) => Some(format!("color:{e}:{}", g.name())),
            Self::Budget(_) => Some("budget".into()),
            // A drag of one box field is one undo step; setting or clearing the box is its own.
            Self::FixedBounds(Some(_)) => Some("fixed_bounds".into()),
            Self::SetInputDefault { name, .. } => Some(format!("input-default:{name}")),
            _ => None,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::AssignMesh(..) => "assign mesh",
            Self::ClearMesh(..) => "clear mesh",
            Self::AddModule(..) => "add module",
            Self::RemoveModule(..) => "remove module",
            Self::SetEnabled(_, _, true) => "enable module",
            Self::SetEnabled(_, _, false) => "disable module",
            Self::SetParam(..) => "parameter",
            Self::Key(..) => "curve key",
            Self::AddEmitter(_) => "add emitter",
            Self::RemoveEmitter(_) => "remove emitter",
            Self::MoveEmitter(..) => "move emitter",
            Self::Budget(_) => "budget",
            Self::FixedBounds(Some(_)) => "fixed bounds",
            Self::FixedBounds(None) => "clear fixed bounds",
            Self::DuplicateEmitter(_) => "duplicate emitter",
            Self::PasteModule(..) => "paste module",
            Self::PromoteInput { .. } => "promote input",
            Self::RenameInput { .. } => "rename input",
            Self::DeleteInput { .. } => "delete input",
            Self::SetInputDefault { .. } => "input default",
        }
    }
}

/// The emitter a new [`VfxChange::AddEmitter`] starts as: 20 particles a second from a point, up at
/// 2 m/s, one second of life, soft additive billboards.
#[must_use]
pub fn new_emitter(name: &str) -> EmitterDef {
    EmitterDef {
        name: name.to_owned(),
        delay: 0.0,
        duration: None,
        spawn: SpawnModule {
            mode: SpawnMode::Rate(20.0),
            lifetime: RangeDef { min: 1.0, max: 1.0 },
            count_scale: 1.0,
        },
        init: InitModule {
            shape: regia_vfx::format::ShapeDef::Point,
            velocity: regia_vfx::format::VelocityDef {
                mode: regia_vfx::format::VelocityMode::Directional {
                    dir: (0.0, 0.0, 1.0),
                    spread: 20.0,
                    speed: RangeDef { min: 2.0, max: 2.0 },
                },
                inherit: 0.0,
            },
            size: RangeDef { min: 0.1, max: 0.2 },
            rotation: RangeDef::default(),
            spin: RangeDef::default(),
            color: Vec::new(),
        },
        update: UpdateModule::default(),
        render: RenderModule::default(),
    }
}

fn emitter_name(state: &DocState, index: usize) -> Result<String, PanelError> {
    state
        .def
        .emitters
        .get(index)
        .map(|e| e.name.clone())
        .ok_or_else(|| {
            err(
                "unknown_emitter",
                format!("no emitter {index} (the effect has {})", state.def.emitters.len()),
            )
        })
}

fn curve_module(c: CurveRef) -> Option<ModuleKind> {
    match c {
        CurveRef::SizeOverLife => Some(ModuleKind::SizeOverLife),
        CurveRef::AlphaOverLife => Some(ModuleKind::AlphaOverLife),
        CurveRef::RotationOverLife => Some(ModuleKind::RotationOverLife),
        CurveRef::RibbonWidth => None,
    }
}

fn gradient_module(g: GradientRef) -> Option<ModuleKind> {
    match g {
        GradientRef::InitColor => Some(ModuleKind::InitColor),
        GradientRef::ColorOverLife => Some(ModuleKind::ColorOverLife),
        GradientRef::RibbonColor => None,
    }
}

fn key_module(edit: &KeyEdit) -> Option<ModuleKind> {
    match edit {
        KeyEdit::AddKey(c, ..) | KeyEdit::MoveKey(c, ..) | KeyEdit::DeleteKey(c, ..) => curve_module(*c),
        KeyEdit::AddColor(g, ..) | KeyEdit::MoveColor(g, ..) | KeyEdit::DeleteColor(g, ..) => {
            gradient_module(*g)
        }
    }
}

/// Applies `change` to `state` and validates the result with the format's validator.
///
/// # Errors
///
/// The codes in [`ERROR_CODES`]: `vfx_editor_invalid` carries the validator's message.
pub fn apply_change(state: &mut DocState, change: &VfxChange) -> Result<(), PanelError> {
    match change {
        VfxChange::ClearMesh(i) => {
            emitter_name(state, *i)?;
            state.def.emitters[*i].render.mesh = None;
        }
        VfxChange::AssignMesh(i, path) => {
            emitter_name(state, *i)?;
            state.def.emitters[*i].render.mode = regia_vfx::format::RenderMode::Mesh;
            state.def.emitters[*i].render.mesh = Some(path.clone());
        }
        VfxChange::AddModule(i, kind) => {
            let name = emitter_name(state, *i)?;
            if kind.required() {
                return Err(err(
                    "required_module",
                    format!("`{}` is part of every emitter", kind.name()),
                ));
            }
            if !kind.addable() {
                return Err(err(
                    "not_addable",
                    format!(
                        "`{}` needs a child emitter: write the link in the .vfx.ron",
                        kind.name()
                    ),
                ));
            }
            let e = &mut state.def.emitters[*i];
            if modules::present(e, *kind)
                || state
                    .disabled
                    .iter()
                    .any(|d| d.emitter == name && d.data.kind() == *kind)
            {
                return Err(err(
                    "already_present",
                    format!("emitter `{name}` already has `{}`", kind.name()),
                ));
            }
            if let Some(data) = ModuleData::default_for(*kind) {
                modules::put(e, data);
            }
            // Ground follow and depth collision share the kernel's surface mode and exclude each
            // other in a valid asset, so adding one replaces the other.
            match kind {
                ModuleKind::GroundFollow => e.update.depth_collision = None,
                ModuleKind::DepthCollision => e.update.ground_follow = None,
                _ => {}
            }
        }
        VfxChange::RemoveModule(i, kind) => {
            let name = emitter_name(state, *i)?;
            if kind.required() {
                return Err(err(
                    "required_module",
                    format!("`{}` is part of every emitter", kind.name()),
                ));
            }
            let before = state.disabled.len();
            state
                .disabled
                .retain(|d| !(d.emitter == name && d.data.kind() == *kind));
            let removed_stash = state.disabled.len() != before;
            let taken = modules::take(&mut state.def.emitters[*i], *kind).is_some();
            if !taken && !removed_stash {
                return Err(err(
                    "not_present",
                    format!("emitter `{name}` has no `{}`", kind.name()),
                ));
            }
        }
        VfxChange::SetEnabled(i, kind, enabled) => {
            let name = emitter_name(state, *i)?;
            if kind.required() {
                return Err(err(
                    "required_module",
                    format!(
                        "`{}` is part of every emitter and cannot be disabled",
                        kind.name()
                    ),
                ));
            }
            let e = &mut state.def.emitters[*i];
            if *enabled {
                let Some(pos) = state
                    .disabled
                    .iter()
                    .position(|d| d.emitter == name && d.data.kind() == *kind)
                else {
                    if modules::present(e, *kind) {
                        return Ok(());
                    }
                    return Err(err(
                        "not_present",
                        format!("emitter `{name}` has no `{}`", kind.name()),
                    ));
                };
                let d = state.disabled.remove(pos);
                modules::put(e, d.data);
            } else if let Some(data) = modules::take(e, *kind) {
                state.disabled.push(Disabled { emitter: name, data });
            } else if !state
                .disabled
                .iter()
                .any(|d| d.emitter == name && d.data.kind() == *kind)
            {
                return Err(err(
                    "not_present",
                    format!("emitter `{name}` has no `{}`", kind.name()),
                ));
            }
        }
        VfxChange::SetParam(i, kind, param, value) => {
            let name = emitter_name(state, *i)?;
            if state
                .disabled
                .iter()
                .any(|d| d.emitter == name && d.data.kind() == *kind)
            {
                return Err(err(
                    "module_disabled",
                    format!("`{}` of `{name}` is disabled: enable it to edit it", kind.name()),
                ));
            }
            let e = &mut state.def.emitters[*i];
            if !modules::present(e, *kind) {
                return Err(err(
                    "not_present",
                    format!("emitter `{name}` has no `{}`", kind.name()),
                ));
            }
            modules::set_param(e, *kind, param, value).map_err(|pe| match pe {
                ParamError::Unknown(m) => err("unknown_param", m),
                ParamError::BadValue(m) => err("bad_value", m),
            })?;
        }
        VfxChange::Key(i, edit) => {
            let name = emitter_name(state, *i)?;
            if let Some(kind) = key_module(edit)
                && state
                    .disabled
                    .iter()
                    .any(|d| d.emitter == name && d.data.kind() == kind)
            {
                return Err(err(
                    "module_disabled",
                    format!(
                        "`{}` of `{name}` is disabled: enable it to edit its keys",
                        kind.name()
                    ),
                ));
            }
            apply_key_edit(&mut state.def.emitters[*i], edit).map_err(|ke| match ke {
                KeyError::BadValue(m) => err("bad_value", m),
                KeyError::BadIndex(m) => err("bad_index", m),
                KeyError::TooMany(m) => err("too_many", m),
            })?;
        }
        VfxChange::AddEmitter(name) => {
            let name = name.trim();
            if name.is_empty() {
                return Err(err("bad_value", "an emitter needs a name"));
            }
            if state.def.emitters.len() >= MAX_EMITTERS {
                return Err(err(
                    "too_many",
                    format!("an effect holds at most {MAX_EMITTERS} emitters in the editor"),
                ));
            }
            state.def.emitters.push(new_emitter(name));
        }
        VfxChange::RemoveEmitter(i) => {
            let name = emitter_name(state, *i)?;
            state.def.emitters.remove(*i);
            state.disabled.retain(|d| d.emitter != name);
        }
        VfxChange::MoveEmitter(from, to) => {
            emitter_name(state, *from)?;
            let len = state.def.emitters.len();
            if *to >= len {
                return Err(err(
                    "bad_index",
                    format!("no position {to} (the effect has {len} emitters)"),
                ));
            }
            let e = state.def.emitters.remove(*from);
            state.def.emitters.insert(*to, e);
        }
        VfxChange::Budget(b) => {
            if *b == 0 {
                return Err(err("bad_value", "`budget` must be at least 1"));
            }
            state.def.system.budget = *b;
        }
        VfxChange::FixedBounds(bounds) => {
            if bounds.is_some_and(|b| !b.is_valid()) {
                return Err(err(
                    "bad_value",
                    "fixed bounds must be finite with `min` <= `max` on every axis",
                ));
            }
            state.def.system.bounds = *bounds;
        }
        VfxChange::DuplicateEmitter(i) => {
            let name = emitter_name(state, *i)?;
            if state.def.emitters.len() >= MAX_EMITTERS {
                return Err(err(
                    "too_many",
                    format!("an effect holds at most {MAX_EMITTERS} emitters in the editor"),
                ));
            }
            let copy_name = duplicate_name(&state.def, &name);
            let mut copy = state.def.emitters[*i].clone();
            copy.name.clone_from(&copy_name);
            // An event child spawns only through a parent link: the copy gets a twin of each link
            // that names the source.
            if copy.spawn.mode == SpawnMode::Event {
                for parent in &mut state.def.emitters {
                    let twins: Vec<_> = parent
                        .update
                        .events
                        .iter()
                        .filter(|link| link.child == name)
                        .map(|link| {
                            let mut twin = link.clone();
                            twin.child.clone_from(&copy_name);
                            twin
                        })
                        .collect();
                    parent.update.events.extend(twins);
                }
            }
            let stashed: Vec<Disabled> = state
                .disabled
                .iter()
                .filter(|d| d.emitter == name)
                .map(|d| Disabled {
                    emitter: copy_name.clone(),
                    data: d.data.clone(),
                })
                .collect();
            state.disabled.extend(stashed);
            state.def.emitters.insert(*i + 1, copy);
        }
        VfxChange::PasteModule(i, clip) => {
            let name = emitter_name(state, *i)?;
            let kind = clip.values.kind();
            if kind == ModuleKind::Events {
                return Err(err(
                    "not_addable",
                    "`events` name child emitters: write the link in the .vfx.ron",
                ));
            }
            if state
                .disabled
                .iter()
                .any(|d| d.emitter == name && d.data.kind() == kind)
            {
                return Err(err(
                    "module_disabled",
                    format!(
                        "`{}` of `{name}` is disabled: enable it to paste into it",
                        kind.name()
                    ),
                ));
            }
            paste_into(&mut state.def.emitters[*i], &clip.values);
        }
        VfxChange::PromoteInput { emitter, field, name } => {
            regia_vfx::inputs::promote_field(&mut state.def, emitter, field, name).map_err(input_err)?;
        }
        VfxChange::RenameInput { from, to } => {
            regia_vfx::inputs::rename_input(&mut state.def, from, to).map_err(input_err)?;
        }
        VfxChange::DeleteInput { name } => {
            regia_vfx::inputs::delete_input(&mut state.def, name).map_err(input_err)?;
        }
        VfxChange::SetInputDefault { name, value } => {
            regia_vfx::inputs::set_default(&mut state.def, name, value.clone()).map_err(input_err)?;
        }
    }
    state.def.validate().map_err(|e| err("invalid", e.to_string()))
}

fn input_err(error: regia_vfx::inputs::InputError) -> PanelError {
    err(error.code(), error.message())
}

/// One reversible change (one undo step) to the effect at `path`. Undo and redo leave the open
/// document alone when another effect session has been opened since.
pub struct VfxEdit {
    session: u64,
    path: String,
    before: DocState,
    after: DocState,
    key: Option<String>,
    label: &'static str,
}

impl VfxEdit {
    fn set(world: &mut World, session: u64, path: &str, state: &DocState) {
        let saved = {
            let Some(mut panel) = world.get_resource_mut::<VfxEditorPanel>() else {
                return;
            };
            if panel.session != session || panel.doc.as_ref().is_none_or(|doc| doc.path != path) {
                // The step belongs to an effect session that is no longer open: nothing to change.
                return;
            }
            let revision = panel.bump();
            let def = state.def.clone();
            if let Some(doc) = panel.doc.as_mut() {
                doc.state = state.clone();
                doc.revision = revision;
            }
            // A rename moves override keys before they are classified against the new defaults.
            panel.inputs.reload_asset(&def);
            regia_vfx::inputs::saved_overrides(&panel.inputs)
        };
        world
            .get_resource_or_insert_with(regia_scene::effect_inputs::LevelEffectInputs::default)
            .upsert_editor_copy(path, saved);
    }
}

impl EditorCommand for VfxEdit {
    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::session(
            crate::command::scope::VFX,
            self.session,
        )]
    }
    fn apply(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.path, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, self.session, &self.path, &self.before);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<VfxEdit>() else {
            return false;
        };
        if self.key.is_some()
            && self.key == next.key
            && self.session == next.session
            && self.path == next.path
        {
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn changes_level_state(&self) -> bool {
        // The `.vfx.ron` file is its own document: keeping level state untouched leaves level dirty
        // tracking accurate and lets `UndoStack::prune` drop closed-effect entries.
        false
    }

    fn description(&self) -> String {
        format!("VFX: {}", self.label)
    }
}

/// Drops [`VfxEdit`] entries whose effect session is no longer open from the shared [`UndoStack`].
pub(crate) fn prune_closed(world: &mut World) {
    let live = world
        .get_resource::<VfxEditorPanel>()
        .and_then(|panel| panel.doc.as_ref().map(|_| panel.session))
        .filter(|&session| session != 0);
    let Some(mut stack) = world.get_resource_mut::<UndoStack>() else {
        return;
    };
    stack.prune(|command| {
        (command as &dyn std::any::Any)
            .downcast_ref::<VfxEdit>()
            .is_some_and(|edit| Some(edit.session) != live)
    });
}

/// Opens the effect at the project-relative `path`.
///
/// # Errors
///
/// `vfx_editor_no_project`, `vfx_editor_bad_path`, `vfx_editor_io_failed` or
/// `vfx_editor_parse_failed` (a file the loader refuses, with the loader's message).
pub fn open_effect(world: &mut World, path: &str) -> Result<(), PanelError> {
    let root = crate::mesh_source::project_root(world)
        .ok_or_else(|| err("no_project", "no project is open; open one first"))?;
    let full = confined(&root, path, &[SUFFIX], "vfx_editor")?;
    let text =
        std::fs::read_to_string(&full).map_err(|e| err("io_failed", format!("{}: {e}", full.display())))?;
    let def = VfxSystemDef::from_ron(&text).map_err(|e| err("parse_failed", format!("{path}: {e}")))?;
    let (meshes, mesh_error) = mesh_drop::load_definition(&root, &def);
    let saved = world
        .get_resource::<regia_scene::effect_inputs::LevelEffectInputs>()
        .and_then(|level| level.editor_copy(path).map(|copy| copy.overrides.clone()));
    let mut panel = world.remove_resource::<VfxEditorPanel>().unwrap_or_default();
    panel.meshes = meshes;
    panel.inputs = match saved {
        Some(overrides) => regia_vfx::inputs::load_saved_overrides(&def, &overrides),
        None => regia_vfx::inputs::EffectInputState::from_def(&def),
    };
    let revision = panel.bump();
    panel.session = next_session();
    path.clone_into(&mut panel.ui.path_input);
    panel.doc = Some(VfxDoc {
        path: path.to_owned(),
        opened_text: text.clone(),
        opened_def: def.clone(),
        saved_text: text,
        saved_def: def.clone(),
        state: DocState {
            def,
            disabled: Vec::new(),
        },
        revision,
    });
    panel.preview = None;
    panel.ui.selected = 0;
    panel.ui.preview_disabled.clear();
    panel.ui.preview_solo.clear();
    panel.last_error = mesh_error;
    world.insert_resource(panel);
    prune_closed(world);
    Ok(())
}

/// The open document's state.
fn current(world: &World) -> Result<DocState, PanelError> {
    world
        .get_resource::<VfxEditorPanel>()
        .and_then(|p| p.doc.as_ref())
        .map(|d| d.state.clone())
        .ok_or_else(|| err("no_effect", "no effect is open; pass `path` to editor.vfx_open"))
}

/// Applies `change` to the open effect as one undo step. `Ok(false)` when it changed nothing. A
/// refused change leaves the document, the undo stack and the file untouched.
///
/// # Errors
///
/// `vfx_editor_no_effect`, else [`apply_change`]'s errors.
pub fn edit_effect(world: &mut World, change: &VfxChange) -> Result<bool, PanelError> {
    let before = current(world)?;
    let loaded_mesh = if let VfxChange::AssignMesh(_, path) = change {
        let root =
            crate::mesh_source::project_root(world).ok_or_else(|| err("no_project", "no project is open"))?;
        Some((path.clone(), mesh_drop::load(&root, path)?))
    } else {
        None
    };
    let (path, session) = {
        let mut panel = world.resource_mut::<VfxEditorPanel>();
        if panel.session == 0 {
            panel.session = next_session();
        }
        let path = panel.doc.as_ref().map(|d| d.path.clone()).unwrap_or_default();
        (path, panel.session)
    };
    let mut after = before.clone();
    apply_change(&mut after, change)?;
    if after == before {
        if let Some((path, mesh)) = loaded_mesh {
            let mut panel = world.resource_mut::<VfxEditorPanel>();
            panel.meshes.insert(path, mesh);
            panel.preview = None;
            panel.ui.texture = None;
        }
        return Ok(false);
    }
    let mut command = VfxEdit {
        session,
        path,
        before,
        after,
        key: change.key(),
        label: change.label(),
    };
    command.apply_or_unwind(world);
    if let Some((path, mesh)) = loaded_mesh {
        world.resource_mut::<VfxEditorPanel>().meshes.insert(path, mesh);
    }
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    Ok(true)
}

/// Copies module `kind` of emitter `emitter` of the open effect (a disabled module's stashed values)
/// to the clipboard. Not an edit: the effect and the undo stack are untouched.
///
/// # Errors
///
/// `vfx_editor_no_effect`, else [`clip_of`]'s errors.
pub fn copy_module(world: &mut World, emitter: usize, kind: ModuleKind) -> Result<(), PanelError> {
    let state = current(world)?;
    let values = clip_of(&state, emitter, kind)?;
    let mut panel = world.get_resource_or_insert_with(VfxEditorPanel::default);
    let path = panel.doc.as_ref().map(|d| d.path.clone()).unwrap_or_default();
    panel.clipboard = Some(ModuleClip {
        path,
        emitter: state.def.emitters[emitter].name.clone(),
        values,
    });
    Ok(())
}

/// Pastes the clipboard into emitter `emitter` of the open effect (any effect's copy) as one undo
/// step. `Ok(false)` when the emitter already held those values.
///
/// # Errors
///
/// `vfx_editor_clipboard_empty`, `vfx_editor_no_effect`, else [`apply_change`]'s errors.
pub fn paste_module(world: &mut World, emitter: usize) -> Result<bool, PanelError> {
    let clip = world
        .get_resource::<VfxEditorPanel>()
        .and_then(|p| p.clipboard.clone())
        .ok_or_else(|| err("clipboard_empty", "nothing is copied: copy a module first"))?;
    edit_effect(world, &VfxChange::PasteModule(emitter, Box::new(clip)))
}

/// What a save did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveReport {
    /// Bytes written (0 when the file already held them).
    pub written: usize,
    /// Disabled modules the file does not hold (they stay in the editor's stash).
    pub disabled_not_saved: usize,
}

/// Saves the open effect atomically. A file that already holds the text to save is not touched.
///
/// # Errors
///
/// `vfx_editor_no_effect`, `vfx_editor_no_project`, `vfx_editor_serialize_failed`,
/// `vfx_editor_invalid` (never expected: every edit is validated) or `vfx_editor_io_failed`.
pub fn save_effect(world: &mut World) -> Result<SaveReport, PanelError> {
    let _span = tracing::info_span!("vfx_editor.save").entered();
    let root =
        crate::mesh_source::project_root(world).ok_or_else(|| err("no_project", "no project is open"))?;
    let mut panel = world.remove_resource::<VfxEditorPanel>().unwrap_or_default();
    let result = (|| -> Result<_, PanelError> {
        let doc = panel
            .doc
            .as_mut()
            .ok_or_else(|| err("no_effect", "no effect is open"))?;
        doc.state
            .def
            .validate()
            .map_err(|e| err("invalid", e.to_string()))?;
        let text = doc.text_to_save()?;
        let full = confined(&root, &doc.path, &[SUFFIX], "vfx_editor")?;
        let on_disk = std::fs::read_to_string(&full).ok();
        let written = if on_disk.as_deref() == Some(text.as_str()) {
            0
        } else {
            write_atomic(&full, &text, "vfx_editor")?;
            text.len()
        };
        doc.saved_text = text;
        doc.saved_def = doc.state.def.clone();
        Ok(SaveReport {
            written,
            disabled_not_saved: doc.state.disabled.len(),
        })
    })();
    world.insert_resource(panel);
    result
}

/// Undoes the last editor step (any panel's: the stack is shared). `true` when one was undone.
pub fn undo(world: &mut World) -> bool {
    if !world.contains_resource::<UndoStack>() {
        return false;
    }
    world.resource_scope::<UndoStack, bool>(|w, mut s| s.undo(w))
}

/// Redoes the last undone editor step. `true` when one was redone.
pub fn redo(world: &mut World) -> bool {
    if !world.contains_resource::<UndoStack>() {
        return false;
    }
    world.resource_scope::<UndoStack, bool>(|w, mut s| s.redo(w))
}

/// A fresh effect file's text: one emitter, the current format version.
#[must_use]
pub fn template(name: &str) -> VfxSystemDef {
    VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: name.to_owned(),
        system: regia_vfx::format::SystemModule::default(),
        emitters: vec![new_emitter("main")],
    }
}

#[cfg(test)]
mod input_tests;
#[cfg(test)]
mod tests;
