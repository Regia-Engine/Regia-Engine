// SPDX-License-Identifier: MPL-2.0
//! The sprite frame clip editor: build a 2D sprite animation from sheet cells, give each frame its
//! own duration, preview playback and put the clip on a sprite entity. Agent surface:
//! `editor.sprite_clip_edit` (`book/agents/sprite-clips.md`).
//!
//! A clip is a `regia_2d::SpriteClip` data asset (`*.data.ron`, the shared data asset envelope read
//! and written by `regia_asset::data_asset::DataAssetFile`), so the file is the same one the runtime
//! loads through `regia_2d::SpriteClipPlayer::clip_path`.
//!
//! Every change to a clip is one [`SpriteClipEdit`] on the editor's undo stack; consecutive changes
//! to one frame's duration (a drag) coalesce into one step. Several clips can be open at once (one
//! is active), so undoing an edit to a clip that is no longer active still lands on that clip.
//! Preview time is view state and never goes on the undo stack. Putting a clip on an entity is one
//! undo step that adds the player and points the entity's sprite at the first frame.

use std::collections::BTreeMap;

use regia_2d::{ClipFrame, Sprite, SpriteClip, SpriteClipPlayer, SpriteSource};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset::data_asset::{DataAssetError, DataAssetFile, ReflectAsset};
use regia_ecs::prelude::*;
use regia_ecs::reflect::{TypePath, TypeRegistry};
use serde_json::{Value, json};

use crate::command::{AddComponent, CommandGroup, CommandTouch, EditorCommand, UndoStack, resolve_entity};
use crate::data_panels::{PanelError, confined, write_atomic};
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/sprite-clips.md";

/// The file suffix of a clip (the data asset suffix).
pub const CLIP_SUFFIX: &str = regia_asset::data_asset::DATA_ASSET_SUFFIX;

/// The duration a new frame gets when none is given, in milliseconds.
pub const DEFAULT_FRAME_MS: u32 = 100;

fn err(code: &str, message: impl Into<String>) -> PanelError {
    PanelError::new(&format!("sprite_clip_{code}"), message)
}

/// A registry holding only the clip types: reading and writing a clip file never depends on what
/// the edit world's game registered.
fn clip_registry() -> TypeRegistry {
    let mut registry = TypeRegistry::default();
    registry.register::<SpriteClip>();
    registry.register_type_data::<SpriteClip, ReflectAsset>();
    registry
}

/// Canonical `.data.ron` text of `clip`.
///
/// # Errors
///
/// `sprite_clip_serialize_failed` when the value does not serialize.
pub fn clip_to_ron(clip: &SpriteClip) -> Result<String, PanelError> {
    DataAssetFile::to_ron(clip, &clip_registry()).map_err(|e| err("serialize_failed", e.to_string()))
}

/// Reads a clip from `.data.ron` text.
///
/// # Errors
///
/// `sprite_clip_wrong_type` when the file holds another data asset type; `sprite_clip_parse_failed`
/// for any other decode error.
pub fn clip_from_ron(text: &str) -> Result<SpriteClip, PanelError> {
    let file = DataAssetFile::parse(text, &clip_registry()).map_err(|e| match e {
        DataAssetError::UnknownType(t) => err(
            "wrong_type",
            format!("the file holds a `{t}`, not a regia_2d::frame_clip::SpriteClip"),
        ),
        other => err("parse_failed", other.to_string()),
    })?;
    file.value
        .downcast_ref::<SpriteClip>()
        .cloned()
        .ok_or_else(|| err("wrong_type", "the file does not hold a sprite clip"))
}

/// One change to a clip: what a widget or `editor.sprite_clip_edit` asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum ClipChange {
    /// The sheet (atlas path; empty keeps the sprite's own atlas).
    Sheet(String),
    /// The cell size `(width, height)` in pixels.
    CellSize(u32, u32),
    /// The pixel offset of the top-left cell.
    Offset([u32; 2]),
    /// The gap between cells.
    Spacing([u32; 2]),
    /// Loop (true) or play once and hold the last frame (false).
    Looping(bool),
    /// Inserts frames at an index (`None` = at the end).
    Insert(Option<usize>, Vec<ClipFrame>),
    /// Removes `count` frames starting at an index.
    Remove(usize, usize),
    /// Moves the frame at the first index to the second.
    Move(usize, usize),
    /// Sets the duration (ms) of the frame at an index.
    Duration(usize, u32),
    /// Sets the duration (ms) of every frame.
    AllDurations(u32),
    /// Sets the cell `(column, row)` of the frame at an index.
    Cell(usize, u32, u32),
}

impl ClipChange {
    /// Coalescing key: consecutive changes with one key (a drag on one value) are one undo step.
    fn key(&self) -> Option<String> {
        match self {
            Self::CellSize(..) => Some("cell_size".into()),
            Self::Offset(_) => Some("offset".into()),
            Self::Spacing(_) => Some("spacing".into()),
            Self::Duration(i, _) => Some(format!("duration:{i}")),
            Self::AllDurations(_) => Some("durations".into()),
            _ => None,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Sheet(_) => "sheet",
            Self::CellSize(..) => "cell size",
            Self::Offset(_) => "offset",
            Self::Spacing(_) => "spacing",
            Self::Looping(_) => "looping",
            Self::Insert(..) => "add frames",
            Self::Remove(..) => "remove frames",
            Self::Move(..) => "move frame",
            Self::Duration(..) => "frame duration",
            Self::AllDurations(_) => "all durations",
            Self::Cell(..) => "frame cell",
        }
    }
}

