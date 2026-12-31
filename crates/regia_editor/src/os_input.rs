// SPDX-License-Identifier: MPL-2.0
//! OS input conventions of the editor (ADR-10152, ADR-8821 item 3d): what makes the editor behave
//! like a Mac app on macOS while Linux and Windows keep their behavior.
//!
//! Everything here is a pure function of the OS ([`KeyOs`]) and its inputs, so Linux tests cover the
//! macOS rules too; the only macOS-only code is the AppKit menu-bar binding (`os_input_macos.rs`,
//! compiled and tested on the Mac, ADR-8821 item 6).
//!
//! - **Primary modifier.** Shortcut tables stay written `Ctrl+…` (the keymap file and the agent
//!   protocol are portable; [`crate::command_palette::KeyChord`] already means Cmd on macOS through
//!   egui's `Modifiers::command`). [`display_shortcut`] draws them with the Mac glyphs on macOS
//!   (`Ctrl+Shift+K` → `⇧⌘K`, Apple's ⌃⌥⇧⌘ order) and unchanged elsewhere; [`primary_held`] is the
//!   "Ctrl on Linux and Windows, Cmd on macOS" test for modifier clicks.
//! - **Standard Mac shortcuts** ([`APP_SHORTCUTS`]): Cmd+Q quits through the close request (unsaved
//!   changes ask first), Cmd+W closes the focused window, Cmd+, opens Preferences, Cmd+H hides the
//!   app, Cmd+Option+H hides the others, Cmd+M minimizes. Redo is Cmd+Shift+Z on every OS already
//!   (`crate::shell::edit_shortcuts`).
//! - **Secondary click and the delete key** ([`MacEventRemap`]): on macOS Control+click is a right
//!   click (context menus open), and the ⌫ key deletes the selection like Delete when no text field
//!   has the keyboard.
//! - **Trackpad** ([`gesture_from_events`], [`apply_view_gesture`]): two-finger scroll (pixel
//!   deltas) pans the viewport, pinch zooms it, a twist turns the perspective view about its target;
//!   a mouse wheel (line deltas) keeps zooming. The raw event deltas are used, without egui's scroll
//!   smoothing, so the camera stops when the OS's momentum ends. `camera.trackpad_scroll`
//!   (`auto`/`pan`/`zoom`) picks it; `auto` pans on macOS and keeps the wheel path elsewhere.
//! - **Retina and mixed DPI** ([`WindowScale`]): the window's scale factor, egui's pixels per point
//!   and the surface size, observed every frame, with a counter of scale changes (moving the window
//!   between displays); `editor.os_conventions` reports them.
//! - **Native menu bar** ([`native_menus`]): the menu model the in-window menus draw
//!   ([`crate::menus::menu_tree`]) arranged the Mac way: an app menu with About, Settings…, Hide,
//!   Hide Others, Show All and Quit, then the editor's menus without the items the app menu took.
//!
//! Agent surface: `editor.os_conventions` and `editor.viewport_gesture` (`book/agents/macos-editor.md`).

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::camera_nav::CameraNav;
use crate::command_palette::KeyChord;
use crate::viewport::EditorCamera;
use crate::viewport_agent::Handler;

// ---------------------------------------------------------------------------------------------
// The OS

/// The keyboard convention an OS follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyOs {
    /// macOS: Cmd is the primary modifier, Control+click is a secondary click, Mac glyphs.
    Mac,
    /// Linux, Windows (and Android): Ctrl is the primary modifier.
    #[default]
    Other,
}

impl KeyOs {
    /// The convention of the OS this build runs on.
    #[must_use]
    pub const fn host() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Other
        }
    }

    /// The protocol name: `macos` or `other`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mac => "macos",
            Self::Other => "other",
        }
    }

    /// Reads [`Self::name`] (also `linux` and `windows` for [`Self::Other`]).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "macos" | "mac" => Some(Self::Mac),
            "other" | "linux" | "windows" => Some(Self::Other),
            _ => None,
        }
    }

    /// The primary modifier's name as the OS writes it.
    #[must_use]
    pub const fn primary_name(self) -> &'static str {
        match self {
            Self::Mac => "Cmd",
            Self::Other => "Ctrl",
        }
    }
}

/// Whether the primary modifier is held: Ctrl (or egui's `command`, which is Ctrl there) on Linux
/// and Windows, Cmd only on macOS, where Control+click is a secondary click instead.
#[must_use]
pub fn primary_held(modifiers: egui::Modifiers, os: KeyOs) -> bool {
    match os {
        KeyOs::Mac => modifiers.command || modifiers.mac_cmd,
        KeyOs::Other => modifiers.command || modifiers.ctrl,
    }
}

// ---------------------------------------------------------------------------------------------
// Shortcut display

/// The Mac glyph of a key name, if it has one (Apple's menu glyphs).
fn mac_key_glyph(key: &str) -> Option<&'static str> {
    Some(match key.to_ascii_lowercase().as_str() {
        // The editor's Delete commands also take the ⌫ key on macOS ([`MacEventRemap`]), which is
        // the key Mac keyboards label "delete".
        "delete" => "⌫",
        "backspace" => "⌫",
        "enter" | "return" => "↩",
        "escape" | "esc" => "⎋",
        "tab" => "⇥",
        "arrowup" | "up" => "↑",
        "arrowdown" | "down" => "↓",
        "arrowleft" | "left" => "←",
        "arrowright" | "right" => "→",
        "pageup" => "⇞",
        "pagedown" => "⇟",
        "home" => "↖",
        "end" => "↘",
        "plus" => "+",
        "minus" => "-",
        "equals" => "=",
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "backslash" => "\\",
        "semicolon" => ";",
        "backtick" => "`",
        _ => return None,
    })
}

/// One shortcut written the table's way (`Ctrl+Shift+K`, `Alt+F5`, `Ctrl+Click`, `F`) as the OS
/// shows it. Unchanged on [`KeyOs::Other`]. On macOS the modifiers become ⌃⌥⇧⌘ in Apple's order
/// with no separators (`Ctrl` is Cmd ⌘, `Alt` is Option ⌥, `Control` is the real Control key ⌃)
/// and named keys get their glyphs (`Delete` ⌫, `Enter` ↩, `Escape` ⎋, arrows); a key without a
/// glyph keeps its name (`⌘Space`, `⌥F5`, `⌘Click`). Several shortcuts joined by ` / ` or `, `
/// are each converted. Empty stays empty.
#[must_use]
pub fn display_shortcut(text: &str, os: KeyOs) -> String {
    if os == KeyOs::Other || text.is_empty() {
        return text.to_owned();
    }
    for sep in [" / ", ", "] {
        if text.contains(sep) {
            return text
                .split(sep)
                .map(|part| display_shortcut(part, os))
                .collect::<Vec<_>>()
                .join(sep);
        }
    }
    // A lone "+" key (`Ctrl++`) splits into an empty last part: keep it as the key.
    let (mods_text, key) = match text.strip_suffix("++") {
        Some(rest) => (rest, "+"),
        None => match text.rsplit_once('+') {
            Some((mods, key)) if !key.is_empty() => (mods, key),
            _ => ("", text),
        },
    };
    let (mut control, mut option, mut shift, mut command) = (false, false, false, false);
    for m in mods_text.split('+').filter(|m| !m.is_empty()) {
        match m.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "cmd" | "command" | "primary" => command = true,
            "alt" | "option" | "opt" => option = true,
            "shift" => shift = true,
            "control" => control = true,
            // Not a modifier: the text is not a chord, keep it as written.
            _ => return text.to_owned(),
        }
    }
    let mut out = String::new();
    for (on, glyph) in [(control, "⌃"), (option, "⌥"), (shift, "⇧"), (command, "⌘")] {
        if on {
            out.push_str(glyph);
        }
    }
    let key = key.trim();
    match mac_key_glyph(key) {
        Some(glyph) => out.push_str(glyph),
        None if key.chars().count() == 1 => out.push_str(&key.to_uppercase()),
        None => out.push_str(key),
    }
    out
}

/// Free text with shortcuts in it (a tooltip: `Find in the code (Ctrl+F)`) as `os` shows it: every
/// word that starts with `Ctrl+`, `Alt+`, `Shift+` or `Cmd+` goes through [`display_shortcut`]
/// (words end at a space or one of `()[],;:`). Unchanged on [`KeyOs::Other`].
#[must_use]
pub fn display_text(text: &str, os: KeyOs) -> String {
    if os == KeyOs::Other {
        return text.to_owned();
    }
    map_shortcuts(text, |word| display_shortcut(word, os))
}

/// `text` with every word that starts with a modifier (`Ctrl+`, `Alt+`, `Shift+`, `Cmd+`) replaced
/// by `shown(word)`; words end at a space or one of `()[],;:`.
fn map_shortcuts(text: &str, shown: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        let chord = ["Ctrl+", "Alt+", "Shift+", "Cmd+"]
            .iter()
            .any(|m| word.starts_with(m));
        if chord {
            out.push_str(&shown(word));
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in text.chars() {
        if c.is_whitespace() || "()[],;:".contains(c) {
            flush(&mut word, &mut out);
            out.push(c);
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Free text with every shortcut in it naming the key the user's keyboard layout prints
/// ([`crate::letter_keys`]).
fn relabel_text(text: &str) -> String {
    map_shortcuts(text, crate::letter_keys::drawn_panel_shortcut)
}

/// [`display_text`] for the host OS (tooltips and hints that name shortcuts), with the keys the
/// user's keyboard layout prints.
#[must_use]
pub fn host_text(text: &str) -> String {
    display_text(&relabel_text(text), KeyOs::host())
}

/// [`display_shortcut`] for the host OS: what the editor's palette, tooltips and menus draw, with
/// the keys the user's keyboard layout prints ([`crate::letter_keys`]).
#[must_use]
pub fn host_shortcut(text: &str) -> String {
    display_shortcut(&crate::letter_keys::drawn_shortcut(text), KeyOs::host())
}

// ---------------------------------------------------------------------------------------------
// Standard app shortcuts

/// An application-level action a standard OS shortcut runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    /// Quit: the window's close request (unsaved changes ask first).
    Quit,
    /// Close the focused window: a floated panel's OS window, else the focused closable tab.
    CloseWindow,
    /// Open Preferences (`window.preferences`).
    Settings,
    /// Hide the application (macOS).
    Hide,
    /// Hide the other applications (macOS).
    HideOthers,
    /// Minimize the focused window.
    Minimize,
}

impl AppAction {
    /// The protocol name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::CloseWindow => "close_window",
            Self::Settings => "settings",
            Self::Hide => "hide",
            Self::HideOthers => "hide_others",
            Self::Minimize => "minimize",
        }
    }

    /// Human-readable description of the macOS system/app chord for keymap conflict notices.
    #[must_use]
    pub const fn mac_conflict_label(self) -> &'static str {
        match self {
            Self::Quit => "macOS app shortcut (Quit)",
            Self::CloseWindow => "macOS app shortcut (Close window)",
            Self::Settings => "macOS app shortcut (Settings)",
            Self::Hide => "macOS app shortcut (Hide)",
            Self::HideOthers => "macOS app shortcut (Hide Others)",
            Self::Minimize => "macOS app shortcut (Minimize)",
        }
    }
}

