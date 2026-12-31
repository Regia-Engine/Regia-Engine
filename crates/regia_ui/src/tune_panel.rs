// SPDX-License-Identifier: MPL-2.0
//! In-game live dials panel (ADR-16413).
//!
//! The panel reads a [`LiveDials`] registry and queues edits with [`TuneSet::set`]. It does not
//! call [`TuneSet::apply_pending`] and it does not pause the game. The sim commits the queue at
//! a tick boundary.
//!
//! Labels request the `Geist` family and numbers request `JetBrains Mono`. The text shaper falls
//! back when those families are not installed. The CPU preview in [`raster_rgba`] uses an original
//! 5×7 bitmap and draws capitals, so a test can check pixels without a font file.
//!
//! A mouse wheel step is not an input-source binding. Gameplay that reads the wheel from the
//! mouse resource still sees it.

use std::sync::{Arc, Mutex, MutexGuard};

use regia_app::prelude::*;
use regia_input::{Gamepads, KeyCode, Keyboard, Mouse, PanelInputGate};
use regia_platform::{GamepadButton, MouseButton};
use regia_tune::{DialKind, DialSpec, TuneDelta, TuneSet, TuneSource, TuneValue};

use crate::a11y::{A11yRole, Accessible};
use crate::color::UiColor;
use crate::focus::{FocusState, Focusable, NavLinks};
use crate::hints::HintDevice;
use crate::input_glyphs::pad_button_glyph;
use crate::layout::LayoutDirty;
use crate::node::{
    Background, BackgroundKind, Border, ComputedNode, Interactable, NodeName, NodeStyle, UiNode, UiRoot,
};
use crate::scale::{ScaleMode, UiScales};
use crate::style::{Dimension, Edges, PositionType, Style};
use crate::text::{Text, TextStyle};
use crate::theme::Themed;

/// Family requested for labels. cosmic-text falls back when it is not installed.
pub const LABEL_FAMILY: &str = "Geist";
/// Family requested for numbers. cosmic-text falls back when it is not installed.
pub const NUMBER_FAMILY: &str = "JetBrains Mono";

/// Group order used when [`TunePanelConfig::tab_order`] is empty.
///
/// Groups the set does not have are skipped. Any other group follows, in [`TuneSet::groups`] order.
pub const DEFAULT_TAB_ORDER: [&str; 7] = ["HOVER", "PILOT", "CAM", "CTRL", "GUN", "IMPACT", "AI"];

const REPEAT_DELAY: u16 = 12;
const REPEAT_SLOW: u16 = 4;
const REPEAT_FAST_AFTER: u16 = 24;
const REPEAT_FAST: u16 = 2;
const OPEN_HOLD_FRAMES: u16 = 18;
const PAD: f32 = 8.0;
const GAP: f32 = 6.0;
const HELP_H: f32 = 28.0;
const MAX_RASTER: u32 = 4096;
const NO_CLIP: [f32; 4] = [-100_000.0, -100_000.0, 300_000.0, 300_000.0];

const SURFACE: [u8; 4] = [24, 30, 39, 255];
const SURFACE_HI: [u8; 4] = [33, 42, 55, 255];
const PRIMARY: [u8; 4] = [61, 157, 240, 255];
const ON_PRIMARY: [u8; 4] = [11, 18, 32, 255];
const TEXT: [u8; 4] = [232, 237, 244, 255];
const TEXT_DIM: [u8; 4] = [139, 149, 166, 255];
const DANGER: [u8; 4] = [226, 84, 76, 255];
const BG: [u8; 4] = [16, 20, 26, 255];

const PAD_BUTTONS: [GamepadButton; 17] = [
    GamepadButton::South,
    GamepadButton::East,
    GamepadButton::West,
    GamepadButton::North,
    GamepadButton::LeftShoulder,
    GamepadButton::RightShoulder,
    GamepadButton::LeftTrigger,
    GamepadButton::RightTrigger,
    GamepadButton::LeftStick,
    GamepadButton::RightStick,
    GamepadButton::DPadUp,
    GamepadButton::DPadDown,
    GamepadButton::DPadLeft,
    GamepadButton::DPadRight,
    GamepadButton::Start,
    GamepadButton::Select,
    GamepadButton::Mode,
];

/// Shared dial registry for the panel and the `tune.*` agent methods.
///
/// `TuneSet` is not cloned. Games insert this resource with the dials they registered. When it
/// is absent the panel stays closed and draws nothing; agent methods then keep using their own
/// session.
#[derive(Resource, Clone)]
pub struct LiveDials {
    set: Arc<Mutex<TuneSet>>,
}

impl LiveDials {
    /// Wraps `set` so the panel and the agent lock the same registry.
    #[must_use]
    pub fn new(set: TuneSet) -> Self {
        Self {
            set: Arc::new(Mutex::new(set)),
        }
    }

    /// Another handle on the same registry.
    #[must_use]
    pub fn handle(&self) -> Arc<Mutex<TuneSet>> {
        Arc::clone(&self.set)
    }

    /// Locks the registry. A poisoned lock still yields the set.
    pub fn lock(&self) -> MutexGuard<'_, TuneSet> {
        self.set.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for LiveDials {
    fn default() -> Self {
        Self::new(TuneSet::new())
    }
}

impl std::fmt::Debug for LiveDials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LiveDials")
    }
}

/// A footer button the game handles. The panel reports the id; it does not call game code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuneAction {
    /// Stable id the game matches on.
    pub id: String,
    /// Label drawn on the button.
    pub label: String,
}

/// Sent when a [`TuneAction`] button is pressed.
#[derive(Message, Clone, Debug, PartialEq, Eq)]
pub struct TuneActionFired {
    /// [`TuneAction::id`].
    pub id: String,
}

/// Pad button and frame count that open the panel when the button stays down.
///
/// A game opts in by storing this on [`TunePanelConfig::open_gamepad_hold`]. `None` means no
/// hold opens the panel. [`Self::DPAD_DOWN`] is D-pad down for 18 frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TunePanelGamepadHold {
    /// Button that must stay down.
    pub button: GamepadButton,
    /// Consecutive frames before the panel opens. Zero is treated as one.
    pub frames: u16,
}

impl TunePanelGamepadHold {
    /// D-pad down held for 18 frames.
    pub const DPAD_DOWN: Self = Self {
        button: GamepadButton::DPadDown,
        frames: OPEN_HOLD_FRAMES,
    };
}

/// Paths, chords, and tab order for the panel.
#[derive(Resource, Clone, Debug)]
pub struct TunePanelConfig {
    /// Key that toggles the panel. `None` means no key opens or closes it.
    pub open_key: Option<KeyCode>,
    /// Held pad button that opens the panel. `None` means no hold opens it.
    pub open_gamepad_hold: Option<TunePanelGamepadHold>,
    /// Held together with [`Self::compare_b`] to show shipped values.
    pub compare_a: GamepadButton,
    /// Held together with [`Self::compare_a`] to show shipped values.
    pub compare_b: GamepadButton,
    /// When true, sticks stay with the game while the D-pad drives the panel.
    pub pass_through: bool,
    /// Group names in tab order. Empty uses [`DEFAULT_TAB_ORDER`].
    pub tab_order: Vec<String>,
    /// Where Save patch writes. Empty hides that button.
    pub patch_path: String,
    /// Where Save as shipped writes. Empty hides that button.
    pub shipped_path: String,
    /// Extra footer buttons, in order.
    pub actions: Vec<TuneAction>,
}

impl Default for TunePanelConfig {
    fn default() -> Self {
        Self {
            open_key: None,
            open_gamepad_hold: None,
            compare_a: GamepadButton::LeftTrigger,
            compare_b: GamepadButton::North,
            pass_through: false,
            tab_order: Vec::new(),
            patch_path: String::new(),
            shipped_path: String::new(),
            actions: Vec::new(),
        }
    }
}

/// Which dial is selected, which tab is showing, and whether compare is held.
#[derive(Resource, Clone, Debug)]
pub struct TunePanel {
    /// The panel is on screen.
    pub open: bool,
    /// Group name of the current tab. Empty when the set has no dials.
    pub tab: String,
    /// Id of the selected dial. Empty when the tab has no dials.
    pub selected: String,
    /// Shipped values are queued until the compare chord is released.
    pub compare_held: bool,
    /// This session asked to leave the sticks with the game.
    pub pass_through: bool,
    /// Glyph device. A key press selects the keyboard. Pad activity selects Xbox only from the
    /// keyboard device, so a game-set PlayStation or Deck device stays until a key is pressed.
    pub hint_device: HintDevice,
    pub(crate) open_hold: u16,
    pub(crate) repeat_dir: i8,
    pub(crate) repeat_frames: u16,
    pub(crate) repeat_wait: u16,
    pub(crate) restore: Vec<(String, TuneValue)>,
    pub(crate) dragging: Option<String>,
    /// Scroll of the dial list, in pixels.
    pub scroll: f32,
    pub(crate) root: Option<Entity>,
    pub(crate) paint_key: u64,
}

impl Default for TunePanel {
    fn default() -> Self {
        Self {
            open: false,
            tab: String::new(),
            selected: String::new(),
            compare_held: false,
            pass_through: false,
            hint_device: HintDevice::KeyboardMouse,
            open_hold: 0,
            repeat_dir: 0,
            repeat_frames: 0,
            repeat_wait: 0,
            restore: Vec::new(),
            dragging: None,
            scroll: 0.0,
            root: None,
            paint_key: 0,
        }
    }
}

impl TunePanel {
    /// Whether the panel is on screen.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the panel and settles the tab and selection onto a real dial.
    ///
    /// `tune.panel_open` applies `tab` and `pass_through`, then calls this. A game command uses
    /// the same call, so the two cannot drift.
    pub fn open(&mut self, set: &TuneSet, config: &TunePanelConfig) {
        self.open = true;
        settle(set, self, config);
    }

    /// Releases compare and closes the panel. The last tab and selection stay.
    ///
    /// `tune.panel_close` calls this.
    pub fn close(&mut self, set: &mut TuneSet) {
        close_panel(set, self);
    }

    /// Opens when the panel is closed and closes when it is open.
    pub fn toggle(&mut self, set: &mut TuneSet, config: &TunePanelConfig) {
        if self.open {
            self.close(set);
        } else {
            self.open(set, config);
        }
    }
}

/// One frame of keys, pad buttons, and the pointer, copied off the device resources.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TuneInput {
    /// Keys that are down, by physical name.
    pub keys_down: Vec<String>,
    /// Keys that went down this frame.
    pub keys_pressed: Vec<String>,
    /// True when any key went down this frame, including keys the panel does not list.
    pub any_key_pressed: bool,
    /// Pad buttons that are down.
    pub pad_down: Vec<GamepadButton>,
    /// Pad buttons that went down this frame.
    pub pad_pressed: Vec<GamepadButton>,
    /// Pointer position in viewport pixels.
    pub pointer: [f32; 2],
    /// Primary mouse button is down.
    pub primary_down: bool,
    /// Primary mouse button went down this frame.
    pub primary_pressed: bool,
    /// Primary mouse button came up this frame.
    pub primary_released: bool,
    /// Wheel ticks this frame. Positive is one step up.
    pub wheel_y: f32,
    /// Shift is down. Steps are ten times larger. Shift is never hidden from the game.
    pub shift: bool,
}

/// What [`drive`] changed, including the sources the game must not also see.
#[derive(Clone, Debug, Default)]
pub struct DriveOutcome {
    /// Hide these sources for this evaluation, including in the menu context.
    pub gate: PanelInputGate,
    /// [`TuneAction`] ids pressed this frame.
    pub fired: Vec<String>,
}

/// What a pointer hit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuneHitKind {
    /// A preset button.
    Preset,
    /// A quick bool toggle.
    Quick,
    /// A group tab.
    Tab,
    /// A dial row (selects the dial).
    Row,
    /// The slider track (selects and drags).
    Track,
    /// A footer button.
    Footer,
}

/// A clickable rectangle in viewport pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct TuneHit {
    /// Preset name, dial id, group name, or a footer id.
    pub id: String,
    /// Which control it is.
    pub kind: TuneHitKind,
    /// `x, y, width, height`.
    pub rect: [f32; 4],
    /// Text on the control.
    pub label: String,
}

/// Paint data for one visible dial row.
#[derive(Clone, Debug, PartialEq)]
pub struct TuneRowPaint {
    /// Dial id.
    pub id: String,
    /// Row title.
    pub label: String,
    /// Delta from shipped, with an up or down mark when the value moved.
    pub delta: String,
    /// Shown value and unit.
    pub value: String,
    /// Caption under the low end of the track.
    pub hint_low: String,
    /// Caption under the high end of the track.
    pub hint_high: String,
    /// Track rectangle.
    pub track: [f32; 4],
    /// Shown value mapped to 0..=1.
    pub shown_norm: f32,
    /// Shipped value mapped to 0..=1. The tick sits here.
    pub shipped_norm: f32,
    /// Shown differs from shipped.
    pub changed: bool,
    /// This row is the selection.
    pub selected: bool,
    /// Row rectangle.
    pub rect: [f32; 4],
}

