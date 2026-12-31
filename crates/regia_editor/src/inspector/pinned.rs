// SPDX-License-Identifier: MPL-2.0
//! Pinned fields, the Inspector lock and pinned Inspector windows (spec addendum § 7.2, § 7.3;
//! P-113, P-117).
//!
//! - **Pin to top** (a field label's context menu) pins a field for its component type; pinned
//!   fields draw in a **Pinned** section at the top of that component on every entity that has
//!   it. Pins are per user: `<user config>/regia/inspector_pins.ron` ([`PINS_FILE`], format
//!   version [`INSPECTOR_PINS_FORMAT_VERSION`]), written atomically on each change.
//! - The lock button keeps the Inspector on its entity while the selection changes
//!   ([`InspectorLock`]); the lock drops when the entity is despawned.
//! - **Open pinned inspector** opens a floating Inspector window locked to the inspected entity
//!   ([`PinnedInspectors`]); several may be open, and each closes when its entity is despawned.
//!   When floating windows are OS windows (`ui.floating_windows = os` and a runner that opens
//!   them, [`crate::os_windows::os_mode_active`]) each pinned window is its own OS window: an egui
//!   deferred viewport ([`viewport_id`]) announced every root pass by [`announce_os_windows`] and
//!   drawn in its own pass by [`os_window_ui`]. **Move into the editor window** keeps one inside
//!   the editor window instead ([`PinnedInspectors::in_editor_window`]); **Move to own window**
//!   takes it out again. In single-window mode every pinned window floats inside the editor
//!   window. An OS window reopens where it last was, at its last size, for the session
//!   ([`PinnedWindowPlaces`]); one off every monitor (its monitor was unplugged) comes back onto
//!   the editor window's monitor, and a new one opens inside that monitor. The palette's
//!   **Move every pinned Inspector into the editor window** ([`INTO_EDITOR_COMMAND`]) brings
//!   them all inside from the keyboard.
//!
//! None of this is on the undo stack or dirties a document (view state).

use std::collections::BTreeMap;
use std::path::Path;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::AppTypeRegistry;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::editor_prefs::EditorConfigPaths;
use crate::selection::Selection;

/// The pins file in the user config directory.
pub const PINS_FILE: &str = "inspector_pins.ron";

/// The current `inspector_pins.ron` format version (a missing field reads as 1).
pub const INSPECTOR_PINS_FORMAT_VERSION: u32 = 1;

/// `inspector_pins.ron` on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinsFile {
    /// [`INSPECTOR_PINS_FORMAT_VERSION`].
    #[serde(default = "current_version")]
    pub format_version: u32,
    /// Pinned reflect paths per component type path, in pin order.
    #[serde(default)]
    pub pins: BTreeMap<String, Vec<String>>,
}

fn current_version() -> u32 {
    INSPECTOR_PINS_FORMAT_VERSION
}

/// Parses `inspector_pins.ron`.
///
/// # Errors
/// A RON error, or a file written by a newer editor (`format_version` above
/// [`INSPECTOR_PINS_FORMAT_VERSION`]).
pub fn parse_pins(text: &str) -> Result<PinsFile, String> {
    /// The version alone, read leniently first: a newer file may add fields this editor's
    /// `deny_unknown_fields` shape refuses, and it must be reported as newer, not as malformed.
    #[derive(Deserialize)]
    struct Version {
        #[serde(default = "current_version")]
        format_version: u32,
    }
    if let Ok(Version { format_version }) = ron::from_str::<Version>(text)
        && format_version > INSPECTOR_PINS_FORMAT_VERSION
    {
        return Err(format!(
            "written by a newer editor (format_version {format_version}, this editor reads up to {INSPECTOR_PINS_FORMAT_VERSION})"
        ));
    }
    ron::from_str(text).map_err(|e| e.to_string())
}

/// The `from` versions of the registered `inspector_pins.ron` migration steps (none: version 1 is
/// the first).
#[must_use]
pub fn pins_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The serde shape of `inspector_pins.ron` (ADR-7902: the `inspector-pins` format).
#[must_use]
pub fn pins_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[regia_core::schema::serde_field_names::<PinsFile>()])
}

/// `inspector_pins.ron`'s text for `pins`.
#[must_use]
pub fn pins_text(pins: &BTreeMap<String, Vec<String>>) -> String {
    let file = PinsFile {
        format_version: INSPECTOR_PINS_FORMAT_VERSION,
        pins: pins.clone(),
    };
    ron::ser::to_string_pretty(&file, regia_core::ron_pretty()).unwrap_or_default()
}

/// The user's pinned fields.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectorPins {
    /// Pinned reflect paths per component type path, in pin order.
    pub pins: BTreeMap<String, Vec<String>>,
    /// Whether the file was read (or there is none to read) this session.
    pub loaded: bool,
    /// Why the pins file could not be read this session (malformed, written by a newer editor, or
    /// an IO error). While it is set no pin change is made or saved, so the file is left untouched
    /// (`pins_file_unreadable`).
    pub unreadable: Option<String>,
}

impl InspectorPins {
    /// The pinned paths of component type `type_path`.
    #[must_use]
    pub fn paths(&self, type_path: &str) -> &[String] {
        self.pins.get(type_path).map_or(&[], Vec::as_slice)
    }

    /// Whether `path` of `type_path` is pinned.
    #[must_use]
    pub fn is_pinned(&self, type_path: &str, path: &str) -> bool {
        self.paths(type_path).iter().any(|p| p == path)
    }

    /// Pins (`on`) or unpins `path` of `type_path`; returns whether anything changed.
    pub fn set(&mut self, type_path: &str, path: &str, on: bool) -> bool {
        if on {
            if self.is_pinned(type_path, path) {
                return false;
            }
            self.pins
                .entry(type_path.to_owned())
                .or_default()
                .push(path.to_owned());
            return true;
        }
        let Some(paths) = self.pins.get_mut(type_path) else {
            return false;
        };
        let before = paths.len();
        paths.retain(|p| p != path);
        let changed = paths.len() != before;
        if paths.is_empty() {
            self.pins.remove(type_path);
        }
        changed
    }
}

/// The pins file path, when the editor reads user files.
fn pins_path(world: &World) -> Option<std::path::PathBuf> {
    world
        .get_resource::<EditorConfigPaths>()
        .and_then(|paths| paths.dir.as_ref().map(|dir| dir.join(PINS_FILE)))
}

/// Reads the pins file once per session (a missing, unreadable or newer file leaves no pins and
/// is reported to the log).
pub fn ensure_pins_loaded(world: &mut World) {
    if world
        .get_resource::<InspectorPins>()
        .is_some_and(|pins| pins.loaded)
    {
        return;
    }
    let mut pins = InspectorPins {
        loaded: true,
        ..Default::default()
    };
    if let Some(path) = pins_path(world) {
        match regia_agent::confined_fs::read_to_string(&path) {
            Ok(text) => match parse_pins(&text) {
                Ok(file) => pins.pins = file.pins,
                Err(err) => {
                    tracing::warn!(target: "regia_editor", "{}: {err}; left untouched", path.display());
                    pins.unreadable = Some(err);
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(target: "regia_editor", "{}: {err}; left untouched", path.display());
                pins.unreadable = Some(err.to_string());
            }
        }
    }
    world.insert_resource(pins);
}

fn save_pins(path: &Path, pins: &BTreeMap<String, Vec<String>>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    crate::atomic_write::write_atomic(path, pins_text(pins).as_bytes())
}

/// The full type path of component `component` (a type path or a short name), when registered.
#[must_use]
pub fn full_type_path(world: &World, component: &str) -> Option<String> {
    let registry = world.get_resource::<AppTypeRegistry>()?.clone();
    let registry = registry.read();
    registry
        .get_with_type_path(component)
        .or_else(|| registry.get_with_short_type_path(component))
        .map(|registration| registration.type_info().type_path().to_owned())
}

/// Pins or unpins `path` of component `component` and writes the pins file. Returns whether the
/// pins changed.
///
/// # Errors
/// The pins file could not be read this session ([`InspectorPins::unreadable`]: nothing changes and
/// the file is left untouched, so its pins are not lost), or it could not be written (the pin
/// stays for the session).
pub fn set_pin(world: &mut World, component: &str, path: &str, on: bool) -> Result<bool, String> {
    ensure_pins_loaded(world);
    if let Some(err) = &world.resource::<InspectorPins>().unreadable {
        return Err(format!("{PINS_FILE} could not be read ({err}); left untouched"));
    }
    let type_path = full_type_path(world, component).unwrap_or_else(|| component.to_owned());
    let path = path.trim_start_matches('.');
    let changed = world.resource_mut::<InspectorPins>().set(&type_path, path, on);
    if changed && let Some(file) = pins_path(world) {
        let pins = world.resource::<InspectorPins>().pins.clone();
        save_pins(&file, &pins)?;
    }
    Ok(changed)
}

/// The Inspector lock: while `entity` is set (and alive) the Inspector shows it whatever the
/// selection is.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InspectorLock {
    /// The locked entity.
    pub entity: Option<Entity>,
}