/// One standard shortcut: the chord (written the table's way) and the OS it applies on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppShortcut {
    /// The chord, `Ctrl+Q` (Cmd+Q on macOS).
    pub chord: &'static str,
    /// What it does.
    pub action: AppAction,
    /// The OS whose convention it is.
    pub os: KeyOs,
}

/// The standard application shortcuts. macOS's are Apple's; Linux and Windows keep the editor's
/// existing keys (File ▸ Exit, the window's close button) and get none here, so their behavior does
/// not change.
pub const APP_SHORTCUTS: &[AppShortcut] = &[
    AppShortcut {
        chord: "Ctrl+Q",
        action: AppAction::Quit,
        os: KeyOs::Mac,
    },
    AppShortcut {
        chord: "Ctrl+W",
        action: AppAction::CloseWindow,
        os: KeyOs::Mac,
    },
    AppShortcut {
        chord: "Ctrl+Comma",
        action: AppAction::Settings,
        os: KeyOs::Mac,
    },
    AppShortcut {
        chord: "Ctrl+H",
        action: AppAction::Hide,
        os: KeyOs::Mac,
    },
    AppShortcut {
        chord: "Ctrl+Alt+H",
        action: AppAction::HideOthers,
        os: KeyOs::Mac,
    },
    AppShortcut {
        chord: "Ctrl+M",
        action: AppAction::Minimize,
        os: KeyOs::Mac,
    },
];

/// The standard shortcuts of `os`, parsed, the ones with more modifiers first.
#[must_use]
pub fn app_shortcuts(os: KeyOs) -> Vec<(KeyChord, AppAction)> {
    let mut out: Vec<(KeyChord, AppAction)> = APP_SHORTCUTS
        .iter()
        .filter(|s| s.os == os)
        .filter_map(|s| Some((KeyChord::parse(s.chord)?, s.action)))
        .collect();
    // egui matches shortcuts logically (an extra Shift or Option still matches), so the chords with
    // more modifiers go first: Cmd+Option+H must reach Hide Others before Cmd+H takes it.
    out.sort_by_key(|(chord, _)| std::cmp::Reverse(u8::from(chord.alt) + u8::from(chord.shift)));
    out
}

/// The standard action a chord runs on `os`, if any.
#[must_use]
pub fn app_action_for(chord: KeyChord, os: KeyOs) -> Option<AppAction> {
    app_shortcuts(os)
        .into_iter()
        .find(|(c, _)| *c == chord)
        .map(|(_, action)| action)
}

/// The standard actions a frame asked for, drained by the editor binary (which owns the window and
/// the event loop: hiding the app and minimizing are window-system calls).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct AppActionRequests(pub Vec<AppAction>);

impl AppActionRequests {
    /// Queues `action`.
    pub fn push(world: &mut World, action: AppAction) {
        world.get_resource_or_insert_with(Self::default).0.push(action);
    }

    /// Takes every queued action.
    pub fn take(world: &mut World) -> Vec<AppAction> {
        world
            .get_resource_mut::<Self>()
            .map(|mut queue| std::mem::take(&mut queue.0))
            .unwrap_or_default()
    }
}

/// Floated OS windows that requested closing via Cmd+W (`AppAction::CloseWindow`) while focused
/// (ADR-13682), drained by the editor binary to dock the floated group or close a pinned Inspector
/// instead of closing the whole editor.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct OsWindowCloseRequests(pub Vec<egui::ViewportId>);

impl OsWindowCloseRequests {
    /// Queues a floated OS window close request.
    pub fn push(world: &mut World, viewport: egui::ViewportId) {
        world.get_resource_or_insert_with(Self::default).0.push(viewport);
    }

    /// Takes every queued floated-window close request.
    pub fn take(world: &mut World) -> Vec<egui::ViewportId> {
        world
            .get_resource_mut::<Self>()
            .map(|mut queue| std::mem::take(&mut queue.0))
            .unwrap_or_default()
    }
}

/// Consumes standard OS shortcuts pressed in a floated panel's OS window (`viewport`): Cmd+W
/// queues closing that floated window ([`OsWindowCloseRequests`]) instead of quitting the editor;
/// Settings, Quit, Hide, Hide Others and Minimize route as in the main window (ADR-13682).
pub fn os_window_app_shortcuts_frame(
    ctx: &egui::Context,
    viewport: egui::ViewportId,
    world: &mut World,
    os: KeyOs,
) {
    for (chord, action) in app_shortcuts(os) {
        if ctx.input_mut(|i| i.consume_shortcut(&chord.shortcut())) {
            match action {
                AppAction::CloseWindow => OsWindowCloseRequests::push(world, viewport),
                AppAction::Settings => {
                    crate::command_palette::run(world, "window.preferences");
                }
                other => AppActionRequests::push(world, other),
            }
        }
    }
}

/// Consumes the standard shortcuts of `os` pressed this pass and queues their actions
/// ([`AppActionRequests`]). They work while a text field has focus too (Cmd+Q quits from a text
/// field on a Mac). Settings is run here (`window.preferences`); the window-system actions are left
/// for the binary. The key events reach only a frame's first egui pass, so a second pass runs
/// nothing twice.
pub fn app_shortcuts_frame(ctx: &egui::Context, world: &mut World, os: KeyOs) {
    for (chord, action) in app_shortcuts(os) {
        if ctx.input_mut(|i| i.consume_shortcut(&chord.shortcut())) {
            match action {
                AppAction::Settings => {
                    crate::command_palette::run(world, "window.preferences");
                }
                other => AppActionRequests::push(world, other),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Event remaps (macOS secondary click and the delete key)

/// Rewrites a frame's raw egui events for the macOS conventions egui-winit leaves to the app:
/// Control+click is a secondary click (the matching release too, wherever Control is by then), and
/// the ⌫ key (egui's `Backspace`) acts as `Delete` while no text field has the keyboard. Does
/// nothing on [`KeyOs::Other`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MacEventRemap {
    /// A Control+click press became a secondary press; its release must too.
    secondary_from_control: bool,
}

impl MacEventRemap {
    /// Applies the remaps to `events` in place. `text_focused`: a text field had the keyboard last
    /// frame (then ⌫ stays Backspace).
    pub fn apply(&mut self, events: &mut [egui::Event], os: KeyOs, text_focused: bool) {
        if os != KeyOs::Mac {
            return;
        }
        for event in events {
            match event {
                egui::Event::PointerButton {
                    button,
                    pressed,
                    modifiers,
                    ..
                } if *button == egui::PointerButton::Primary => {
                    if *pressed {
                        if modifiers.ctrl && !modifiers.command && !modifiers.mac_cmd {
                            *button = egui::PointerButton::Secondary;
                            self.secondary_from_control = true;
                        }
                    } else if self.secondary_from_control {
                        *button = egui::PointerButton::Secondary;
                        self.secondary_from_control = false;
                    }
                }
                egui::Event::Key { key, modifiers, .. }
                    if *key == egui::Key::Backspace && !text_focused && modifiers.is_none() =>
                {
                    *key = egui::Key::Delete;
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Trackpad gestures

/// What two-finger scrolling (pixel-delta scroll) does in the viewport (`camera.trackpad_scroll`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackpadScroll {
    /// `auto`: [`Self::Pan`] on macOS, [`Self::Zoom`] elsewhere.
    #[default]
    Auto,
    /// Pixel-delta scroll pans; a wheel (line deltas) zooms; Cmd+scroll zooms.
    Pan,
    /// Every scroll zooms (the wheel path, smoothed by egui), as before this setting.
    Zoom,
}

/// The `camera.trackpad_scroll` choices, in order.
pub const TRACKPAD_SCROLL_NAMES: &[&str] = &["auto", "pan", "zoom"];

impl TrackpadScroll {
    /// The preference name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pan => "pan",
            Self::Zoom => "zoom",
        }
    }

    /// Reads [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "auto" => Some(Self::Auto),
            "pan" => Some(Self::Pan),
            "zoom" => Some(Self::Zoom),
            _ => None,
        }
    }

    /// Whether pixel-delta scroll pans on `os`.
    #[must_use]
    pub fn pans(self, os: KeyOs) -> bool {
        match self {
            Self::Auto => os == KeyOs::Mac,
            Self::Pan => true,
            Self::Zoom => false,
        }
    }
}

/// One frame of view gestures, read from the raw events.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewGesture {
    /// Two-finger scroll in points, in egui's content direction (positive x moves the content
    /// right): pans like a drag of the same size.
    pub pan: Vec2,
    /// Wheel steps (line-delta scroll and Cmd+pixel scroll; positive zooms in): one 10 % zoom step
    /// per line, as the wheel.
    pub wheel_lines: f32,
    /// Pinch: the product of the frame's zoom factors (above 1 magnifies).
    pub pinch: f32,
    /// Twist in radians (egui's sign: positive is clockwise).
    pub rotate: f32,
    /// A scroll phase ended or was cancelled this frame (the momentum is over).
    pub ended: bool,
}

impl Default for ViewGesture {
    fn default() -> Self {
        Self {
            pan: Vec2::ZERO,
            wheel_lines: 0.0,
            pinch: 1.0,
            rotate: 0.0,
            ended: false,
        }
    }
}

impl ViewGesture {
    /// Whether the gesture moves the camera.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.pan != Vec2::ZERO || self.wheel_lines != 0.0 || self.pinch != 1.0 || self.rotate != 0.0
    }
}

/// Points per pixel-delta "line" for Cmd+scroll zoom (egui's line scroll speed).
const POINTS_PER_LINE: f32 = 40.0;

/// Reads a frame's gestures from its raw events when pixel scroll pans (`pans`); otherwise only the
/// pinch and twist (the wheel path keeps the scroll).
#[must_use]
pub fn gesture_from_events(events: &[egui::Event], pans: bool) -> ViewGesture {
    let mut out = ViewGesture::default();
    for event in events {
        match event {
            egui::Event::MouseWheel {
                unit,
                delta,
                phase,
                modifiers,
            } => {
                if matches!(phase, egui::TouchPhase::End | egui::TouchPhase::Cancel) {
                    out.ended = true;
                }
                if !pans {
                    continue;
                }
                match unit {
                    egui::MouseWheelUnit::Point if modifiers.command || modifiers.mac_cmd => {
                        out.wheel_lines += delta.y / POINTS_PER_LINE;
                    }
                    egui::MouseWheelUnit::Point => out.pan += Vec2::new(delta.x, delta.y),
                    egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => {
                        out.wheel_lines += delta.y;
                    }
                }
            }
            egui::Event::Zoom(factor) if factor.is_finite() && *factor > 0.0 => out.pinch *= factor,
            egui::Event::Rotate(radians) if radians.is_finite() => out.rotate += radians,
            _ => {}
        }
    }
    out
}

/// The camera move one [`ViewGesture`] makes, for the agent's report.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GestureApplied {
    /// The pan drag applied (points, after the invert options).
    pub pan: Vec2,
    /// The distance factor applied (below 1 moved closer).
    pub zoom: f32,
    /// The yaw change in radians.
    pub yaw: f32,
}