/// Layout of one frame. Pointer tests and the CPU preview both use it.
#[derive(Clone, Debug, PartialEq)]
pub struct TunePanelFrame {
    /// Panel column.
    pub panel_rect: [f32; 4],
    /// Clickable controls.
    pub hits: Vec<TuneHit>,
    /// Visible dial rows.
    pub rows: Vec<TuneRowPaint>,
    /// Title rectangle.
    pub title_rect: [f32; 4],
    /// "N changed" rectangle.
    pub changed_rect: [f32; 4],
    /// Context line rectangle.
    pub context_rect: [f32; 4],
    /// Tuned badge, when [`TuneSet::is_tuned`] is true.
    pub tuned_rect: Option<[f32; 4]>,
    /// Large compare badge, while compare is held.
    pub shipped_rect: Option<[f32; 4]>,
    /// Help line rectangle.
    pub help_rect: [f32; 4],
    /// Help line text.
    pub help: String,
    /// "N changed".
    pub changed_line: String,
    /// Context the game set.
    pub context: String,
    /// Committed values differ from shipped.
    pub tuned: bool,
    /// Compare is held.
    pub compare: bool,
}

/// True when sticks stay with the game.
///
/// A `true` on the config wins over a `false` on the panel. An agent cannot turn pass-through off
/// while the config keeps it on.
#[must_use]
pub fn effective_pass_through(panel: &TunePanel, config: &TunePanelConfig) -> bool {
    panel.pass_through || config.pass_through
}

/// Tabs to show, in order. Missing names are skipped. Other groups follow [`TuneSet::groups`].
#[must_use]
pub fn ordered_groups(set: &TuneSet, config: &TunePanelConfig) -> Vec<(String, usize)> {
    let groups = set.groups();
    let mut out = Vec::new();
    let order: Vec<&str> = if config.tab_order.is_empty() {
        DEFAULT_TAB_ORDER.to_vec()
    } else {
        config.tab_order.iter().map(String::as_str).collect()
    };
    for name in order {
        if let Some((group, changed)) = groups.iter().find(|(group, _)| group == name) {
            out.push((group.clone(), *changed));
        }
    }
    for (group, changed) in &groups {
        if !out.iter().any(|(name, _)| name == group) {
            out.push((group.clone(), *changed));
        }
    }
    out
}

/// Puts `tab` and `selected` on a real group and dial, when the set has any.
pub fn settle(set: &TuneSet, panel: &mut TunePanel, config: &TunePanelConfig) {
    let groups = ordered_groups(set, config);
    if groups.is_empty() {
        panel.selected.clear();
        return;
    }
    if panel.tab.is_empty() || !groups.iter().any(|(name, _)| name == &panel.tab) {
        panel.tab.clone_from(&groups[0].0);
    }
    let ids = dials_in(set, &panel.tab);
    if !ids.iter().any(|id| id == &panel.selected) {
        panel.selected = ids.first().cloned().unwrap_or_default();
    }
}

/// Queues the values from before compare and clears the compare flag.
pub fn release_compare(set: &mut TuneSet, panel: &mut TunePanel) {
    if !panel.compare_held && panel.restore.is_empty() {
        return;
    }
    let restore = std::mem::take(&mut panel.restore);
    panel.compare_held = false;
    for (id, value) in restore {
        queue(set, &id, value);
    }
}

/// Releases compare, then closes the panel. The last tab and selection stay.
pub fn close_panel(set: &mut TuneSet, panel: &mut TunePanel) {
    release_compare(set, panel);
    panel.open = false;
    panel.dragging = None;
    panel.open_hold = 0;
    panel.repeat_dir = 0;
    panel.repeat_frames = 0;
    panel.repeat_wait = 0;
}

/// JSON for `tune.panel_state`. Answers even when the panel is closed.
#[must_use]
pub fn panel_state_value(set: &TuneSet, panel: &TunePanel, config: &TunePanelConfig) -> serde_json::Value {
    serde_json::json!({
        "open": panel.open,
        "tab": panel.tab,
        "selected": panel.selected,
        "compare_held": panel.compare_held,
        "tuned": set.is_tuned(),
        "pass_through": effective_pass_through(panel, config),
        "changed": set.changed_count(),
    })
}

/// Applies one frame of input. Both compare and a slider edit only queue; the sim commits later.
#[must_use]
pub fn drive(
    set: &mut TuneSet,
    panel: &mut TunePanel,
    config: &TunePanelConfig,
    input: &TuneInput,
    viewport: [f32; 2],
    device: &mut HintDevice,
) -> DriveOutcome {
    let _span = tracing::trace_span!(target: "regia_ui", "tune_panel.drive").entered();
    note_device(panel, input, device);
    let mut fired = Vec::new();
    match open_chord(set, panel, config, input) {
        Chord::Idle => DriveOutcome::default(),
        Chord::Close => DriveOutcome {
            gate: close_gate(config, input.primary_pressed),
            fired,
        },
        Chord::Open => {
            panel.open(set, config);
            apply_compare(set, panel, config, input);
            let frame = layout_frame(set, panel, config, viewport);
            apply_pointer(set, panel, config, input, &frame, &mut fired);
            if !panel.open {
                return DriveOutcome {
                    gate: close_gate(config, input.primary_pressed),
                    fired,
                };
            }
            DriveOutcome {
                gate: open_gate(panel, config, input, &frame),
                fired,
            }
        }
        Chord::Stay => {
            apply_compare(set, panel, config, input);
            apply_nav(set, panel, config, input);
            let frame = layout_frame(set, panel, config, viewport);
            apply_pointer(set, panel, config, input, &frame, &mut fired);
            if !panel.open {
                return DriveOutcome {
                    gate: close_gate(config, input.primary_pressed),
                    fired,
                };
            }
            DriveOutcome {
                gate: open_gate(panel, config, input, &frame),
                fired,
            }
        }
    }
}

/// Lays out the column and scrolls the selection into view.
#[must_use]
pub fn layout_frame(
    set: &TuneSet,
    panel: &mut TunePanel,
    config: &TunePanelConfig,
    viewport: [f32; 2],
) -> TunePanelFrame {
    let _span = tracing::trace_span!(target: "regia_ui", "tune_panel.layout").entered();
    settle(set, panel, config);
    let metrics = metrics(viewport);
    let mut hits = Vec::new();
    let mut y = PAD;
    let x0 = metrics.origin_x + PAD;
    let right = metrics.origin_x + metrics.width - PAD;
    let inner_w = (right - x0).max(0.0);

    let title_rect = [x0, y, inner_w * 0.55, 22.0];
    let changed_rect = [x0 + inner_w * 0.55, y, inner_w * 0.45, 22.0];
    y += 24.0;
    let context_rect = [x0, y, inner_w, 20.0];
    y += 22.0;
    let tuned = set.is_tuned();
    let tuned_rect = if tuned {
        let rect = [x0, y, (inner_w).min(220.0), metrics.button_h];
        y += metrics.button_h + GAP;
        Some(rect)
    } else {
        None
    };
    let shipped_rect = if panel.compare_held {
        let rect = [x0, y, (inner_w).min(240.0), metrics.button_h.max(48.0)];
        y += rect[3] + GAP;
        Some(rect)
    } else {
        None
    };

    y = place_wrap(
        &mut hits,
        preset_items(set),
        TuneHitKind::Preset,
        x0,
        y,
        right,
        metrics.button_h,
    );
    y += GAP;
    y = place_wrap(
        &mut hits,
        quick_items(set),
        TuneHitKind::Quick,
        x0,
        y,
        right,
        metrics.button_h,
    );
    y += GAP;
    let groups = ordered_groups(set, config);
    let tab_items: Vec<(String, String)> = groups
        .iter()
        .map(|(name, changed)| (name.clone(), format!("{name} {changed}")))
        .collect();
    y = place_wrap(
        &mut hits,
        tab_items,
        TuneHitKind::Tab,
        x0,
        y,
        right,
        metrics.button_h,
    );
    y += GAP;
    let dial_top = y;

    let help = help_line(config, panel.hint_device);
    let help_rect = [x0, metrics.height - PAD - HELP_H, inner_w, HELP_H];
    let footer_items = footer_items(set, config);
    let footer_h = wrap_height(&footer_items, x0, right, metrics.button_h);
    let footer_top = (help_rect[1] - GAP - footer_h).max(dial_top);
    let dial_bottom = (footer_top - GAP).max(dial_top);
    let view_h = (dial_bottom - dial_top).max(metrics.row_h);
    let ids = dials_in(set, &panel.tab);
    if let Some(index) = ids.iter().position(|id| id == &panel.selected) {
        reveal(panel, index, metrics.row_h, view_h, ids.len());
    }
    let rows = paint_rows(
        set,
        panel,
        &ids,
        x0,
        dial_top,
        inner_w,
        metrics.row_h,
        view_h,
        &mut hits,
    );
    place_wrap_at(
        &mut hits,
        footer_items,
        TuneHitKind::Footer,
        x0,
        footer_top,
        right,
        metrics.button_h,
    );

    TunePanelFrame {
        panel_rect: [metrics.origin_x, 0.0, metrics.width, metrics.height],
        hits,
        rows,
        title_rect,
        changed_rect,
        context_rect,
        tuned_rect,
        shipped_rect,
        help_rect,
        help,
        changed_line: changed_line(set.changed_count()),
        context: set.context().to_owned(),
        tuned,
        compare: panel.compare_held,
    }
}

/// CPU preview of [`layout_frame`], RGBA8, sRGB bytes of the dark theme.
///
/// `TUNE_PANEL_SHOTS` is read by the unit test, not here. The buffer is capped at 4096 on a side.
#[must_use]
pub fn raster_rgba(
    set: &TuneSet,
    panel: &TunePanel,
    config: &TunePanelConfig,
    viewport: [f32; 2],
) -> Vec<u8> {
    let _span = tracing::trace_span!(target: "regia_ui", "tune_panel.raster").entered();
    if !panel.open {
        return fill_canvas(viewport, BG);
    }
    let mut panel = panel.clone();
    let frame = layout_frame(set, &mut panel, config, viewport);
    paint_frame(&frame, viewport)
}

/// `PreUpdate`, after devices and before action evaluation.
///
/// Copies the gate onto [`PanelInputGate`] so sources the panel used do not reach the game.
pub fn drive_tune_panel(world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_ui", "tune_panel.drive_system").entered();
    let Some(arc) = world.get_resource::<LiveDials>().map(LiveDials::handle) else {
        if let Some(mut panel) = world.get_resource_mut::<TunePanel>() {
            panel.open = false;
            panel.compare_held = false;
            panel.restore.clear();
            panel.dragging = None;
        }
        world.insert_resource(PanelInputGate::default());
        return;
    };
    ensure_panel(world);
    let open_key = world
        .get_resource::<TunePanelConfig>()
        .and_then(|config| config.open_key.as_ref().map(|key| key.as_str().to_owned()));
    let input = read_input(world, open_key.as_deref());
    let viewport = viewport_of(world);
    let mut device = world.get_resource::<HintDevice>().copied().unwrap_or_default();
    let config = world
        .get_resource::<TunePanelConfig>()
        .cloned()
        .unwrap_or_default();
    let mut panel = world.get_resource::<TunePanel>().cloned().unwrap_or_default();
    let outcome = {
        let mut set = arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        drive(&mut set, &mut panel, &config, &input, viewport, &mut device)
    };
    panel.hint_device = device;
    world.insert_resource(panel);
    world.insert_resource(device);
    world.insert_resource(outcome.gate);
    for id in outcome.fired {
        world.write_message(TuneActionFired { id });
    }
}

/// `Update`, before pointer interaction. Rebuilds the retained tree when the paint key changes.
pub fn sync_tune_panel(world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_ui", "tune_panel.sync").entered();
    let Some(arc) = world.get_resource::<LiveDials>().map(LiveDials::handle) else {
        despawn_root(world);
        return;
    };
    let open = world.get_resource::<TunePanel>().is_some_and(|panel| panel.open);
    if !open {
        despawn_root(world);
        return;
    }
    ensure_panel(world);
    let viewport = viewport_of(world);
    let config = world
        .get_resource::<TunePanelConfig>()
        .cloned()
        .unwrap_or_default();
    let panel = world.get_resource::<TunePanel>().cloned().unwrap_or_default();
    let (frame, key, mut panel) = {
        let set = arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut panel = panel;
        let frame = layout_frame(&set, &mut panel, &config, viewport);
        let key = paint_key(&set, &panel, &config, viewport);
        (frame, key, panel)
    };
    let root_ok = panel.root.is_some_and(|entity| world.get_entity(entity).is_ok());
    if key == panel.paint_key && key != 0 && root_ok {
        world.insert_resource(panel);
        return;
    }
    if world.get_resource::<FocusState>().is_none() {
        world.init_resource::<FocusState>();
    }
    let root = spawn_tree(world, &frame, panel.root);
    panel.root = Some(root);
    panel.paint_key = if key == 0 { 1 } else { key };
    world.insert_resource(panel);
    if let Some(mut dirty) = world.get_resource_mut::<LayoutDirty>() {
        dirty.mark();
    }
}

