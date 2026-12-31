// SPDX-License-Identifier: MPL-2.0
//! Recently placed entries, favorite kinds and kind descriptions for the Create menu, the
//! command palette, the Outliner's Change kind menu and the empty-level quick-create buttons
//! (ADR-13268).
//!
//! [`CreatePicks`] is per-user view state saved in the open project's [`PICKS_FILE`]: the last
//! [`RECENT_PLACED_LEN`] kinds and assets placed (Create menu, palette, quick-create, content drops),
//! the last [`RECENT_KIND_CHANGES_LEN`] kinds picked in Change kind, and the ordered favorites.
//! It is never on the undo stack and never part of a level. The list rules (newest first, once,
//! capped; favorites toggle at the end; a moved favorite lands before or after another) are in
//! [`crate::kind_picks`]. [`kind_description`] reads a kind's text from the reflected doc comment
//! of the component (or shape variant) it makes.

use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_ecs::reflect::{TypeInfo, Typed};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::kind_picks::{DropSide, move_favorite as move_in_list, note_recent, toggle_favorite};

/// The per-user picks file, relative to the project root.
pub const PICKS_FILE: &str = ".regia/create_picks.ron";
/// How many placed kinds and assets the recently placed list keeps.
pub const RECENT_PLACED_LEN: usize = 10;
/// How many Change kind picks the recent list keeps.
pub const RECENT_KIND_CHANGES_LEN: usize = 8;
/// The most favorites kept (a toggle past it is refused).
pub const MAX_FAVORITES: usize = 24;
/// The empty-level quick-create kinds, in button order (favorites follow them).
pub const STARTER_KINDS: [&str; 6] = [
    "directional_light",
    "player_start",
    "plane",
    "cuboid",
    "point_light",
    "camera",
];

/// One recently placed entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Placed {
    /// A Create kind (`editor.create_entity { kind }`).
    Kind(String),
    /// An asset dropped into the level (mesh, sound or prefab), by project-relative path.
    Asset(String),
}

/// The recently placed list, the Change kind recents and the favorites of the open project.
/// Saved to [`PICKS_FILE`]; never on the undo stack and never part of a level.
#[derive(Resource, Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CreatePicks {
    /// Placed kinds and assets, newest first.
    #[serde(default)]
    pub placed: Vec<Placed>,
    /// Kinds picked in Change kind, newest first.
    #[serde(default)]
    pub kind_changes: Vec<String>,
    /// Favorite kinds, in the user's order.
    #[serde(default)]
    pub favorites: Vec<String>,
    /// The file it was loaded from (and is saved to).
    #[serde(skip)]
    pub path: Option<PathBuf>,
    /// Bumped by every change.
    #[serde(skip)]
    pub revision: u64,
    /// The project root the picks belong to (`None`: no project, in memory only). A different
    /// open project reloads the picks from its own file.
    #[serde(skip)]
    pub root: Option<PathBuf>,
    /// Why the file at `path` must not be overwritten: it exists but did not read or parse.
    #[serde(skip)]
    pub refuse_save: Option<String>,
}

impl CreatePicks {
    /// Reads a picks file. A missing file is the default; a file that exists but does not read
    /// or parse is also the default, logged, with [`refuse_save`](Self::refuse_save) set.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let mut picks = match regia_agent::confined_fs::read_to_string(path) {
            Ok(text) => ron::from_str::<Self>(&text).unwrap_or_else(|err| {
                tracing::warn!(
                    target: "regia_editor",
                    "create picks {}: {err} (kept as is; fix or delete the file to save picks again)",
                    path.display()
                );
                Self {
                    refuse_save: Some(format!("{} does not parse: {err}", path.display())),
                    ..Self::default()
                }
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                tracing::warn!(target: "regia_editor", "create picks {}: {err} (kept as is)", path.display());
                Self {
                    refuse_save: Some(format!("{} cannot be read: {err}", path.display())),
                    ..Self::default()
                }
            }
        };
        picks.path = Some(path.to_path_buf());
        picks
    }

    /// Writes the picks to their file (atomically); picks without a file stay in memory.
    ///
    /// # Errors
    /// The write failure, as text; the [`refuse_save`](Self::refuse_save) reason when the file on
    /// disk did not read or parse (it is not overwritten).
    pub fn save(&self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(reason) = &self.refuse_save {
            return Err(format!("not saved: {reason}"));
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let text = ron::ser::to_string_pretty(self, regia_core::ron_pretty()).map_err(|e| e.to_string())?;
        crate::atomic_write::write_atomic(path, text.as_bytes())
    }

    /// Whether `kind` is a favorite.
    #[must_use]
    pub fn is_favorite(&self, kind: &str) -> bool {
        self.favorites.iter().any(|f| f == kind)
    }
}

/// The open project's root, if any.
fn open_root(world: &World) -> Option<&Path> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.as_deref())
}