fn duration_ok(ms: u32) -> Result<u32, PanelError> {
    if ms == 0 || ms > regia_2d::frame_clip::MAX_FRAME_DURATION_MS {
        return Err(err(
            "bad_value",
            format!(
                "a frame lasts 1 to {} ms, not {ms}",
                regia_2d::frame_clip::MAX_FRAME_DURATION_MS
            ),
        ));
    }
    Ok(ms)
}

fn index_ok(clip: &SpriteClip, i: usize) -> Result<usize, PanelError> {
    if i >= clip.frames.len() {
        return Err(err(
            "bad_index",
            format!("no frame {i} (the clip has {})", clip.frames.len()),
        ));
    }
    Ok(i)
}

/// Applies `change` to `clip`, validating it.
///
/// # Errors
///
/// `sprite_clip_bad_value` for a zero cell size or a duration outside 1 ms to one hour,
/// `sprite_clip_bad_index` for a frame that does not exist, `sprite_clip_too_many_frames` past
/// `regia_2d::frame_clip::MAX_CLIP_FRAMES`.
pub fn apply_change(clip: &mut SpriteClip, change: &ClipChange) -> Result<(), PanelError> {
    match change {
        ClipChange::Sheet(s) => clip.sheet = s.trim().to_owned(),
        ClipChange::CellSize(w, h) => {
            if *w == 0 || *h == 0 {
                return Err(err(
                    "bad_value",
                    format!("a cell is at least 1 x 1 pixel, not {w} x {h}"),
                ));
            }
            clip.cell_width = *w;
            clip.cell_height = *h;
        }
        ClipChange::Offset(o) => clip.sheet_offset = *o,
        ClipChange::Spacing(s) => clip.spacing = *s,
        ClipChange::Looping(l) => clip.looping = *l,
        ClipChange::Insert(at, frames) => {
            let max = regia_2d::frame_clip::MAX_CLIP_FRAMES;
            if clip.frames.len().saturating_add(frames.len()) > max {
                return Err(err(
                    "too_many_frames",
                    format!("a clip holds at most {max} frames"),
                ));
            }
            for f in frames {
                duration_ok(f.duration_ms)?;
            }
            let at = match at {
                None => clip.frames.len(),
                Some(i) if *i <= clip.frames.len() => *i,
                Some(i) => {
                    return Err(err(
                        "bad_index",
                        format!("cannot insert at {i} (the clip has {} frames)", clip.frames.len()),
                    ));
                }
            };
            clip.frames.splice(at..at, frames.iter().copied());
        }
        ClipChange::Remove(i, count) => {
            index_ok(clip, *i)?;
            let end = i.saturating_add(*count).min(clip.frames.len());
            clip.frames.drain(*i..end);
        }
        ClipChange::Move(from, to) => {
            index_ok(clip, *from)?;
            index_ok(clip, *to)?;
            let frame = clip.frames.remove(*from);
            clip.frames.insert(*to, frame);
        }
        ClipChange::Duration(i, ms) => {
            let ms = duration_ok(*ms)?;
            let i = index_ok(clip, *i)?;
            clip.frames[i].duration_ms = ms;
        }
        ClipChange::AllDurations(ms) => {
            let ms = duration_ok(*ms)?;
            for f in &mut clip.frames {
                f.duration_ms = ms;
            }
        }
        ClipChange::Cell(i, column, row) => {
            let i = index_ok(clip, *i)?;
            clip.frames[i].column = *column;
            clip.frames[i].row = *row;
        }
    }
    Ok(())
}

/// The frames of one sheet row: `count` cells from `first_column`, each shown for `duration_ms`.
#[must_use]
pub fn row_frames(row: u32, first_column: u32, count: u32, duration_ms: u32) -> Vec<ClipFrame> {
    (0..count)
        .map(|i| ClipFrame::new(first_column.saturating_add(i), row, duration_ms))
        .collect()
}

/// One open clip.
#[derive(Clone, Debug)]
pub struct ClipDoc {
    /// Project-relative path of the `.data.ron`.
    pub path: String,
    /// The clip as the file holds it (`None` for a new clip not saved yet).
    pub saved: Option<SpriteClip>,
    /// The clip being edited.
    pub clip: SpriteClip,
}

impl ClipDoc {
    /// Whether the edited clip differs from the file (a new clip is always dirty).
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.clip)
    }
}

/// The preview of the active clip: view state, never on the undo stack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipPreview {
    /// Milliseconds since the clip started (wrapped by the cycle when looping, capped at the end
    /// when it plays once).
    pub time_ms: u64,
    /// Whether the preview advances with editor time.
    pub playing: bool,
}