fn ensure_panel(world: &mut World) {
    if world.get_resource::<TunePanel>().is_none() {
        world.insert_resource(TunePanel::default());
    }
    if world.get_resource::<TunePanelConfig>().is_none() {
        world.insert_resource(TunePanelConfig::default());
    }
}

fn read_input(world: &World, open_key: Option<&str>) -> TuneInput {
    let mut input = TuneInput::default();
    if let Some(keys) = world.get_resource::<Keyboard>() {
        input.any_key_pressed = keys.any_just_pressed();
        for name in [
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "ShiftLeft",
            "ShiftRight",
        ] {
            note_key(&mut input, keys, name);
        }
        if let Some(name) = open_key {
            note_key(&mut input, keys, name);
        }
        input.shift = keys.pressed("ShiftLeft") || keys.pressed("ShiftRight");
    }
    if let Some(mouse) = world.get_resource::<Mouse>() {
        let position = mouse.position();
        input.pointer = [position.x, position.y];
        input.primary_down = mouse.pressed(MouseButton::Left);
        input.primary_pressed = mouse.just_pressed(MouseButton::Left);
        input.primary_released = mouse.just_released(MouseButton::Left);
        input.wheel_y = mouse.wheel().y;
    }
    if let Some(pads) = world.get_resource::<Gamepads>() {
        for (_, pad) in pads.pads() {
            for button in PAD_BUTTONS {
                if pad.pressed(button) {
                    push_button(&mut input.pad_down, button);
                }
                if pad.just_pressed(button) {
                    push_button(&mut input.pad_pressed, button);
                }
            }
        }
    }
    input
}

fn note_key(input: &mut TuneInput, keys: &Keyboard, name: &str) {
    if keys.pressed(name) && !input.keys_down.iter().any(|key| key == name) {
        input.keys_down.push(name.to_owned());
    }
    if keys.just_pressed(name) && !input.keys_pressed.iter().any(|key| key == name) {
        input.keys_pressed.push(name.to_owned());
    }
}

fn push_button(list: &mut Vec<GamepadButton>, button: GamepadButton) {
    if !list.contains(&button) {
        list.push(button);
    }
}

fn viewport_of(world: &World) -> [f32; 2] {
    let size = world
        .get_resource::<UiScales>()
        .map(|scales| scales.window_size)
        .unwrap_or([0.0, 0.0]);
    if size[0] < 1.0 || size[1] < 1.0 {
        [1280.0, 720.0]
    } else {
        size
    }
}