/// The picks when they belong to the open project (picks left from a previously open project
/// read as none until [`picks`] reloads them).
#[must_use]
pub fn current_picks(world: &World) -> Option<&CreatePicks> {
    world
        .get_resource::<CreatePicks>()
        .filter(|picks| picks.root.as_deref() == open_root(world))
}

/// Loads the open project's picks when the world holds none for it.
pub fn ensure_loaded(world: &mut World) {
    if current_picks(world).is_some() {
        return;
    }
    let root = open_root(world).map(Path::to_path_buf);
    let mut picks = match &root {
        Some(root) => CreatePicks::load(&root.join(PICKS_FILE)),
        None => CreatePicks::default(),
    };
    picks.root = root;
    picks.revision = world
        .get_resource::<CreatePicks>()
        .map_or(0, |old| old.revision + 1);
    world.insert_resource(picks);
}

/// The open project's picks, loaded from [`PICKS_FILE`] the first time and again whenever
/// another project is opened.
pub fn picks(world: &mut World) -> &CreatePicks {
    ensure_loaded(world);
    world.resource::<CreatePicks>()
}

/// Changes the picks with `edit` and saves them. A picks file that did not read or parse is not
/// overwritten: the edit stays in memory until the file is fixed or deleted, then the file is
/// read again and the edit is applied to it.
pub fn edit_picks<R>(world: &mut World, edit: impl FnOnce(&mut CreatePicks) -> R) -> R {
    ensure_loaded(world);
    let mut picks = world.resource_mut::<CreatePicks>();
    if picks.refuse_save.is_some()
        && let Some(path) = picks.path.clone()
    {
        let reread = CreatePicks::load(&path);
        if reread.refuse_save.is_none() {
            let (root, revision) = (picks.root.clone(), picks.revision);
            *picks = CreatePicks {
                root,
                revision,
                ..reread
            };
        }
    }
    let out = edit(&mut picks);
    picks.revision += 1;
    if let Err(err) = picks.save() {
        tracing::warn!(target: "regia_editor", "create picks: {err}");
    }
    out
}

/// Puts a placed kind or asset at the front of the recently placed list.
pub fn record_placed(world: &mut World, placed: Placed) {
    edit_picks(world, |picks| {
        note_recent(&mut picks.placed, placed, RECENT_PLACED_LEN)
    });
}

/// Puts a Change kind pick at the front of its recent list.
pub fn record_kind_change(world: &mut World, kind: &str) {
    edit_picks(world, |picks| {
        note_recent(&mut picks.kind_changes, kind.to_string(), RECENT_KIND_CHANGES_LEN);
    });
}

/// Every kind a favorite may name: the Create kinds, then the Change kind kinds not among them.
#[must_use]
pub fn known_kinds() -> Vec<&'static str> {
    let mut kinds = crate::shapes::create_kinds();
    let change = crate::change_kind::LIGHT_KINDS
        .iter()
        .map(|(kind, _, _)| *kind)
        .chain(crate::change_kind::COLLIDER_KINDS.iter().map(|(kind, _)| *kind))
        .chain(crate::change_kind::CAMERA_KINDS.iter().map(|(kind, _)| *kind));
    for kind in change {
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    kinds
}

/// Why a favorite edit was refused (each has a stable lowercase code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickError {
    /// The kind is not one of [`known_kinds`].
    UnknownKind,
    /// The kind is not a favorite.
    NotFavorite,
    /// [`MAX_FAVORITES`] favorites are kept already.
    FavoritesFull,
}

impl PickError {
    /// The stable code (`create_picks_unknown_kind`, ...).
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownKind => "create_picks_unknown_kind",
            Self::NotFavorite => "create_picks_not_favorite",
            Self::FavoritesFull => "create_picks_favorites_full",
        }
    }
}

/// Makes `kind` a favorite (at the end) or not. Returns whether the list changed.
///
/// # Errors
/// [`PickError::UnknownKind`] for a kind outside [`known_kinds`]; [`PickError::FavoritesFull`]
/// when adding past [`MAX_FAVORITES`].
pub fn set_favorite(world: &mut World, kind: &str, on: bool) -> Result<bool, PickError> {
    if !known_kinds().contains(&kind) {
        return Err(PickError::UnknownKind);
    }
    let current = picks(world);
    if current.is_favorite(kind) == on {
        return Ok(false);
    }
    if on && current.favorites.len() >= MAX_FAVORITES {
        return Err(PickError::FavoritesFull);
    }
    edit_picks(world, |picks| {
        toggle_favorite(&mut picks.favorites, kind.to_string())
    });
    Ok(true)
}

/// Moves favorite `kind` before or after favorite `target`.
///
/// # Errors
/// [`PickError::NotFavorite`] when either is not a favorite.
pub fn move_favorite(world: &mut World, kind: &str, target: &str, side: DropSide) -> Result<(), PickError> {
    let current = picks(world);
    if !current.is_favorite(kind) || !current.is_favorite(target) {
        return Err(PickError::NotFavorite);
    }
    edit_picks(world, |picks| {
        move_in_list(&mut picks.favorites, &kind.to_string(), &target.to_string(), side);
    });
    Ok(())
}