/// The sprite clip editor's state (a resource of the edit world).
#[derive(Resource, Debug, Default)]
pub struct SpriteClipEditor {
    docs: BTreeMap<String, ClipDoc>,
    active: Option<String>,
    preview: ClipPreview,
    /// UI scratch: the path box.
    pub path_input: String,
}

impl SpriteClipEditor {
    /// The path of the clip file the panel shows.
    pub(crate) fn active_path(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// The active clip.
    #[must_use]
    pub fn doc(&self) -> Option<&ClipDoc> {
        self.active.as_ref().and_then(|p| self.docs.get(p))
    }

    /// The open clip at `path`.
    #[must_use]
    pub fn doc_at(&self, path: &str) -> Option<&ClipDoc> {
        self.docs.get(path)
    }

    /// The preview state.
    #[must_use]
    pub fn preview(&self) -> &ClipPreview {
        &self.preview
    }

    /// The frame index the preview shows (`None` without an active clip or frames).
    #[must_use]
    pub fn preview_frame(&self) -> Option<usize> {
        let clip = &self.doc()?.clip;
        clip.frame_at_ns(self.preview.time_ms.saturating_mul(1_000_000))
    }

    /// Project-relative paths of every open clip, sorted.
    #[must_use]
    pub fn open_paths(&self) -> Vec<String> {
        self.docs.keys().cloned().collect()
    }

    /// Whether any open clip has unsaved edits.
    #[must_use]
    pub fn has_dirty(&self) -> bool {
        self.docs.values().any(ClipDoc::dirty)
    }
}

fn wrap_ms(clip: &SpriteClip, time_ms: u64) -> u64 {
    let cycle = clip.cycle_ms();
    if cycle == 0 {
        0
    } else if clip.looping {
        time_ms % cycle
    } else {
        time_ms.min(cycle)
    }
}

/// One reversible clip change (one undo step).
pub struct SpriteClipEdit {
    path: String,
    before: SpriteClip,
    after: SpriteClip,
    key: Option<String>,
    label: &'static str,
}

impl SpriteClipEdit {
    fn set(&self, world: &mut World, clip: &SpriteClip) {
        let mut editor = world.get_resource_or_insert_with(SpriteClipEditor::default);
        if let Some(doc) = editor.docs.get_mut(&self.path) {
            doc.clip = clip.clone();
        }
        // The preview clock stays inside the edited clip's cycle.
        let time = editor.preview.time_ms;
        if let Some(active) = editor.doc().map(|d| d.clip.clone()) {
            editor.preview.time_ms = wrap_ms(&active, time);
        }
    }
}

impl EditorCommand for SpriteClipEdit {
    fn changes_nothing(&self) -> bool {
        self.before == self.after
    }

    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        vec![crate::command::HistoryScope::path(
            crate::command::scope::SPRITE_CLIP,
            &self.path,
        )]
    }
    fn apply(&mut self, world: &mut World) {
        self.set(world, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        self.set(world, &self.before);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<SpriteClipEdit>() else {
            return false;
        };
        if self.key.is_some() && self.key == next.key && self.path == next.path {
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::asset(
            self.path.clone(),
            Some(self.label.to_owned()),
        )]
    }

    fn description(&self) -> String {
        format!("Sprite clip: {}", self.label)
    }
}

fn project_root(world: &World) -> Result<std::path::PathBuf, PanelError> {
    crate::mesh_source::project_root(world)
        .ok_or_else(|| err("no_project", "no project is open; open one first"))
}

fn full_path(world: &World, path: &str) -> Result<std::path::PathBuf, PanelError> {
    let root = project_root(world)?;
    confined(&root, path, &[CLIP_SUFFIX], "sprite_clip")
}

fn activate(world: &mut World, doc: ClipDoc) {
    let mut editor = world.get_resource_or_insert_with(SpriteClipEditor::default);
    let same = editor.active.as_deref() == Some(doc.path.as_str());
    editor.path_input.clone_from(&doc.path);
    editor.active = Some(doc.path.clone());
    let clip = doc.clip.clone();
    editor.docs.insert(doc.path.clone(), doc);
    if same {
        editor.preview.time_ms = wrap_ms(&clip, editor.preview.time_ms);
    } else {
        editor.preview = ClipPreview::default();
    }
}

/// Opens the clip at the project-relative `path` and makes it active. A clip already open with
/// unsaved edits stays as edited; an unedited one is read again from the file.
///
/// # Errors
///
/// `sprite_clip_no_project`, `sprite_clip_bad_path`, `sprite_clip_io_failed`,
/// `sprite_clip_wrong_type` or `sprite_clip_parse_failed`.
pub fn open_clip(world: &mut World, path: &str) -> Result<(), PanelError> {
    let full = full_path(world, path)?;
    if let Some(doc) = world
        .get_resource::<SpriteClipEditor>()
        .and_then(|e| e.docs.get(path))
        .filter(|d| d.dirty())
        .cloned()
    {
        activate(world, doc);
        return Ok(());
    }
    let text =
        std::fs::read_to_string(&full).map_err(|e| err("io_failed", format!("{}: {e}", full.display())))?;
    let clip = clip_from_ron(&text)?;
    activate(
        world,
        ClipDoc {
            path: path.to_owned(),
            saved: Some(clip.clone()),
            clip,
        },
    );
    Ok(())
}

/// Starts a new clip at `path` (written on [`save_clip`]) and makes it active.
///
/// # Errors
///
/// `sprite_clip_no_project`, `sprite_clip_bad_path`, or `sprite_clip_exists` when the file or an
/// open clip already has that path.
pub fn new_clip(world: &mut World, path: &str, clip: SpriteClip) -> Result<(), PanelError> {
    let full = full_path(world, path)?;
    let open = world
        .get_resource::<SpriteClipEditor>()
        .is_some_and(|e| e.docs.contains_key(path));
    if open || full.exists() {
        return Err(err("exists", format!("`{path}` already exists; open it instead")));
    }
    if let Err(e) = clip.validate() {
        return Err(err("bad_value", e.to_string()));
    }
    activate(
        world,
        ClipDoc {
            path: path.to_owned(),
            saved: None,
            clip,
        },
    );
    Ok(())
}

/// Applies `changes` to the active clip, all or nothing, as one undo step. `Ok(false)` when they
/// changed nothing.
///
/// # Errors
///
/// `sprite_clip_no_clip` when none is active, else [`apply_change`]'s errors.
pub fn edit_clip(world: &mut World, changes: &[ClipChange]) -> Result<bool, PanelError> {
    let (path, before) = world
        .get_resource::<SpriteClipEditor>()
        .and_then(|e| e.doc())
        .map(|d| (d.path.clone(), d.clip.clone()))
        .ok_or_else(|| err("no_clip", "no sprite clip is open; pass `path`"))?;
    let mut after = before.clone();
    for change in changes {
        apply_change(&mut after, change)?;
    }
    if after == before {
        return Ok(false);
    }
    let (key, label) = match changes {
        [one] => (one.key(), one.label()),
        _ => (None, "edit"),
    };
    let mut command = SpriteClipEdit {
        path,
        before,
        after,
        key,
        label,
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    Ok(true)
}

/// Saves the open clip at `path`. An unedited clip is left alone (returns 0); an edited or new
/// one is written atomically in the data asset envelope.
///
/// # Errors
///
/// `sprite_clip_no_clip`, `sprite_clip_no_project`, `sprite_clip_bad_path`,
/// `sprite_clip_bad_value`, `sprite_clip_serialize_failed` or `sprite_clip_io_failed`.
pub fn save_clip_at(world: &mut World, path: &str) -> Result<usize, PanelError> {
    let doc = world
        .get_resource::<SpriteClipEditor>()
        .and_then(|e| e.docs.get(path))
        .cloned()
        .ok_or_else(|| err("no_clip", format!("sprite clip `{path}` is not open")))?;
    if !doc.dirty() {
        return Ok(0);
    }
    doc.clip.validate().map_err(|e| err("bad_value", e.to_string()))?;
    let full = full_path(world, &doc.path)?;
    let text = clip_to_ron(&doc.clip)?;
    write_atomic(&full, &text, "sprite_clip")?;
    let mut editor = world.get_resource_or_insert_with(SpriteClipEditor::default);
    if let Some(d) = editor.docs.get_mut(&doc.path) {
        d.saved = Some(doc.clip.clone());
    }
    Ok(text.len())
}

/// Saves the active clip. An unedited clip is left alone (the file keeps its bytes); an edited or
/// new one is written atomically in the data asset envelope. Returns the bytes written (0 when
/// nothing was written).
///
/// # Errors
///
/// `sprite_clip_no_clip`, `sprite_clip_no_project`, `sprite_clip_bad_path`,
/// `sprite_clip_bad_value` (a clip that does not validate), `sprite_clip_serialize_failed` or
/// `sprite_clip_io_failed`.
pub fn save_clip(world: &mut World) -> Result<usize, PanelError> {
    let path = world
        .get_resource::<SpriteClipEditor>()
        .and_then(|e| e.active.clone())
        .ok_or_else(|| err("no_clip", "no sprite clip is open"))?;
    save_clip_at(world, &path)
}

/// Moves the preview of the active clip: to `time_ms`, to the start of `frame`, or by `step`
/// frames (wrapping when the clip loops, clamped when it plays once). View state: never an undo
/// step. Returns the frame shown.
///
/// # Errors
///
/// `sprite_clip_no_clip`, or `sprite_clip_empty` when the clip has no frames.
pub fn seek_preview(
    world: &mut World,
    time_ms: Option<u64>,
    frame: Option<usize>,
    step: Option<i64>,
) -> Result<usize, PanelError> {
    let mut editor = world.get_resource_or_insert_with(SpriteClipEditor::default);
    let clip = editor
        .doc()
        .map(|d| d.clip.clone())
        .ok_or_else(|| err("no_clip", "no sprite clip is open"))?;
    if clip.frames.is_empty() {
        return Err(err("empty", "the clip has no frames"));
    }
    let last = clip.frames.len() - 1;
    let start_ms = |i: usize| clip.frame_start_ns(i).unwrap_or(0) / 1_000_000;
    if let Some(t) = time_ms {
        editor.preview.time_ms = wrap_ms(&clip, t);
    }
    if let Some(f) = frame {
        editor.preview.time_ms = start_ms(f.min(last));
    }
    if let Some(s) = step {
        let current = editor.preview_frame().unwrap_or(0);
        let len = clip.frames.len() as i64;
        let target = if clip.looping {
            (current as i64 + s.rem_euclid(len)).rem_euclid(len)
        } else {
            (current as i64).saturating_add(s).clamp(0, len - 1)
        };
        editor.preview.time_ms = start_ms(target as usize);
    }
    Ok(editor.preview_frame().unwrap_or(0))
}

/// Advances the preview by `dt_ms` when it is playing (the panel calls this once per drawn frame).
pub fn tick_preview(world: &mut World, dt_ms: u64) {
    let Some(mut editor) = world.get_resource_mut::<SpriteClipEditor>() else {
        return;
    };
    if !editor.preview.playing {
        return;
    }
    if let Some(clip) = editor.doc().map(|d| d.clip.clone()) {
        let t = editor.preview.time_ms.saturating_add(dt_ms);
        editor.preview.time_ms = wrap_ms(&clip, t);
    }
}

/// Starts or stops the preview's playback (view state).
pub fn set_preview_playing(world: &mut World, playing: bool) {
    world
        .get_resource_or_insert_with(SpriteClipEditor::default)
        .preview
        .playing = playing;
}

fn ensure_registered(world: &mut World) {
    let registry = world
        .get_resource_or_insert_with(AppTypeRegistry::default)
        .clone();
    let mut registry = registry.write();
    if registry.get(std::any::TypeId::of::<SpriteClipPlayer>()).is_none() {
        registry.register::<SpriteClipPlayer>();
    }
    if registry.get(std::any::TypeId::of::<Sprite>()).is_none() {
        registry.register::<Sprite>();
    }
}

/// Puts the active clip on `entity` (which must have a `Sprite`) as one undo step: adds (or
/// replaces) its `SpriteClipPlayer`, naming the clip's path and holding a copy of the clip, and
/// points the sprite at the clip's first frame (and the clip's sheet, when it names one).
///
/// # Errors
///
/// `sprite_clip_no_clip`, `sprite_clip_entity_not_found`, `sprite_clip_not_a_sprite` or
/// `sprite_clip_assign_failed`.
pub fn assign_clip(world: &mut World, entity: Entity) -> Result<(), PanelError> {
    let doc = world
        .get_resource::<SpriteClipEditor>()
        .and_then(|e| e.doc())
        .cloned()
        .ok_or_else(|| err("no_clip", "no sprite clip is open"))?;
    let entity = resolve_entity(world, entity.to_bits()).ok_or_else(|| {
        err(
            "entity_not_found",
            format!("entity {} does not exist", entity.to_bits()),
        )
    })?;
    let Some(sprite) = world.get::<Sprite>(entity).cloned() else {
        return Err(err(
            "not_a_sprite",
            format!("entity {} has no Sprite; add one first", entity.to_bits()),
        ));
    };
    ensure_registered(world);
    let mut player = SpriteClipPlayer::new(doc.clip.clone());
    player.clip_path.clone_from(&doc.path);
    let mut shown = sprite;
    if let Some(rect) = doc.clip.frame_rect(0) {
        shown.source = SpriteSource::Rect { rect };
    }
    if !doc.clip.sheet.is_empty() {
        shown.atlas.clone_from(&doc.clip.sheet);
    }
    // Full type paths: a short name such as `Sprite` can be ambiguous in the editor's registry.
    let failed = |e: crate::command::CommandError| err("assign_failed", e.to_string());
    let add_player = AddComponent::capture(
        world,
        entity,
        <SpriteClipPlayer as TypePath>::type_path(),
        Box::new(player),
    )
    .map_err(failed)?;
    let set_sprite = AddComponent::capture(world, entity, <Sprite as TypePath>::type_path(), Box::new(shown))
        .map_err(failed)?;
    let mut group = CommandGroup::new("Assign sprite clip");
    group.push(Box::new(add_player));
    group.push(Box::new(set_sprite));
    group.apply_or_unwind(world);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(group));
    Ok(())
}

// --------------------------------------------------------------------------------------- agent surface

fn frame_json(clip: &SpriteClip, i: usize, f: &ClipFrame) -> Value {
    json!({
        "column": f.column,
        "row": f.row,
        "duration_ms": f.duration_ms,
        "rect": clip.cell_rect(f.column, f.row),
        "start_ms": clip.frame_start_ns(i).unwrap_or(0) / 1_000_000,
    })
}

fn doc_json(world: &World) -> Value {
    let Some(editor) = world.get_resource::<SpriteClipEditor>() else {
        return json!({ "open": false });
    };
    let Some(doc) = editor.doc() else {
        return json!({ "open": false });
    };
    let clip = &doc.clip;
    let frame = editor.preview_frame();
    json!({
        "open": true,
        "path": doc.path,
        "dirty": doc.dirty(),
        "saved": doc.saved.is_some(),
        "sheet": clip.sheet,
        "cell_size": [clip.cell_width, clip.cell_height],
        "offset": clip.sheet_offset,
        "spacing": clip.spacing,
        "looping": clip.looping,
        "fps": clip.fps,
        "frame_count": clip.frames.len(),
        "cycle_ms": clip.cycle_ms(),
        "frames": clip.frames.iter().enumerate().map(|(i, f)| frame_json(clip, i, f)).collect::<Vec<_>>(),
        "preview": {
            "time_ms": editor.preview.time_ms,
            "playing": editor.preview.playing,
            "frame": frame,
            "rect": frame.and_then(|i| clip.frame_rect(i)),
            "finished": !clip.looping && clip.cycle_ms() > 0 && editor.preview.time_ms >= clip.cycle_ms(),
        },
        "open_clips": editor.docs.keys().collect::<Vec<_>>(),
    })
}

fn bad_param(key: &str, expected: &str) -> RpcError {
    RpcError::invalid_params(format!("`{key}` must be {expected}"))
}

fn opt_u64(params: &Value, key: &str) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| bad_param(key, "a non-negative integer")),
    }
}