fn note_device(panel: &mut TunePanel, input: &TuneInput, device: &mut HintDevice) {
    if input.any_key_pressed || !input.keys_pressed.is_empty() {
        *device = HintDevice::KeyboardMouse;
    } else if (!input.pad_down.is_empty() || !input.pad_pressed.is_empty())
        && *device == HintDevice::KeyboardMouse
    {
        *device = HintDevice::Xbox;
    }
    panel.hint_device = *device;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Chord {
    Idle,
    Open,
    Stay,
    Close,
}

fn open_chord(
    set: &mut TuneSet,
    panel: &mut TunePanel,
    config: &TunePanelConfig,
    input: &TuneInput,
) -> Chord {
    let toggle = open_key_name(config).is_some_and(|name| input.keys_pressed.iter().any(|key| key == name));
    let east = input.pad_pressed.contains(&GamepadButton::East);
    if panel.open {
        if toggle || east {
            panel.close(set);
            return Chord::Close;
        }
        return Chord::Stay;
    }
    if toggle {
        panel.open_hold = 0;
        return Chord::Open;
    }
    if let Some(hold) = config.open_gamepad_hold {
        if input.pad_down.contains(&hold.button) {
            panel.open_hold = panel.open_hold.saturating_add(1);
            if panel.open_hold >= hold.frames.max(1) {
                panel.open_hold = 0;
                return Chord::Open;
            }
        } else {
            panel.open_hold = 0;
        }
    } else {
        panel.open_hold = 0;
    }
    Chord::Idle
}

fn open_key_name(config: &TunePanelConfig) -> Option<&str> {
    config.open_key.as_ref().map(KeyCode::as_str)
}

fn apply_compare(set: &mut TuneSet, panel: &mut TunePanel, config: &TunePanelConfig, input: &TuneInput) {
    let held = input.pad_down.contains(&config.compare_a) && input.pad_down.contains(&config.compare_b);
    if held && !panel.compare_held {
        begin_compare(set, panel);
    } else if !held && panel.compare_held {
        release_compare(set, panel);
    }
}

fn begin_compare(set: &mut TuneSet, panel: &mut TunePanel) {
    if !set.live_edit() {
        tracing::debug!(target: "regia_ui", "tune panel compare skipped because live editing is off");
        return;
    }
    let ids: Vec<String> = set.specs().iter().map(|spec| spec.id.clone()).collect();
    let mut applied: Vec<(String, TuneValue)> = Vec::new();
    for id in ids {
        let Some(shown) = set.shown(&id) else { continue };
        let Some(shipped) = set.shipped(&id) else { continue };
        if shown.same_bits(&shipped) {
            continue;
        }
        if let Err(err) = set.set(&id, shipped, TuneSource::Panel) {
            tracing::debug!(
                target: "regia_ui",
                id = id.as_str(),
                code = err.code(),
                "tune panel compare was not queued"
            );
            for (restore_id, restore_value) in applied.into_iter().rev() {
                queue(set, &restore_id, restore_value);
            }
            return;
        }
        applied.push((id, shown));
    }
    panel.restore = applied;
    panel.compare_held = true;
}

fn apply_nav(set: &mut TuneSet, panel: &mut TunePanel, config: &TunePanelConfig, input: &TuneInput) {
    let groups = ordered_groups(set, config);
    if input.pad_pressed.contains(&GamepadButton::LeftShoulder) {
        shift_tab(set, panel, &groups, -1);
    }
    if input.pad_pressed.contains(&GamepadButton::RightShoulder) {
        shift_tab(set, panel, &groups, 1);
    }
    if input.pad_pressed.contains(&GamepadButton::RightStick) && !panel.compare_held {
        reset_selected(set, panel);
    }
    let pad_nav = [
        GamepadButton::DPadUp,
        GamepadButton::DPadDown,
        GamepadButton::DPadLeft,
        GamepadButton::DPadRight,
    ]
    .iter()
    .any(|button| input.pad_down.contains(button));
    let vertical = if pad_nav {
        axis_pad(input, GamepadButton::DPadUp, GamepadButton::DPadDown)
    } else {
        axis_key(input, "ArrowUp", "ArrowDown")
    };
    let horizontal = if pad_nav {
        axis_pad(input, GamepadButton::DPadLeft, GamepadButton::DPadRight)
    } else {
        axis_key(input, "ArrowLeft", "ArrowRight")
    };
    let dir = if vertical != 0 {
        vertical.saturating_mul(2)
    } else {
        horizontal
    };
    if !repeat_due(panel, dir) {
        return;
    }
    if vertical != 0 {
        move_selection(set, panel, i32::from(vertical));
    } else if horizontal != 0 && !panel.compare_held {
        let steps = i32::from(horizontal) * if input.shift { 10 } else { 1 };
        step_selected(set, panel, steps);
    }
}

fn axis_pad(input: &TuneInput, neg: GamepadButton, pos: GamepadButton) -> i8 {
    let negative = input.pad_down.contains(&neg);
    let positive = input.pad_down.contains(&pos);
    match (negative, positive) {
        (true, false) => -1,
        (false, true) => 1,
        _ => 0,
    }
}

fn axis_key(input: &TuneInput, neg: &str, pos: &str) -> i8 {
    let negative = input.keys_down.iter().any(|key| key == neg);
    let positive = input.keys_down.iter().any(|key| key == pos);
    match (negative, positive) {
        (true, false) => -1,
        (false, true) => 1,
        _ => 0,
    }
}

fn repeat_due(panel: &mut TunePanel, dir: i8) -> bool {
    if dir == 0 {
        panel.repeat_dir = 0;
        panel.repeat_frames = 0;
        panel.repeat_wait = 0;
        return false;
    }
    if panel.repeat_dir != dir {
        panel.repeat_dir = dir;
        panel.repeat_frames = 1;
        panel.repeat_wait = REPEAT_DELAY;
        return true;
    }
    panel.repeat_frames = panel.repeat_frames.saturating_add(1);
    if panel.repeat_wait > 0 {
        panel.repeat_wait -= 1;
        if panel.repeat_wait > 0 {
            return false;
        }
    }
    panel.repeat_wait = if panel.repeat_frames >= REPEAT_FAST_AFTER {
        REPEAT_FAST
    } else {
        REPEAT_SLOW
    };
    true
}

fn shift_tab(set: &TuneSet, panel: &mut TunePanel, groups: &[(String, usize)], delta: i32) {
    if groups.is_empty() {
        return;
    }
    let current = groups
        .iter()
        .position(|(name, _)| name == &panel.tab)
        .unwrap_or(0);
    let len = groups.len() as i32;
    let next = (current as i32 + delta).rem_euclid(len);
    let Some((name, _)) = groups.get(next as usize) else {
        return;
    };
    panel.tab.clone_from(name);
    panel.selected = dials_in(set, &panel.tab).into_iter().next().unwrap_or_default();
    panel.scroll = 0.0;
}

fn move_selection(set: &TuneSet, panel: &mut TunePanel, delta: i32) {
    let ids = dials_in(set, &panel.tab);
    if ids.is_empty() {
        return;
    }
    let current = ids.iter().position(|id| id == &panel.selected).unwrap_or(0);
    let last = ids.len() as i32 - 1;
    let next = (current as i32 + delta).clamp(0, last);
    if let Some(id) = ids.get(next as usize) {
        panel.selected.clone_from(id);
    }
}

fn step_selected(set: &mut TuneSet, panel: &TunePanel, steps: i32) {
    if steps == 0 || panel.selected.is_empty() {
        return;
    }
    let Some(spec) = set.specs().iter().find(|spec| spec.id == panel.selected).cloned() else {
        return;
    };
    let Some(current) = set.shown(&spec.id) else {
        return;
    };
    if let Some(next) = stepped(&spec, &current, steps) {
        queue(set, &spec.id, next);
    }
}

fn stepped(spec: &DialSpec, current: &TuneValue, steps: i32) -> Option<TuneValue> {
    let choice_len = spec.kind.labels().len();
    let raw = match (&spec.kind, current) {
        (DialKind::Bool, _) => TuneValue::Bool(steps > 0),
        (DialKind::Choice { .. }, TuneValue::Choice(index)) => {
            let len = i32::try_from(choice_len).unwrap_or(0);
            if len <= 0 {
                return None;
            }
            let next = (i32::try_from(*index).unwrap_or(0) + steps).clamp(0, len - 1);
            TuneValue::Choice(u32::try_from(next).unwrap_or(0))
        }
        (DialKind::I32, TuneValue::I32(value)) => {
            TuneValue::I32(value.saturating_add(steps.saturating_mul(i32_step(spec.step))))
        }
        (DialKind::F32, TuneValue::F32(value)) => TuneValue::F32(float_step(*value, spec, steps)),
        (DialKind::Multiplier, TuneValue::Multiplier(value)) => {
            TuneValue::Multiplier(float_step(*value, spec, steps))
        }
        _ => return None,
    };
    spec.normalize_value(raw).ok()
}

fn i32_step(step: f64) -> i32 {
    if step >= 1.0 && step <= f64::from(i32::MAX) {
        step as i32
    } else {
        1
    }
}

fn float_step(value: f32, spec: &DialSpec, steps: i32) -> f32 {
    let step = if spec.step > 0.0 {
        spec.step
    } else {
        let span = spec.max - spec.min;
        if span > 0.0 { span / 20.0 } else { 1.0 }
    };
    (f64::from(value) + f64::from(steps) * step) as f32
}

fn apply_pointer(
    set: &mut TuneSet,
    panel: &mut TunePanel,
    config: &TunePanelConfig,
    input: &TuneInput,
    frame: &TunePanelFrame,
    fired: &mut Vec<String>,
) {
    if input.primary_pressed {
        if let Some(hit) = find_hit(&frame.hits, TuneHitKind::Footer, input.pointer) {
            if !(panel.compare_held && (hit.id == "reset_dial" || hit.id == "reset_tab")) {
                activate_footer(set, panel, config, &hit.id, fired);
            }
        } else if let Some(hit) = find_hit(&frame.hits, TuneHitKind::Tab, input.pointer) {
            panel.tab.clone_from(&hit.id);
            panel.selected = dials_in(set, &panel.tab).into_iter().next().unwrap_or_default();
            panel.scroll = 0.0;
        } else if !panel.compare_held {
            if let Some(hit) = find_hit(&frame.hits, TuneHitKind::Preset, input.pointer) {
                if let Err(err) = set.apply_preset(&hit.id) {
                    tracing::debug!(target: "regia_ui", code = err.code(), "tune panel preset was not applied");
                }
            } else if let Some(hit) = find_hit(&frame.hits, TuneHitKind::Quick, input.pointer) {
                toggle_quick(set, &hit.id);
            } else if let Some(hit) = find_hit(&frame.hits, TuneHitKind::Track, input.pointer) {
                panel.selected.clone_from(&hit.id);
                panel.dragging = Some(hit.id.clone());
                drag_to(set, &hit.id, input.pointer[0], frame);
            } else if let Some(hit) = find_hit(&frame.hits, TuneHitKind::Row, input.pointer) {
                panel.selected.clone_from(&hit.id);
            }
        } else if let Some(hit) = find_hit(&frame.hits, TuneHitKind::Row, input.pointer) {
            panel.selected.clone_from(&hit.id);
        }
    }
    if input.primary_down {
        if let Some(id) = panel.dragging.clone()
            && !panel.compare_held
        {
            drag_to(set, &id, input.pointer[0], frame);
        }
    } else {
        panel.dragging = None;
    }
    if !panel.compare_held && input.wheel_y != 0.0 && contains(frame.panel_rect, input.pointer) {
        let step = if input.wheel_y > 0.0 { 1 } else { -1 };
        let step = if input.shift { step * 10 } else { step };
        step_selected(set, panel, step);
    }
}

fn find_hit(hits: &[TuneHit], kind: TuneHitKind, pointer: [f32; 2]) -> Option<&TuneHit> {
    hits.iter()
        .rev()
        .find(|hit| hit.kind == kind && contains(hit.rect, pointer))
}

fn activate_footer(
    set: &mut TuneSet,
    panel: &mut TunePanel,
    config: &TunePanelConfig,
    id: &str,
    fired: &mut Vec<String>,
) {
    match id {
        "reset_dial" => reset_selected(set, panel),
        "reset_tab" => {
            if let Err(err) = set.reset_group(&panel.tab, TuneSource::Panel) {
                tracing::debug!(target: "regia_ui", code = err.code(), "tune panel tab reset was not queued");
            }
        }
        "close" => close_panel(set, panel),
        "save_patch" => {
            if let Err(err) = set.export_patch_to(std::path::Path::new(&config.patch_path)) {
                tracing::debug!(target: "regia_ui", code = err.code(), "tune panel patch was not written");
            }
        }
        "save_shipped" => {
            if let Err(err) = set.save_as_shipped(std::path::Path::new(&config.shipped_path)) {
                tracing::debug!(target: "regia_ui", code = err.code(), "tune panel shipped save was not written");
            }
        }
        other => {
            if let Some(action) = other.strip_prefix("action:") {
                fired.push(action.to_owned());
            }
        }
    }
}

fn reset_selected(set: &mut TuneSet, panel: &TunePanel) {
    if panel.selected.is_empty() {
        return;
    }
    if let Err(err) = set.reset_id(&panel.selected, TuneSource::Panel) {
        tracing::debug!(target: "regia_ui", code = err.code(), "tune panel dial reset was not queued");
    }
}

fn toggle_quick(set: &mut TuneSet, id: &str) {
    if let Some(TuneValue::Bool(value)) = set.shown(id) {
        queue(set, id, TuneValue::Bool(!value));
    }
}

fn drag_to(set: &mut TuneSet, id: &str, x: f32, frame: &TunePanelFrame) {
    let Some(row) = frame.rows.iter().find(|row| row.id == id) else {
        return;
    };
    let Some(spec) = set.specs().iter().find(|spec| spec.id == id).cloned() else {
        return;
    };
    let width = row.track[2];
    if width <= 0.0 {
        return;
    }
    let norm = f64::from(((x - row.track[0]) / width).clamp(0.0, 1.0));
    if let Ok(value) = spec.from_norm(norm) {
        queue(set, id, value);
    }
}

fn queue(set: &mut TuneSet, id: &str, value: TuneValue) {
    if let Err(err) = set.set(id, value, TuneSource::Panel) {
        tracing::debug!(target: "regia_ui", id, code = err.code(), "tune panel edit was not queued");
    }
}

fn close_gate(config: &TunePanelConfig, hide_mouse: bool) -> PanelInputGate {
    PanelInputGate {
        active: true,
        buttons: vec![GamepadButton::East],
        keys: open_key_list(config),
        hide_sticks: false,
        hide_mouse_buttons: hide_mouse,
        hide_mouse_delta: false,
    }
}

fn open_key_list(config: &TunePanelConfig) -> Vec<String> {
    open_key_name(config)
        .map(|name| vec![name.to_owned()])
        .unwrap_or_default()
}

fn open_gate(
    panel: &TunePanel,
    config: &TunePanelConfig,
    input: &TuneInput,
    frame: &TunePanelFrame,
) -> PanelInputGate {
    let mut buttons = vec![
        GamepadButton::DPadUp,
        GamepadButton::DPadDown,
        GamepadButton::DPadLeft,
        GamepadButton::DPadRight,
        GamepadButton::LeftShoulder,
        GamepadButton::RightShoulder,
        GamepadButton::RightStick,
        GamepadButton::East,
    ];
    push_button(&mut buttons, config.compare_a);
    push_button(&mut buttons, config.compare_b);
    if let Some(hold) = config.open_gamepad_hold {
        push_button(&mut buttons, hold.button);
    }
    let mut keys = vec![
        "ArrowUp".to_owned(),
        "ArrowDown".to_owned(),
        "ArrowLeft".to_owned(),
        "ArrowRight".to_owned(),
    ];
    if let Some(name) = open_key_name(config)
        && !keys.iter().any(|key| key == name)
    {
        keys.push(name.to_owned());
    }
    let over = contains(frame.panel_rect, input.pointer) || panel.dragging.is_some();
    PanelInputGate {
        active: true,
        buttons,
        keys,
        hide_sticks: !effective_pass_through(panel, config),
        hide_mouse_buttons: over,
        hide_mouse_delta: panel.dragging.is_some(),
    }
}

struct Metrics {
    origin_x: f32,
    width: f32,
    height: f32,
    button_h: f32,
    row_h: f32,
}

fn metrics(viewport: [f32; 2]) -> Metrics {
    let width_px = viewport[0].max(1.0);
    let height_px = viewport[1].max(1.0);
    let phone = width_px < 600.0;
    let mut width = if phone {
        width_px
    } else {
        (width_px * 0.46).clamp(280.0, 440.0)
    };
    width = width.min(width_px);
    let origin_x = if phone { 0.0 } else { (width_px - width).max(0.0) };
    let touch = width_px.min(height_px) <= 800.0;
    Metrics {
        origin_x,
        width,
        height: height_px,
        button_h: if touch { 48.0 } else { 32.0 },
        row_h: if touch { 64.0 } else { 56.0 },
    }
}

fn place_wrap(
    hits: &mut Vec<TuneHit>,
    items: Vec<(String, String)>,
    kind: TuneHitKind,
    x0: f32,
    y: f32,
    right: f32,
    height: f32,
) -> f32 {
    place_wrap_at(hits, items, kind, x0, y, right, height) + height
}

fn place_wrap_at(
    hits: &mut Vec<TuneHit>,
    items: Vec<(String, String)>,
    kind: TuneHitKind,
    x0: f32,
    mut y: f32,
    right: f32,
    height: f32,
) -> f32 {
    if items.is_empty() {
        return y - height;
    }
    let min_w = if height >= 44.0 { 88.0 } else { 72.0 };
    let mut x = x0;
    for (id, label) in items {
        let width = (label.chars().count() as f32 * 8.0 + 24.0)
            .max(min_w)
            .min((right - x0).max(min_w));
        if x > x0 && x + width > right {
            x = x0;
            y += height + GAP;
        }
        hits.push(TuneHit {
            id,
            kind,
            rect: [x, y, width.min(right - x), height],
            label,
        });
        x += width + GAP;
    }
    y
}

fn wrap_height(items: &[(String, String)], x0: f32, right: f32, height: f32) -> f32 {
    if items.is_empty() {
        return 0.0;
    }
    let mut hits = Vec::new();
    let end = place_wrap_at(
        &mut hits,
        items.to_vec(),
        TuneHitKind::Footer,
        x0,
        0.0,
        right,
        height,
    );
    end + height
}

fn preset_items(set: &TuneSet) -> Vec<(String, String)> {
    set.presets()
        .into_iter()
        .map(|preset| (preset.name.clone(), preset.name))
        .collect()
}

fn quick_items(set: &TuneSet) -> Vec<(String, String)> {
    set.specs()
        .iter()
        .filter(|spec| spec.quick && matches!(spec.kind, DialKind::Bool))
        .map(|spec| (spec.id.clone(), spec.label.clone()))
        .collect()
}

fn footer_items(set: &TuneSet, config: &TunePanelConfig) -> Vec<(String, String)> {
    let mut items: Vec<(String, String)> = config
        .actions
        .iter()
        .map(|action| (format!("action:{}", action.id), action.label.clone()))
        .collect();
    items.push(("reset_dial".to_owned(), "Reset dial".to_owned()));
    items.push(("reset_tab".to_owned(), "Reset tab".to_owned()));
    items.push(("close".to_owned(), "Close".to_owned()));
    if !config.patch_path.is_empty() {
        items.push(("save_patch".to_owned(), "Save patch".to_owned()));
    }
    if set.allow_save_as_shipped() && !config.shipped_path.is_empty() {
        items.push(("save_shipped".to_owned(), "Save as shipped".to_owned()));
    }
    items
}

fn paint_rows(
    set: &TuneSet,
    panel: &TunePanel,
    ids: &[String],
    x0: f32,
    view_y: f32,
    inner_w: f32,
    row_h: f32,
    view_h: f32,
    hits: &mut Vec<TuneHit>,
) -> Vec<TuneRowPaint> {
    let mut rows = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        let y = view_y + index as f32 * row_h - panel.scroll;
        if y + row_h <= view_y || y >= view_y + view_h {
            continue;
        }
        let Some(spec) = set.specs().iter().find(|spec| spec.id == *id) else {
            continue;
        };
        let rect = [x0, y, inner_w, row_h];
        let track = [x0 + 8.0, y + row_h * 0.48, (inner_w - 16.0).max(1.0), 8.0];
        let shown = set.shown(id);
        let changed = is_changed(set, id);
        let row = TuneRowPaint {
            id: id.clone(),
            label: spec.label.clone(),
            delta: delta_mark(set, id),
            value: shown
                .as_ref()
                .map(|value| value_text(spec, value))
                .unwrap_or_default(),
            hint_low: spec.hint_low.clone(),
            hint_high: spec.hint_high.clone(),
            track,
            shown_norm: set.norm_of(id).unwrap_or(0.0).clamp(0.0, 1.0) as f32,
            shipped_norm: shipped_norm(set, spec),
            changed,
            selected: id == &panel.selected,
            rect,
        };
        hits.push(TuneHit {
            id: id.clone(),
            kind: TuneHitKind::Row,
            rect,
            label: spec.label.clone(),
        });
        hits.push(TuneHit {
            id: id.clone(),
            kind: TuneHitKind::Track,
            rect: track,
            label: spec.label.clone(),
        });
        rows.push(row);
    }
    rows
}

fn reveal(panel: &mut TunePanel, index: usize, row_h: f32, view_h: f32, count: usize) {
    let top = index as f32 * row_h;
    let bottom = top + row_h;
    if top < panel.scroll {
        panel.scroll = top;
    } else if bottom > panel.scroll + view_h {
        panel.scroll = bottom - view_h;
    }
    let max_scroll = (count as f32 * row_h - view_h).max(0.0);
    panel.scroll = panel.scroll.clamp(0.0, max_scroll);
}

fn dials_in(set: &TuneSet, tab: &str) -> Vec<String> {
    set.specs()
        .iter()
        .filter(|spec| spec.group == tab)
        .map(|spec| spec.id.clone())
        .collect()
}

fn is_changed(set: &TuneSet, id: &str) -> bool {
    !matches!(set.delta(id), None | Some(TuneDelta::Unchanged))
}