/// Moves favorite `kind` to position `to` of the list (clamped to the end).
///
/// # Errors
/// [`PickError::NotFavorite`] when `kind` is not a favorite.
pub fn move_favorite_to(world: &mut World, kind: &str, to: usize) -> Result<(), PickError> {
    let current = picks(world);
    let Some(from) = current.favorites.iter().position(|f| f == kind) else {
        return Err(PickError::NotFavorite);
    };
    let last = current.favorites.len() - 1;
    let to = to.min(last);
    if to == from {
        return Ok(());
    }
    let target = current.favorites[to].clone();
    let side = if to > from {
        DropSide::After
    } else {
        DropSide::Before
    };
    move_favorite(world, kind, &target, side)
}

/// The label of a kind in the editor's language: the Create entry's label, else the Change kind
/// menu's, else the kind itself.
#[must_use]
pub fn kind_label(kind: &str) -> String {
    if let Some(action) = crate::shapes::ACTOR_ENTRIES
        .iter()
        .find(|action| crate::shapes::actor_kind(action) == kind)
    {
        return action.label_text();
    }
    if regia_render::PrimitiveShape::KINDS.contains(&kind) {
        return crate::shapes::shape_label(kind);
    }
    crate::change_kind::COLLIDER_KINDS
        .iter()
        .chain(crate::change_kind::CAMERA_KINDS.iter())
        .find(|(k, _)| *k == kind)
        .map_or_else(|| kind.to_string(), |(_, label)| (*label).to_string())
}

/// The label of a placed entry: its kind's label, or an asset's file name.
#[must_use]
pub fn placed_label(placed: &Placed) -> String {
    match placed {
        Placed::Kind(kind) => kind_label(kind),
        Placed::Asset(path) => path.rsplit('/').next().unwrap_or(path).to_string(),
    }
}

/// The description of a placed entry: its kind's [`kind_description`], or an asset's path.
#[must_use]
pub fn placed_description(placed: &Placed) -> Option<String> {
    match placed {
        Placed::Kind(kind) => kind_description(kind),
        Placed::Asset(path) => Some(tr!(
            "ed-create-picks-asset-description",
            "Asset { $path }",
            path = path
        )),
    }
}

/// The doc comment of a reflected type.
fn type_doc<T: Typed>() -> Option<&'static str> {
    T::type_info().docs()
}

/// The doc comment of field `field` of a reflected struct.
fn field_doc<T: Typed>(field: &str) -> Option<&'static str> {
    match T::type_info() {
        TypeInfo::Struct(info) => info.field(field)?.docs(),
        _ => None,
    }
}

/// The doc comment of the variant of a reflected enum whose name, lowercased, is `kind` without
/// its underscores (`conical_frustum` → `ConicalFrustum`).
fn variant_doc<T: Typed>(kind: &str) -> Option<&'static str> {
    let wanted = kind.replace('_', "");
    match T::type_info() {
        TypeInfo::Enum(info) => info
            .iter()
            .find(|variant| variant.name().to_lowercase() == wanted)?
            .docs(),
        _ => None,
    }
}

/// The raw doc comment a kind is described by.
fn kind_doc(kind: &str) -> Option<&'static str> {
    use regia_render as render;
    match kind {
        "player_start" => type_doc::<regia_framework::player::PlayerStart>(),
        "trigger_volume" => field_doc::<regia_physics::Collider>("sensor"),
        "point_light" => type_doc::<render::PointLight>(),
        "spot_light" => type_doc::<render::SpotLight>(),
        "directional_light" => type_doc::<render::DirectionalLight>(),
        "rect_light" => type_doc::<render::RectLight>(),
        "tube_light" => type_doc::<render::TubeLight>(),
        "camera" | "camera_perspective" => type_doc::<render::Camera>(),
        "camera_orthographic" => field_doc::<render::Camera>("ortho_size"),
        "reflection_capture" => type_doc::<render::LocalCapture>(),
        "audio_emitter" => type_doc::<regia_audio::AudioEmitter>(),
        "decal" => type_doc::<regia_vfx::StaticDecal>(),
        "post_process_volume" => type_doc::<render::PostVolume>(),
        "spline" => type_doc::<regia_scene::spline::Spline>(),
        "nav_link" => type_doc::<regia_nav::NavLinkAnchor>(),
        "smart_object" => type_doc::<regia_ai::SmartObject>(),
        "water_plane" => type_doc::<regia_terrain::water_body::WaterBody>(),
        "fog_volume" => type_doc::<regia_render::FogVolumeComponent>(),
        "river" | "lake" | "ocean_edge" => {
            crate::water_spline::WaterKind::parse(kind).map(crate::water_spline::WaterKind::description)
        }
        _ => match kind.strip_prefix("collider_") {
            Some(shape) => variant_doc::<regia_physics::ColliderShape>(shape),
            None => variant_doc::<render::PrimitiveShape>(kind),
        },
    }
}