fn opt_u32(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    opt_u64(params, key)?
        .map(|v| u32::try_from(v).map_err(|_| bad_param(key, "an integer up to 4294967295")))
        .transpose()
}

fn opt_index(params: &Value, key: &str) -> Result<Option<usize>, RpcError> {
    opt_u64(params, key)?
        .map(|v| usize::try_from(v).map_err(|_| bad_param(key, "a frame index")))
        .transpose()
}

fn req_index(params: &Value, key: &str) -> Result<usize, RpcError> {
    opt_index(params, key)?.ok_or_else(|| RpcError::invalid_params(format!("`{key}` is required")))
}

fn opt_i64(params: &Value, key: &str) -> Result<Option<i64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_i64().map(Some).ok_or_else(|| bad_param(key, "an integer")),
    }
}

fn opt_pair(params: &Value, key: &str) -> Result<Option<[u32; 2]>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) if a.len() == 2 => {
            let one = |v: &Value| {
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| bad_param(key, "two non-negative integers `[x, y]`"))
            };
            Ok(Some([one(&a[0])?, one(&a[1])?]))
        }
        Some(_) => Err(bad_param(key, "two non-negative integers `[x, y]`")),
    }
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(bad_param(key, "a string")),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    crate::data_panels::opt_bool(params, key)
}