fn delta_mark(set: &TuneSet, id: &str) -> String {
    let Some(text) = set.delta_text(id) else {
        return String::new();
    };
    if text.is_empty() {
        return String::new();
    }
    match set.delta(id) {
        Some(TuneDelta::F32 { delta, .. } | TuneDelta::Multiplier { delta, .. }) => {
            if delta > 0.0 {
                format!("▲ {text}")
            } else if delta < 0.0 {
                format!("▼ {text}")
            } else {
                String::new()
            }
        }
        Some(TuneDelta::I32 { delta, .. }) => {
            if delta > 0 {
                format!("▲ {text}")
            } else if delta < 0 {
                format!("▼ {text}")
            } else {
                String::new()
            }
        }
        Some(TuneDelta::Bool { .. } | TuneDelta::Choice { .. }) => text,
        _ => String::new(),
    }
}

fn value_text(spec: &DialSpec, value: &TuneValue) -> String {
    let body = match value {
        TuneValue::F32(number) => number_body(*number),
        TuneValue::Multiplier(number) => format!("{}x", number_body(*number)),
        TuneValue::I32(number) => number.to_string(),
        TuneValue::Bool(true) => "On".to_owned(),
        TuneValue::Bool(false) => "Off".to_owned(),
        TuneValue::Choice(index) => spec
            .kind
            .labels()
            .get(*index as usize)
            .cloned()
            .unwrap_or_else(|| index.to_string()),
    };
    if spec.unit.is_empty() {
        body
    } else {
        format!("{body} {}", spec.unit)
    }
}

fn number_body(number: f32) -> String {
    let number = f64::from(number);
    if !number.is_finite() {
        return "0".to_owned();
    }
    if (number - number.round()).abs() < 0.001 {
        format!("{:.0}", number.round())
    } else {
        format!("{number:.2}")
    }
}

fn shipped_norm(set: &TuneSet, spec: &DialSpec) -> f32 {
    set.shipped(&spec.id)
        .and_then(|value| spec.to_norm(&value).ok())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0) as f32
}

fn changed_line(count: usize) -> String {
    if count == 1 {
        "1 changed".to_owned()
    } else {
        format!("{count} changed")
    }
}

fn help_line(config: &TunePanelConfig, device: HintDevice) -> String {
    if device == HintDevice::KeyboardMouse {
        let close = match open_key_name(config) {
            Some(name) => format!(" / {name} close"),
            None => String::new(),
        };
        return format!("Arrows move and step / Shift x10{close}");
    }
    let glyph = |button| pad_button_glyph(button, device);
    format!(
        "{}/{} pick  {}/{} step  {}/{} tabs  {} reset  {} close  {}+{} compare",
        glyph(GamepadButton::DPadUp),
        glyph(GamepadButton::DPadDown),
        glyph(GamepadButton::DPadLeft),
        glyph(GamepadButton::DPadRight),
        glyph(GamepadButton::LeftShoulder),
        glyph(GamepadButton::RightShoulder),
        glyph(GamepadButton::RightStick),
        glyph(GamepadButton::East),
        glyph(config.compare_a),
        glyph(config.compare_b),
    )
}

fn contains(rect: [f32; 4], pointer: [f32; 2]) -> bool {
    pointer[0] >= rect[0]
        && pointer[1] >= rect[1]
        && pointer[0] < rect[0] + rect[2]
        && pointer[1] < rect[1] + rect[3]
}

fn paint_key(set: &TuneSet, panel: &TunePanel, config: &TunePanelConfig, viewport: [f32; 2]) -> u64 {
    let mut state = 0xcbf29ce484222325_u64;
    let mix = |state: &mut u64, bytes: &[u8]| {
        for byte in bytes {
            *state ^= u64::from(*byte);
            *state = state.wrapping_mul(0x100000001b3);
        }
    };
    mix(
        &mut state,
        &[
            u8::from(panel.open),
            u8::from(panel.compare_held),
            u8::from(panel.pass_through),
        ],
    );
    mix(&mut state, panel.tab.as_bytes());
    mix(&mut state, panel.selected.as_bytes());
    mix(&mut state, set.context().as_bytes());
    mix(&mut state, panel.hint_device.name().as_bytes());
    mix(&mut state, &panel.scroll.to_le_bytes());
    mix(&mut state, &viewport[0].to_le_bytes());
    mix(&mut state, &viewport[1].to_le_bytes());
    mix(&mut state, &set.changed_count().to_le_bytes());
    mix(&mut state, &[u8::from(set.is_tuned())]);
    mix(&mut state, config.patch_path.as_bytes());
    mix(&mut state, config.shipped_path.as_bytes());
    mix(
        &mut state,
        &[
            u8::from(config.pass_through),
            u8::from(set.allow_save_as_shipped()),
        ],
    );
    for preset in set.presets() {
        mix(&mut state, preset.name.as_bytes());
        mix(&mut state, &[0xff]);
    }
    for tab in &config.tab_order {
        mix(&mut state, tab.as_bytes());
        mix(&mut state, &[0xff]);
    }
    for action in &config.actions {
        mix(&mut state, action.id.as_bytes());
        mix(&mut state, action.label.as_bytes());
    }
    for spec in set.specs() {
        mix(&mut state, spec.id.as_bytes());
        if let Some(value) = set.shown(&spec.id) {
            match value {
                TuneValue::F32(number) => mix(&mut state, &number.to_le_bytes()),
                TuneValue::I32(number) => mix(&mut state, &number.to_le_bytes()),
                TuneValue::Bool(bit) => mix(&mut state, &[u8::from(bit)]),
                TuneValue::Choice(index) => mix(&mut state, &index.to_le_bytes()),
                TuneValue::Multiplier(number) => mix(&mut state, &number.to_le_bytes()),
            }
        }
    }
    if state == 0 { 1 } else { state }
}

fn fill_canvas(viewport: [f32; 2], color: [u8; 4]) -> Vec<u8> {
    let (width, height) = raster_size(viewport);
    let mut pixels = vec![0_u8; width as usize * height as usize * 4];
    for pixel in pixels.chunks_mut(4) {
        pixel.copy_from_slice(&color);
    }
    pixels
}

fn raster_size(viewport: [f32; 2]) -> (u32, u32) {
    let width = viewport[0].max(1.0).min(MAX_RASTER as f32) as u32;
    let height = viewport[1].max(1.0).min(MAX_RASTER as f32) as u32;
    (width.max(1), height.max(1))
}

fn paint_frame(frame: &TunePanelFrame, viewport: [f32; 2]) -> Vec<u8> {
    let (width, height) = raster_size(viewport);
    let mut pixels = vec![0_u8; width as usize * height as usize * 4];
    for pixel in pixels.chunks_mut(4) {
        pixel.copy_from_slice(&BG);
    }
    fill_rect(&mut pixels, width, height, frame.panel_rect, SURFACE);
    blit_text(
        &mut pixels,
        width,
        height,
        frame.title_rect,
        "LIVE DIALS",
        TEXT,
        2,
    );
    blit_text(
        &mut pixels,
        width,
        height,
        frame.changed_rect,
        &frame.changed_line,
        PRIMARY,
        2,
    );
    blit_text(
        &mut pixels,
        width,
        height,
        frame.context_rect,
        &frame.context,
        TEXT_DIM,
        2,
    );
    if let Some(rect) = frame.tuned_rect {
        fill_rect(&mut pixels, width, height, rect, DANGER);
        blit_text(
            &mut pixels,
            width,
            height,
            rect,
            "TUNED - OFFLINE ONLY",
            ON_PRIMARY,
            2,
        );
    }
    if let Some(rect) = frame.shipped_rect {
        fill_rect(&mut pixels, width, height, rect, DANGER);
        blit_text(&mut pixels, width, height, rect, "SHIPPED", ON_PRIMARY, 3);
    }
    for hit in &frame.hits {
        if matches!(hit.kind, TuneHitKind::Row | TuneHitKind::Track) {
            continue;
        }
        fill_rect(&mut pixels, width, height, hit.rect, SURFACE_HI);
        blit_text(&mut pixels, width, height, hit.rect, &hit.label, TEXT, 2);
    }
    for row in &frame.rows {
        let fill = if row.changed { PRIMARY } else { SURFACE_HI };
        let ink = if row.changed { ON_PRIMARY } else { TEXT };
        let dim = if row.changed { ON_PRIMARY } else { TEXT_DIM };
        fill_rect(&mut pixels, width, height, row.rect, fill);
        if row.selected {
            stroke_rect(&mut pixels, width, height, row.rect, TEXT);
        }
        blit_text(&mut pixels, width, height, row.rect, &row.label, ink, 2);
        let value_rect = [
            row.rect[0] + row.rect[2] * 0.55,
            row.rect[1],
            row.rect[2] * 0.42,
            18.0,
        ];
        blit_text(&mut pixels, width, height, value_rect, &row.value, ink, 2);
        let delta_rect = [row.rect[0] + 8.0, row.rect[1] + 16.0, row.rect[2] * 0.6, 16.0];
        blit_text(&mut pixels, width, height, delta_rect, &row.delta, ink, 2);
        fill_rect(
            &mut pixels,
            width,
            height,
            row.track,
            if row.changed { ON_PRIMARY } else { SURFACE },
        );
        let fill_w = row.track[2] * row.shown_norm.clamp(0.0, 1.0);
        fill_rect(
            &mut pixels,
            width,
            height,
            [row.track[0], row.track[1], fill_w.max(1.0), row.track[3]],
            PRIMARY,
        );
        let tick_x = row.track[0] + row.track[2] * row.shipped_norm.clamp(0.0, 1.0);
        fill_rect(
            &mut pixels,
            width,
            height,
            [tick_x, row.track[1], 2.0, row.track[3]],
            TEXT,
        );
        let hints = [
            row.rect[0] + 8.0,
            row.track[1] + row.track[3] + 2.0,
            row.rect[2] - 16.0,
            16.0,
        ];
        blit_text(&mut pixels, width, height, hints, &row.hint_low, dim, 1);
        blit_text(
            &mut pixels,
            width,
            height,
            [hints[0] + hints[2] * 0.55, hints[1], hints[2] * 0.45, hints[3]],
            &row.hint_high,
            dim,
            1,
        );
    }
    blit_text(
        &mut pixels,
        width,
        height,
        frame.help_rect,
        &frame.help,
        TEXT_DIM,
        1,
    );
    pixels
}

fn fill_rect(pixels: &mut [u8], width: u32, height: u32, rect: [f32; 4], color: [u8; 4]) {
    let x0 = rect[0].floor().max(0.0) as i32;
    let y0 = rect[1].floor().max(0.0) as i32;
    let x1 = (rect[0] + rect[2]).ceil().min(width as f32) as i32;
    let y1 = (rect[1] + rect[3]).ceil().min(height as f32) as i32;
    for y in y0..y1 {
        for x in x0..x1 {
            put(pixels, width, x, y, color);
        }
    }
}

fn stroke_rect(pixels: &mut [u8], width: u32, height: u32, rect: [f32; 4], color: [u8; 4]) {
    fill_rect(pixels, width, height, [rect[0], rect[1], rect[2], 2.0], color);
    fill_rect(
        pixels,
        width,
        height,
        [rect[0], rect[1] + rect[3] - 2.0, rect[2], 2.0],
        color,
    );
    fill_rect(pixels, width, height, [rect[0], rect[1], 2.0, rect[3]], color);
    fill_rect(
        pixels,
        width,
        height,
        [rect[0] + rect[2] - 2.0, rect[1], 2.0, rect[3]],
        color,
    );
}

fn put(pixels: &mut [u8], width: u32, x: i32, y: i32, color: [u8; 4]) {
    if x < 0 || y < 0 {
        return;
    }
    let x = x as u32;
    let y = y as u32;
    let index = (y as usize) * (width as usize) + (x as usize);
    let Some(pixel) = pixels.chunks_mut(4).nth(index) else {
        return;
    };
    if pixel.len() >= 4 {
        pixel[..4].copy_from_slice(&color);
    }
}

fn blit_text(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    rect: [f32; 4],
    text: &str,
    color: [u8; 4],
    scale: i32,
) {
    let mut x = rect[0] as i32 + 4;
    let y = rect[1] as i32 + 2;
    for ch in text.chars() {
        if x > (rect[0] + rect[2]) as i32 {
            break;
        }
        blit_char(pixels, width, height, x, y, ch, color, scale);
        x += (5 * scale) + scale;
    }
}