/// The locked entity, when the lock is on and the entity is alive; a dead entity's lock is
/// dropped.
pub fn locked_entity(world: &mut World) -> Option<Entity> {
    let entity = world.get_resource::<InspectorLock>()?.entity?;
    if world.get_entity(entity).is_ok() {
        return Some(entity);
    }
    world.insert_resource(InspectorLock::default());
    None
}

/// Locks the Inspector on `entity` (`Some`) or unlocks it.
pub fn set_lock(world: &mut World, entity: Option<Entity>) {
    world.insert_resource(InspectorLock { entity });
}

/// The open pinned Inspector windows, by entity, in open order.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct PinnedInspectors {
    /// One window per entity.
    pub windows: Vec<Entity>,
    /// The windows kept inside the editor window while floating windows are OS windows (each
    /// is also in [`Self::windows`]). The others are OS windows in that mode; in single-window
    /// mode every window is inside the editor window and this list is kept for when the mode
    /// changes back.
    pub in_editor_window: Vec<Entity>,
}

impl PinnedInspectors {
    /// Whether `entity`'s window is its own OS window when floating windows are OS windows
    /// (`os_mode`).
    #[must_use]
    pub fn is_os_window(&self, entity: Entity, os_mode: bool) -> bool {
        os_mode && self.windows.contains(&entity) && !self.in_editor_window.contains(&entity)
    }

    /// The windows that are their own OS windows when floating windows are OS windows
    /// (`os_mode`), in open order.
    #[must_use]
    pub fn os_windows(&self, os_mode: bool) -> Vec<Entity> {
        self.windows
            .iter()
            .copied()
            .filter(|entity| self.is_os_window(*entity, os_mode))
            .collect()
    }

    /// Closes `entity`'s window; returns whether one was open.
    pub fn close(&mut self, entity: Entity) -> bool {
        let before = self.windows.len();
        self.windows.retain(|e| *e != entity);
        self.in_editor_window.retain(|e| *e != entity);
        self.windows.len() != before
    }
}

/// Opens a pinned Inspector window on `entity`; returns `false` when one is already open.
pub fn open_pinned(world: &mut World, entity: Entity) -> bool {
    let mut pinned = world.get_resource_or_insert_with(PinnedInspectors::default);
    if pinned.windows.contains(&entity) {
        return false;
    }
    pinned.windows.push(entity);
    true
}

/// Places `entity`'s open window in its own OS window (`os_window`) or inside the editor window,
/// for when floating windows are OS windows. Returns whether the placement changed; a closed
/// window is left closed.
pub fn set_os_window(world: &mut World, entity: Entity, os_window: bool) -> bool {
    let Some(mut pinned) = world.get_resource_mut::<PinnedInspectors>() else {
        return false;
    };
    if !pinned.windows.contains(&entity) {
        return false;
    }
    let inside = pinned.in_editor_window.contains(&entity);
    if os_window && inside {
        pinned.in_editor_window.retain(|e| *e != entity);
        true
    } else if !os_window && !inside {
        pinned.in_editor_window.push(entity);
        true
    } else {
        false
    }
}

/// Closes the windows of despawned entities; returns the windows left.
pub fn live_pinned(world: &mut World) -> Vec<Entity> {
    let Some(pinned) = world.get_resource::<PinnedInspectors>() else {
        return Vec::new();
    };
    let live: Vec<Entity> = pinned
        .windows
        .iter()
        .copied()
        .filter(|entity| world.get_entity(*entity).is_ok())
        .collect();
    if live.len() != pinned.windows.len() {
        let in_editor_window = pinned
            .in_editor_window
            .iter()
            .copied()
            .filter(|entity| live.contains(entity))
            .collect();
        world.insert_resource(PinnedInspectors {
            windows: live.clone(),
            in_editor_window,
        });
        super::compare::prune(world);
    }
    live
}

/// The egui viewport id of `entity`'s pinned Inspector OS window.
#[must_use]
pub fn viewport_id(entity: Entity) -> egui::ViewportId {
    egui::ViewportId::from_hash_of(("regia.pinned_inspector", entity.to_bits()))
}

/// The entity whose pinned Inspector OS window is viewport `id`.
#[must_use]
pub fn entity_of_viewport(world: &World, id: egui::ViewportId) -> Option<Entity> {
    world
        .get_resource::<PinnedInspectors>()?
        .windows
        .iter()
        .copied()
        .find(|entity| viewport_id(*entity) == id)
}

/// The default size of a pinned Inspector OS window (points).
const OS_WINDOW_SIZE: [f32; 2] = [360.0, 520.0];

/// The offset of the first pinned Inspector OS window from the main window's top-left corner,
/// and the step between windows opened after it (points), so they do not open exactly on top of
/// each other or of a floated panel's window.
const OS_WINDOW_CASCADE: (f32, f32) = (96.0, 28.0);

/// How many closed pinned Inspector windows' places are remembered; past it the least recently
/// used closed place is forgotten.
pub const REMEMBERED_PLACES: usize = 64;

/// The smallest size (points) a pinned Inspector OS window is placed at, so a remembered or
/// requested rectangle never makes a window too small to grab.
const OS_WINDOW_MIN_SIZE: [f32; 2] = [160.0, 120.0];

/// One pinned Inspector OS window's place (view state for this session; not saved).
#[derive(Debug, Clone, Copy, PartialEq)]
struct PinnedWindowPlace {
    /// `[x, y, width, height]` (points), the position relative to the main window's inner
    /// top-left corner: where the window last was, or where it was asked to go. `None` until
    /// either happens, and the window opens at the cascade.
    rect: Option<[f32; 4]>,
    /// The desktop rectangle (points) announced while the window is open, kept so an open window
    /// is not moved back after the user moves it; changed only to bring the window back onto a
    /// monitor. `None` while the window is closed or inside the editor window.
    announced: Option<[f32; 4]>,
    /// The desktop rectangle (points) the window's own pass last read. `None` while closed.
    seen: Option<[f32; 4]>,
    /// The use counter's value when the place was last used, so the oldest closed place is
    /// forgotten first.
    used: u64,
}

/// Where each pinned Inspector's OS window is, by entity: remembered while the window is closed
/// or inside the editor window, so it reopens where it was, at the size it had. View state: not
/// on the undo stack. The editor layout (version 5) saves the rectangle, the OS-window flag and
/// whether the window is open.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct PinnedWindowPlaces {
    places: BTreeMap<u64, PinnedWindowPlace>,
    /// The main window's inner rectangle (points) from the last root pass.
    main_inner: Option<egui::Rect>,
    /// The use counter.
    clock: u64,
}

impl PinnedWindowPlaces {
    /// `entity`'s window rectangle `[x, y, width, height]` (points, the position relative to the
    /// main window's inner top-left corner): where it last was or was asked to go.
    #[must_use]
    pub fn rect(&self, entity: Entity) -> Option<[f32; 4]> {
        self.places.get(&entity.to_bits()).and_then(|place| place.rect)
    }

    /// The desktop rectangle (points) announced for `entity`'s open OS window.
    #[must_use]
    pub fn announced(&self, entity: Entity) -> Option<[f32; 4]> {
        self.places
            .get(&entity.to_bits())
            .and_then(|place| place.announced)
    }