/// The grid and looping changes a `set` (or `new`) call asks for.
fn set_changes(params: &Value) -> Result<Vec<ClipChange>, RpcError> {
    let mut out = Vec::new();
    if let Some(s) = opt_str(params, "sheet")? {
        out.push(ClipChange::Sheet(s.to_owned()));
    }
    if let Some([w, h]) = opt_pair(params, "cell_size")? {
        out.push(ClipChange::CellSize(w, h));
    }
    if let Some(o) = opt_pair(params, "offset")? {
        out.push(ClipChange::Offset(o));
    }
    if let Some(s) = opt_pair(params, "spacing")? {
        out.push(ClipChange::Spacing(s));
    }
    if let Some(l) = opt_bool(params, "looping")? {
        out.push(ClipChange::Looping(l));
    }
    Ok(out)
}

/// The frames an `add_frames` call names: `cells: [[column, row], ...]`, or `row` with
/// `first_column` (default 0) and `count`.
fn frames_of(params: &Value) -> Result<Vec<ClipFrame>, RpcError> {
    let ms = opt_u32(params, "duration_ms")?.unwrap_or(DEFAULT_FRAME_MS);
    match params.get("cells") {
        None | Some(Value::Null) => {
            let row = opt_u32(params, "row")?.ok_or_else(|| {
                RpcError::invalid_params("`add_frames` needs `cells` or `row` with `count`")
            })?;
            let count = opt_u32(params, "count")?
                .ok_or_else(|| RpcError::invalid_params("`count` is required with `row`"))?;
            let first = opt_u32(params, "first_column")?.unwrap_or(0);
            if count as usize > regia_2d::frame_clip::MAX_CLIP_FRAMES {
                return Err(err(
                    "too_many_frames",
                    format!(
                        "a clip holds at most {} frames",
                        regia_2d::frame_clip::MAX_CLIP_FRAMES
                    ),
                )
                .rpc(HINT));
            }
            Ok(row_frames(row, first, count, ms))
        }
        Some(Value::Array(cells)) => {
            if cells.len() > regia_2d::frame_clip::MAX_CLIP_FRAMES {
                return Err(err(
                    "too_many_frames",
                    format!(
                        "a clip holds at most {} frames",
                        regia_2d::frame_clip::MAX_CLIP_FRAMES
                    ),
                )
                .rpc(HINT));
            }
            cells
                .iter()
                .map(|c| {
                    let pair = c
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| bad_param("cells", "a list of `[column, row]` pairs"))?;
                    let n = |v: &Value| {
                        v.as_u64()
                            .and_then(|n| u32::try_from(n).ok())
                            .ok_or_else(|| bad_param("cells", "a list of `[column, row]` pairs"))
                    };
                    Ok(ClipFrame::new(n(&pair[0])?, n(&pair[1])?, ms))
                })
                .collect()
        }
        Some(_) => Err(bad_param("cells", "a list of `[column, row]` pairs")),
    }
}