/// Applies a gesture to a perspective camera (`ortho` = `Some((right, up, units_per_point))` for an
/// orthographic pane, which pans along its screen axes and never turns):
/// - the pan moves the view like a pan drag of the same points (the invert options apply);
/// - each wheel line zooms 10 % ([`CameraNav::wheel_factor`], so `camera.invert_wheel` applies);
/// - a pinch of factor `p` divides the orbit distance by `p` (fingers apart move closer), clamped
///   like the wheel;
/// - a twist of `r` radians turns the perspective view about its target by `r` (clockwise fingers
///   turn the view clockwise seen from above).
pub fn apply_view_gesture(
    camera: &mut EditorCamera,
    nav: &CameraNav,
    gesture: &ViewGesture,
    ortho: Option<(regia_core::math::Vec3, regia_core::math::Vec3, f32)>,
) -> GestureApplied {
    apply_view_gesture_anchored(camera, nav, gesture, ortho, None)
}

/// [`apply_view_gesture`] with an optional world-space `anchor` (from
/// [`crate::camera_nav::cursor_anchor`]) so pinch and gesture wheel zoom pull toward the hovered
/// pointer when `camera.zoom_to_cursor` is on (ADR-13682).
pub fn apply_view_gesture_anchored(
    camera: &mut EditorCamera,
    nav: &CameraNav,
    gesture: &ViewGesture,
    ortho: Option<(regia_core::math::Vec3, regia_core::math::Vec3, f32)>,
    anchor: Option<regia_core::math::Vec3>,
) -> GestureApplied {
    let mut applied = GestureApplied {
        zoom: 1.0,
        ..GestureApplied::default()
    };
    if gesture.pan != Vec2::ZERO {
        let d = nav.drag_delta(crate::camera_nav::NavGesture::Pan, gesture.pan);
        match ortho {
            Some((right, up, per_point)) => camera.target += (right * -d.x + up * d.y) * per_point,
            None => camera.pan(d.x, d.y),
        }
        applied.pan = d;
    }
    let before = camera.distance;
    let zoom_step = |camera: &mut EditorCamera, factor: f32| match anchor {
        Some(point) => crate::camera_nav::zoom_toward(camera, factor, point),
        None => camera.zoom(factor),
    };
    if gesture.wheel_lines != 0.0 {
        let steps = gesture.wheel_lines.abs().round().max(1.0) as i32;
        for _ in 0..steps.min(20) {
            zoom_step(camera, nav.wheel_factor(gesture.wheel_lines));
        }
    }
    if gesture.pinch.is_finite() && gesture.pinch > 0.0 && gesture.pinch != 1.0 {
        zoom_step(camera, 1.0 / gesture.pinch);
    }
    applied.zoom = camera.distance / before.max(1e-6);
    if ortho.is_none() && gesture.rotate != 0.0 {
        camera.yaw += gesture.rotate;
        applied.yaw = gesture.rotate;
    }
    applied
}

/// Applies trackpad gestures (two-finger pixel pan, wheel lines, pinch zoom) to a 2D canvas
/// [`crate::anim::view2d::View2d`] anchored at `anchor` (ADR-13682). `zoom_axes` selects which
/// axes zoom (`vec2(1.0, 1.0)` for both axes, `vec2(1.0, 0.0)` for time-only); `pan_y` enables
/// vertical panning. Returns `true` if any gesture updated `view`.
pub fn apply_view2d_gesture(
    view: &mut crate::anim::view2d::View2d,
    gesture: &ViewGesture,
    anchor: egui::Pos2,
    zoom_axes: egui::Vec2,
    pan_y: bool,
) -> bool {
    let mut moved = false;
    if gesture.pan != Vec2::ZERO {
        let delta = egui::vec2(gesture.pan.x, if pan_y { gesture.pan.y } else { 0.0 });
        if delta != egui::Vec2::ZERO {
            view.pan(delta);
            moved = true;
        }
    }
    let axis_factor = |k: f32| {
        egui::vec2(
            if zoom_axes.x > 0.0 { k } else { 1.0 },
            if zoom_axes.y > 0.0 { k } else { 1.0 },
        )
    };
    if gesture.wheel_lines != 0.0 {
        let k = 1.1_f32.powf(gesture.wheel_lines.clamp(-20.0, 20.0));
        view.zoom_about(anchor, axis_factor(k));
        moved = true;
    }
    if gesture.pinch.is_finite() && gesture.pinch > 0.0 && gesture.pinch != 1.0 {
        view.zoom_about(anchor, axis_factor(gesture.pinch));
        moved = true;
    }
    moved
}

fn trackpad_pans_key() -> egui::Id {
    egui::Id::new("regia_editor::os_input::trackpad_pans")
}

/// Publishes the current `camera.trackpad_scroll` panning mode onto `ctx` so 2D canvases without
/// direct `&World` access follow the same preference.
pub fn sync_trackpad_ctx(ctx: &egui::Context, world: &World) {
    let pans = trackpad_pans(world);
    if ctx.data(|d| d.get_temp::<bool>(trackpad_pans_key())) != Some(pans) {
        ctx.data_mut(|d| d.insert_temp(trackpad_pans_key(), pans));
    }
}

/// Whether pixel scroll pans in 2D canvases on `ctx` (reads the cached preference synced by
/// [`sync_trackpad_ctx`], falling back to the host OS default).
#[must_use]
pub fn trackpad_pans_ctx(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(trackpad_pans_key()))
        .unwrap_or_else(|| TrackpadScroll::default().pans(KeyOs::host()))
}

/// Reads raw trackpad/wheel events from `ui` and applies them to `view` about `anchor`. Returns
/// `(pans, gesture_applied)`: when `pans` is `true`, callers should skip `smooth_scroll_delta`
/// wheel zoom so two-finger panning does not also zoom.
pub fn view2d_gesture_from_ui(
    ui: &egui::Ui,
    view: &mut crate::anim::view2d::View2d,
    anchor: egui::Pos2,
    zoom_axes: egui::Vec2,
    pan_y: bool,
) -> (bool, bool) {
    let pans = trackpad_pans_ctx(ui.ctx());
    let gesture = ui.input(|i| gesture_from_events(&i.events, pans));
    let applied = if gesture.is_active() {
        apply_view2d_gesture(view, &gesture, anchor, zoom_axes, pan_y)
    } else {
        false
    };
    (pans, applied)
}

/// What `camera.trackpad_scroll` is set to this session.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TrackpadSetting(pub TrackpadScroll);

/// Whether pixel scroll pans in this world on the host OS.
#[must_use]
pub fn trackpad_pans(world: &World) -> bool {
    world
        .get_resource::<TrackpadSetting>()
        .copied()
        .unwrap_or_default()
        .0
        .pans(KeyOs::host())
}