fn blit_char(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    ch: char,
    color: [u8; 4],
    scale: i32,
) {
    if ch == '▲' || ch == '▼' {
        blit_arrow(pixels, width, height, x, y, color, scale, ch == '▲');
        return;
    }
    let rows = glyph(ch);
    for (row_index, row) in rows.iter().enumerate() {
        for col in 0..5 {
            if row & (1 << (4 - col)) == 0 {
                continue;
            }
            fill_rect(
                pixels,
                width,
                height,
                [
                    (x + col * scale) as f32,
                    (y + row_index as i32 * scale) as f32,
                    scale.max(1) as f32,
                    scale.max(1) as f32,
                ],
                color,
            );
        }
    }
}

fn blit_arrow(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    color: [u8; 4],
    scale: i32,
    up: bool,
) {
    for row in 0..5 {
        let span = if up { row } else { 4 - row };
        let half = span.min(2);
        for col in (2 - half)..=(2 + half) {
            fill_rect(
                pixels,
                width,
                height,
                [
                    (x + col * scale) as f32,
                    (y + row * scale) as f32,
                    scale.max(1) as f32,
                    scale.max(1) as f32,
                ],
                color,
            );
        }
    }
}

fn glyph(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        ' ' => [0, 0, 0, 0, 0, 0, 0],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b10000, 0b11110, 0b00001, 0b00001, 0b11110],
        '6' => [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        '+' => [0b00100, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00100],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        _ => [0b11111, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11111],
    }
}

fn despawn_root(world: &mut World) {
    let root = world.get_resource::<TunePanel>().and_then(|panel| panel.root);
    if let Some(root) = root
        && let Ok(entity) = world.get_entity_mut(root)
    {
        entity.despawn();
    }
    if let Some(mut panel) = world.get_resource_mut::<TunePanel>() {
        panel.root = None;
        panel.paint_key = 0;
    }
}

fn spawn_tree(world: &mut World, frame: &TunePanelFrame, previous: Option<Entity>) -> Entity {
    if let Some(previous) = previous
        && let Ok(entity) = world.get_entity_mut(previous)
    {
        entity.despawn();
    }
    let root_rect = [
        0.0,
        0.0,
        frame.panel_rect[0] + frame.panel_rect[2],
        frame.panel_rect[3],
    ];
    let root = spawn_node(
        world,
        None,
        "tune.panel",
        root_rect,
        [0.0; 4],
        Some(hex("#10141a")),
        None,
        Some((A11yRole::Window, "Live dials")),
        false,
    );
    let panel = spawn_node(
        world,
        Some(root),
        "tune.panel.column",
        frame.panel_rect,
        [0.0; 4],
        Some(hex("#181e27")),
        None,
        None,
        false,
    );
    spawn_label(
        world,
        panel,
        "tune.panel.title",
        frame.title_rect,
        frame.panel_rect,
        "Live dials",
        hex("#e8edf4"),
        LABEL_FAMILY,
        16.0,
    );
    spawn_label(
        world,
        panel,
        "tune.panel.changed",
        frame.changed_rect,
        frame.panel_rect,
        &frame.changed_line,
        hex("#3d9df0"),
        LABEL_FAMILY,
        16.0,
    );
    spawn_label(
        world,
        panel,
        "tune.panel.context",
        frame.context_rect,
        frame.panel_rect,
        &frame.context,
        hex("#8b95a6"),
        LABEL_FAMILY,
        14.0,
    );
    if let Some(rect) = frame.tuned_rect {
        let badge = spawn_node(
            world,
            Some(panel),
            "tune.panel.tuned",
            rect,
            frame.panel_rect,
            Some(hex("#e2544c")),
            None,
            Some((A11yRole::Status, "TUNED - offline only")),
            false,
        );
        spawn_label(
            world,
            badge,
            "tune.panel.tuned.text",
            inset_text(rect),
            rect,
            "TUNED - offline only",
            hex("#0b1220"),
            LABEL_FAMILY,
            16.0,
        );
    }
    if let Some(rect) = frame.shipped_rect {
        let badge = spawn_node(
            world,
            Some(panel),
            "tune.panel.shipped",
            rect,
            frame.panel_rect,
            Some(hex("#e2544c")),
            None,
            Some((A11yRole::Status, "SHIPPED")),
            false,
        );
        spawn_label(
            world,
            badge,
            "tune.panel.shipped.text",
            inset_text(rect),
            rect,
            "SHIPPED",
            hex("#0b1220"),
            NUMBER_FAMILY,
            16.0,
        );
    }
    let mut chain = Vec::new();
    for hit in frame.hits.iter().filter(|hit| hit.kind == TuneHitKind::Preset) {
        spawn_control(
            world,
            panel,
            frame,
            hit,
            A11yRole::Button,
            hex("#212a37"),
            hex("#e8edf4"),
            &mut chain,
        );
    }
    for hit in frame.hits.iter().filter(|hit| hit.kind == TuneHitKind::Quick) {
        spawn_control(
            world,
            panel,
            frame,
            hit,
            A11yRole::CheckBox,
            hex("#212a37"),
            hex("#e8edf4"),
            &mut chain,
        );
    }
    if frame.hits.iter().any(|hit| hit.kind == TuneHitKind::Tab) {
        let top = frame
            .hits
            .iter()
            .filter(|hit| hit.kind == TuneHitKind::Tab)
            .map(|hit| hit.rect[1])
            .fold(f32::MAX, f32::min);
        let bottom = frame
            .hits
            .iter()
            .filter(|hit| hit.kind == TuneHitKind::Tab)
            .map(|hit| hit.rect[1] + hit.rect[3])
            .fold(0.0, f32::max);
        let _tabs = spawn_node(
            world,
            Some(panel),
            "tune.panel.tabs",
            [
                frame.panel_rect[0] + PAD,
                top,
                frame.panel_rect[2] - PAD * 2.0,
                (bottom - top).max(1.0),
            ],
            frame.panel_rect,
            None,
            None,
            Some((A11yRole::TabList, "Groups")),
            false,
        );
    }
    for hit in frame.hits.iter().filter(|hit| hit.kind == TuneHitKind::Tab) {
        spawn_control(
            world,
            panel,
            frame,
            hit,
            A11yRole::Button,
            hex("#212a37"),
            hex("#e8edf4"),
            &mut chain,
        );
    }
    for row in &frame.rows {
        let fill = if row.changed {
            hex("#3d9df0")
        } else {
            hex("#181e27")
        };
        let ink = if row.changed {
            hex("#0b1220")
        } else {
            hex("#e8edf4")
        };
        let hint = if row.changed {
            hex("#0b1220")
        } else {
            hex("#8b95a6")
        };
        let border = if row.selected { Some(hex("#e8edf4")) } else { None };
        let entity = spawn_node(
            world,
            Some(panel),
            &format!("tune.row.{}", row.id),
            row.rect,
            frame.panel_rect,
            Some(fill),
            border,
            Some((A11yRole::Slider, row.label.as_str())),
            true,
        );
        chain.push(entity);
        let label_rect = [row.rect[0] + 8.0, row.rect[1] + 4.0, row.rect[2] * 0.5, 18.0];
        spawn_label(
            world,
            entity,
            "label",
            label_rect,
            row.rect,
            &row.label,
            ink,
            LABEL_FAMILY,
            16.0,
        );
        let value_rect = [
            row.rect[0] + row.rect[2] * 0.5,
            row.rect[1] + 4.0,
            row.rect[2] * 0.46,
            18.0,
        ];
        spawn_label(
            world,
            entity,
            "value",
            value_rect,
            row.rect,
            &row.value,
            ink,
            NUMBER_FAMILY,
            15.0,
        );
        if !row.delta.is_empty() {
            let delta_rect = [row.rect[0] + 8.0, row.rect[1] + 22.0, row.rect[2] * 0.7, 16.0];
            spawn_label(
                world,
                entity,
                "delta",
                delta_rect,
                row.rect,
                &row.delta,
                ink,
                NUMBER_FAMILY,
                14.0,
            );
        }
        let _track = spawn_node(
            world,
            Some(entity),
            "track",
            row.track,
            row.rect,
            Some(hex("#212a37")),
            None,
            None,
            false,
        );
        if !row.hint_low.is_empty() {
            let hint_rect = [
                row.rect[0] + 8.0,
                row.track[1] + row.track[3] + 2.0,
                row.rect[2] * 0.45,
                16.0,
            ];
            spawn_label(
                world,
                entity,
                "hint.low",
                hint_rect,
                row.rect,
                &row.hint_low,
                hint,
                LABEL_FAMILY,
                14.0,
            );
        }
        if !row.hint_high.is_empty() {
            let hint_rect = [
                row.rect[0] + row.rect[2] * 0.5,
                row.track[1] + row.track[3] + 2.0,
                row.rect[2] * 0.45,
                16.0,
            ];
            spawn_label(
                world,
                entity,
                "hint.high",
                hint_rect,
                row.rect,
                &row.hint_high,
                hint,
                LABEL_FAMILY,
                14.0,
            );
        }
    }
    for hit in frame.hits.iter().filter(|hit| hit.kind == TuneHitKind::Footer) {
        spawn_control(
            world,
            panel,
            frame,
            hit,
            A11yRole::Button,
            hex("#212a37"),
            hex("#e8edf4"),
            &mut chain,
        );
    }
    spawn_label(
        world,
        panel,
        "tune.panel.help",
        frame.help_rect,
        frame.panel_rect,
        &frame.help,
        hex("#8b95a6"),
        LABEL_FAMILY,
        14.0,
    );
    link_focus(world, &chain);
    root
}

fn spawn_control(
    world: &mut World,
    parent: Entity,
    frame: &TunePanelFrame,
    hit: &TuneHit,
    role: A11yRole,
    fill: UiColor,
    ink: UiColor,
    chain: &mut Vec<Entity>,
) {
    let name = format!("tune.{}.{}", hit_kind_name(hit.kind), hit.id);
    let entity = spawn_node(
        world,
        Some(parent),
        &name,
        hit.rect,
        frame.panel_rect,
        Some(fill),
        None,
        Some((role, hit.label.as_str())),
        true,
    );
    chain.push(entity);
    spawn_label(
        world,
        entity,
        "text",
        inset_text(hit.rect),
        hit.rect,
        &hit.label,
        ink,
        LABEL_FAMILY,
        16.0,
    );
}

fn hit_kind_name(kind: TuneHitKind) -> &'static str {
    match kind {
        TuneHitKind::Preset => "preset",
        TuneHitKind::Quick => "quick",
        TuneHitKind::Tab => "tab",
        TuneHitKind::Row => "row",
        TuneHitKind::Track => "track",
        TuneHitKind::Footer => "footer",
    }
}

fn inset_text(rect: [f32; 4]) -> [f32; 4] {
    let height = 20.0_f32.min(rect[3] - 4.0).max(8.0);
    [
        rect[0] + 8.0,
        rect[1] + (rect[3] - height) * 0.5,
        (rect[2] - 16.0).max(8.0),
        height,
    ]
}

fn spawn_label(
    world: &mut World,
    parent: Entity,
    name: &str,
    rect: [f32; 4],
    parent_rect: [f32; 4],
    text: &str,
    color: UiColor,
    family: &str,
    font_px: f32,
) {
    if text.is_empty() || rect[2] < 1.0 || rect[3] < 1.0 {
        return;
    }
    let entity = spawn_node(
        world,
        Some(parent),
        name,
        rect,
        parent_rect,
        None,
        None,
        None,
        false,
    );
    world
        .entity_mut(entity)
        .insert(Text::new(text).with_style(TextStyle {
            font_px,
            color,
            family: Some(family.to_owned()),
            ..Default::default()
        }));
}

fn spawn_node(
    world: &mut World,
    parent: Option<Entity>,
    name: &str,
    rect: [f32; 4],
    parent_rect: [f32; 4],
    fill: Option<UiColor>,
    border: Option<UiColor>,
    role: Option<(A11yRole, &str)>,
    focus: bool,
) -> Entity {
    let local_x = rect[0] - parent_rect[0];
    let local_y = rect[1] - parent_rect[1];
    let style = Style {
        position: PositionType::Absolute,
        inset: Edges {
            left: Dimension::Points(local_x),
            top: Dimension::Points(local_y),
            ..Default::default()
        },
        size: [
            Dimension::Points(rect[2].max(1.0)),
            Dimension::Points(rect[3].max(1.0)),
        ],
        ..Default::default()
    };
    let computed = ComputedNode {
        rect,
        clip_rect: NO_CLIP,
        scale: 1.0,
        paint_order: 1,
        ..Default::default()
    };
    let mut entity = world.spawn((UiNode, NodeName(name.to_owned()), NodeStyle(style), computed));
    if parent.is_none() {
        // The frame's rects are window px already.
        entity.insert(UiRoot {
            scale_mode: ScaleMode::ConstantPixelSize,
            ..Default::default()
        });
    }
    if let Some(parent) = parent {
        entity.insert(ChildOf(parent));
    }
    if let Some(fill) = fill {
        entity.insert(Background {
            kind: BackgroundKind::Color(fill),
        });
    }
    if let Some(color) = border {
        entity.insert(Border {
            color,
            widths: [2.0, 2.0, 2.0, 2.0],
            radius: [0.0; 4],
        });
    }
    if let Some((role, label)) = role {
        entity.insert(Accessible::default().with_role(role).with_label(label));
    }
    if focus {
        entity.insert((
            Focusable {
                nav: NavLinks::default(),
            },
            Interactable { pick_through: false },
            Themed {
                focus_ring: Some(hex("#3d9df0")),
                focus_ring_width: Some(2.0),
                focus_ring_offset: Some(2.0),
                ..Default::default()
            },
        ));
    }
    entity.id()
}