    /// How many places are remembered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.places.len()
    }

    /// Whether no place is remembered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.places.is_empty()
    }

    /// Asks `entity`'s window to go to `rect` (`[x, y, width, height]`, points, the position
    /// relative to the main window's inner top-left corner); an open window moves there on the
    /// next root pass.
    pub fn set_rect(&mut self, entity: Entity, rect: [f32; 4]) {
        let used = self.tick();
        let place = self.entry(entity, used);
        place.rect = Some(sized(rect));
        place.announced = None;
        self.forget_oldest();
    }

    /// Records the desktop rectangle (points) `entity`'s open window's pass read. Ignores
    /// non-finite or zero-sized rectangles (such as a minimized window on Windows) so they never
    /// corrupt the remembered place or trigger an off-monitor rescue.
    pub fn observe(&mut self, entity: Entity, desktop: [f32; 4]) {
        if !desktop.iter().all(|v| v.is_finite()) || desktop[2] <= 0.0 || desktop[3] <= 0.0 {
            return;
        }
        let main = self.main_inner;
        let used = self.tick();
        let place = self.entry(entity, used);
        let desktop = sized(desktop);
        place.seen = Some(desktop);
        if let Some(main) = main {
            place.rect = Some([
                desktop[0] - main.min.x,
                desktop[1] - main.min.y,
                desktop[2],
                desktop[3],
            ]);
        }
    }

    /// Marks every window but `open` closed: its next opening is placed afresh from its
    /// remembered rectangle.
    fn close_others(&mut self, open: &[Entity]) {
        for (bits, place) in &mut self.places {
            if !open.iter().any(|entity| entity.to_bits() == *bits) {
                place.announced = None;
                place.seen = None;
            }
        }
        self.forget_oldest();
    }

    /// The desktop rectangle (points) to announce for `entity`'s open OS window: unchanged while
    /// it stays on a monitor; on opening, its remembered rectangle (or the cascade `step`)
    /// against the main window; brought back onto the main window's monitor when it would be
    /// off every monitor. `None` (no position) while the main window's position is unknown.
    fn place(&mut self, entity: Entity, step: usize, ppp: f32, monitors: &[[i32; 4]]) -> Option<[f32; 4]> {
        let main = self.main_inner?;
        let used = self.tick();
        let place = self.entry(entity, used);
        let home = home_monitor(main, ppp, monitors);
        let announced = match (place.announced, place.seen) {
            (Some(announced), Some(seen)) => match home {
                Some(home) if !on_monitors(seen, ppp, monitors) => fit_points(seen, ppp, home),
                _ => announced,
            },
            (Some(announced), None) => announced,
            (None, _) => {
                let (rel, fresh) = place
                    .rect
                    .map_or_else(|| (cascade(step), true), |rect| (rect, false));
                let desktop = [main.min.x + rel[0], main.min.y + rel[1], rel[2], rel[3]];
                match home {
                    Some(home) if fresh || !on_monitors(desktop, ppp, monitors) => {
                        fit_points(desktop, ppp, home)
                    }
                    _ => desktop,
                }
            }
        };
        place.announced = Some(announced);
        Some(announced)
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn entry(&mut self, entity: Entity, used: u64) -> &mut PinnedWindowPlace {
        let place = self.places.entry(entity.to_bits()).or_insert(PinnedWindowPlace {
            rect: None,
            announced: None,
            seen: None,
            used,
        });
        place.used = used;
        place
    }

    /// Layout records for the remembered rectangles, in entity-id order, at most
    /// [`REMEMBERED_PLACES`] written records.
    ///
    /// A place with no finite positive rectangle is skipped, and the walk stops once that many
    /// records are written, so a higher entity id can be left out. Forgetting drops the least
    /// recently used closed place while the map is over the cap, and leaves the map alone when
    /// every remaining place is still open.
    ///
    /// A place with no finite positive rectangle is skipped. The id is `guid:<32 hex>` when the
    /// entity has a guid, otherwise `bits:<u64>`. `open` is true only while that entity's pinned
    /// window is open, so remembering a rectangle does not reopen a closed window.
    pub(crate) fn saved_layout(&self, world: &World) -> Vec<crate::editor_layout::SavedPinnedInspector> {
        let (open_bits, os_bits) = world
            .get_resource::<PinnedInspectors>()
            .map(|pinned| {
                (
                    pinned
                        .windows
                        .iter()
                        .map(|entity| entity.to_bits())
                        .collect::<Vec<_>>(),
                    pinned
                        .os_windows(true)
                        .into_iter()
                        .map(Entity::to_bits)
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default();
        let mut out = Vec::new();
        for (bits, place) in &self.places {
            let Some(rect) = place.rect else {
                continue;
            };
            if !rect.iter().copied().all(f32::is_finite) || rect[2] <= 0.0 || rect[3] <= 0.0 {
                continue;
            }
            let id = label_for_bits(world, *bits);
            let is_open = open_bits.contains(bits);
            let is_os = if is_open {
                os_bits.contains(bits)
            } else {
                place.announced.is_some()
            };
            out.push(crate::editor_layout::SavedPinnedInspector {
                id,
                rect,
                os_window: is_os,
                open: is_open,
            });
            if out.len() == REMEMBERED_PLACES {
                break;
            }
        }
        out
    }

    /// Forgets the least recently used closed places past [`REMEMBERED_PLACES`].
    fn forget_oldest(&mut self) {
        while self.places.len() > REMEMBERED_PLACES {
            let oldest = self
                .places
                .iter()
                .filter(|(_, place)| place.announced.is_none())
                .min_by_key(|(_, place)| place.used)
                .map(|(bits, _)| *bits);
            let Some(bits) = oldest else {
                return;
            };
            self.places.remove(&bits);
        }
    }
}

/// Replaces remembered places with `records`, keeping the main window rectangle.
///
/// Non-finite or non-positive rectangles are skipped. `open` reopens a live entity of that id.
/// An id of `bits:<u64>` is stored even when no entity has those bits.
pub(crate) fn apply_saved_places(world: &mut World, records: &[crate::editor_layout::SavedPinnedInspector]) {
    let main_inner = world
        .get_resource::<PinnedWindowPlaces>()
        .and_then(|places| places.main_inner);
    let mut places = PinnedWindowPlaces {
        main_inner,
        ..PinnedWindowPlaces::default()
    };
    let mut reopen = Vec::new();
    for record in records.iter().take(REMEMBERED_PLACES) {
        if !record.rect.iter().copied().all(f32::is_finite) || record.rect[2] <= 0.0 || record.rect[3] <= 0.0
        {
            continue;
        }
        let Some(bits) = bits_of_saved_id(world, &record.id) else {
            continue;
        };
        let used = places.tick();
        places.places.insert(
            bits,
            PinnedWindowPlace {
                rect: Some(sized(record.rect)),
                announced: None,
                seen: None,
                used,
            },
        );
        if record.open {
            reopen.push((bits, record.os_window));
        }
    }
    world.insert_resource(places);
    for (bits, os_window) in reopen {
        let Some(entity) = entity_for_bits(world, bits) else {
            continue;
        };
        open_pinned(world, entity);
        let _ = set_os_window(world, entity, os_window);
    }
}

fn label_for_bits(world: &World, bits: u64) -> String {
    let entities: Vec<Entity> = world.iter_entities().map(|entity| entity.id()).collect();
    for entity in entities {
        if entity.to_bits() != bits {
            continue;
        }
        if let Some(text) = crate::panel_instances::locked_text(world, entity) {
            return text;
        }
        break;
    }
    format!("bits:{bits}")
}

fn entity_for_bits(world: &World, bits: u64) -> Option<Entity> {
    world
        .iter_entities()
        .map(|entity| entity.id())
        .find(|entity| entity.to_bits() == bits)
}

fn bits_of_saved_id(world: &World, id: &str) -> Option<u64> {
    if let Some(rest) = id.strip_prefix("bits:") {
        return rest.parse().ok();
    }
    let hex = id.strip_prefix("guid:")?;
    let guid: regia_core::id::Guid = hex.parse().ok()?;
    let entities: Vec<Entity> = world.iter_entities().map(|entity| entity.id()).collect();
    entities
        .into_iter()
        .find(|entity| {
            world
                .get::<regia_scene::prelude::EntityGuid>(*entity)
                .is_some_and(|id| id.0 == guid)
        })
        .map(Entity::to_bits)
}

/// `rect` with its size raised to [`OS_WINDOW_MIN_SIZE`].
fn sized(rect: [f32; 4]) -> [f32; 4] {
    [
        rect[0],
        rect[1],
        rect[2].max(OS_WINDOW_MIN_SIZE[0]),
        rect[3].max(OS_WINDOW_MIN_SIZE[1]),
    ]
}

/// The cascade rectangle (points, relative to the main window) of the window opened `step`-th.
fn cascade(step: usize) -> [f32; 4] {
    let step = u16::try_from(step % 16).map_or(0.0, f32::from);
    let offset = OS_WINDOW_CASCADE.0 + OS_WINDOW_CASCADE.1 * step;
    [offset, offset, OS_WINDOW_SIZE[0], OS_WINDOW_SIZE[1]]
}

/// Points to physical pixels.
fn px(points: f32, ppp: f32) -> i32 {
    (points * ppp).round() as i32
}

/// Whether a desktop rectangle (points) shows enough of itself on `monitors` to be grabbed
/// ([`crate::os_windows::visible_on_monitors`]); with no monitors known it counts as visible.
fn on_monitors(rect: [f32; 4], ppp: f32, monitors: &[[i32; 4]]) -> bool {
    monitors.is_empty()
        || crate::os_windows::visible_on_monitors(
            [px(rect[0], ppp), px(rect[1], ppp)],
            [px(rect[2], ppp), px(rect[3], ppp)],
            monitors,
        )
}

/// The monitor holding the main window's center (the first monitor when none does), physical
/// pixels; `None` with no monitors known.
fn home_monitor(main: egui::Rect, ppp: f32, monitors: &[[i32; 4]]) -> Option<[i32; 4]> {
    let center = main.center();
    monitor_at([px(center.x, ppp), px(center.y, ppp)], monitors).or_else(|| monitors.first().copied())
}

/// `rect` (points) moved inside `monitor` (physical pixels) by [`fit_into_monitor`].
fn fit_points(rect: [f32; 4], ppp: f32, monitor: [i32; 4]) -> [f32; 4] {
    let at = fit_into_monitor(
        [px(rect[0], ppp), px(rect[1], ppp)],
        [px(rect[2], ppp), px(rect[3], ppp)],
        monitor,
    );
    let ppp = ppp.max(f32::EPSILON);
    [at[0] as f32 / ppp, at[1] as f32 / ppp, rect[2], rect[3]]
}

/// The monitor `(x, y, width, height)` that holds `point`; all physical pixels.
#[must_use]
pub fn monitor_at(point: [i32; 2], monitors: &[[i32; 4]]) -> Option<[i32; 4]> {
    monitors.iter().copied().find(|m| {
        point[0] >= m[0]
            && point[1] >= m[1]
            && i64::from(point[0]) < i64::from(m[0]) + i64::from(m[2])
            && i64::from(point[1]) < i64::from(m[1]) + i64::from(m[3])
    })
}

/// The position nearest `pos` at which a window of `size` lies wholly inside `monitor`
/// (`(x, y, width, height)`); a window larger than the monitor goes to its top-left corner.
/// All physical pixels.
#[must_use]
pub fn fit_into_monitor(pos: [i32; 2], size: [i32; 2], monitor: [i32; 4]) -> [i32; 2] {
    let axis = |at: i32, len: i32, start: i32, span: i32| {
        let end = start.saturating_add(span).saturating_sub(len);
        if end <= start { start } else { at.clamp(start, end) }
    };
    [
        axis(pos[0], size[0], monitor[0], monitor[2]),
        axis(pos[1], size[1], monitor[1], monitor[3]),
    ]
}

/// Moves every pinned Inspector that is its own OS window into the editor window (the palette's
/// **Move every pinned Inspector into the editor window**, which brings back windows lost off
/// screen); returns how many moved.
pub fn all_into_editor_window(world: &mut World) -> usize {
    let Some(mut pinned) = world.get_resource_mut::<PinnedInspectors>() else {
        return 0;
    };
    let moving = pinned.os_windows(true);
    pinned.in_editor_window.extend(moving.iter().copied());
    moving.len()
}

/// The palette command id of [`all_into_editor_window`].
pub const INTO_EDITOR_COMMAND: &str = "view.pinned_inspectors_into_editor";

/// Runs the pinned Inspectors' palette command `id` and returns its status line; `None` when `id`
/// is not one of theirs.
pub fn run_command(world: &mut World, id: &str) -> Option<String> {
    (id == INTO_EDITOR_COMMAND).then(|| {
        let count = all_into_editor_window(world);
        tr!(
            "ed-inspector-pinned-moved-into-editor",
            "Pinned Inspectors moved into the editor window: { $count }",
            count = count
        )
    })
}

/// Announces every pinned Inspector that is its own OS window to egui for this root pass (a
/// deferred viewport the runner draws with [`os_window_ui`]; the callback egui keeps is empty).
/// Call it from the root pass only, when [`crate::os_windows::os_mode_active`].
pub fn announce_os_windows(ctx: &egui::Context, world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_editor", "pinned_inspector_announce").entered();
    live_pinned(world);
    let entities = world
        .get_resource::<PinnedInspectors>()
        .map(|pinned| pinned.os_windows(true))
        .unwrap_or_default();
    let main = ctx.input(|i| i.viewport().inner_rect);
    if entities.is_empty() {
        if let Some(mut places) = world.get_resource_mut::<PinnedWindowPlaces>() {
            places.main_inner = main;
            places.close_others(&[]);
        }
        return;
    }
    let ppp = ctx.pixels_per_point();
    let monitors = world
        .get_resource::<crate::os_windows::OsWindowSupport>()
        .map(|support| support.monitors.clone())
        .unwrap_or_default();
    let titles: Vec<String> = entities
        .iter()
        .map(|entity| {
            let name = super::entity_label(world, *entity);
            tr!("ed-inspector-inspector-2", "Inspector: { $name }", name = name)
        })
        .collect();
    let mut places = world.get_resource_or_insert_with(PinnedWindowPlaces::default);
    places.main_inner = main;
    places.close_others(&entities);
    for (index, (entity, title)) in entities.into_iter().zip(titles).enumerate() {
        // The cascade step is chosen the first time the window is announced and kept, so a
        // window does not move when another one closes.
        let step = ctx.data_mut(|d| {
            *d.get_temp_mut_or_insert_with(
                egui::Id::new(("pinned_inspector_cascade", entity.to_bits())),
                || index,
            )
        });
        let placed = places.place(entity, step, ppp, &monitors);
        let size = placed
            .or_else(|| places.rect(entity))
            .map_or(OS_WINDOW_SIZE, |rect| [rect[2], rect[3]]);
        let mut builder = egui::ViewportBuilder::default()
            .with_title(format!("{title} - Regia Engine Editor"))
            .with_app_id("regia.editor-panel")
            .with_inner_size(size);
        if let Some(rect) = placed {
            builder = builder.with_position([rect[0], rect[1]]);
        }
        if let Some(icon) = crate::app_icon::egui_icon() {
            builder = builder.with_icon(icon);
        }
        let builder = crate::os_windows::tool_window(builder);
        ctx.show_viewport_deferred(viewport_id(entity), builder, |_, _| {});
    }
}

/// Draws the pass of viewport `id` when it is a pinned Inspector's OS window: the entity's
/// Inspector, a **Move into the editor window** button, and the window's close button closes
/// the pinned Inspector. Returns `false` (drawing nothing) for any other viewport.
pub fn os_window_ui(ui: &mut egui::Ui, id: egui::ViewportId, world: &mut World) -> bool {
    let Some(entity) = entity_of_viewport(world, id) else {
        return false;
    };
    let _span = tracing::trace_span!(target: "regia_editor", "pinned_inspector_os_window").entered();
    // The window's desktop rectangle: the outer position (what the runner places a window by,
    // so a reopened window does not creep down by its title bar) and the inner size. Skip while
    // minimized (Windows reports 0x0 at -32000, -32000).
    let (outer, inner, minimized) = ui.ctx().input(|i| {
        let viewport = i.viewport();
        (
            viewport.outer_rect,
            viewport.inner_rect,
            viewport.minimized == Some(true),
        )
    });
    if !minimized
        && let Some(inner) = inner
        && inner.width() > 0.0
        && inner.height() > 0.0
    {
        let at = outer.unwrap_or(inner).min;
        world
            .get_resource_or_insert_with(PinnedWindowPlaces::default)
            .observe(entity, [at.x, at.y, inner.width(), inner.height()]);
    }
    if ui.ctx().input(|i| i.viewport().close_requested()) {
        if let Some(mut pinned) = world.get_resource_mut::<PinnedInspectors>() {
            pinned.close(entity);
        }
        super::compare::prune(world);
        return true;
    }
    egui::CentralPanel::default().show(ui, |ui| {
        super::compare::pinned_window_body(ui, world, entity, true, true);
    });
    true
}

/// Closes the pinned Inspector whose OS window is viewport `id` (the runner calls it when that
/// window's close button is pressed). Returns `false` when `id` is not a pinned Inspector.
pub fn close_os_viewport(world: &mut World, id: egui::ViewportId) -> bool {
    let Some(entity) = entity_of_viewport(world, id) else {
        return false;
    };
    let closed = world
        .get_resource_mut::<PinnedInspectors>()
        .is_some_and(|mut pinned| pinned.close(entity));
    if closed {
        super::compare::prune(world);
    }
    closed
}

/// Draws the pinned Inspector windows that float inside the editor window: all of them in
/// single-window mode, the ones kept inside ([`PinnedInspectors::in_editor_window`]) when
/// floating windows are OS windows.
pub fn draw_pinned_windows(ctx: &egui::Context, world: &mut World) {
    let windows = live_pinned(world);
    super::compare::prune(world);
    let os_mode = crate::os_windows::os_mode_active(ctx, world);
    let mut closed = Vec::new();
    for entity in windows {
        if world
            .get_resource::<PinnedInspectors>()
            .is_some_and(|pinned| pinned.is_os_window(entity, os_mode))
        {
            continue;
        }
        let name = super::entity_label(world, entity);
        let comparing = world
            .get_resource::<super::compare::InspectorCompare>()
            .is_some_and(|compare| compare.contains(entity));
        let mut open = true;
        let mut window = egui::Window::new(tr!(
            "ed-inspector-inspector-2",
            "Inspector: { $name }",
            name = name
        ))
        .id(egui::Id::new(("pinned_inspector", entity.to_bits())))
        .open(&mut open)
        .default_width(340.0)
        .vscroll(false);
        if comparing {
            window = window.default_height(520.0);
        }
        window.show(ctx, |ui| {
            super::compare::pinned_window_body(ui, world, entity, os_mode, false);
        });
        if !open {
            closed.push(entity);
        }
    }
    if !closed.is_empty()
        && let Some(mut pinned) = world.get_resource_mut::<PinnedInspectors>()
    {
        for entity in closed {
            pinned.close(entity);
        }
        super::compare::prune(world);
    }
}

/// The options a pinned field is drawn with: its own attributes, read from its parent struct.
fn pinned_field_options(
    component: &str,
    value: &dyn regia_ecs::reflect::PartialReflect,
    path: &str,
) -> super::options::FieldOptions {
    use regia_ecs::reflect::ReflectPath as _;
    let (parent, name) = path.rsplit_once('.').unwrap_or(("", path));
    let parent_value = if parent.is_empty() {
        Some(value)
    } else {
        parent.reflect_element(value).ok()
    };
    let attrs = parent_value
        .and_then(|parent| match parent.get_represented_type_info() {
            Some(regia_ecs::reflect::TypeInfo::Struct(info)) => info
                .field(name)
                .map(|field| regia_ecs::attrs::EditorAttrs::from_custom(field.custom_attributes())),
            _ => None,
        })
        .unwrap_or_default();
    super::options::FieldOptions::for_field(component, name, attrs)
}

/// Draws the **Pinned** section of a component: each pinned field of `value` (that the row
/// filter keeps) with its widget, edits recorded at its own path. Its label's context menu
/// unpins it (the pick lands in `context`'s pin requests).
pub(crate) fn pinned_section(
    ui: &mut egui::Ui,
    registry: &regia_ecs::reflect::TypeRegistry,
    context: &mut super::InspectorContext,
    value: &mut dyn regia_ecs::reflect::PartialReflect,
    component: &str,
    pins: &[String],
) {
    use regia_ecs::reflect::ReflectPath as _;
    let visible: Vec<&String> = pins.iter().filter(|path| context.row_visible(path)).collect();
    if visible.is_empty() {
        return;
    }
    let id = egui::Id::new(("inspector_pinned", component));
    egui::CollapsingHeader::new(tr!("ed-inspector-pinned", "Pinned"))
        .id_salt(id)
        .default_open(true)
        .show(ui, |ui| {
            egui::Grid::new(id.with("grid")).num_columns(2).show(ui, |ui| {
                for path in visible {
                    let options = pinned_field_options(component, value, path);
                    let Ok(field) = path.as_str().reflect_element_mut(value) else {
                        continue;
                    };
                    let label = path.rsplit('.').next().unwrap_or(path);
                    let shown = options.attrs.display_name.unwrap_or(label);
                    let mirrored = crate::l10n::mirrored();
                    let draw_label = |ui: &mut egui::Ui, context: &mut super::InspectorContext| {
                        let response = ui.add(egui::Label::new(shown).sense(egui::Sense::click()));
                        super::reflect_ui::field_context_menu(&response, |ui| {
                            if crate::agent_parity::action_button_text(
                                ui,
                                &crate::agent_parity::INSPECTOR_PIN_FIELD,
                                tr!("ed-inspector-unpin-from-top", "Unpin from top"),
                            )
                            .clicked()
                            {
                                context.request_pin(path, false);
                                ui.close();
                            }
                        });
                    };
                    if mirrored {
                        super::InspectorUi::new(registry, context).ui_at_path(
                            field,
                            path,
                            ui,
                            id.with(path.as_str()),
                            &options,
                        );
                        draw_label(ui, context);
                    } else {
                        draw_label(ui, context);
                        super::InspectorUi::new(registry, context).ui_at_path(
                            field,
                            path,
                            ui,
                            id.with(path.as_str()),
                            &options,
                        );
                    }
                    ui.end_row();
                }
            });
        });
}

/// The fields an extension's inspector registered to draw as rows while a filter is on: the
/// reflect paths to draw (`paths`) and which of them are pinned to the top (`pinned`), for
/// `component`.
pub(crate) struct ExtensionRows<'a> {
    pub(crate) component: &'a str,
    pub(crate) paths: &'a [String],
    pub(crate) pinned: &'a [String],
}

/// Draws the fields in `rows` of `value` as reflected rows in a grid, each label with a menu that
/// pins or unpins it (`filter` gives the search highlight). Used for the fields an extension's
/// inspector registered while a filter is on, since the extension's own widget cannot be filtered.
pub(crate) fn field_rows(
    ui: &mut egui::Ui,
    registry: &regia_ecs::reflect::TypeRegistry,
    context: &mut super::InspectorContext,
    value: &mut dyn regia_ecs::reflect::PartialReflect,
    rows: ExtensionRows<'_>,
    filter: Option<&super::search::RowFilter>,
) {
    use regia_ecs::reflect::ReflectPath as _;
    let id = egui::Id::new(("inspector_field_rows", rows.component));
    egui::Grid::new(id).num_columns(2).show(ui, |ui| {
        for path in rows.paths {
            let options = pinned_field_options(rows.component, value, path);
            let Ok(field) = path.as_str().reflect_element_mut(value) else {
                continue;
            };
            let label = path.rsplit('.').next().unwrap_or(path);
            let shown = options.attrs.display_name.unwrap_or(label);
            let positions = filter
                .and_then(|filter| filter.highlight(path))
                .unwrap_or_default();
            let text = super::search::highlighted(ui, shown, positions);
            let response = ui.add(egui::Label::new(text).sense(egui::Sense::click()));
            let is_pinned = rows.pinned.contains(path);
            super::reflect_ui::field_context_menu(&response, |ui| {
                let text = if is_pinned {
                    tr!("ed-inspector-unpin-from-top", "Unpin from top")
                } else {
                    tr!("ed-inspector-pin-to-top", "Pin to top")
                };
                if crate::agent_parity::action_button_text(
                    ui,
                    &crate::agent_parity::INSPECTOR_PIN_FIELD,
                    text,
                )
                .clicked()
                {
                    context.request_pin(path, !is_pinned);
                    ui.close();
                }
            });
            super::InspectorUi::new(registry, context).ui_at_path(
                field,
                path,
                ui,
                id.with(path.as_str()),
                &options,
            );
            ui.end_row();
        }
    });
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// An error with a lowercase `reason` code in its data.
fn reason(mut err: RpcError, code: &str) -> RpcError {
    match err.data.as_mut() {
        Some(Value::Object(data)) => {
            data.insert("reason".into(), Value::String(code.to_owned()));
        }
        _ => err.data = Some(json!({ "reason": code })),
    }
    err
}

/// One entity id parameter.
fn entity_param(world: &World, params: &Value, name: &str) -> Result<Entity, RpcError> {
    let Some(bits) = params.get(name).and_then(Value::as_u64) else {
        return Err(reason(
            RpcError::invalid_params(format!("`{name}` must be an entity id")),
            "entity_required",
        ));
    };
    crate::command::resolve_entity(world, bits).ok_or_else(|| {
        reason(
            RpcError::not_found(
                format!("entity {bits} does not exist"),
                "use scene.query_entities",
            ),
            "entity_gone",
        )
    })
}

/// The `entities` parameter (absent: the selection).
pub(crate) fn entities_param(world: &mut World, params: &Value) -> Result<Vec<Entity>, RpcError> {
    let Some(value) = params.get("entities").filter(|v| !v.is_null()) else {
        return Ok(world
            .get_resource_or_insert_with(Selection::default)
            .entities()
            .to_vec());
    };
    let Some(items) = value.as_array() else {
        return Err(RpcError::invalid_params(
            "`entities` must be an array of entity ids",
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let bits = item
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("`entities` elements must be entity ids"))?;
        let entity = crate::command::resolve_entity(world, bits).ok_or_else(|| {
            reason(
                RpcError::not_found(
                    format!("entity {bits} does not exist"),
                    "use scene.query_entities",
                ),
                "entity_gone",
            )
        })?;
        out.push(entity);
    }
    Ok(out)
}

/// The agent surface: `editor.inspector_pin`, `editor.inspector_lock`,
/// `editor.inspector_open_pinned` (`book/agents/inspector.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.inspector_pin",
                tool: "inspector_pin",
                description: "Pins (on: true) or unpins a field for a component type, as the \
                    Inspector's Pin to top does: pinned fields show in a Pinned section at the top \
                    of that component for every entity with it. Pins are per user \
                    (inspector_pins.ron in the user config directory); not undoable.",
                params: &[
                    ParamSchema {
                        name: "type",
                        kind: "string",
                        required: true,
                        description: "Component type path or short name.",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "Reflect path of the field (intensity, translation.x).",
                    },
                    ParamSchema {
                        name: "on",
                        kind: "boolean",
                        required: false,
                        description: "true pins (default), false unpins.",
                    },
                ],
                result: "{ type, path, pinned, changed, pins: [path] }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_inspector_pin as Handler,
        ),
        (
            MethodSchema {
                name: "editor.inspector_lock",
                tool: "inspector_lock",
                description: "Locks the Inspector on an entity (on: true; the selection's primary \
                    entity unless `entity` is given) so it stays there while the selection \
                    changes, or unlocks it (on: false). The lock drops when the entity is \
                    despawned. View state: not undoable.",
                params: &[
                    ParamSchema {
                        name: "on",
                        kind: "boolean",
                        required: true,
                        description: "Lock or unlock.",
                    },
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: false,
                        description: "The entity to lock on (default: the selection's primary).",
                    },
                ],
                result: "{ locked, entity }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_inspector_lock as Handler,
        ),
        (
            MethodSchema {
                name: "editor.inspector_open_pinned",
                tool: "inspector_open_pinned",
                description: "Opens a floating Inspector window locked to `entity`, as the \
                    Inspector's Open pinned inspector does. Several windows may be open; each \
                    closes when its entity is despawned. close: true closes the entity's window. \
                    When floating windows are OS windows (os_mode) each window is its own OS \
                    window unless os_window: false keeps it inside the editor window; \
                    os_window: true takes it out again (float_mode_mismatch in single-window \
                    mode). rect places the OS window; an OS window reopens where it last was, at \
                    its last size, for this session (rect in the result). View state: not \
                    undoable.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: true,
                        description: "The entity the window shows.",
                    },
                    ParamSchema {
                        name: "close",
                        kind: "boolean",
                        required: false,
                        description: "Close the window instead (default false).",
                    },
                    ParamSchema {
                        name: "os_window",
                        kind: "boolean",
                        required: false,
                        description: "Its own OS window (true) or inside the editor window \
                            (false); unchanged when absent.",
                    },
                    ParamSchema {
                        name: "rect",
                        kind: "array",
                        required: false,
                        description: "[x, y, width, height] in points, the position relative to \
                            the editor window's top-left corner: where the entity's OS window goes \
                            (now when it is open, else when it next opens). Sizes below 160 x 120 \
                            are raised; a window off every monitor comes back onto the editor's.",
                    },
                ],
                result: "{ entity, open, opened, os_window, os_mode, windows: [entity], os_windows: [entity], rect: { x, y, width, height } | null }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_inspector_open_pinned as Handler,
        ),
    ]
}