/// Applies the `camera.trackpad_scroll` preference; whether `key` was it.
pub fn apply_pref(world: &mut World, key: &str, value: &crate::editor_prefs::PrefValue) -> bool {
    match (key, value) {
        ("camera.trackpad_scroll", crate::editor_prefs::PrefValue::Text(name)) => {
            world.insert_resource(TrackpadSetting(
                TrackpadScroll::from_name(name).unwrap_or_default(),
            ));
            true
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Retina and mixed DPI

/// The main window's scale, observed every frame by the editor binary.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default)]
pub struct WindowScale {
    /// The window system's scale factor (2 on a Retina display).
    pub scale_factor: f32,
    /// egui's pixels per point: the scale factor times the UI-scale preference.
    pub pixels_per_point: f32,
    /// The surface size in physical pixels.
    pub size_px: [u32; 2],
    /// How many times the scale factor changed (the window moved to a display of another scale).
    pub scale_changes: u32,
}

impl WindowScale {
    /// Records one frame's values; whether the scale factor changed (not counted for the first
    /// observation).
    pub fn observe(&mut self, scale_factor: f32, pixels_per_point: f32, size_px: [u32; 2]) -> bool {
        let changed = self.scale_factor > 0.0 && (self.scale_factor - scale_factor).abs() > f32::EPSILON;
        if changed {
            self.scale_changes += 1;
        }
        self.scale_factor = scale_factor;
        self.pixels_per_point = pixels_per_point;
        self.size_px = size_px;
        changed
    }

    /// The window's size in points (`size_px / pixels_per_point`).
    #[must_use]
    pub fn size_points(&self) -> [f32; 2] {
        let ppp = if self.pixels_per_point > 0.0 {
            self.pixels_per_point
        } else {
            1.0
        };
        [self.size_px[0] as f32 / ppp, self.size_px[1] as f32 / ppp]
    }

    /// The protocol object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "scale_factor": self.scale_factor,
            "pixels_per_point": self.pixels_per_point,
            "size_px": self.size_px,
            "size_points": self.size_points(),
            "scale_changes": self.scale_changes,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Native menu bar model

/// One item of a native menu.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeItem {
    /// The title shown.
    pub title: String,
    /// The `editor.menu_list` path a click runs (`File/Save level`), or an app-menu action
    /// (`app:about`, `app:settings`, `app:hide`, `app:hide_others`, `app:show_all`, `app:quit`).
    pub path: String,
    /// The native key equivalent (`Ctrl+Q` style), only for the app menu: AppKit handles those keys
    /// itself, so the editor's other shortcuts stay with egui and never fire twice.
    pub key: Option<&'static str>,
    /// A separator goes before this item.
    pub separator_before: bool,
}

/// One native menu: its title and items (a `/` in an item's title opens a submenu level).
#[derive(Debug, Clone, PartialEq)]
pub struct NativeMenu {
    /// The menu title (the app menu's is the app name).
    pub title: String,
    /// The items.
    pub items: Vec<NativeItem>,
}

/// Paths the macOS app menu takes over from the editor's menus.
const APP_MENU_TAKES: &[&str] = &["File/Exit", "Help/About Regia Engine", "Edit/Preferences…"];

/// The menu bar for `os` from the editor's menu model, in [`crate::menus::MENUS`] order. On macOS
/// the first menu is the app menu (`app_name`: About, Settings…, Hide, Hide Others, Show All, Quit)
/// and the items it took (File ▸ Exit, Help ▸ About, Edit ▸ Preferences…) leave their menus. Items with no
/// agent path (view-only rows) are left out. Elsewhere this is the editor's menus unchanged (the
/// in-window menu bar draws them; no native menu bar is built).
#[must_use]
pub fn native_menus(items: &[crate::menus::MenuItem], os: KeyOs, app_name: &str) -> Vec<NativeMenu> {
    let mut menus = Vec::new();
    if os == KeyOs::Mac {
        let app = |title: String, path: &str, key: Option<&'static str>, separator_before: bool| NativeItem {
            title,
            path: path.to_owned(),
            key,
            separator_before,
        };
        menus.push(NativeMenu {
            title: app_name.to_owned(),
            items: vec![
                app(format!("About {app_name}"), "app:about", None, false),
                app("Settings…".to_owned(), "app:settings", Some("Ctrl+Comma"), true),
                app(format!("Hide {app_name}"), "app:hide", Some("Ctrl+H"), true),
                app(
                    "Hide Others".to_owned(),
                    "app:hide_others",
                    Some("Ctrl+Alt+H"),
                    false,
                ),
                app("Show All".to_owned(), "app:show_all", None, false),
                app(format!("Quit {app_name}"), "app:quit", Some("Ctrl+Q"), true),
            ],
        });
    }
    for menu in crate::menus::MENUS {
        let rows: Vec<NativeItem> = items
            .iter()
            .filter(|item| item.menu == *menu && !item.method.is_empty())
            .filter(|item| os != KeyOs::Mac || !APP_MENU_TAKES.contains(&item.path().as_str()))
            .map(|item| NativeItem {
                title: item.label.clone(),
                path: item.path(),
                key: None,
                separator_before: false,
            })
            .collect();
        if !rows.is_empty() {
            menus.push(NativeMenu {
                title: (*menu).to_owned(),
                items: rows,
            });
        }
    }
    menus
}

/// What a click on a native item does.
#[derive(Debug, Clone, PartialEq)]
pub enum NativeClick {
    /// A standard action ([`AppActionRequests`]).
    App(AppAction),
    /// Open the About window (Help ▸ About's path).
    About,
    /// Show every hidden app (AppKit's `unhideAllApplications:`; the binding handles it natively).
    ShowAll,
    /// Run the editor menu item at this `editor.menu_list` path, as a click on the in-window item.
    Menu(String),
}

/// The click a native item's path stands for; `None` for an unknown path.
#[must_use]
pub fn native_click(path: &str, items: &[crate::menus::MenuItem]) -> Option<NativeClick> {
    Some(match path {
        "app:about" => NativeClick::About,
        "app:settings" => NativeClick::App(AppAction::Settings),
        "app:hide" => NativeClick::App(AppAction::Hide),
        "app:hide_others" => NativeClick::App(AppAction::HideOthers),
        "app:show_all" => NativeClick::ShowAll,
        "app:quit" => NativeClick::App(AppAction::Quit),
        other => {
            items.iter().find(|item| item.path() == other)?;
            NativeClick::Menu(other.to_owned())
        }
    })
}

/// Installs the native menu bar ([`native_menus`] for macOS) in place of the window system's
/// default menu; `wake` is called after each click so an idle editor draws the frame that runs it.
/// Call once, on the main thread, after the event loop started (winit installs its default menu at
/// launch). Returns whether a menu bar was installed: always `false` off macOS, where the in-window
/// menu bar is the only one.
pub fn install_native_menu_bar(wake: Option<std::sync::Arc<dyn Fn() + Send + Sync>>) -> bool {
    #[cfg(target_os = "macos")]
    {
        let menus = native_menus(&crate::menus::menu_tree(), KeyOs::Mac, "Regia Engine");
        crate::os_input_macos::install(&menus, wake)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = wake;
        false
    }
}

/// Enabled state of every native menu item in `menus`, in the flat tag order assigned by
/// `os_input_macos::install` (ADR-13682). App-menu items (`app:*`) are always enabled; editor
/// items mirror [`crate::menus::item_enabled`].
#[must_use]
pub fn native_menu_enabled(
    world: &World,
    menus: &[NativeMenu],
    items: &[crate::menus::MenuItem],
) -> Vec<bool> {
    let mut flags = Vec::new();
    NativeMenuStates::new(menus, items.to_vec()).fill(world, &mut flags);
    flags
}

/// Where one native menu entry's enabled state comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeSource {
    /// An app-menu item (`app:*`): always enabled.
    App,
    /// The editor item at this index of [`NativeMenuStates`]' items.
    Item(usize),
    /// No editor item has the entry's path: shown disabled.
    Missing,
}

/// The enabled-state lookup of a native menu bar, resolved once from its menus: each entry, in the
/// flat tag order of `os_input_macos::install`, knows the editor item it mirrors, so a refresh
/// compares no paths and allocates nothing. The menu bar is refreshed every frame, and matching
/// entries to items by their formatted `Menu/Label` paths each time costs one `String` per
/// comparison, quadratic in the menu size.
#[derive(Debug, Clone)]
pub struct NativeMenuStates {
    items: Vec<crate::menus::MenuItem>,
    sources: Vec<NativeSource>,
}

impl NativeMenuStates {
    /// Resolves every entry of `menus` against `items` (the menu tree `menus` was built from).
    /// When two items share a path, the first one wins.
    #[must_use]
    pub fn new(menus: &[NativeMenu], items: Vec<crate::menus::MenuItem>) -> Self {
        let mut by_path = std::collections::HashMap::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            by_path.entry(item.path()).or_insert(index);
        }
        let sources = menus
            .iter()
            .flat_map(|menu| menu.items.iter())
            .map(|entry| {
                if entry.path.starts_with("app:") {
                    NativeSource::App
                } else {
                    by_path
                        .get(entry.path.as_str())
                        .map_or(NativeSource::Missing, |&index| NativeSource::Item(index))
                }
            })
            .collect();
        Self { items, sources }
    }

    /// The number of native menu entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// Whether the menus have no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Replaces `flags` with each entry's enabled state in `world`, reusing its storage.
    pub fn fill(&self, world: &World, flags: &mut Vec<bool>) {
        flags.clear();
        flags.extend(self.sources.iter().map(|source| match *source {
            NativeSource::App => true,
            NativeSource::Item(index) => crate::menus::item_enabled(world, &self.items[index]),
            NativeSource::Missing => false,
        }));
    }
}