fn link_focus(world: &mut World, chain: &[Entity]) {
    for (index, entity) in chain.iter().enumerate() {
        let up = if index == 0 { None } else { Some(chain[index - 1]) };
        let down = chain.get(index + 1).copied();
        if let Some(mut focusable) = world.get_mut::<Focusable>(*entity) {
            focusable.nav.up = up;
            focusable.nav.down = down;
        }
    }
    if world.get_resource::<FocusState>().is_none() {
        world.init_resource::<FocusState>();
    }
    if let Some(mut state) = world.get_resource_mut::<FocusState>() {
        state.focused = chain.first().copied();
    }
}

fn hex(text: &str) -> UiColor {
    UiColor::from_hex(text).unwrap_or(UiColor::WHITE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a11y_audit::{AuditOptions, AuditRule, AuditSeverity, audit_ui};
    use regia_input::{InputSource, Stick};
    use regia_tune::SHIPPED_BASELINE_NAME;

    fn clock() -> u64 {
        0
    }

    fn sample_set() -> TuneSet {
        let mut set = TuneSet::with_live_edit(true);
        set.set_clock(clock);
        let add = |set: &mut TuneSet, id: &str, group: &str| {
            set.register_f32(
                DialSpec::new(id, group, DialKind::F32).range(0.0, 1.0).step(0.1),
                0.0,
            )
            .expect("register");
        };
        add(&mut set, "hover.lift", "HOVER");
        add(&mut set, "hover.boom", "HOVER");
        add(&mut set, "pilot.yaw", "PILOT");
        add(&mut set, "cam.fov", "CAM");
        add(&mut set, "ctrl.gain", "CTRL");
        add(&mut set, "gun.spread", "GUN");
        set.register_f32(
            DialSpec::new("gun.speed", "GUN", DialKind::F32)
                .label("Bullet speed")
                .range(0.0, 2000.0)
                .step(10.0)
                .unit("m/s")
                .hints("slow", "fast"),
            100.0,
        )
        .expect("speed");
        add(&mut set, "impact.kick", "IMPACT");
        add(&mut set, "ai.range", "AI");
        set.register_bool(
            DialSpec::new("gun.safety", "GUN", DialKind::Bool)
                .label("Safety")
                .quick(),
            false,
        )
        .expect("safety");
        set.set_context("HOLDING sidearm 1 of 4").expect("context");
        set
    }

    fn hold(button: GamepadButton) -> TuneInput {
        TuneInput {
            pad_down: vec![button],
            ..Default::default()
        }
    }

    fn press(button: GamepadButton) -> TuneInput {
        TuneInput {
            pad_down: vec![button],
            pad_pressed: vec![button],
            ..Default::default()
        }
    }

    fn drive_at(
        set: &mut TuneSet,
        panel: &mut TunePanel,
        config: &TunePanelConfig,
        input: &TuneInput,
    ) -> DriveOutcome {
        let mut device = panel.hint_device;
        drive(set, panel, config, input, [1280.0, 720.0], &mut device)
    }

    #[test]
    fn a_short_tap_does_not_open_and_eighteen_frames_do() {
        let mut set = sample_set();
        let mut panel = TunePanel::default();
        let config = TunePanelConfig {
            open_gamepad_hold: Some(TunePanelGamepadHold::DPAD_DOWN),
            ..Default::default()
        };
        let down = hold(GamepadButton::DPadDown);
        for _ in 0..17 {
            let outcome = drive_at(&mut set, &mut panel, &config, &down);
            assert!(!panel.open);
            assert!(!outcome.gate.active);
        }
        assert_eq!(panel.open_hold, 17);
        drive_at(&mut set, &mut panel, &config, &down);
        assert!(panel.open);
        assert_eq!(panel.tab, "HOVER");
        assert_eq!(panel.selected, "hover.lift");
        drive_at(&mut set, &mut panel, &config, &down);
        assert_eq!(panel.selected, "hover.boom");
    }

    #[test]
    fn arrow_steps_shift_by_ten_and_a_hold_speeds_up() {
        let mut set = sample_set();
        let mut panel = TunePanel {
            open: true,
            tab: "GUN".to_owned(),
            selected: "gun.speed".to_owned(),
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        let mut right = TuneInput {
            pad_down: vec![GamepadButton::DPadRight],
            ..Default::default()
        };
        drive_at(&mut set, &mut panel, &config, &right);
        assert_eq!(set.shown("gun.speed"), Some(TuneValue::F32(110.0)));
        for _ in 0..11 {
            drive_at(&mut set, &mut panel, &config, &right);
        }
        assert_eq!(set.shown("gun.speed"), Some(TuneValue::F32(110.0)));
        drive_at(&mut set, &mut panel, &config, &right);
        assert_eq!(set.shown("gun.speed"), Some(TuneValue::F32(120.0)));
        right.pad_down.clear();
        drive_at(&mut set, &mut panel, &config, &right);
        let shifted = TuneInput {
            keys_down: vec!["ArrowRight".to_owned()],
            shift: true,
            ..Default::default()
        };
        drive_at(&mut set, &mut panel, &config, &shifted);
        assert_eq!(set.shown("gun.speed"), Some(TuneValue::F32(220.0)));
    }

    #[test]
    fn shoulders_follow_the_default_order_and_wrap() {
        let mut set = sample_set();
        let mut panel = TunePanel {
            open: true,
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        settle(&set, &mut panel, &config);
        let mut seen = vec![panel.tab.clone()];
        let next = press(GamepadButton::RightShoulder);
        for _ in 0..7 {
            drive_at(&mut set, &mut panel, &config, &next);
            seen.push(panel.tab.clone());
        }
        assert_eq!(
            seen,
            ["HOVER", "PILOT", "CAM", "CTRL", "GUN", "IMPACT", "AI", "HOVER"]
        );
    }

    #[test]
    fn stick_click_resets_the_shown_value_and_leaves_the_live_value() {
        let mut set = sample_set();
        set.set("gun.speed", TuneValue::F32(400.0), TuneSource::Panel)
            .expect("queue");
        set.apply_pending(1);
        set.set("gun.speed", TuneValue::F32(500.0), TuneSource::Panel)
            .expect("queue again");
        let mut panel = TunePanel {
            open: true,
            tab: "GUN".to_owned(),
            selected: "gun.speed".to_owned(),
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        drive_at(&mut set, &mut panel, &config, &press(GamepadButton::RightStick));
        assert_eq!(set.shown("gun.speed"), Some(TuneValue::F32(100.0)));
        assert_eq!(set.get("gun.speed"), Some(TuneValue::F32(400.0)));
    }

    #[test]
    fn east_closes_and_f8_toggles() {
        let mut set = sample_set();
        let mut panel = TunePanel {
            open: true,
            tab: "HOVER".to_owned(),
            selected: "hover.lift".to_owned(),
            ..Default::default()
        };
        let config = TunePanelConfig {
            open_key: Some(KeyCode::new("F8")),
            ..Default::default()
        };
        let outcome = drive_at(&mut set, &mut panel, &config, &press(GamepadButton::East));
        assert!(!panel.open);
        assert!(outcome.gate.active);
        assert!(
            outcome
                .gate
                .hides("Menu", &InputSource::gamepad_button(GamepadButton::East))
        );
        let open = TuneInput {
            keys_pressed: vec!["F8".to_owned()],
            any_key_pressed: true,
            ..Default::default()
        };
        drive_at(&mut set, &mut panel, &config, &open);
        assert!(panel.open);
        drive_at(&mut set, &mut panel, &config, &open);
        assert!(!panel.open);
    }

    #[test]
    fn compare_queues_shipped_and_release_restores_without_a_commit() {
        let mut set = sample_set();
        set.set("gun.speed", TuneValue::F32(400.0), TuneSource::Panel)
            .expect("queue");
        let mut panel = TunePanel {
            open: true,
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        let held = TuneInput {
            pad_down: vec![GamepadButton::LeftTrigger, GamepadButton::North],
            ..Default::default()
        };
        drive_at(&mut set, &mut panel, &config, &held);
        assert!(panel.compare_held);
        assert_eq!(set.shown("gun.speed"), Some(TuneValue::F32(100.0)));
        assert_eq!(set.get("gun.speed"), Some(TuneValue::F32(100.0)));
        drive_at(&mut set, &mut panel, &config, &TuneInput::default());
        assert!(!panel.compare_held);
        assert_eq!(set.shown("gun.speed"), Some(TuneValue::F32(400.0)));
        assert_eq!(set.get("gun.speed"), Some(TuneValue::F32(100.0)));
    }

    #[test]
    fn compare_does_not_start_when_live_editing_is_off() {
        let mut set = TuneSet::with_live_edit(false);
        set.register_f32(DialSpec::new("gun.speed", "GUN", DialKind::F32), 1.0)
            .expect("register");
        let mut panel = TunePanel {
            open: true,
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        let held = TuneInput {
            pad_down: vec![GamepadButton::LeftTrigger, GamepadButton::North],
            ..Default::default()
        };
        drive_at(&mut set, &mut panel, &config, &held);
        assert!(!panel.compare_held);
    }

    #[test]
    fn the_tuned_badge_follows_the_committed_value() {
        let mut set = sample_set();
        set.set("gun.speed", TuneValue::F32(400.0), TuneSource::Panel)
            .expect("queue");
        let mut panel = TunePanel {
            open: true,
            tab: "GUN".to_owned(),
            selected: "gun.speed".to_owned(),
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        let before = layout_frame(&set, &mut panel, &config, [1920.0, 1080.0]);
        assert!(!before.tuned);
        assert!(before.tuned_rect.is_none());
        set.apply_pending(2);
        let after = layout_frame(&set, &mut panel, &config, [1920.0, 1080.0]);
        assert!(after.tuned);
        assert!(after.tuned_rect.is_some());
        let state = panel_state_value(&set, &panel, &config);
        assert_eq!(state.get("tuned").and_then(|value| value.as_bool()), Some(true));
    }

    #[test]
    fn save_as_shipped_is_hidden_when_the_baseline_is_pinned() {
        let mut set = sample_set();
        set.set_allow_save_as_shipped(false);
        let mut panel = TunePanel {
            open: true,
            ..Default::default()
        };
        let config = TunePanelConfig {
            patch_path: "patch.tune.ron".to_owned(),
            shipped_path: "shipped.tune.ron".to_owned(),
            ..Default::default()
        };
        let frame = layout_frame(&set, &mut panel, &config, [1280.0, 720.0]);
        let labels: Vec<&str> = frame.hits.iter().map(|hit| hit.label.as_str()).collect();
        assert!(labels.contains(&"Save patch"));
        assert!(!labels.contains(&"Save as shipped"));
        set.set_allow_save_as_shipped(true);
        let frame = layout_frame(&set, &mut panel, &config, [1280.0, 720.0]);
        assert!(frame.hits.iter().any(|hit| hit.label == "Save as shipped"));
    }

    #[test]
    fn presets_are_baseline_then_game_then_user() {
        let mut set = sample_set();
        let text = "(\n    format: \"regia-tune\",\n    version: 1,\n    dials: [\n        (id: \"gun.speed\", value: 100),\n    ],\n    presets: [\n        (\n            name: \"arcade\",\n            kind: \"game\",\n            note: \"snappier\",\n            values: [\n                (id: \"gun.speed\", value: 200),\n            ],\n        ),\n    ],\n)\n";
        set.load_shipped_str(text).expect("load");
        set.save_user_preset("mine", "", false).expect("user preset");
        let names: Vec<String> = set.presets().into_iter().map(|preset| preset.name).collect();
        assert_eq!(names, [SHIPPED_BASELINE_NAME, "arcade", "mine"]);
        let mut panel = TunePanel {
            open: true,
            ..Default::default()
        };
        let frame = layout_frame(&set, &mut panel, &TunePanelConfig::default(), [1280.0, 720.0]);
        let shown: Vec<&str> = frame
            .hits
            .iter()
            .filter(|hit| hit.kind == TuneHitKind::Preset)
            .map(|hit| hit.label.as_str())
            .collect();
        assert_eq!(shown, [SHIPPED_BASELINE_NAME, "arcade", "mine"]);
    }

    #[test]
    fn a_quick_toggle_and_a_drag_and_a_wheel_step_queue() {
        let mut set = sample_set();
        let mut panel = TunePanel {
            open: true,
            tab: "GUN".to_owned(),
            selected: "gun.speed".to_owned(),
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        let frame = layout_frame(&set, &mut panel, &config, [1280.0, 720.0]);
        let quick = frame
            .hits
            .iter()
            .find(|hit| hit.kind == TuneHitKind::Quick)
            .expect("quick");
        let click = TuneInput {
            pointer: [quick.rect[0] + 4.0, quick.rect[1] + 4.0],
            primary_pressed: true,
            primary_down: true,
            ..Default::default()
        };
        drive_at(&mut set, &mut panel, &config, &click);
        assert_eq!(set.shown("gun.safety"), Some(TuneValue::Bool(true)));
        let frame = layout_frame(&set, &mut panel, &config, [1280.0, 720.0]);
        let row = frame.rows.iter().find(|row| row.id == "gun.speed").expect("row");
        let drag = TuneInput {
            pointer: [row.track[0] + row.track[2] - 1.0, row.track[1] + 1.0],
            primary_pressed: true,
            primary_down: true,
            ..Default::default()
        };
        drive_at(&mut set, &mut panel, &config, &drag);
        let shown = set
            .shown("gun.speed")
            .and_then(|value| value.as_f32())
            .expect("speed");
        assert!(shown > 1000.0, "{shown}");
        let wheel = TuneInput {
            pointer: [frame.panel_rect[0] + 8.0, frame.panel_rect[1] + 8.0],
            wheel_y: -1.0,
            ..Default::default()
        };
        let before = shown;
        drive_at(&mut set, &mut panel, &config, &wheel);
        let after = set
            .shown("gun.speed")
            .and_then(|value| value.as_f32())
            .expect("speed");
        assert!(after < before, "wheel down from {before} stayed at {after}");
    }

    #[test]
    fn pass_through_hides_the_dpad_and_keeps_the_sticks() {
        let mut set = sample_set();
        let mut panel = TunePanel {
            open: true,
            pass_through: true,
            ..Default::default()
        };
        let config = TunePanelConfig {
            open_key: Some(KeyCode::new("F8")),
            ..Default::default()
        };
        let outcome = drive_at(&mut set, &mut panel, &config, &hold(GamepadButton::DPadDown));
        assert!(!outcome.gate.hide_sticks);
        assert!(
            outcome
                .gate
                .hides("Menu", &InputSource::gamepad_button(GamepadButton::DPadDown))
        );
        assert!(
            !outcome
                .gate
                .hides("Menu", &InputSource::gamepad_stick(Stick::Left))
        );
        assert!(!outcome.gate.hides("Gameplay", &InputSource::key("ShiftLeft")));
        assert!(outcome.gate.hides("Menu", &InputSource::key("F8")));
    }

    #[test]
    fn the_column_stays_inside_720p_and_a_phone_starts_at_the_left_edge() {
        let mut set = sample_set();
        set.set("gun.speed", TuneValue::F32(400.0), TuneSource::Panel)
            .expect("queue");
        let mut panel = TunePanel {
            open: true,
            tab: "GUN".to_owned(),
            selected: "gun.speed".to_owned(),
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        let deck = layout_frame(&set, &mut panel, &config, [1280.0, 720.0]);
        assert!(deck.panel_rect[0] >= 0.0);
        assert!(deck.panel_rect[0] + deck.panel_rect[2] <= 1280.0);
        assert!(deck.panel_rect[3] <= 720.0);
        for hit in &deck.hits {
            assert!(hit.rect[0] >= deck.panel_rect[0]);
            assert!(hit.rect[0] + hit.rect[2] <= deck.panel_rect[0] + deck.panel_rect[2] + 0.5);
            assert!(hit.rect[1] + hit.rect[3] <= 720.5);
        }
        let phone = layout_frame(&set, &mut panel, &config, [500.0, 900.0]);
        assert_eq!(phone.panel_rect[0], 0.0);
        assert_eq!(phone.panel_rect[2], 500.0);
    }

    #[test]
    fn the_raster_paints_a_changed_row_in_the_accent_and_a_shipped_tick() {
        let mut set = sample_set();
        set.set("gun.speed", TuneValue::F32(400.0), TuneSource::Panel)
            .expect("queue");
        let mut panel = TunePanel {
            open: true,
            tab: "GUN".to_owned(),
            selected: "gun.speed".to_owned(),
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        let wide = [1920.0, 1080.0];
        let frame = layout_frame(&set, &mut panel, &config, wide);
        let pixels = raster_rgba(&set, &panel, &config, wide);
        let row = frame.rows.iter().find(|row| row.id == "gun.speed").expect("row");
        assert!(row.changed);
        assert!(sample(&pixels, 1920, row.rect[0] + 12.0, row.rect[1] + 8.0) == PRIMARY);
        let tick_x = row.track[0] + row.track[2] * row.shipped_norm;
        let tick = sample(&pixels, 1920, tick_x + 0.5, row.track[1] + 4.0);
        assert_eq!(tick, TEXT);
        assert!(frame.panel_rect[0] > 1400.0);
        let deck = raster_rgba(&set, &panel, &config, [1280.0, 720.0]);
        assert!(deck.chunks(4).any(|pixel| pixel == PRIMARY));
        assert!(deck.len() == 1280 * 720 * 4);
        if let Ok(dir) = std::env::var("TUNE_PANEL_SHOTS") {
            save_shot(&dir, "tune_panel_1080.png", 1920, 1080, &pixels);
            save_shot(&dir, "tune_panel_720.png", 1280, 720, &deck);
        }
    }

    #[test]
    fn the_spawned_tree_has_no_accessibility_errors() {
        let mut set = sample_set();
        set.set("gun.speed", TuneValue::F32(400.0), TuneSource::Panel)
            .expect("queue");
        let mut panel = TunePanel {
            open: true,
            tab: "GUN".to_owned(),
            selected: "gun.speed".to_owned(),
            ..Default::default()
        };
        let config = TunePanelConfig::default();
        let frame = layout_frame(&set, &mut panel, &config, [1280.0, 720.0]);
        let mut world = World::new();
        world.init_resource::<FocusState>();
        spawn_tree(&mut world, &frame, None);
        let report = audit_ui(
            &mut world,
            &AuditOptions {
                rules: vec![
                    AuditRule::UnnamedInteractive,
                    AuditRule::TextContrast,
                    AuditRule::NontextContrast,
                    AuditRule::TargetSize,
                    AuditRule::FocusUnreachable,
                    AuditRule::NoFocusIndicator,
                ],
                min_target_px: Some(44.0),
                ..Default::default()
            },
        );
        let errors: Vec<_> = report
            .findings
            .iter()
            .filter(|finding| finding.severity == AuditSeverity::Error)
            .collect();
        assert!(errors.is_empty(), "{}", report.to_lines());
    }

    #[test]
    fn default_config_ignores_f8_and_a_dpad_hold() {
        let mut set = sample_set();
        let mut panel = TunePanel::default();
        let config = TunePanelConfig::default();
        assert!(config.open_key.is_none());
        assert!(config.open_gamepad_hold.is_none());
        let f8 = TuneInput {
            keys_pressed: vec!["F8".to_owned()],
            any_key_pressed: true,
            ..Default::default()
        };
        let outcome = drive_at(&mut set, &mut panel, &config, &f8);
        assert!(!panel.is_open());
        assert!(!outcome.gate.active);
        assert!(!outcome.gate.hides("Gameplay", &InputSource::key("F8")));
        let down = hold(GamepadButton::DPadDown);
        for _ in 0..OPEN_HOLD_FRAMES {
            let outcome = drive_at(&mut set, &mut panel, &config, &down);
            assert!(!panel.is_open());
            assert!(!outcome.gate.active);
        }
        assert_eq!(panel.open_hold, 0);
    }

    #[test]
    fn toggle_from_code_opens_then_panel_state_reports_closed() {
        let mut set = sample_set();
        let mut panel = TunePanel::default();
        let config = TunePanelConfig::default();
        assert!(!panel.is_open());
        panel.toggle(&mut set, &config);
        assert!(panel.is_open());
        let opened = panel_state_value(&set, &panel, &config);
        assert_eq!(opened.get("open").and_then(|value| value.as_bool()), Some(true));
        panel.toggle(&mut set, &config);
        assert!(!panel.is_open());
        let closed = panel_state_value(&set, &panel, &config);
        assert_eq!(closed.get("open").and_then(|value| value.as_bool()), Some(false));
    }

    #[test]
    fn panel_state_reports_closed_until_the_panel_opens() {
        let set = sample_set();
        let panel = TunePanel::default();
        let config = TunePanelConfig::default();
        let state = panel_state_value(&set, &panel, &config);
        assert_eq!(state.get("open").and_then(|value| value.as_bool()), Some(false));
        assert_eq!(
            state.get("compare_held").and_then(|value| value.as_bool()),
            Some(false)
        );
    }

    #[test]
    fn impact_and_ai_tabs_list_their_rows() {
        let set = sample_set();
        let config = TunePanelConfig::default();
        let mut impact = TunePanel {
            open: true,
            tab: "IMPACT".to_owned(),
            ..Default::default()
        };
        let frame = layout_frame(&set, &mut impact, &config, [1280.0, 720.0]);
        assert!(frame.rows.iter().any(|row| row.id == "impact.kick"));
        let mut ai = TunePanel {
            open: true,
            tab: "AI".to_owned(),
            ..Default::default()
        };
        let frame = layout_frame(&set, &mut ai, &config, [1280.0, 720.0]);
        assert!(frame.rows.iter().any(|row| row.id == "ai.range"));
    }

    fn sample(pixels: &[u8], width: u32, x: f32, y: f32) -> [u8; 4] {
        let x = x.floor().max(0.0) as usize;
        let y = y.floor().max(0.0) as usize;
        let index = (y * width as usize + x) * 4;
        let pixel = pixels.get(index..index + 4).unwrap_or(&[0, 0, 0, 0]);
        [pixel[0], pixel[1], pixel[2], pixel[3]]
    }

    fn save_shot(dir: &str, name: &str, width: u32, height: u32, pixels: &[u8]) {
        let image = image::RgbaImage::from_raw(width, height, pixels.to_vec()).expect("rgba");
        let path = std::path::Path::new(dir).join(name);
        image.save(&path).expect("shot");
    }

    /// The frame is laid out and hit-tested in window px: the drawn tree must not scale it again.
    #[test]
    fn the_drawn_panel_covers_the_rect_the_pointer_is_tested_against() {
        for window in [[1280.0, 720.0], [1920.0, 1080.0], [3840.0, 2160.0]] {
            let set = sample_set();
            let mut panel = TunePanel {
                open: true,
                ..Default::default()
            };
            let frame = layout_frame(&set, &mut panel, &TunePanelConfig::default(), window);
            let mut app = App::new();
            app.add_plugins(crate::UiPlugin::code_only());
            app.add_message::<regia_platform::WindowResized>()
                .add_message::<regia_platform::WindowScaleFactorChanged>()
                .add_message::<regia_platform::CursorMoved>()
                .add_message::<regia_platform::MouseButtonInput>()
                .add_message::<regia_platform::TouchInput>()
                .add_message::<regia_platform::MouseWheel>()
                .add_message::<regia_platform::KeyboardInput>()
                .add_message::<regia_platform::ImeEvent>();
            app.world_mut().resource_mut::<UiScales>().window_size = window;
            spawn_tree(app.world_mut(), &frame, None);
            app.update();
            app.update();
            let mut nodes = app.world_mut().query::<(&NodeName, &ComputedNode)>();
            let drawn = nodes
                .iter(app.world())
                .find(|(name, _)| name.0 == "tune.panel.column")
                .map(|(_, computed)| computed.rect)
                .expect("the column");
            for (drawn, wanted) in drawn.iter().zip(frame.panel_rect) {
                assert!((drawn - wanted).abs() <= 1.0, "{window:?}: {drawn} for {wanted}");
            }
        }
    }

    #[test]
    fn a_new_preset_or_tab_order_paints_the_panel_again() {
        let mut set = sample_set();
        let panel = TunePanel::default();
        let mut config = TunePanelConfig::default();
        let key = |set: &TuneSet, config: &TunePanelConfig| paint_key(set, &panel, config, [1280.0, 720.0]);
        let first = key(&set, &config);
        set.save_user_preset("mine", "", false).expect("saved");
        let named = key(&set, &config);
        assert_ne!(first, named, "a preset button was added");
        config.tab_order = vec!["ZOOM".to_owned()];
        assert_ne!(named, key(&set, &config), "the tabs moved");
        assert_eq!(key(&set, &config), key(&set, &config));
    }
}