fn bool_param(params: &Value, name: &str, default: bool) -> Result<bool, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(on)) => Ok(*on),
        Some(_) => Err(RpcError::invalid_params(format!("`{name}` must be a boolean"))),
    }
}

/// `editor.inspector_pin`.
fn editor_inspector_pin(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(component) = params.get("type").and_then(Value::as_str) else {
        return Err(reason(
            RpcError::invalid_params("`type` must be a string"),
            "type_required",
        ));
    };
    let Some(path) = params.get("path").and_then(Value::as_str) else {
        return Err(reason(
            RpcError::invalid_params("`path` must be a string"),
            "path_required",
        ));
    };
    let on = bool_param(params, "on", true)?;
    ensure_pins_loaded(world);
    if let Some(err) = world.resource::<InspectorPins>().unreadable.clone() {
        return Err(reason(
            RpcError::internal(format!(
                "{PINS_FILE} could not be read ({err}); it is left untouched and no pin is changed this session"
            )),
            "pins_file_unreadable",
        ));
    }
    let Some(type_path) = full_type_path(world, component) else {
        return Err(reason(
            RpcError::not_found(
                format!("no component type {component}"),
                "see editor.component_types",
            ),
            "type_unknown",
        ));
    };
    let path = path.trim_start_matches('.');
    if path.is_empty() {
        return Err(reason(
            RpcError::invalid_params("`path` must name a field"),
            "path_required",
        ));
    }
    let changed = set_pin(world, &type_path, path, on).map_err(|err| {
        reason(
            RpcError::internal(format!("writing {PINS_FILE}: {err}")),
            "pins_write_failed",
        )
    })?;
    let pins = world.resource::<InspectorPins>().paths(&type_path).to_vec();
    Ok(json!({
        "type": type_path,
        "path": path,
        "pinned": pins.iter().any(|p| p == path),
        "changed": changed,
        "pins": pins,
    }))
}