/// Refreshes the native macOS menu bar's enabled/greyed state from `world` (`NSMenuItemValidation`,
/// ADR-13682). No-op off macOS.
pub fn sync_native_menu_enabled(world: &World) {
    #[cfg(target_os = "macos")]
    {
        use std::cell::RefCell;
        use std::sync::OnceLock;
        static STATES: OnceLock<NativeMenuStates> = OnceLock::new();
        thread_local! {
            static BUF: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
        }
        let states = STATES.get_or_init(|| {
            let items = crate::menus::menu_tree();
            let menus = native_menus(&items, KeyOs::Mac, "Regia Engine");
            NativeMenuStates::new(&menus, items)
        });
        BUF.with(|buf| {
            let mut flags = buf.borrow_mut();
            states.fill(world, &mut flags);
            crate::os_input_macos::set_enabled(&flags);
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = world;
    }
}

/// The native menu items clicked since the last call, as paths for [`run_native_click`] (always
/// empty off macOS).
#[must_use]
pub fn take_native_clicks() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        crate::os_input_macos::take_clicks()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Runs one native menu click (a path from [`native_menus`]): the standard actions go to
/// [`AppActionRequests`] (Settings runs `window.preferences`), an editor item runs its agent call
/// from [`crate::menus::menu_tree`], the call a click on the in-window item makes. Items that need
/// a file name or a confirmation (OS-dialog and confirm rows) open in the in-window menu instead and
/// answer a status saying so. Returns the status line for the toast.
pub fn run_native_click(world: &mut World, path: &str) -> String {
    let items = crate::menus::menu_tree();
    match native_click(path, &items) {
        None => format!("Unknown menu item {path}"),
        Some(NativeClick::App(AppAction::Settings)) => {
            crate::command_palette::run(world, "window.preferences")
                .unwrap_or_else(|| "Preferences".to_owned())
        }
        Some(NativeClick::App(action)) => {
            AppActionRequests::push(world, action);
            String::new()
        }
        Some(NativeClick::ShowAll) => String::new(),
        Some(NativeClick::About) => run_item(world, &items, "Help/About Regia Engine"),
        Some(NativeClick::Menu(path)) => run_item(world, &items, &path),
    }
}

fn run_item(world: &mut World, items: &[crate::menus::MenuItem], path: &str) -> String {
    let Some(item) = items.iter().find(|item| item.path() == path) else {
        return format!("Unknown menu item {path}");
    };
    if !crate::menus::item_enabled(world, item) {
        return format!("{path} is not available now");
    }
    if matches!(
        item.action.path,
        crate::agent_parity::ActionPath::OsDialog(_) | crate::agent_parity::ActionPath::Confirm(_)
    ) {
        return format!("{path}: use the in-window menu (it asks for a file or a confirmation)");
    }
    let handler = crate::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == item.method)
        .map(|(_, handler)| handler);
    match handler {
        Some(handler) => match handler(world, &item.params) {
            Ok(_) => item.label.clone(),
            Err(err) => format!("{path}: {}", err.message),
        },
        None => format!("{path}: no handler for {}", item.method),
    }
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/macos-editor.md")
}

fn os_param(params: &Value) -> Result<KeyOs, RpcError> {
    match params.get("os").filter(|v| !v.is_null()) {
        None => Ok(KeyOs::host()),
        Some(v) => v.as_str().and_then(KeyOs::from_name).ok_or_else(|| {
            bad(
                "os_unknown",
                "os is \"macos\" or \"other\" (also \"linux\", \"windows\")",
            )
        }),
    }
}

/// `editor.os_conventions`.
fn os_conventions(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let os = os_param(params)?;
    let shortcuts: Vec<Value> = APP_SHORTCUTS
        .iter()
        .filter(|s| s.os == os)
        .map(|s| json!({ "chord": s.chord, "display": display_shortcut(s.chord, os), "action": s.action.name() }))
        .collect();
    let samples: Vec<Value> = ["Ctrl+Z", "Ctrl+Shift+Z", "Ctrl+Alt+F11", "Delete", "Alt+P"]
        .iter()
        .map(|c| json!({ "chord": c, "display": display_shortcut(c, os) }))
        .collect();
    let setting = world
        .get_resource::<TrackpadSetting>()
        .copied()
        .unwrap_or_default()
        .0;
    let menus = native_menus(&crate::menus::menu_tree(), os, "Regia Engine");
    let app_menu = (os == KeyOs::Mac).then(|| {
        menus.first().map(|m| {
            m.items
                .iter()
                .map(|i| json!({ "title": i.title, "path": i.path, "key": i.key.map(|k| display_shortcut(k, os)) }))
                .collect::<Vec<_>>()
        })
    });
    Ok(json!({
        "os": os.name(),
        "host": KeyOs::host().name(),
        "primary_modifier": os.primary_name(),
        "secondary_click": if os == KeyOs::Mac { "right click or Control+click" } else { "right click" },
        "app_shortcuts": shortcuts,
        "shortcut_samples": samples,
        "trackpad_scroll": setting.name(),
        "trackpad_pans": setting.pans(os),
        "native_menu_bar": os == KeyOs::Mac,
        "native_menus": menus.iter().map(|m| json!({ "title": m.title, "items": m.items.len() })).collect::<Vec<_>>(),
        "app_menu": app_menu.flatten(),
        "window": world.get_resource::<WindowScale>().map(WindowScale::to_json),
    }))
}

fn camera_json(camera: &EditorCamera) -> Value {
    json!({
        "target": [camera.target.x, camera.target.y, camera.target.z],
        "distance": camera.distance,
        "yaw": camera.yaw,
        "pitch": camera.pitch,
    })
}

fn finite(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    match params.get(name).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v
            .as_f64()
            .map(|f| f as f32)
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or_else(|| bad("gesture_bad_value", format!("{name} must be a finite number"))),
    }
}

/// `editor.viewport_gesture`: builds the raw events a trackpad would send and runs them through
/// [`gesture_from_events`] and [`apply_view_gesture`] on the main perspective camera, the path the
/// viewport uses.
fn viewport_gesture(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut events = Vec::new();
    let mut modifiers = egui::Modifiers::NONE;
    if params.get("command").and_then(Value::as_bool) == Some(true) {
        modifiers = egui::Modifiers::COMMAND;
    }
    if let Some(scroll) = params.get("scroll").filter(|v| !v.is_null()) {
        let pair = scroll
            .as_array()
            .filter(|a| a.len() == 2)
            .and_then(|a| Some([a[0].as_f64()? as f32, a[1].as_f64()? as f32]))
            .filter(|[x, y]| x.is_finite() && y.is_finite())
            .ok_or_else(|| bad("gesture_bad_value", "scroll is [dx, dy], finite numbers"))?;
        let unit = match params.get("unit").and_then(Value::as_str).unwrap_or("point") {
            "point" | "pixel" => egui::MouseWheelUnit::Point,
            "line" => egui::MouseWheelUnit::Line,
            other => {
                return Err(bad(
                    "gesture_bad_unit",
                    format!("unit `{other}`: point (trackpad) or line (wheel)"),
                ));
            }
        };
        events.push(egui::Event::MouseWheel {
            unit,
            delta: egui::vec2(pair[0], pair[1]),
            phase: egui::TouchPhase::Move,
            modifiers,
        });
    }
    if let Some(pinch) = finite(params, "pinch")? {
        if pinch <= 0.0 {
            return Err(bad(
                "gesture_bad_value",
                "pinch is a zoom factor above 0 (1 = none)",
            ));
        }
        events.push(egui::Event::Zoom(pinch));
    }
    if let Some(rotate) = finite(params, "rotate")? {
        events.push(egui::Event::Rotate(rotate));
    }
    if params.get("end").and_then(Value::as_bool) == Some(true) {
        events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::Vec2::ZERO,
            phase: egui::TouchPhase::End,
            modifiers,
        });
    }
    if events.is_empty() {
        return Err(bad(
            "gesture_empty",
            "give at least one of scroll, pinch, rotate or end",
        ));
    }
    let pans = match params.get("mode").and_then(Value::as_str) {
        None => trackpad_pans(world),
        Some(name) => TrackpadScroll::from_name(name)
            .ok_or_else(|| bad("gesture_bad_mode", format!("mode `{name}`: auto, pan or zoom")))?
            .pans(os_param(params)?),
    };
    let gesture = gesture_from_events(&events, pans);
    let nav = world.get_resource::<CameraNav>().copied().unwrap_or_default();
    let mut camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
    let before = camera_json(&camera);
    let applied = apply_view_gesture(&mut camera, &nav, &gesture, None);
    let after = camera_json(&camera);
    if world.get_resource::<EditorCamera>() != Some(&camera) {
        world.insert_resource(camera);
    }
    Ok(json!({
        "pans": pans,
        "gesture": {
            "pan": [gesture.pan.x, gesture.pan.y],
            "wheel_lines": gesture.wheel_lines,
            "pinch": gesture.pinch,
            "rotate": gesture.rotate,
            "ended": gesture.ended,
        },
        "applied": { "pan": [applied.pan.x, applied.pan.y], "zoom": applied.zoom, "yaw": applied.yaw },
        "before": before,
        "camera": after,
    }))
}

const OS_PARAM: ParamSchema = ParamSchema {
    name: "os",
    kind: "string",
    required: false,
    description: "macos or other (default: the host's convention).",
};