/// Whether [`kind_description`] would return `Some` for `kind`, without allocating.
#[must_use]
pub(crate) fn has_kind_description(kind: &str) -> bool {
    kind_doc(kind).is_some_and(|doc| !doc.trim().is_empty())
}

/// The description of a kind: the first paragraph of the doc comment of the component (or shape
/// variant) it makes, with code marks and link brackets taken out. `None` for an unknown kind or
/// a type compiled without reflect documentation.
#[must_use]
pub fn kind_description(kind: &str) -> Option<String> {
    let doc = kind_doc(kind)?;
    let paragraph = crate::inspector::tooltip::first_paragraph(doc)?;
    Some(plain_doc_text(&paragraph))
}

/// `text` with backticks removed and every `[label](target)` or `[label]` link shown as `label`.
#[must_use]
pub fn plain_doc_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' | '[' | ']' => {
                if c == ']' && chars.peek() == Some(&'(') {
                    // Skip a link's `(target)`.
                    let mut depth = 0usize;
                    for skipped in chars.by_ref() {
                        match skipped {
                            '(' => depth += 1,
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Visits the kinds that [`quick_create_kinds`] returns in the same order without allocating
/// per-kind `String`s on the idle path.
pub(crate) fn for_each_quick_create_kind(world: &World, mut visit: impl FnMut(&str)) {
    for kind in STARTER_KINDS {
        if !crate::feature_profiles::kind_hidden(world, kind) {
            visit(kind);
        }
    }
    let Some(picks) = current_picks(world) else {
        return;
    };
    if picks.favorites.is_empty() {
        return;
    }
    let create = crate::shapes::create_kinds();
    for (idx, favorite) in picks.favorites.iter().enumerate() {
        let kind = favorite.as_str();
        if !STARTER_KINDS.contains(&kind)
            && !picks.favorites[..idx].iter().any(|prev| prev == favorite)
            && create.contains(&kind)
            && !crate::feature_profiles::kind_hidden(world, kind)
        {
            visit(kind);
        }
    }
}

/// The kinds the empty-level quick-create buttons offer: [`STARTER_KINDS`], then the favorites
/// that are Create kinds, without kinds the feature profile hides.
#[must_use]
pub fn quick_create_kinds(world: &World) -> Vec<String> {
    let create = crate::shapes::create_kinds();
    let favorites = current_picks(world)
        .map(|p| p.favorites.clone())
        .unwrap_or_default();
    let mut kinds: Vec<String> = STARTER_KINDS.iter().map(|k| (*k).to_string()).collect();
    for favorite in favorites {
        if create.contains(&favorite.as_str()) && !kinds.contains(&favorite) {
            kinds.push(favorite);
        }
    }
    kinds.retain(|kind| !crate::feature_profiles::kind_hidden(world, kind));
    kinds
}

/// Places a recently placed entry again: a kind through [`crate::shapes::create_kind`] at the
/// focus point, an asset through the content drop at the editor camera's target. Each is one
/// undo step and moves the entry to the front of the list. Returns the status line.
///
/// # Errors
/// The create or drop failure, as text.
pub fn place(world: &mut World, placed: &Placed) -> Result<String, String> {
    match placed {
        Placed::Kind(kind) => crate::shapes::create_kind(world, kind, None).map(|_| {
            tr!(
                "ed-create-picks-placed",
                "{ $label } placed",
                label = kind_label(kind)
            )
        }),
        Placed::Asset(path) => place_asset(world, path),
    }
}

/// Drops `path` along the editor camera's view ray (eye to target), as a release over the
/// viewport's center would. The frame's own drop aim is put back afterwards.
fn place_asset(world: &mut World, path: &str) -> Result<String, String> {
    let aim = world
        .get_resource::<crate::viewport::EditorCamera>()
        .map(|camera| {
            let eye = camera.eye();
            crate::content::ViewportDropAim {
                origin: eye,
                direction: (camera.target - eye).normalize_or_zero(),
                target_depth: camera.distance,
            }
        });
    let kept = world.get_resource::<crate::content::ViewportDropAim>().copied();
    if let Some(aim) = aim {
        world.insert_resource(aim);
    }
    let result = crate::content::drop_at_aim(world, path);
    match kept {
        Some(kept) => world.insert_resource(kept),
        None if aim.is_some() => {
            world.remove_resource::<crate::content::ViewportDropAim>();
        }
        None => {}
    }
    result.map_err(str::to_string)
}

// ---------------------------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------------------------

/// What a click in the picks sections asked for (applied after the draw).
#[derive(Debug, Clone, PartialEq, Eq)]
enum MenuPick {
    Place(Placed),
    Favorite(String, bool),
    Move(String, String, DropSide),
}

/// The hovered or focused entry's description, under a separator, wrapped (the picker's
/// description pane). Nothing when no entry is hovered.
pub fn description_pane(ui: &mut egui::Ui, description: Option<String>) {
    ui.separator();
    let text = description.unwrap_or_else(|| {
        tr!(
            "ed-create-picks-description-hint",
            "Hover an entry to read what it makes."
        )
    });
    ui.add(egui::Label::new(egui::RichText::new(text).weak()).wrap());
}

/// Notes `kind`'s description when `response` is hovered or focused.
fn note_hover(
    response: &egui::Response,
    hovered: &mut Option<Option<String>>,
    description: impl FnOnce() -> Option<String>,
) {
    if response.hovered() || response.has_focus() {
        *hovered = Some(description());
    }
}

/// The favorites of `world` that the Create menu shows (Create kinds the feature profile does
/// not hide), in order.
fn create_favorites(world: &World, picks: &CreatePicks) -> Vec<String> {
    let create = crate::shapes::create_kinds();
    picks
        .favorites
        .iter()
        .filter(|kind| create.contains(&kind.as_str()) && !crate::feature_profiles::kind_hidden(world, kind))
        .cloned()
        .collect()
}

/// The Create menu's Recently placed and Favorites submenus, drawn above its entries. Returns a
/// toast line when an entry was placed.
pub fn create_menu_sections(ui: &mut egui::Ui, world: &mut World) -> Option<String> {
    ensure_loaded(world);
    let picks = world.resource::<CreatePicks>().clone();
    let mut pick: Option<MenuPick> = None;
    {
        let world: &World = world;
        ui.menu_button(tr!("ed-create-picks-recently-placed", "Recently placed"), |ui| {
            let mut hovered = None;
            let mut shown = 0usize;
            for entry in &picks.placed {
                if let Placed::Kind(kind) = entry
                    && crate::feature_profiles::kind_hidden(world, kind)
                {
                    continue;
                }
                shown += 1;
                let response = ui.button(placed_label(entry));
                note_hover(&response, &mut hovered, || placed_description(entry));
                if response.clicked() {
                    pick = Some(MenuPick::Place(entry.clone()));
                    ui.close();
                }
            }
            if shown == 0 {
                ui.weak(tr!("ed-create-picks-nothing-placed", "Nothing placed yet"));
            }
            description_pane(ui, hovered.flatten());
        });
        ui.menu_button(tr!("ed-create-picks-favorites", "Favorites"), |ui| {
            let favorites = create_favorites(world, &picks);
            let mut hovered = None;
            for (at, kind) in favorites.iter().enumerate() {
                ui.horizontal(|ui| {
                    let label = kind_label(kind);
                    let response = ui.button(&label);
                    note_hover(&response, &mut hovered, || kind_description(kind));
                    if response.clicked() {
                        pick = Some(MenuPick::Place(Placed::Kind(kind.clone())));
                        ui.close();
                    }
                    if let Some(prev) = at.checked_sub(1).and_then(|i| favorites.get(i)) {
                        let up = tr!("ed-create-picks-move-up", "Move { $label } up", label = label);
                        if crate::a11y_audit::glyph_button(ui, "\u{25b2}", &up).clicked() {
                            pick = Some(MenuPick::Move(kind.clone(), prev.clone(), DropSide::Before));
                        }
                    }
                    if let Some(next) = favorites.get(at + 1) {
                        let down = tr!("ed-create-picks-move-down", "Move { $label } down", label = label);
                        if crate::a11y_audit::glyph_button(ui, "\u{25bc}", &down).clicked() {
                            pick = Some(MenuPick::Move(kind.clone(), next.clone(), DropSide::After));
                        }
                    }
                    let remove = tr!(
                        "ed-create-picks-remove-favorite",
                        "Remove { $label } from favorites",
                        label = label
                    );
                    if crate::a11y_audit::glyph_button(ui, "\u{2605}", &remove).clicked() {
                        pick = Some(MenuPick::Favorite(kind.clone(), false));
                    }
                });
            }
            if favorites.is_empty() {
                ui.weak(tr!("ed-create-picks-no-favorites", "No favorites yet"));
            }
            ui.menu_button(tr!("ed-create-picks-add-favorite", "Add favorite"), |ui| {
                let mut hovered_add = None;
                for kind in crate::shapes::create_kinds() {
                    if picks.is_favorite(kind) || crate::feature_profiles::kind_hidden(world, kind) {
                        continue;
                    }
                    let response = ui.button(kind_label(kind));
                    note_hover(&response, &mut hovered_add, || kind_description(kind));
                    if response.clicked() {
                        pick = Some(MenuPick::Favorite(kind.to_string(), true));
                    }
                }
                description_pane(ui, hovered_add.flatten());
            });
            description_pane(ui, hovered.flatten());
        });
    }
    ui.separator();
    match pick? {
        MenuPick::Place(entry) => Some(place(world, &entry).unwrap_or_else(|err| {
            tr!(
                "ed-create-picks-place-failed",
                "Create failed: { $error }",
                error = err
            )
        })),
        MenuPick::Favorite(kind, on) => set_favorite(world, &kind, on).err().map(pick_error_text),
        MenuPick::Move(kind, target, side) => move_favorite(world, &kind, &target, side)
            .err()
            .map(pick_error_text),
    }
}

/// The status line of a refused favorite edit, in the editor's language.
fn pick_error_text(err: PickError) -> String {
    match err {
        PickError::UnknownKind => tr!("ed-create-picks-unknown-kind", "That kind cannot be a favorite"),
        PickError::NotFavorite => tr!("ed-create-picks-not-favorite", "That kind is not a favorite"),
        PickError::FavoritesFull => tr!(
            "ed-create-picks-favorites-full",
            "At most { $max } favorites",
            max = MAX_FAVORITES
        ),
    }
}

/// The ranking bonus the command palette gives a row id of a recently placed kind: `create.<kind>`
/// shape rows and `menu:Create/<label>` actor rows. `placed` is newest first.
#[must_use]
pub fn palette_bonus(placed: &[String], row_id: &str) -> i32 {
    let kind = row_id.strip_prefix("create.").map(str::to_string).or_else(|| {
        let label = row_id.strip_prefix("menu:Create/")?;
        crate::shapes::ACTOR_ENTRIES
            .iter()
            .find(|action| action.label == label)
            .map(|action| crate::shapes::actor_kind(action).to_string())
    });
    let Some(kind) = kind else {
        return 0;
    };
    placed
        .iter()
        .position(|p| *p == kind)
        .and_then(|age| i32::try_from(age).ok())
        .map_or(0, |age| (PLACED_BONUS - age * 2).max(1))
}

/// The palette bonus of the newest placed kind (older ones get 2 less per step).
pub const PLACED_BONUS: i32 = 30;

/// The placed kinds, newest first, for the command palette.
#[must_use]
pub fn placed_kinds(world: &World) -> Vec<String> {
    current_picks(world)
        .map(|picks| {
            picks
                .placed
                .iter()
                .filter_map(|p| match p {
                    Placed::Kind(kind) => Some(kind.clone()),
                    Placed::Asset(_) => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The Change kind menu's order of `kinds`: favorites in their order, then recent picks newest
/// first, then the rest in their own order.
#[must_use]
pub fn order_kinds<'a>(picks: Option<&CreatePicks>, kinds: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let Some(picks) = picks else {
        return kinds.to_vec();
    };
    let rank = |kind: &str| -> (usize, usize) {
        if let Some(at) = picks.favorites.iter().position(|f| f == kind) {
            (0, at)
        } else if let Some(at) = picks.kind_changes.iter().position(|f| f == kind) {
            (1, at)
        } else {
            (2, 0)
        }
    };
    let mut ordered = kinds.to_vec();
    // Stable: kinds of the same rank keep their own order.
    ordered.sort_by_key(|(kind, _)| rank(kind));
    ordered
}

// ---------------------------------------------------------------------------------------------
// Agent surface
// ---------------------------------------------------------------------------------------------

fn coded(code: &str, message: impl Into<String>) -> RpcError {
    crate::gameplay_panel::reason_error(code, message)
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(RpcError::wrong_type(key, "a string")),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(RpcError::wrong_type(key, "a boolean")),
    }
}

fn opt_index(params: &Value, key: &str) -> Result<Option<usize>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| RpcError::wrong_type(key, "a non-negative integer")),
    }
}

fn pick_error(err: PickError, kind: &str) -> RpcError {
    let message = match err {
        PickError::UnknownKind => format!("unknown kind `{kind}`: one of {}", known_kinds().join(", ")),
        PickError::NotFavorite => format!("`{kind}` is not a favorite"),
        PickError::FavoritesFull => format!("at most {MAX_FAVORITES} favorites"),
    };
    coded(err.code(), message)
}

fn picks_json(world: &World) -> Value {
    let empty = CreatePicks::default();
    let picks = current_picks(world).unwrap_or(&empty);
    let placed: Vec<Value> = picks
        .placed
        .iter()
        .map(|p| {
            let mut row = match p {
                Placed::Kind(kind) => json!({ "kind": kind }),
                Placed::Asset(path) => json!({ "asset": path }),
            };
            row["label"] = json!(placed_label(p));
            row["description"] = json!(placed_description(p));
            row
        })
        .collect();
    let kinds = |list: &[String]| -> Vec<Value> {
        list.iter()
            .map(|kind| json!({ "kind": kind, "label": kind_label(kind), "description": kind_description(kind) }))
            .collect()
    };
    json!({
        "placed": placed,
        "kind_changes": kinds(&picks.kind_changes),
        "favorites": kinds(&picks.favorites),
        "quick_create": quick_create_kinds(world),
    })
}

/// `editor.create_picks { favorite?, on?, move?, to?, place? }`.
fn editor_create_picks(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    ensure_loaded(world);
    let favorite = opt_str(params, "favorite")?;
    let on = opt_bool(params, "on")?;
    let moved = opt_str(params, "move")?;
    let to = opt_index(params, "to")?;
    let place_at = opt_index(params, "place")?;
    let ops =
        usize::from(favorite.is_some()) + usize::from(moved.is_some()) + usize::from(place_at.is_some());
    if ops > 1 {
        return Err(RpcError::invalid_params(
            "give one of `favorite`, `move` or `place`",
        ));
    }
    let mut changed = false;
    let mut message = None;
    if let Some(kind) = favorite {
        changed = set_favorite(world, kind, on.unwrap_or(true)).map_err(|e| pick_error(e, kind))?;
    }
    if let Some(kind) = moved {
        let to = to.ok_or_else(|| RpcError::invalid_params("`move` needs `to` (a favorites index)"))?;
        let before = picks(world).favorites.clone();
        move_favorite_to(world, kind, to).map_err(|e| pick_error(e, kind))?;
        changed = picks(world).favorites != before;
    }
    if let Some(index) = place_at {
        let entry = picks(world).placed.get(index).cloned().ok_or_else(|| {
            coded(
                "create_picks_no_such_pick",
                format!("no recently placed entry {index}"),
            )
        })?;
        let line = place(world, &entry).map_err(|err| coded("create_picks_place_failed", err))?;
        changed = true;
        message = Some(line);
    }
    let mut out = picks_json(world);
    out["changed"] = json!(changed);
    if let Some(message) = message {
        out["message"] = json!(message);
    }
    Ok(out)
}

/// The methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.create_picks",
            tool: "create_picks",
            description: "The Create menu's recently placed list (kinds and assets, newest first, kept per project in .regia/create_picks.ron), the Change kind recents, the ordered favorites with each kind's label and description (from the component's doc comment) and the empty-level quick-create kinds. With `favorite` (+ `on`, default true) adds or removes a favorite; with `move` + `to` moves a favorite to that index; with `place` places recently placed entry `place` again (one undo step). Errors carry data.reason create_picks_unknown_kind, create_picks_not_favorite, create_picks_favorites_full, create_picks_no_such_pick or create_picks_place_failed.",
            params: &[
                ParamSchema {
                    name: "favorite",
                    kind: "string",
                    required: false,
                    description: "A kind to add to or remove from the favorites (a Create kind or a Change kind kind).",
                },
                ParamSchema {
                    name: "on",
                    kind: "boolean",
                    required: false,
                    description: "With `favorite`: true adds (the default), false removes.",
                },
                ParamSchema {
                    name: "move",
                    kind: "string",
                    required: false,
                    description: "A favorite to move; needs `to`.",
                },
                ParamSchema {
                    name: "to",
                    kind: "integer",
                    required: false,
                    description: "With `move`: the favorites index it moves to (clamped to the end).",
                },
                ParamSchema {
                    name: "place",
                    kind: "integer",
                    required: false,
                    description: "Place the recently placed entry at this index again.",
                },
            ],
            result: "{ placed: [{ kind | asset, label, description }], kind_changes: [{ kind, label, description }], favorites: [{ kind, label, description }], quick_create, changed, message? }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_create_picks as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An edit world (scene types registered) with `dir` as the open project.
    fn project_app(dir: &Path) -> regia_app::App {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.world_mut().insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.to_path_buf()),
        });
        app
    }

    #[test]
    fn recently_placed_updates_on_placement_and_survives_a_restart() {
        let dir = regia_test_utils::unique_temp_dir("create-picks-recent");
        let mut app = project_app(&dir);
        let world = app.world_mut();
        crate::shapes::create_kind(world, "cuboid", None).expect("cuboid");
        crate::shapes::create_kind(world, "sphere", None).expect("sphere");
        crate::shapes::create_kind(world, "cuboid", None).expect("cuboid again");
        assert_eq!(
            picks(world).placed,
            [Placed::Kind("cuboid".into()), Placed::Kind("sphere".into())]
        );
        // A restart: a new edit world reads the project's file.
        let mut restarted_app = project_app(&dir);
        let restarted = restarted_app.world_mut();
        assert_eq!(
            picks(restarted).placed,
            [Placed::Kind("cuboid".into()), Placed::Kind("sphere".into())]
        );
        assert!(dir.join(PICKS_FILE).is_file());
        // Placing again from the list is one undo step and keeps it newest first.
        let entry = picks(restarted).placed[1].clone();
        place(restarted, &entry).expect("place again");
        assert_eq!(restarted.resource::<crate::command::UndoStack>().undo_depth(), 1);
        assert_eq!(picks(restarted).placed[0], Placed::Kind("sphere".into()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn favorites_reorder_and_persist() {
        let dir = regia_test_utils::unique_temp_dir("create-picks-favorites");
        let mut app = project_app(&dir);
        let world = app.world_mut();
        for kind in ["point_light", "cuboid", "camera"] {
            assert_eq!(set_favorite(world, kind, true), Ok(true));
        }
        assert_eq!(
            set_favorite(world, "not_a_kind", true),
            Err(PickError::UnknownKind)
        );
        move_favorite(world, "camera", "point_light", DropSide::Before).expect("move");
        assert_eq!(picks(world).favorites, ["camera", "point_light", "cuboid"]);
        move_favorite_to(world, "camera", 9).expect("move to end");
        assert_eq!(picks(world).favorites, ["point_light", "cuboid", "camera"]);
        assert_eq!(
            move_favorite(world, "sphere", "cuboid", DropSide::After),
            Err(PickError::NotFavorite)
        );
        let mut restarted_app = project_app(&dir);
        let restarted = restarted_app.world_mut();
        assert_eq!(picks(restarted).favorites, ["point_light", "cuboid", "camera"]);
        // View state, not a document edit.
        assert!(restarted.get_resource::<crate::command::UndoStack>().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn descriptions_come_from_the_kind_docs() {
        let cuboid = kind_description("cuboid").expect("cuboid doc");
        assert_eq!(cuboid, "A box.");
        let box_collider = kind_description("collider_box").expect("collider doc");
        assert_eq!(box_collider, "Axis-aligned box with the given half-extents.");
        let point = kind_description("point_light").expect("point light doc");
        assert!(!point.contains('`') && !point.contains("]("), "{point}");
        for kind in known_kinds() {
            assert!(kind_description(kind).is_some(), "{kind} has no description");
        }
        assert_eq!(kind_description("not_a_kind"), None);
        assert_eq!(
            plain_doc_text("Uses [`Foo`](crate::Foo) and [`Bar`]."),
            "Uses Foo and Bar."
        );
    }

    #[test]
    fn change_kind_order_is_favorites_then_recents_then_the_rest() {
        let picks = CreatePicks {
            favorites: vec!["tube_light".into()],
            kind_changes: vec!["rect_light".into(), "spot_light".into()],
            ..CreatePicks::default()
        };
        let kinds = [
            ("point_light", "Point light"),
            ("spot_light", "Spot light"),
            ("rect_light", "Rectangle light"),
            ("tube_light", "Tube light"),
        ];
        let ordered: Vec<&str> = order_kinds(Some(&picks), &kinds)
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(ordered, ["tube_light", "rect_light", "spot_light", "point_light"]);
    }

    #[test]
    fn palette_bonus_ranks_recently_placed_rows() {
        let placed = vec!["sphere".to_string(), "point_light".to_string()];
        assert_eq!(palette_bonus(&placed, "create.sphere"), PLACED_BONUS);
        assert_eq!(
            palette_bonus(&placed, "menu:Create/Point light"),
            PLACED_BONUS - 2
        );
        assert_eq!(palette_bonus(&placed, "create.cuboid"), 0);
        assert_eq!(palette_bonus(&placed, "file.save"), 0);
    }

    /// Calls `editor.create_picks` by name through the editor's registered method table.
    fn editor_create_picks_by_name(world: &mut World, params: &Value) -> Result<Value, RpcError> {
        let (_, handler) = crate::agent_ext::all_methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.create_picks")
            .expect("editor.create_picks is registered");
        handler(world, params)
    }

    #[test]
    fn agent_method_edits_favorites_and_places_again() {
        let dir = regia_test_utils::unique_temp_dir("create-picks-agent");
        let mut app = project_app(&dir);
        let world = app.world_mut();
        let out = editor_create_picks_by_name(world, &json!({ "favorite": "camera" })).expect("favorite");
        assert_eq!(out["changed"], json!(true));
        assert_eq!(out["favorites"][0]["kind"], json!("camera"));
        assert!(out["favorites"][0]["description"].is_string());
        let err = editor_create_picks_by_name(world, &json!({ "favorite": "nope" })).expect_err("unknown");
        assert_eq!(
            crate::gameplay_panel::reason_of(&err).as_deref(),
            Some("create_picks_unknown_kind")
        );
        let err = editor_create_picks_by_name(world, &json!({ "place": 0 })).expect_err("empty");
        assert_eq!(
            crate::gameplay_panel::reason_of(&err).as_deref(),
            Some("create_picks_no_such_pick")
        );
        crate::shapes::create_kind(world, "plane", None).expect("plane");
        let out = editor_create_picks_by_name(world, &json!({ "place": 0 })).expect("place");
        assert_eq!(out["placed"][0]["kind"], json!("plane"));
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 2);
        let err =
            editor_create_picks_by_name(world, &json!({ "move": "plane", "to": 0 })).expect_err("not fav");
        assert_eq!(
            crate::gameplay_panel::reason_of(&err).as_deref(),
            Some("create_picks_not_favorite")
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