/// `editor.inspector_lock`.
fn editor_inspector_lock(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(on) = params.get("on").and_then(Value::as_bool) else {
        return Err(reason(
            RpcError::invalid_params("`on` must be a boolean"),
            "on_required",
        ));
    };
    if !on {
        set_lock(world, None);
        return Ok(json!({ "locked": false, "entity": Value::Null }));
    }
    let entity = if params.get("entity").is_some_and(|v| !v.is_null()) {
        entity_param(world, params, "entity")?
    } else {
        let primary = world.get_resource_or_insert_with(Selection::default).primary();
        primary.ok_or_else(|| {
            reason(
                RpcError::invalid_params("nothing is selected; pass `entity`"),
                "nothing_selected",
            )
        })?
    };
    set_lock(world, Some(entity));
    Ok(json!({ "locked": true, "entity": entity.to_bits() }))
}

/// Whether floating windows are OS windows for the agent: the shell's published mode, or a
/// runner that opens OS windows with the mode preferred (before the shell's next frame publishes
/// it, so a call before the first frame answers the mode that frame will use).
fn agent_os_mode(world: &World) -> bool {
    use crate::os_windows::{FloatMode, OsWindowStatus, OsWindowSupport};
    world
        .get_resource::<OsWindowStatus>()
        .is_some_and(|status| status.os_mode)
        || (world.contains_resource::<OsWindowSupport>() && FloatMode::preferred(world) == FloatMode::Os)
}