/// The methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.os_conventions",
                tool: "os_conventions",
                description: "The editor's OS input conventions (ADR-10152): the primary modifier (Cmd on macOS, Ctrl \
                    elsewhere), the standard app shortcuts with their displayed form (Mac glyphs on macOS), sample \
                    shortcut displays, what two-finger scroll does (camera.trackpad_scroll), whether a native menu \
                    bar is built and the app menu's items, and the main window's scale (scale_factor, \
                    pixels_per_point, size in pixels and points, scale changes). Refusal: os_unknown.",
                params: &[OS_PARAM],
                result: "{ os, host, primary_modifier, secondary_click, app_shortcuts: [{ chord, display, action }], \
                    shortcut_samples, trackpad_scroll, trackpad_pans, native_menu_bar, native_menus, app_menu, window }",
                mutating: false,
                permission: Permission::Read,
            },
            os_conventions as Handler,
        ),
        (
            MethodSchema {
                name: "editor.viewport_gesture",
                tool: "viewport_gesture",
                description: "Send trackpad or wheel input to the main perspective camera through the viewport's \
                    gesture path (ADR-10152): scroll [dx, dy] in points (unit point = two-finger trackpad scroll, \
                    which pans when camera.trackpad_scroll pans; unit line = a mouse wheel, which zooms 10 % a \
                    line; command: true = Cmd+scroll, which zooms), pinch (a zoom factor, above 1 moves closer), \
                    rotate (radians, positive clockwise: turns the view about its target) and end (the scroll \
                    phase ends). Returns the camera before and after. Refusals: gesture_empty, gesture_bad_value, \
                    gesture_bad_unit, gesture_bad_mode, os_unknown.",
                params: &[
                    ParamSchema {
                        name: "scroll",
                        kind: "array",
                        required: false,
                        description: "[dx, dy] scroll delta (egui's content direction).",
                    },
                    ParamSchema {
                        name: "unit",
                        kind: "string",
                        required: false,
                        description: "point (trackpad, default) or line (mouse wheel).",
                    },
                    ParamSchema {
                        name: "command",
                        kind: "boolean",
                        required: false,
                        description: "The primary modifier is held during the scroll.",
                    },
                    ParamSchema {
                        name: "pinch",
                        kind: "number",
                        required: false,
                        description: "Pinch zoom factor (1 = none).",
                    },
                    ParamSchema {
                        name: "rotate",
                        kind: "number",
                        required: false,
                        description: "Twist in radians (positive clockwise).",
                    },
                    ParamSchema {
                        name: "end",
                        kind: "boolean",
                        required: false,
                        description: "End the scroll phase (momentum over).",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "auto, pan or zoom: override camera.trackpad_scroll for this call.",
                    },
                    OS_PARAM,
                ],
                result: "{ pans, gesture: { pan, wheel_lines, pinch, rotate, ended }, applied: { pan, zoom, yaw }, \
                    before, camera }",
                mutating: true,
                permission: Permission::EditScene,
            },
            viewport_gesture as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// Integration (ADR-10671): the two agent methods answer through the editor's method table.
    /// `editor.os_conventions` reports the Mac convention when asked for it and refuses an unknown
    /// OS; `editor.viewport_gesture` refuses an empty gesture and a bad unit before it touches a
    /// camera.
    #[test]
    fn the_os_methods_answer_through_the_method_table() {
        let dispatch = |world: &mut World, method: &str, params: Value| {
            let (_, handler) = crate::agent_ext::all_methods()
                .into_iter()
                .find(|(m, _)| m.name == method)
                .expect("registered");
            handler(world, &params)
        };
        let mut world = World::new();
        let mac = dispatch(&mut world, "editor.os_conventions", json!({ "os": "macos" })).expect("macos");
        assert_eq!(mac["primary_modifier"], "Cmd", "{mac}");
        assert_eq!(mac["native_menu_bar"], true, "{mac}");
        let other = dispatch(&mut world, "editor.os_conventions", json!({ "os": "other" })).expect("other");
        assert_eq!(other["primary_modifier"], "Ctrl", "{other}");
        assert_eq!(other["native_menu_bar"], false, "{other}");
        let err =
            dispatch(&mut world, "editor.os_conventions", json!({ "os": "beos" })).expect_err("unknown os");
        assert!(format!("{err:?}").contains("os_unknown"), "{err:?}");

        let err = dispatch(&mut world, "editor.viewport_gesture", json!({})).expect_err("empty");
        assert!(format!("{err:?}").contains("gesture_empty"), "{err:?}");
        let err = dispatch(
            &mut world,
            "editor.viewport_gesture",
            json!({ "scroll": [0.0, 4.0], "unit": "furlong" }),
        )
        .expect_err("bad unit");
        assert!(format!("{err:?}").contains("gesture_bad_unit"), "{err:?}");
    }

    #[test]
    fn display_is_identity_off_mac_and_glyphs_on_mac() {
        for text in ["Ctrl+Shift+Z", "Alt+P", "F", "", "Ctrl+Click", "Delete"] {
            assert_eq!(display_shortcut(text, KeyOs::Other), text);
        }
        let mac = |t| display_shortcut(t, KeyOs::Mac);
        assert_eq!(mac("Ctrl+Z"), "⌘Z");
        assert_eq!(mac("Ctrl+Shift+Z"), "⇧⌘Z");
        // Apple's order is ⌃⌥⇧⌘ whatever order the table writes.
        assert_eq!(mac("Shift+Alt+Ctrl+K"), "⌥⇧⌘K");
        assert_eq!(mac("Ctrl+Alt+F11"), "⌥⌘F11");
        assert_eq!(mac("Control+Click"), "⌃Click");
        assert_eq!(mac("Ctrl+Click"), "⌘Click");
        assert_eq!(mac("Delete"), "⌫");
        assert_eq!(mac("Shift+Enter"), "⇧↩");
        assert_eq!(mac("Escape"), "⎋");
        assert_eq!(mac("Ctrl+Space"), "⌘Space");
        assert_eq!(mac("Ctrl+Plus"), "⌘+");
        assert_eq!(mac("Ctrl++"), "⌘+");
        assert_eq!(mac("Ctrl+Comma"), "⌘,");
        assert_eq!(mac("f"), "F");
        assert_eq!(mac("Ctrl+Z / Ctrl+Y"), "⌘Z / ⌘Y");
        // Not a chord: kept as written.
        assert_eq!(mac("Hold RMB+WASD"), "Hold RMB+WASD");
    }

    #[test]
    fn free_text_shortcuts_follow_the_os() {
        let text = "Apply the code (Ctrl+Enter); find with Ctrl+F, Shift+click adds, Alt+P plays";
        assert_eq!(display_text(text, KeyOs::Other), text);
        assert_eq!(
            display_text(text, KeyOs::Mac),
            "Apply the code (⌘↩); find with ⌘F, ⇧click adds, ⌥P plays"
        );
        assert_eq!(display_text("Ctrl+Shift+Space", KeyOs::Mac), "⇧⌘Space");
        assert_eq!(display_text("no shortcuts here", KeyOs::Mac), "no shortcuts here");
    }

    #[test]
    fn every_built_in_command_shortcut_has_a_mac_display() {
        for def in crate::command_palette::COMMANDS.iter() {
            if def.shortcut.is_empty() {
                continue;
            }
            let shown = display_shortcut(def.shortcut, KeyOs::Mac);
            assert!(
                !shown.contains("Ctrl"),
                "{}: {} shows {shown}",
                def.id,
                def.shortcut
            );
            assert!(
                !shown.contains("Alt+"),
                "{}: {} shows {shown}",
                def.id,
                def.shortcut
            );
            if KeyChord::parse(def.shortcut).is_some_and(|c| c.command) {
                assert!(shown.contains('⌘'), "{}: {shown}", def.id);
            }
        }
    }

    #[test]
    fn primary_modifier_per_os() {
        let ctrl = egui::Modifiers::CTRL;
        let cmd = egui::Modifiers::COMMAND;
        let mac_cmd = egui::Modifiers::MAC_CMD;
        assert!(primary_held(ctrl, KeyOs::Other));
        assert!(primary_held(cmd, KeyOs::Other));
        assert!(
            !primary_held(ctrl, KeyOs::Mac),
            "Control is not the Mac's primary modifier"
        );
        assert!(primary_held(cmd, KeyOs::Mac));
        assert!(primary_held(mac_cmd, KeyOs::Mac));
        assert!(!primary_held(egui::Modifiers::SHIFT, KeyOs::Mac));
    }

    #[test]
    fn mac_app_shortcuts_are_apples_and_other_oses_get_none() {
        assert!(
            app_shortcuts(KeyOs::Other).is_empty(),
            "Linux and Windows keep their keys"
        );
        let chord = |t| KeyChord::parse(t).unwrap();
        assert_eq!(app_action_for(chord("Cmd+Q"), KeyOs::Mac), Some(AppAction::Quit));
        assert_eq!(
            app_action_for(chord("Cmd+W"), KeyOs::Mac),
            Some(AppAction::CloseWindow)
        );
        assert_eq!(
            app_action_for(chord("Cmd+Comma"), KeyOs::Mac),
            Some(AppAction::Settings)
        );
        assert_eq!(app_action_for(chord("Cmd+H"), KeyOs::Mac), Some(AppAction::Hide));
        assert_eq!(
            app_action_for(chord("Cmd+Option+H"), KeyOs::Mac),
            Some(AppAction::HideOthers)
        );
        assert_eq!(
            app_action_for(chord("Cmd+M"), KeyOs::Mac),
            Some(AppAction::Minimize)
        );
        assert_eq!(app_action_for(chord("Cmd+Q"), KeyOs::Other), None);
        // Every row parses (a typo would silently drop a shortcut).
        assert_eq!(app_shortcuts(KeyOs::Mac).len(), APP_SHORTCUTS.len());
    }

    #[test]
    fn no_built_in_command_uses_a_mac_app_shortcut() {
        // The app shortcuts are consumed before the palette's: a built-in command on one of their
        // chords would never run on macOS.
        for (chord, action) in app_shortcuts(KeyOs::Mac) {
            for def in crate::command_palette::COMMANDS.iter() {
                assert_ne!(
                    KeyChord::parse(def.shortcut),
                    Some(chord),
                    "{} uses {}, the macOS {} shortcut",
                    def.id,
                    def.shortcut,
                    action.name()
                );
            }
        }
    }

    fn run_frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>, os: KeyOs) {
        let raw = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| app_shortcuts_frame(ui.ctx(), world, os));
        output.textures_delta.clear();
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn cmd_q_and_cmd_m_queue_their_actions_on_mac_only() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        run_frame(
            &ctx,
            &mut world,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::COMMAND),
                key(egui::Key::Q, egui::Modifiers::COMMAND),
            ],
            KeyOs::Mac,
        );
        assert_eq!(AppActionRequests::take(&mut world), vec![AppAction::Quit]);
        run_frame(
            &ctx,
            &mut world,
            vec![key(egui::Key::Q, egui::Modifiers::COMMAND)],
            KeyOs::Other,
        );
        assert!(
            AppActionRequests::take(&mut world).is_empty(),
            "Ctrl+Q does nothing new on Linux"
        );
        // egui matches logically (extra modifiers still match), so Cmd+Option+H must be tried
        // before Cmd+H: it hides the others, not the editor.
        run_frame(
            &ctx,
            &mut world,
            vec![key(egui::Key::H, egui::Modifiers::COMMAND | egui::Modifiers::ALT)],
            KeyOs::Mac,
        );
        assert_eq!(AppActionRequests::take(&mut world), vec![AppAction::HideOthers]);
        run_frame(
            &ctx,
            &mut world,
            vec![key(egui::Key::M, egui::Modifiers::COMMAND)],
            KeyOs::Mac,
        );
        assert_eq!(AppActionRequests::take(&mut world), vec![AppAction::Minimize]);
    }

    fn button(b: egui::PointerButton, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::PointerButton {
            pos: egui::pos2(10.0, 10.0),
            button: b,
            pressed,
            modifiers,
        }
    }

    #[test]
    fn control_click_is_a_secondary_click_on_mac_only() {
        let primary = egui::PointerButton::Primary;
        let secondary = egui::PointerButton::Secondary;
        let ctrl = egui::Modifiers::CTRL;
        let mut events = vec![
            button(primary, true, ctrl),
            button(primary, false, egui::Modifiers::NONE),
        ];
        MacEventRemap::default().apply(&mut events, KeyOs::Other, false);
        assert_eq!(events[0], button(primary, true, ctrl), "Linux: unchanged");

        let mut remap = MacEventRemap::default();
        // Control released before the button: the release still matches the secondary press.
        remap.apply(&mut events, KeyOs::Mac, false);
        assert_eq!(events[0], button(secondary, true, ctrl));
        assert_eq!(events[1], button(secondary, false, egui::Modifiers::NONE));
        // Across frames: press in one, release in the next.
        let mut press = vec![button(primary, true, ctrl)];
        remap.apply(&mut press, KeyOs::Mac, false);
        let mut release = vec![button(primary, false, ctrl)];
        remap.apply(&mut release, KeyOs::Mac, false);
        assert_eq!(release[0], button(secondary, false, ctrl));
        // A plain click and a Cmd+click stay primary.
        let mut plain = vec![
            button(primary, true, egui::Modifiers::NONE),
            button(primary, false, egui::Modifiers::NONE),
            button(primary, true, egui::Modifiers::COMMAND | ctrl),
        ];
        remap.apply(&mut plain, KeyOs::Mac, false);
        assert!(
            plain
                .iter()
                .all(|e| matches!(e, egui::Event::PointerButton { button, .. } if *button == primary))
        );
    }

    #[test]
    fn mac_backspace_deletes_outside_text_fields() {
        let mut remap = MacEventRemap::default();
        let mut events = vec![key(egui::Key::Backspace, egui::Modifiers::NONE)];
        remap.apply(&mut events, KeyOs::Mac, false);
        assert_eq!(events[0], key(egui::Key::Delete, egui::Modifiers::NONE));
        let mut typing = vec![key(egui::Key::Backspace, egui::Modifiers::NONE)];
        remap.apply(&mut typing, KeyOs::Mac, true);
        assert_eq!(
            typing[0],
            key(egui::Key::Backspace, egui::Modifiers::NONE),
            "a text field keeps ⌫"
        );
        let mut linux = vec![key(egui::Key::Backspace, egui::Modifiers::NONE)];
        remap.apply(&mut linux, KeyOs::Other, false);
        assert_eq!(linux[0], key(egui::Key::Backspace, egui::Modifiers::NONE));
        let mut modified = vec![key(egui::Key::Backspace, egui::Modifiers::COMMAND)];
        remap.apply(&mut modified, KeyOs::Mac, false);
        assert_eq!(modified[0], key(egui::Key::Backspace, egui::Modifiers::COMMAND));
    }

    fn wheel(unit: egui::MouseWheelUnit, x: f32, y: f32, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::MouseWheel {
            unit,
            delta: egui::vec2(x, y),
            phase: egui::TouchPhase::Move,
            modifiers,
        }
    }

    #[test]
    fn gestures_from_events_split_trackpad_pan_wheel_pinch_and_twist() {
        let point = egui::MouseWheelUnit::Point;
        let line = egui::MouseWheelUnit::Line;
        let none = egui::Modifiers::NONE;
        let events = vec![
            wheel(point, 3.0, -4.0, none),
            wheel(point, 1.0, 2.0, none),
            wheel(line, 0.0, 1.0, none),
            wheel(point, 0.0, 80.0, egui::Modifiers::COMMAND),
            egui::Event::Zoom(1.25),
            egui::Event::Zoom(1.2),
            egui::Event::Rotate(0.1),
            egui::Event::Zoom(f32::NAN),
        ];
        let g = gesture_from_events(&events, true);
        assert_eq!(g.pan, Vec2::new(4.0, -2.0));
        assert_eq!(g.wheel_lines, 1.0 + 80.0 / POINTS_PER_LINE);
        assert!((g.pinch - 1.5).abs() < 1e-6);
        assert_eq!(g.rotate, 0.1);
        assert!(!g.ended);
        // Zoom mode: scroll stays on the wheel path; pinch and twist still apply.
        let z = gesture_from_events(&events, false);
        assert_eq!((z.pan, z.wheel_lines), (Vec2::ZERO, 0.0));
        assert!((z.pinch - 1.5).abs() < 1e-6);
        // The momentum's end is seen.
        let end = gesture_from_events(
            &[egui::Event::MouseWheel {
                unit: point,
                delta: egui::Vec2::ZERO,
                phase: egui::TouchPhase::End,
                modifiers: none,
            }],
            true,
        );
        assert!(end.ended && !end.is_active(), "an ended phase moves nothing");
    }

    #[test]
    fn gesture_camera_math() {
        let nav = CameraNav::default();
        // Pan: the same move as a pan drag of the same points.
        let mut by_gesture = EditorCamera::default();
        let mut by_drag = EditorCamera::default();
        let g = ViewGesture {
            pan: Vec2::new(30.0, -12.0),
            ..ViewGesture::default()
        };
        let applied = apply_view_gesture(&mut by_gesture, &nav, &g, None);
        crate::camera_nav::apply_drag(
            &mut by_drag,
            &nav,
            crate::camera_nav::NavGesture::Pan,
            Vec2::new(30.0, -12.0),
            None,
        );
        assert_eq!(by_gesture, by_drag);
        assert_eq!(applied.pan, Vec2::new(30.0, -12.0));
        assert_eq!(applied.zoom, 1.0);
        // Pinch 2x halves the distance; 0.5x doubles it; the wheel's clamp holds.
        let mut cam = EditorCamera::default();
        let d0 = cam.distance;
        let pinch = |p| ViewGesture {
            pinch: p,
            ..ViewGesture::default()
        };
        apply_view_gesture(&mut cam, &nav, &pinch(2.0), None);
        assert!((cam.distance - d0 / 2.0).abs() < 1e-5);
        let out = apply_view_gesture(&mut cam, &nav, &pinch(0.5), None);
        assert!((cam.distance - d0).abs() < 1e-5);
        assert!((out.zoom - 2.0).abs() < 1e-5);
        apply_view_gesture(&mut cam, &nav, &pinch(1e9), None);
        assert_eq!(cam.distance, 0.2, "clamped like the wheel");
        // One wheel line is one 10 % step in; invert_wheel flips it.
        let mut cam = EditorCamera::default();
        let line = ViewGesture {
            wheel_lines: 1.0,
            ..ViewGesture::default()
        };
        apply_view_gesture(&mut cam, &nav, &line, None);
        assert!((cam.distance - d0 * 0.9).abs() < 1e-5);
        let mut inverted = nav;
        inverted.invert.wheel = true;
        let mut cam = EditorCamera::default();
        apply_view_gesture(&mut cam, &inverted, &line, None);
        assert!((cam.distance - d0 * 1.1).abs() < 1e-5);
        // Twist turns the perspective view by the same angle; an orthographic pane never turns
        // and pans along its screen axes.
        let mut cam = EditorCamera::default();
        let yaw0 = cam.yaw;
        let twist = ViewGesture {
            rotate: 0.25,
            pan: Vec2::new(10.0, 0.0),
            ..ViewGesture::default()
        };
        let a = apply_view_gesture(&mut cam, &nav, &twist, None);
        assert_eq!((cam.yaw - yaw0, a.yaw), (0.25, 0.25));
        let mut ortho = EditorCamera::default();
        let t0 = ortho.target;
        let axes = (regia_core::math::Vec3::X, regia_core::math::Vec3::Y, 0.5);
        let a = apply_view_gesture(&mut ortho, &nav, &twist, Some(axes));
        assert_eq!((ortho.yaw, a.yaw), (yaw0, 0.0));
        assert_eq!(ortho.target, t0 + regia_core::math::Vec3::X * -5.0);
    }

    #[test]
    fn trackpad_setting_names_and_auto_per_os() {
        for name in TRACKPAD_SCROLL_NAMES {
            assert_eq!(TrackpadScroll::from_name(name).unwrap().name(), *name);
        }
        assert!(TrackpadScroll::Auto.pans(KeyOs::Mac));
        assert!(
            !TrackpadScroll::Auto.pans(KeyOs::Other),
            "Linux keeps the wheel path by default"
        );
        assert!(TrackpadScroll::Pan.pans(KeyOs::Other));
        assert!(!TrackpadScroll::Zoom.pans(KeyOs::Mac));
    }

    #[test]
    fn window_scale_counts_display_changes_and_egui_screen_follows() {
        let mut scale = WindowScale::default();
        assert!(
            !scale.observe(1.0, 1.0, [1600, 900]),
            "the first observation is not a change"
        );
        assert!(!scale.observe(1.0, 1.0, [1600, 900]));
        // Moved to a Retina display: the surface doubles, the size in points stays.
        assert!(scale.observe(2.0, 2.0, [3200, 1800]));
        assert_eq!(scale.scale_changes, 1);
        assert_eq!(scale.size_points(), [1600.0, 900.0]);
        assert!(scale.observe(1.0, 1.0, [1600, 900]));
        assert_eq!(scale.scale_changes, 2);
        // egui's screen follows the scale every frame (`editor_prefs::frame_screen`).
        let ctx = egui::Context::default();
        for (ppp, px) in [(1.0, [1600, 900]), (2.0, [3200, 1800]), (2.0, [3000, 1800])] {
            let mut raw = egui::RawInput::default();
            crate::editor_prefs::frame_screen(&ctx, &mut raw, ppp, px);
            let rect = raw.screen_rect.unwrap();
            assert_eq!(rect.width(), px[0] as f32 / ppp);
            assert_eq!(rect.height(), px[1] as f32 / ppp);
            assert_eq!(
                raw.viewports[&egui::ViewportId::ROOT].native_pixels_per_point,
                Some(ppp)
            );
        }
    }

    #[test]
    fn mac_menu_bar_has_the_app_menu_and_the_editor_menus() {
        let items = crate::menus::menu_tree();
        let linux = native_menus(&items, KeyOs::Other, "Regia Engine");
        let mac = native_menus(&items, KeyOs::Mac, "Regia Engine");
        assert_eq!(mac.len(), linux.len() + 1, "the app menu comes first");
        let app = &mac[0];
        assert_eq!(app.title, "Regia Engine");
        let paths: Vec<&str> = app.items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "app:about",
                "app:settings",
                "app:hide",
                "app:hide_others",
                "app:show_all",
                "app:quit"
            ]
        );
        assert_eq!(app.items.last().unwrap().title, "Quit Regia Engine");
        // The app menu's keys are the standard shortcuts (one table).
        for item in &app.items {
            if let Some(key) = item.key {
                let chord = KeyChord::parse(key).unwrap();
                let click = native_click(&item.path, &items).unwrap();
                assert_eq!(
                    click,
                    NativeClick::App(app_action_for(chord, KeyOs::Mac).unwrap())
                );
            }
        }
        // The other menus mirror the in-window menus in order, minus what the app menu took;
        // every native item maps back to a menu path.
        let titles: Vec<&str> = mac[1..].iter().map(|m| m.title.as_str()).collect();
        let order: Vec<&str> = crate::menus::MENUS
            .iter()
            .copied()
            .filter(|m| titles.contains(m))
            .collect();
        assert_eq!(titles, order);
        let all: Vec<&NativeItem> = mac[1..].iter().flat_map(|m| &m.items).collect();
        assert!(
            all.iter().all(|i| i.path != "File/Exit"),
            "Quit lives in the app menu"
        );
        assert!(
            all.iter().all(|i| i.key.is_none()),
            "the editor's own shortcuts stay with egui"
        );
        for item in all {
            assert_eq!(
                native_click(&item.path, &items),
                Some(NativeClick::Menu(item.path.clone()))
            );
        }
        let linux_items: usize = linux.iter().map(|m| m.items.len()).sum();
        assert!(linux_items > 20);
        assert_eq!(native_click("Nope/Nothing", &items), None);
    }

    #[test]
    fn native_clicks_run_what_the_in_window_items_run() {
        let mut world = World::new();
        assert_eq!(run_native_click(&mut world, "app:quit"), "");
        assert_eq!(AppActionRequests::take(&mut world), vec![AppAction::Quit]);
        assert_eq!(run_native_click(&mut world, "app:show_all"), "");
        assert!(
            AppActionRequests::take(&mut world).is_empty(),
            "Show All is AppKit's own"
        );
        assert!(run_native_click(&mut world, "Nope/Nothing").starts_with("Unknown menu item"));
        // Undo with an empty history is disabled, as in the window.
        assert_eq!(
            run_native_click(&mut world, "Edit/Undo"),
            "Edit/Undo is not available now"
        );
        // A row that needs a file name stays with the in-window menu.
        let items = crate::menus::menu_tree();
        let dialog = items
            .iter()
            .find(|i| matches!(i.action.path, crate::agent_parity::ActionPath::OsDialog(_)))
            .unwrap();
        if crate::menus::item_enabled(&world, dialog) {
            assert!(run_native_click(&mut world, &dialog.path()).contains("use the in-window menu"));
        }
        assert!(take_native_clicks().is_empty() || KeyOs::host() == KeyOs::Mac);
    }

    #[test]
    fn agent_gesture_moves_the_camera_and_refuses_bad_input() {
        let mut world = World::new();
        let d0 = EditorCamera::default().distance;
        let out = viewport_gesture(&mut world, &json!({ "pinch": 2.0 })).unwrap();
        assert!((out["camera"]["distance"].as_f64().unwrap() as f32 - d0 / 2.0).abs() < 1e-4);
        let pan = viewport_gesture(&mut world, &json!({ "scroll": [20.0, 0.0], "mode": "pan" })).unwrap();
        assert_eq!(pan["pans"], true);
        assert_ne!(pan["before"]["target"], pan["camera"]["target"]);
        let zoom_mode =
            viewport_gesture(&mut world, &json!({ "scroll": [20.0, 0.0], "mode": "zoom" })).unwrap();
        assert_eq!(
            zoom_mode["before"], zoom_mode["camera"],
            "zoom mode leaves scroll to the wheel path"
        );
        let wheel = viewport_gesture(
            &mut world,
            &json!({ "scroll": [0.0, 1.0], "unit": "line", "mode": "pan" }),
        )
        .unwrap();
        assert!(wheel["applied"]["zoom"].as_f64().unwrap() < 1.0);
        let mut reason = |params: Value| {
            viewport_gesture(&mut world, &params).unwrap_err().data.unwrap()["code"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(reason(json!({})), "gesture_empty");
        assert_eq!(reason(json!({ "pinch": 0.0 })), "gesture_bad_value");
        assert_eq!(reason(json!({ "scroll": [1.0] })), "gesture_bad_value");
        assert_eq!(
            reason(json!({ "scroll": [1.0, 2.0], "unit": "page" })),
            "gesture_bad_unit"
        );
        assert_eq!(reason(json!({ "pinch": 2.0, "mode": "fly" })), "gesture_bad_mode");
    }

    #[test]
    fn agent_os_conventions_reports_mac_rules_on_any_host() {
        let mut world = World::new();
        world.insert_resource(WindowScale {
            scale_factor: 2.0,
            pixels_per_point: 2.0,
            size_px: [2880, 1800],
            scale_changes: 1,
        });
        let mac = os_conventions(&mut world, &json!({ "os": "macos" })).unwrap();
        assert_eq!(mac["primary_modifier"], "Cmd");
        assert_eq!(mac["native_menu_bar"], true);
        assert_eq!(mac["app_shortcuts"][0]["display"], "⌘Q");
        assert_eq!(mac["app_menu"][5]["key"], "⌘Q");
        assert_eq!(mac["trackpad_pans"], true);
        assert_eq!(mac["window"]["size_points"], json!([1440.0, 900.0]));
        let other = os_conventions(&mut world, &json!({ "os": "linux" })).unwrap();
        assert_eq!(other["primary_modifier"], "Ctrl");
        assert_eq!(other["app_shortcuts"], json!([]));
        assert_eq!(other["shortcut_samples"][1]["display"], "Ctrl+Shift+Z");
        assert!(other["app_menu"].is_null());
        let err = os_conventions(&mut world, &json!({ "os": "beos" })).unwrap_err();
        assert_eq!(err.data.unwrap()["code"], "os_unknown");
    }

    #[test]
    fn native_menu_enabled_tracks_disabled_editor_items() {
        let items = crate::menus::menu_tree();
        let menus = native_menus(&items, KeyOs::Mac, "Regia Engine");
        let mut world = World::new();
        let flags = native_menu_enabled(&world, &menus, &items);
        let flat: Vec<&str> = menus
            .iter()
            .flat_map(|m| m.items.iter().map(|i| i.path.as_str()))
            .collect();
        assert_eq!(flags.len(), flat.len());
        let quit_idx = flat.iter().position(|p| *p == "app:quit").expect("app:quit");
        let undo_idx = flat.iter().position(|p| *p == "Edit/Undo").expect("Edit/Undo");
        let delete_idx = flat
            .iter()
            .position(|p| *p == "Edit/Delete")
            .expect("Edit/Delete");
        assert!(flags[quit_idx], "app menu Quit stays enabled");
        assert!(
            !flags[undo_idx],
            "Edit/Undo is disabled when the undo stack is empty"
        );
        assert!(!flags[delete_idx], "Edit/Delete is disabled with no selection");

        let e = world.spawn_empty().id();
        let mut sel = crate::selection::Selection::default();
        sel.select(e, crate::selection::SelectMode::Replace);
        world.insert_resource(sel);
        let flags_after = native_menu_enabled(&world, &menus, &items);
        assert!(
            flags_after[delete_idx],
            "Edit/Delete becomes enabled once an entity is selected"
        );
    }

    #[test]
    fn apply_view_gesture_anchored_pulls_target_toward_anchor() {
        let mut camera = EditorCamera::default();
        let nav = CameraNav::default();
        let before_target = camera.target;
        let anchor = regia_core::math::Vec3::new(10.0, 2.0, -5.0);
        let gesture = ViewGesture {
            pinch: 2.0,
            ..ViewGesture::default()
        };
        let applied = apply_view_gesture_anchored(&mut camera, &nav, &gesture, None, Some(anchor));
        assert!(applied.zoom < 1.0);
        assert!(
            (camera.target - before_target).length() > 1e-3,
            "anchored pinch shifts target toward anchor"
        );
        assert!(
            camera.target.distance(anchor) < before_target.distance(anchor),
            "target moved closer to anchor"
        );
    }

    #[test]
    fn view2d_gesture_pans_and_pinches_about_anchor() {
        let mut view = crate::anim::view2d::View2d {
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0)),
            position: egui::vec2(2.0, 1.0),
            scale: egui::vec2(100.0, 100.0),
        };
        let anchor = egui::pos2(300.0, 60.0);
        let before_pos = view.position;
        let pan = ViewGesture {
            pan: Vec2::new(50.0, -20.0),
            ..ViewGesture::default()
        };
        assert!(apply_view2d_gesture(
            &mut view,
            &pan,
            anchor,
            egui::vec2(1.0, 1.0),
            true
        ));
        assert_ne!(view.position, before_pos, "two-finger pan shifted the 2D view");

        let value_under_anchor = view.to_value(anchor);
        let pinch = ViewGesture {
            pinch: 1.5,
            ..ViewGesture::default()
        };
        assert!(apply_view2d_gesture(
            &mut view,
            &pinch,
            anchor,
            egui::vec2(1.0, 1.0),
            true
        ));
        assert!((view.scale.x - 150.0).abs() < 1e-3);
        assert!(
            (view.to_value(anchor) - value_under_anchor).length() < 1e-3,
            "pinch kept the value under the pointer fixed"
        );
    }

    #[test]
    fn cmd_w_in_a_floated_os_window_requests_closing_that_window_not_the_editor() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let viewport = egui::ViewportId::from_hash_of("floated-outliner");
        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::W,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers {
                    command: true,
                    ..egui::Modifiers::NONE
                },
            }],
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            os_window_app_shortcuts_frame(ui.ctx(), viewport, &mut world, KeyOs::Mac);
        });
        out.textures_delta.clear();
        assert_eq!(OsWindowCloseRequests::take(&mut world), vec![viewport]);
        assert!(
            AppActionRequests::take(&mut world).is_empty(),
            "Cmd+W in a floated window must not queue closing the whole editor"
        );
    }
}