fn sprite_clip_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = opt_str(params, "op")?.unwrap_or("get");
    if !matches!(
        op,
        "get"
            | "new"
            | "set"
            | "add_frames"
            | "remove_frames"
            | "move_frame"
            | "set_frame"
            | "save"
            | "preview"
            | "assign"
    ) {
        return Err(err(
            "bad_op",
            format!(
                "unknown op `{op}` (get, new, set, add_frames, remove_frames, move_frame, set_frame, \
                 save, preview, assign)"
            ),
        )
        .rpc(HINT));
    }
    let path = opt_str(params, "path")?;
    if op == "new" {
        let path = path.ok_or_else(|| RpcError::invalid_params("`new` needs `path` (a .data.ron)"))?;
        let mut clip = SpriteClip::default();
        for c in set_changes(params)? {
            apply_change(&mut clip, &c).map_err(|e| e.rpc(HINT))?;
        }
        new_clip(world, path, clip).map_err(|e| e.rpc(HINT))?;
    } else if let Some(path) = path {
        open_clip(world, path).map_err(|e| e.rpc(HINT))?;
    }
    let mut extra = json!({});
    match op {
        "get" | "new" => {
            if op == "get"
                && world
                    .get_resource::<SpriteClipEditor>()
                    .and_then(SpriteClipEditor::doc)
                    .is_none()
            {
                return Err(err("no_clip", "no sprite clip is open; pass `path`").rpc(HINT));
            }
        }
        "set" => {
            let changes = set_changes(params)?;
            if changes.is_empty() {
                return Err(RpcError::invalid_params(
                    "`set` needs at least one of sheet, cell_size, offset, spacing, looping",
                ));
            }
            extra["changed"] = json!(edit_clip(world, &changes).map_err(|e| e.rpc(HINT))?);
        }
        "add_frames" => {
            let frames = frames_of(params)?;
            let at = opt_index(params, "index")?;
            extra["changed"] =
                json!(edit_clip(world, &[ClipChange::Insert(at, frames)]).map_err(|e| e.rpc(HINT))?);
        }
        "remove_frames" => {
            let index = req_index(params, "index")?;
            let count = opt_index(params, "count")?.unwrap_or(1);
            extra["changed"] =
                json!(edit_clip(world, &[ClipChange::Remove(index, count)]).map_err(|e| e.rpc(HINT))?);
        }
        "move_frame" => {
            let index = req_index(params, "index")?;
            let to = req_index(params, "to")?;
            extra["changed"] =
                json!(edit_clip(world, &[ClipChange::Move(index, to)]).map_err(|e| e.rpc(HINT))?);
        }
        "set_frame" => {
            let mut changes = Vec::new();
            let all = opt_bool(params, "all")?.unwrap_or(false);
            let ms = opt_u32(params, "duration_ms")?;
            if all {
                let ms = ms.ok_or_else(|| RpcError::invalid_params("`all` needs `duration_ms`"))?;
                changes.push(ClipChange::AllDurations(ms));
            } else {
                let index = req_index(params, "index")?;
                if let Some(ms) = ms {
                    changes.push(ClipChange::Duration(index, ms));
                }
                match (opt_u32(params, "column")?, opt_u32(params, "row")?) {
                    (None, None) => {}
                    (Some(c), Some(r)) => changes.push(ClipChange::Cell(index, c, r)),
                    _ => return Err(RpcError::invalid_params("give `column` and `row` together")),
                }
            }
            if changes.is_empty() {
                return Err(RpcError::invalid_params(
                    "`set_frame` needs `duration_ms`, or `column` and `row`",
                ));
            }
            extra["changed"] = json!(edit_clip(world, &changes).map_err(|e| e.rpc(HINT))?);
        }
        "save" => {
            extra["written"] = json!(save_clip(world).map_err(|e| e.rpc(HINT))?);
        }
        "preview" => {
            let playing = opt_bool(params, "playing")?;
            let time_ms = opt_u64(params, "time_ms")?;
            let frame = opt_index(params, "frame")?;
            let step = opt_i64(params, "step")?;
            if time_ms.is_some() || frame.is_some() || step.is_some() {
                seek_preview(world, time_ms, frame, step).map_err(|e| e.rpc(HINT))?;
            } else if world
                .get_resource::<SpriteClipEditor>()
                .and_then(SpriteClipEditor::doc)
                .is_none()
            {
                return Err(err("no_clip", "no sprite clip is open; pass `path`").rpc(HINT));
            }
            if let Some(p) = playing {
                set_preview_playing(world, p);
            }
        }
        "assign" => {
            let entity = crate::gameplay_panel::entity_param(params, "entity")?
                .ok_or_else(|| RpcError::invalid_params("`assign` needs `entity`"))?;
            assign_clip(world, entity).map_err(|e| e.rpc(HINT))?;
            extra["entity"] = json!(entity.to_bits());
        }
        other => {
            return Err(err(
                "bad_op",
                format!(
                    "unknown op `{other}` (get, new, set, add_frames, remove_frames, move_frame, set_frame, \
                     save, preview, assign)"
                ),
            )
            .rpc(HINT));
        }
    }
    let mut out = doc_json(world);
    if let (Value::Object(out), Value::Object(extra)) = (&mut out, extra) {
        out.extend(extra);
    }
    out["undo_depth"] = json!(world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth));
    Ok(out)
}