/// `editor.inspector_open_pinned`.
fn editor_inspector_open_pinned(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = entity_param(world, params, "entity")?;
    let close = bool_param(params, "close", false)?;
    let os_window = match params.get("os_window") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(on)) => Some(*on),
        Some(_) => {
            return Err(RpcError::invalid_params("`os_window` must be a boolean"));
        }
    };
    let rect = rect_param(params)?;
    let os_mode = agent_os_mode(world);
    if !close && os_window == Some(true) && !os_mode {
        return Err(reason(
            RpcError::invalid_params(
                "floating windows are inside the editor window here (ui.floating_windows, or no \
                 runner that opens OS windows)",
            ),
            "float_mode_mismatch",
        ));
    }
    let opened = if close {
        if let Some(mut pinned) = world.get_resource_mut::<PinnedInspectors>() {
            pinned.close(entity);
        }
        super::compare::prune(world);
        false
    } else {
        let opened = open_pinned(world, entity);
        if let Some(on) = os_window {
            set_os_window(world, entity, on);
        }
        if let Some(rect) = rect {
            world
                .get_resource_or_insert_with(PinnedWindowPlaces::default)
                .set_rect(entity, rect);
        }
        opened
    };
    let rect = world
        .get_resource::<PinnedWindowPlaces>()
        .and_then(|places| places.rect(entity))
        .map_or(
            Value::Null,
            |[x, y, width, height]| json!({ "x": x, "y": y, "width": width, "height": height }),
        );
    let windows = live_pinned(world);
    let (is_os_window, os_windows) = world
        .get_resource::<PinnedInspectors>()
        .map(|pinned| (pinned.is_os_window(entity, os_mode), pinned.os_windows(os_mode)))
        .unwrap_or_default();
    Ok(json!({
        "entity": entity.to_bits(),
        "open": windows.contains(&entity),
        "opened": opened,
        "os_window": is_os_window,
        "os_mode": os_mode,
        "windows": windows.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
        "os_windows": os_windows.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
        "rect": rect,
    }))
}