const EDIT_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "op",
        kind: "string",
        required: false,
        description: "get (default), new, set, add_frames, remove_frames, move_frame, set_frame, save, preview \
            or assign.",
    },
    ParamSchema {
        name: "path",
        kind: "string",
        required: false,
        description: "Project-relative clip path (`….data.ron`): opens it (new: creates it in memory; \
            save writes it).",
    },
    ParamSchema {
        name: "sheet",
        kind: "string",
        required: false,
        description: "new/set: the atlas the frames come from (empty keeps the sprite's own atlas).",
    },
    ParamSchema {
        name: "cell_size",
        kind: "array",
        required: false,
        description: "new/set: `[width, height]` of one cell in pixels (at least 1 x 1).",
    },
    ParamSchema {
        name: "offset",
        kind: "array",
        required: false,
        description: "new/set: `[x, y]` pixel offset of the top-left cell.",
    },
    ParamSchema {
        name: "spacing",
        kind: "array",
        required: false,
        description: "new/set: `[x, y]` gap in pixels between cells.",
    },
    ParamSchema {
        name: "looping",
        kind: "boolean",
        required: false,
        description: "new/set: loop (true) or play once and hold the last frame (false).",
    },
    ParamSchema {
        name: "cells",
        kind: "array",
        required: false,
        description: "add_frames: `[[column, row], ...]` cells to add, in play order.",
    },
    ParamSchema {
        name: "row",
        kind: "integer",
        required: false,
        description: "add_frames: add `count` cells of this sheet row (instead of `cells`); set_frame: the \
            frame's new row (with `column`).",
    },
    ParamSchema {
        name: "first_column",
        kind: "integer",
        required: false,
        description: "add_frames with `row`: the first column (default 0).",
    },
    ParamSchema {
        name: "count",
        kind: "integer",
        required: false,
        description: "add_frames with `row`: how many cells; remove_frames: how many frames (default 1).",
    },
    ParamSchema {
        name: "column",
        kind: "integer",
        required: false,
        description: "set_frame: the frame's new column (with `row`).",
    },
    ParamSchema {
        name: "duration_ms",
        kind: "integer",
        required: false,
        description: "add_frames: each new frame's duration (default 100); set_frame: the frame's duration \
            (1 to 3600000 ms).",
    },
    ParamSchema {
        name: "all",
        kind: "boolean",
        required: false,
        description: "set_frame: apply `duration_ms` to every frame.",
    },
    ParamSchema {
        name: "index",
        kind: "integer",
        required: false,
        description: "add_frames: insert before this frame (default at the end); remove_frames, move_frame, \
            set_frame: the frame.",
    },
    ParamSchema {
        name: "to",
        kind: "integer",
        required: false,
        description: "move_frame: the frame's new index.",
    },
    ParamSchema {
        name: "time_ms",
        kind: "integer",
        required: false,
        description: "preview: show the frame at this time (wrapped when looping, clamped when not).",
    },
    ParamSchema {
        name: "frame",
        kind: "integer",
        required: false,
        description: "preview: show the start of this frame.",
    },
    ParamSchema {
        name: "step",
        kind: "integer",
        required: false,
        description: "preview: move by this many frames (negative goes back).",
    },
    ParamSchema {
        name: "playing",
        kind: "boolean",
        required: false,
        description: "preview: start or stop playback in the editor.",
    },
    ParamSchema {
        name: "entity",
        kind: "integer",
        required: false,
        description: "assign: the sprite entity that plays the clip.",
    },
];

/// The sprite clip editor's agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.sprite_clip_edit",
            tool: "sprite_clip_edit",
            description: "The sprite frame clip editor: create or open a 2D sprite animation (a regia_2d \
                SpriteClip data asset), set its sheet grid, add, remove, reorder and retime frames (each \
                change one undo step), save it, scrub or play the preview (view state, not undoable), \
                or put it on a sprite entity (one undo step).",
            params: EDIT_PARAMS,
            result: "{ open, path, dirty, saved, sheet, cell_size: [w, h], offset: [x, y], spacing: [x, y], \
                looping, fps, frame_count, cycle_ms, frames: [{ column, row, duration_ms, rect: [x, y, w, h], \
                start_ms }], preview: { time_ms, playing, frame, rect, finished }, open_clips, undo_depth, \
                changed?, written?, entity? }",
            mutating: true,
            permission: Permission::Assets,
        },
        sprite_clip_edit as Handler,
    )]
}

pub(crate) mod autosave;
pub mod panel;

#[cfg(test)]
mod tests;