/// The optional `rect` parameter: four finite numbers `[x, y, width, height]` with a positive
/// size.
fn rect_param(params: &Value) -> Result<Option<[f32; 4]>, RpcError> {
    let Some(value) = params.get("rect").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let bad = || {
        reason(
            RpcError::invalid_params(
                "`rect` must be [x, y, width, height]: four finite numbers, width and height above 0",
            ),
            "bad_rect",
        )
    };
    let items = value
        .as_array()
        .filter(|items| items.len() == 4)
        .ok_or_else(bad)?;
    let mut rect = [0.0_f32; 4];
    for (slot, item) in rect.iter_mut().zip(items) {
        let number = item.as_f64().ok_or_else(bad)? as f32;
        if !number.is_finite() {
            return Err(bad());
        }
        *slot = number;
    }
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return Err(bad());
    }
    Ok(Some(rect))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_round_trip_and_a_newer_file_is_refused() {
        let mut pins = InspectorPins::default();
        assert!(pins.set("a::Lamp", "intensity", true));
        assert!(
            !pins.set("a::Lamp", "intensity", true),
            "pinning twice changes nothing"
        );
        assert!(pins.set("a::Lamp", "color", true));
        let text = pins_text(&pins.pins);
        let back = parse_pins(&text).expect("parse");
        assert_eq!(back.format_version, INSPECTOR_PINS_FORMAT_VERSION);
        assert_eq!(back.pins["a::Lamp"], ["intensity", "color"]);
        assert!(parse_pins("(pins: {})").is_ok(), "a missing version reads as 1");
        let newer = parse_pins("(format_version: 2, pins: {})").expect_err("newer");
        assert!(newer.contains("newer editor"), "{newer}");
        assert!(pins.set("a::Lamp", "intensity", false));
        assert!(pins.set("a::Lamp", "color", false));
        assert!(pins.pins.is_empty(), "the last unpin drops the type");
        let newer_shape = parse_pins("(format_version: 2, pins: {}, groups: [])").expect_err("newer");
        assert!(
            newer_shape.contains("newer editor"),
            "a newer file with a new field is newer, not malformed: {newer_shape}"
        );
    }

    /// ADR-7758: an unreadable `inspector_pins.ron` (malformed, or from a newer
    /// editor) is left untouched. A pin is refused (`pins_file_unreadable` from the agent), the file
    /// keeps its bytes, and no pin is set for the session.
    #[test]
    fn an_unreadable_pins_file_is_left_untouched_and_pinning_is_refused() {
        for text in [
            "(pins: {\"a::Lamp\": [\"color\"",
            "(format_version: 9, pins: {}, groups: [])",
        ] {
            let dir = regia_test_utils::unique_temp_dir("inspector-pins-unreadable");
            std::fs::write(dir.join(PINS_FILE), text).expect("write");
            let mut world = World::new();
            world.insert_resource(EditorConfigPaths::at(dir.clone()));
            let err = set_pin(&mut world, "a::Lamp", "intensity", true).expect_err("refused");
            assert!(err.contains("left untouched"), "{err}");
            assert!(world.resource::<InspectorPins>().unreadable.is_some());
            assert!(world.resource::<InspectorPins>().pins.is_empty(), "no pin set");
            let err = editor_inspector_pin(&mut world, &json!({ "type": "a::Lamp", "path": "intensity" }))
                .expect_err("the agent is refused too");
            assert_eq!(
                err.data.as_ref().and_then(|d| d["reason"].as_str()),
                Some("pins_file_unreadable")
            );
            assert_eq!(
                std::fs::read_to_string(dir.join(PINS_FILE)).expect("read"),
                text,
                "the file keeps its bytes"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn pinned_windows_are_os_windows_unless_kept_inside_and_close_with_their_entity() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        assert!(open_pinned(&mut world, a));
        assert!(open_pinned(&mut world, b));
        assert!(!open_pinned(&mut world, a), "one window per entity");
        let pinned = world.resource::<PinnedInspectors>().clone();
        assert_eq!(
            pinned.os_windows(true),
            [a, b],
            "OS windows by default in OS mode"
        );
        assert!(pinned.os_windows(false).is_empty(), "none in single-window mode");
        assert!(set_os_window(&mut world, a, false));
        assert!(!set_os_window(&mut world, a, false), "already inside");
        let pinned = world.resource::<PinnedInspectors>().clone();
        assert!(!pinned.is_os_window(a, true));
        assert!(pinned.is_os_window(b, true));
        assert_eq!(pinned.os_windows(true), [b]);
        assert!(set_os_window(&mut world, a, true));
        assert_eq!(world.resource::<PinnedInspectors>().os_windows(true), [a, b]);
        let c = world.spawn_empty().id();
        assert!(
            !set_os_window(&mut world, c, false),
            "a closed window stays closed"
        );
        assert!(world.resource::<PinnedInspectors>().in_editor_window.is_empty());

        assert_ne!(viewport_id(a), viewport_id(b));
        assert_eq!(entity_of_viewport(&world, viewport_id(b)), Some(b));
        assert_eq!(entity_of_viewport(&world, egui::ViewportId::ROOT), None);

        set_os_window(&mut world, a, false);
        world.despawn(a);
        assert_eq!(live_pinned(&mut world), [b]);
        assert!(
            world.resource::<PinnedInspectors>().in_editor_window.is_empty(),
            "a despawned entity leaves both lists"
        );
        assert!(close_os_viewport(&mut world, viewport_id(b)));
        assert!(!close_os_viewport(&mut world, viewport_id(b)), "already closed");
        assert_eq!(*world.resource::<PinnedInspectors>(), PinnedInspectors::default());
    }

    #[test]
    fn open_pinned_answers_its_placement_and_refuses_an_os_window_without_os_mode() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let reply =
            editor_inspector_open_pinned(&mut world, &json!({ "entity": a.to_bits() })).expect("open");
        assert_eq!(reply["os_mode"], false, "{reply}");
        assert_eq!(reply["os_window"], false, "{reply}");
        assert_eq!(reply["os_windows"], json!([]), "{reply}");
        let err =
            editor_inspector_open_pinned(&mut world, &json!({ "entity": a.to_bits(), "os_window": true }))
                .expect_err("no OS windows");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("float_mode_mismatch")
        );
        let reply =
            editor_inspector_open_pinned(&mut world, &json!({ "entity": a.to_bits(), "os_window": false }))
                .expect("inside is always allowed");
        assert_eq!(reply["os_window"], false, "{reply}");
        assert_eq!(world.resource::<PinnedInspectors>().in_editor_window, [a]);
        world.insert_resource(crate::os_windows::OsWindowStatus {
            os_mode: true,
            supported: true,
            windows: Vec::new(),
        });
        let reply =
            editor_inspector_open_pinned(&mut world, &json!({ "entity": a.to_bits(), "os_window": true }))
                .expect("OS mode");
        assert_eq!(reply["os_mode"], true, "{reply}");
        assert_eq!(reply["os_window"], true, "{reply}");
        assert_eq!(reply["os_windows"], json!([a.to_bits()]), "{reply}");
        let reply =
            editor_inspector_open_pinned(&mut world, &json!({ "entity": a.to_bits(), "close": true }))
                .expect("close");
        assert_eq!(reply["open"], false, "{reply}");
        assert_eq!(reply["os_window"], false, "{reply}");
        assert_eq!(*world.resource::<PinnedInspectors>(), PinnedInspectors::default());
    }

    #[test]
    fn a_window_fits_inside_its_monitor_and_an_oversized_one_takes_the_corner() {
        let left = [0, 0, 1920, 1080];
        let right = [1920, -200, 1280, 1024];
        assert_eq!(monitor_at([100, 100], &[left, right]), Some(left));
        assert_eq!(
            monitor_at([1920, 0], &[left, right]),
            Some(right),
            "edges belong to the right"
        );
        assert_eq!(
            monitor_at([1919, -100], &[left, right]),
            None,
            "above the left monitor"
        );
        assert_eq!(monitor_at([0, 0], &[]), None);
        assert_eq!(
            fit_into_monitor([100, 100], [400, 300], left),
            [100, 100],
            "already inside"
        );
        assert_eq!(
            fit_into_monitor([1800, 900], [400, 300], left),
            [1520, 780],
            "pulled in"
        );
        assert_eq!(
            fit_into_monitor([-500, -40], [400, 300], left),
            [0, 0],
            "pulled in"
        );
        assert_eq!(fit_into_monitor([3000, 500], [400, 300], right), [2800, 500]);
        assert_eq!(
            fit_into_monitor([300, 300], [2500, 1200], left),
            [0, 0],
            "larger than the monitor: its top-left corner"
        );
    }

    #[test]
    fn places_cascade_remember_rescue_and_forget_the_oldest_closed_one() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let mut places = PinnedWindowPlaces {
            main_inner: Some(egui::Rect::from_min_size(
                egui::pos2(100.0, 50.0),
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        // No monitors known: the cascade as is.
        assert_eq!(places.place(a, 1, 1.0, &[]), Some([224.0, 174.0, 360.0, 520.0]));
        assert_eq!(places.rect(a), None, "nothing remembered until seen");
        // Seen elsewhere: an open window keeps its announced place.
        places.observe(a, [900.0, 300.0, 500.0, 400.0]);
        assert_eq!(places.rect(a), Some([800.0, 250.0, 500.0, 400.0]));
        assert_eq!(places.place(a, 1, 1.0, &[]), Some([224.0, 174.0, 360.0, 520.0]));
        // A minimized or non-finite observation is ignored so it keeps the real place.
        places.observe(a, [-32000.0, -32000.0, 0.0, 0.0]);
        places.observe(a, [f32::NAN, 0.0, 400.0, 300.0]);
        assert_eq!(places.rect(a), Some([800.0, 250.0, 500.0, 400.0]));
        // Off every monitor (scale 2: 1800 px is past a 1600 px monitor): back onto the main
        // window's monitor, at its size.
        let home = [0, 0, 1600, 1200];
        assert_eq!(
            places.place(a, 1, 2.0, &[home]),
            Some([300.0, 200.0, 500.0, 400.0])
        );
        // Closed, then reopened: its remembered place.
        places.close_others(&[]);
        assert_eq!(places.announced(a), None);
        assert_eq!(places.place(a, 0, 1.0, &[]), Some([900.0, 300.0, 500.0, 400.0]));
        // The main window's position unknown: no position.
        places.close_others(&[]);
        places.main_inner = None;
        assert_eq!(places.place(a, 0, 1.0, &[]), None);
        // A requested rect is raised to a size that can be grabbed.
        places.set_rect(a, [5.0, 6.0, 10.0, 500.0]);
        assert_eq!(places.rect(a), Some([5.0, 6.0, 160.0, 500.0]));
        // Past the cap the least recently used closed places go.
        let many: Vec<Entity> = (0..REMEMBERED_PLACES + 5)
            .map(|_| world.spawn_empty().id())
            .collect();
        for entity in &many {
            places.set_rect(*entity, [0.0, 0.0, 400.0, 300.0]);
        }
        assert_eq!(places.len(), REMEMBERED_PLACES);
        assert_eq!(places.rect(a), None, "the oldest is forgotten");
        assert_eq!(places.rect(many[4]), None);
        assert!(places.rect(many[5]).is_some());
        assert!(places.rect(*many.last().expect("many")).is_some());
    }

    /// KIF-1982: a remembered rectangle that sat on a monitor this session does not have is
    /// pulled onto the main window's monitor, not replaced by the cascade.
    #[test]
    fn kib_editor_layout_state_pinned_inspector_missing_monitor_uses_the_saved_rect() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut places = PinnedWindowPlaces {
            main_inner: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        places.set_rect(entity, [5000.0, 5000.0, 400.0, 300.0]);
        let records = places.saved_layout(&world);
        assert_eq!(records.len(), 1);
        assert!(records[0].id.starts_with("bits:"), "{}", records[0].id);
        world.insert_resource(PinnedWindowPlaces::default());
        apply_saved_places(&mut world, &records);
        world
            .get_resource_mut::<PinnedWindowPlaces>()
            .expect("places")
            .main_inner = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(800.0, 600.0),
        ));
        let announced = world
            .get_resource_mut::<PinnedWindowPlaces>()
            .expect("places")
            .place(entity, 0, 1.0, &[[0, 0, 800, 600]]);
        assert_eq!(announced, Some([400.0, 300.0, 400.0, 300.0]));
        assert_ne!(
            announced,
            Some([96.0, 28.0, 360.0, 520.0]),
            "a saved rectangle must not fall back to the cascade"
        );
    }

    /// KIF-1982, KIF-1983, KIF-1984: open OS windows, open in-editor windows and closed remembered
    /// places round-trip through saved layout records without reopening closed windows.
    #[test]
    fn kib_editor_layout_state_pinned_inspector_round_trips_open_and_inside_state() {
        let mut world = World::new();
        let os_ent = world
            .spawn(regia_scene::prelude::EntityGuid(regia_core::id::Guid::from_u128(
                0x11,
            )))
            .id();
        let inside_ent = world
            .spawn(regia_scene::prelude::EntityGuid(regia_core::id::Guid::from_u128(
                0x22,
            )))
            .id();
        let closed_ent = world
            .spawn(regia_scene::prelude::EntityGuid(regia_core::id::Guid::from_u128(
                0x33,
            )))
            .id();

        open_pinned(&mut world, os_ent);
        open_pinned(&mut world, inside_ent);
        assert!(set_os_window(&mut world, inside_ent, false));

        let mut places = PinnedWindowPlaces::default();
        places.set_rect(os_ent, [10.0, 20.0, 380.0, 420.0]);
        places.set_rect(inside_ent, [50.0, 60.0, 320.0, 280.0]);
        places.set_rect(closed_ent, [90.0, 100.0, 300.0, 260.0]);
        let records = places.saved_layout(&world);
        assert_eq!(records.len(), 3);

        // Fresh session with the same entities (by guid) and no open pinned windows.
        world.insert_resource(PinnedInspectors::default());
        world.insert_resource(PinnedWindowPlaces::default());
        apply_saved_places(&mut world, &records);

        let pinned = world.resource::<PinnedInspectors>();
        assert!(pinned.is_os_window(os_ent, true), "OS window stays an OS window");
        assert!(
            pinned.windows.contains(&inside_ent) && !pinned.is_os_window(inside_ent, true),
            "in-editor pinned window reopens inside the editor window"
        );
        assert!(
            !pinned.windows.contains(&closed_ent),
            "open: false remembers the rectangle without reopening the window"
        );
        let restored = world.resource::<PinnedWindowPlaces>();
        assert_eq!(restored.rect(os_ent), Some([10.0, 20.0, 380.0, 420.0]));
        assert_eq!(restored.rect(inside_ent), Some([50.0, 60.0, 320.0, 280.0]));
        assert_eq!(restored.rect(closed_ent), Some([90.0, 100.0, 300.0, 260.0]));
    }

    #[test]
    fn open_pinned_takes_a_rect_and_the_palette_moves_os_windows_inside() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let reply = editor_inspector_open_pinned(
            &mut world,
            &json!({ "entity": a.to_bits(), "rect": [1.5, 2, 300, 200] }),
        )
        .expect("rect");
        assert_eq!(
            reply["rect"],
            json!({ "x": 1.5, "y": 2.0, "width": 300.0, "height": 200.0 })
        );
        let err = editor_inspector_open_pinned(
            &mut world,
            &json!({ "entity": a.to_bits(), "rect": [0, 0, 0, 1] }),
        )
        .expect_err("zero width");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("bad_rect")
        );
        let reply =
            editor_inspector_open_pinned(&mut world, &json!({ "entity": a.to_bits() })).expect("status");
        assert_eq!(reply["rect"]["width"], 300.0, "remembered: {reply}");
        let b = world.spawn_empty().id();
        open_pinned(&mut world, b);
        assert_eq!(world.resource::<PinnedInspectors>().os_windows(true), [a, b]);
        assert!(run_command(&mut world, "view.other").is_none());
        assert!(run_command(&mut world, INTO_EDITOR_COMMAND).is_some());
        assert!(world.resource::<PinnedInspectors>().os_windows(true).is_empty());
        assert_eq!(world.resource::<PinnedInspectors>().windows, [a, b], "still open");
        assert_eq!(all_into_editor_window(&mut world), 0, "nothing left outside");
    }
}
