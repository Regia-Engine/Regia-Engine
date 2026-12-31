// SPDX-License-Identifier: MPL-2.0
//! The editor's notification center: one place every panel posts its messages to (LAY-03).
//!
//! A [`Notifications`] resource lives on the editor `World` for the whole session, so its history
//! lasts until the editor restarts. Panels post through it instead of drawing their own status
//! text:
//!
//! - [`Notifications::post`] adds a notification at a [`NotificationLevel`] (info, warning or
//!   error) under a `source` (the panel's id). A post with the same level, source and text as one
//!   already in the history merges into it: its `count` goes up, it moves to the top and its toast
//!   shows again.
//! - [`Notifications::update`] replaces a notification's text, [`Notifications::set_progress`]
//!   gives it a progress bar (a progress toast stays until the progress is cleared) and
//!   [`Notifications::add_action`] gives it a button. A click on the button (or
//!   `editor.notifications_action`) queues the action; the poster reads it with
//!   [`Notifications::take_triggered`].
//! - [`Notifications::dismiss`] closes a toast and keeps the history row;
//!   [`Notifications::clear`] empties the history.
//! - [`Notifications::history`] lists the notifications, newest first.
//!
//! Each post shows as a toast at the bottom right, above the status bar. Toasts stack (at most
//! [`TOAST_STACK`] show at once), time out by level, pause while the pointer is over them and have
//! Copy and Dismiss buttons. The status bar's Notifications button shows the unread count in the
//! color of the worst unread level and opens the history window, which can silence toasts (the
//! history still records every post) and clear the history.
//!
//! Panels that keep a status string of their own (`toast` fields the agent methods also report)
//! are mirrored into the center by [`adopt_panel_toasts`]: a new non-empty text posts once.
//!
//! Agent methods: `editor.notifications` lists them; `editor.notifications_post`,
//! `editor.notifications_update`, `editor.notifications_dismiss`, `editor.notifications_silence`
//! and `editor.notifications_action` do what the toast and history controls do
//! (`book/agents/editor-notifications.md`).

use std::collections::{HashMap, VecDeque};

use regia_agent::protocol::{NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::agent_parity as parity;
use crate::viewport_agent::Handler;

/// The most notifications the history keeps; posting past it drops the oldest.
pub const HISTORY_CAP: usize = 500;
/// The most toasts shown at once; older visible toasts wait below the stack.
pub const TOAST_STACK: usize = 5;
/// The longest step one [`Notifications::tick`] takes, so a stalled frame does not expire every
/// toast at once.
const MAX_TICK_SECONDS: f32 = 0.25;
/// The longest text a notification keeps, in bytes (longer text is cut at a char boundary).
const MAX_TEXT_BYTES: usize = 4096;
/// The source of a notification that names none.
pub const DEFAULT_SOURCE: &str = "editor";

/// How serious a notification is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum NotificationLevel {
    /// Something finished or changed.
    #[default]
    Info,
    /// Something needs a look but nothing failed.
    Warning,
    /// Something failed.
    Error,
}

impl NotificationLevel {
    /// The level's agent name: `info`, `warning` or `error`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }

    /// The level an agent name names.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "info" => Some(Self::Info),
            "warning" => Some(Self::Warning),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    /// How long the level's toast shows before it times out, in seconds.
    #[must_use]
    pub fn toast_seconds(self) -> f32 {
        match self {
            Self::Info => 4.0,
            Self::Warning => 6.0,
            Self::Error => 10.0,
        }
    }

    /// The level a status line of a panel that does not state one implies: error words make it
    /// an error, warning words a warning, anything else info.
    #[must_use]
    pub fn infer(text: &str) -> Self {
        let lower = text.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
        if has(&[
            "error",
            "failed",
            "fail:",
            "cannot",
            "can't",
            "could not",
            "invalid",
        ]) {
            Self::Error
        } else if has(&["warning", "warn:"]) {
            Self::Warning
        } else {
            Self::Info
        }
    }

    /// The level's name in the editor's language.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::Info => tr!("ed-notifications-level-info", "Info"),
            Self::Warning => tr!("ed-notifications-level-warning", "Warning"),
            Self::Error => tr!("ed-notifications-level-error", "Error"),
        }
    }

    /// The level's theme color (the log level accents).
    #[must_use]
    pub fn color(self, tokens: &crate::theme::ThemeTokens) -> egui::Color32 {
        match self {
            Self::Info => tokens.accents.log_info,
            Self::Warning => tokens.accents.log_warn,
            Self::Error => tokens.accents.log_error,
        }
    }
}

/// A notification's id, unique for the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NotificationId(pub u64);

/// A button on a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationAction {
    /// The id the poster reads back from [`Notifications::take_triggered`].
    pub id: String,
    /// The button's text (already in the editor's language).
    pub label: String,
}

/// An action a click (or `editor.notifications_action`) triggered, waiting for its poster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggeredAction {
    /// The notification the button is on.
    pub notification: NotificationId,
    /// The notification's source.
    pub source: String,
    /// The action's id.
    pub action: String,
}

/// One notification.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    /// The id.
    pub id: NotificationId,
    /// How serious it is.
    pub level: NotificationLevel,
    /// Who posted it (a panel id such as `material_editor`).
    pub source: String,
    /// The message.
    pub text: String,
    /// How many times the same message was posted (1 for one post).
    pub count: u32,
    /// Progress from 0 to 1 while the work it reports runs.
    pub progress: Option<f32>,
    /// The buttons on it.
    pub actions: Vec<NotificationAction>,
    toast_left: f32,
    toast: bool,
    read: bool,
}

impl Notification {
    /// Whether its toast is showing (or waiting below the stack).
    #[must_use]
    pub fn toast(&self) -> bool {
        self.toast
    }

    /// Whether the history window was opened since it was last posted.
    #[must_use]
    pub fn read(&self) -> bool {
        self.read
    }

    /// Seconds left before its toast times out.
    #[must_use]
    pub fn toast_seconds_left(&self) -> f32 {
        self.toast_left
    }
}

/// The notification center (see the module docs).
#[derive(Resource, Debug, Default)]
pub struct Notifications {
    /// Oldest first.
    entries: VecDeque<Notification>,
    next_id: u64,
    silenced: bool,
    hovered: Option<NotificationId>,
    triggered: Vec<TriggeredAction>,
    /// The last text [`Notifications::adopt`] posted per source.
    adopted: HashMap<String, String>,
    /// Whether the history window is open.
    pub history_open: bool,
    last_frame: Option<u64>,
    /// The live asset reload results already looked at (reloads + errors).
    asset_watch_seen: u64,
    /// The last `(launch_id, reloads + failed)` posted for launched-game code reloads.
    launch_code_reload_seen: Option<(u32, u64)>,
    /// The last `CodeReloadStatus::report_serial` posted for in-editor hot reloads.
    code_reload_seen: Option<u64>,
}

impl Notifications {
    /// Posts `text` at `level` from `source` and answers its id. The same level, source and text
    /// as a notification in the history merges into it (count + 1, moved to the top, toast shown
    /// again, unread).
    pub fn post(&mut self, level: NotificationLevel, source: &str, text: &str) -> NotificationId {
        let text = bounded(text);
        let source = if source.is_empty() { DEFAULT_SOURCE } else { source };
        let silenced = self.silenced;
        if let Some(index) = self
            .entries
            .iter()
            .rposition(|n| n.level == level && n.source == source && n.text == text)
            && let Some(mut entry) = self.entries.remove(index)
        {
            entry.count = entry.count.saturating_add(1);
            entry.toast = !silenced;
            entry.toast_left = level.toast_seconds();
            entry.read = false;
            let id = entry.id;
            self.entries.push_back(entry);
            return id;
        }
        self.post_separate(level, source, &text)
    }

    /// Posts a separate notice when identical text represents distinct actions or connections.
    pub(crate) fn post_separate(
        &mut self,
        level: NotificationLevel,
        source: &str,
        text: &str,
    ) -> NotificationId {
        let text = bounded(text);
        let source = if source.is_empty() { DEFAULT_SOURCE } else { source };
        let silenced = self.silenced;
        self.next_id += 1;
        let id = NotificationId(self.next_id);
        self.entries.push_back(Notification {
            id,
            level,
            source: source.to_string(),
            text,
            count: 1,
            progress: None,
            actions: Vec::new(),
            toast_left: level.toast_seconds(),
            toast: !silenced,
            read: false,
        });
        while self.entries.len() > HISTORY_CAP {
            self.entries.pop_front();
        }
        id
    }

    /// Posts an info notification.
    pub fn info(&mut self, source: &str, text: &str) -> NotificationId {
        self.post(NotificationLevel::Info, source, text)
    }

    /// Posts a warning.
    pub fn warning(&mut self, source: &str, text: &str) -> NotificationId {
        self.post(NotificationLevel::Warning, source, text)
    }

    /// Posts an error.
    pub fn error(&mut self, source: &str, text: &str) -> NotificationId {
        self.post(NotificationLevel::Error, source, text)
    }

    /// The notification `id`, while the history holds it.
    #[must_use]
    pub fn get(&self, id: NotificationId) -> Option<&Notification> {
        self.entries.iter().find(|n| n.id == id)
    }

    fn get_mut(&mut self, id: NotificationId) -> Option<&mut Notification> {
        self.entries.iter_mut().find(|n| n.id == id)
    }

    /// Replaces the text of `id`; false when the history no longer holds it.
    pub fn update(&mut self, id: NotificationId, text: &str) -> bool {
        let text = bounded(text);
        self.get_mut(id).map(|n| n.text = text).is_some()
    }

    /// Changes the level of `id` (its toast restarts with the new level's time); false when the
    /// history no longer holds it.
    pub fn set_level(&mut self, id: NotificationId, level: NotificationLevel) -> bool {
        self.get_mut(id)
            .map(|n| {
                n.level = level;
                n.toast_left = level.toast_seconds();
            })
            .is_some()
    }

    /// Sets the progress of `id` (clamped to 0..=1); `None` ends it and starts the toast's
    /// time-out. False when the history no longer holds it.
    pub fn set_progress(&mut self, id: NotificationId, progress: Option<f32>) -> bool {
        self.get_mut(id)
            .map(|n| {
                n.progress = progress.filter(|p| p.is_finite()).map(|p| p.clamp(0.0, 1.0));
                if n.progress.is_none() {
                    n.toast_left = n.level.toast_seconds();
                }
            })
            .is_some()
    }

    /// Adds a button `label` with id `action` to `id` (an action with the same id is relabeled);
    /// false when the history no longer holds it.
    pub fn add_action(&mut self, id: NotificationId, action: &str, label: &str) -> bool {
        self.get_mut(id)
            .map(|n| match n.actions.iter_mut().find(|a| a.id == action) {
                Some(existing) => existing.label = label.to_string(),
                None => n.actions.push(NotificationAction {
                    id: action.to_string(),
                    label: label.to_string(),
                }),
            })
            .is_some()
    }

    /// Queues action `action` of `id` for its poster and closes the toast; false when the
    /// history does not hold `id` or it has no such action.
    pub fn trigger_action(&mut self, id: NotificationId, action: &str) -> bool {
        let Some(n) = self.get_mut(id) else {
            return false;
        };
        if !n.actions.iter().any(|a| a.id == action) {
            return false;
        }
        n.toast = false;
        n.read = true;
        let source = n.source.clone();
        self.triggered.push(TriggeredAction {
            notification: id,
            source,
            action: action.to_string(),
        });
        true
    }

    /// Takes the triggered actions of notifications from `source`, oldest first.
    pub fn take_triggered(&mut self, source: &str) -> Vec<TriggeredAction> {
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.triggered)
            .into_iter()
            .partition(|t| t.source == source);
        self.triggered = rest;
        mine
    }

    /// Closes the toast of `id` (the history keeps it); false when the history no longer holds
    /// it.
    pub fn dismiss(&mut self, id: NotificationId) -> bool {
        self.get_mut(id).map(|n| n.toast = false).is_some()
    }

    /// Closes every toast and answers how many were showing.
    pub fn dismiss_all(&mut self) -> usize {
        let mut closed = 0;
        for n in self.entries.iter_mut().filter(|n| n.toast) {
            n.toast = false;
            closed += 1;
        }
        closed
    }

    /// Empties the history and answers how many notifications it held.
    pub fn clear(&mut self) -> usize {
        let held = self.entries.len();
        self.entries.clear();
        self.hovered = None;
        held
    }

    /// Whether toasts are silenced (the history still records every post).
    #[must_use]
    pub fn silenced(&self) -> bool {
        self.silenced
    }

    /// Silences toasts (closing those showing) or lets them show again.
    pub fn set_silenced(&mut self, silenced: bool) {
        self.silenced = silenced;
        if silenced {
            self.dismiss_all();
        }
    }

    /// The toast under the pointer, whose time-out is paused.
    pub fn set_hovered(&mut self, id: Option<NotificationId>) {
        self.hovered = id;
    }

    /// The toast under the pointer.
    #[must_use]
    pub fn hovered(&self) -> Option<NotificationId> {
        self.hovered
    }

    /// Advances the toasts' time-outs by `seconds` (clamped to 0..=0.25). The hovered toast and
    /// toasts with progress do not time out.
    pub fn tick(&mut self, seconds: f32) {
        let step = if seconds.is_finite() {
            seconds.clamp(0.0, MAX_TICK_SECONDS)
        } else {
            0.0
        };
        let hovered = self.hovered;
        for n in self
            .entries
            .iter_mut()
            .filter(|n| n.toast && n.progress.is_none() && Some(n.id) != hovered)
        {
            n.toast_left -= step;
            if n.toast_left <= 0.0 {
                n.toast_left = 0.0;
                n.toast = false;
            }
        }
    }

    /// The toasts to draw, newest first, at most [`TOAST_STACK`].
    pub fn visible_toasts(&self) -> impl Iterator<Item = &Notification> {
        self.entries.iter().rev().filter(|n| n.toast).take(TOAST_STACK)
    }

    /// Every notification, newest first.
    pub fn history(&self) -> impl ExactSizeIterator<Item = &Notification> + DoubleEndedIterator {
        self.entries.iter().rev()
    }

    /// How many notifications the history holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the history is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many notifications are unread.
    #[must_use]
    pub fn unread_count(&self) -> usize {
        self.entries.iter().filter(|n| !n.read).count()
    }

    /// The worst level among the unread notifications.
    #[must_use]
    pub fn worst_unread(&self) -> Option<NotificationLevel> {
        self.entries.iter().filter(|n| !n.read).map(|n| n.level).max()
    }

    /// Marks every notification read.
    pub fn mark_all_read(&mut self) {
        for n in &mut self.entries {
            n.read = true;
        }
    }

    /// The newest notification from `source`.
    #[must_use]
    pub fn latest(&self, source: &str) -> Option<&Notification> {
        self.entries.iter().rev().find(|n| n.source == source)
    }

    /// Mirrors a panel's own status string: a changed non-empty `text` posts once (at the level
    /// [`NotificationLevel::infer`] reads from it); an empty one forgets the last, so the same
    /// text set again posts again.
    pub fn adopt(&mut self, source: &str, text: &str) -> Option<NotificationId> {
        if text.is_empty() {
            self.adopted.remove(source);
            return None;
        }
        if self.adopted.get(source).is_some_and(|last| last == text) {
            return None;
        }
        self.adopted.insert(source.to_string(), text.to_string());
        Some(self.post(NotificationLevel::infer(text), source, text))
    }

    /// True once per egui frame: the UI pass can run twice per frame, and the tick and the
    /// mirroring must run once.
    fn first_pass(&mut self, frame: u64) -> bool {
        if self.last_frame == Some(frame) {
            return false;
        }
        self.last_frame = Some(frame);
        true
    }
}

/// `text` cut to [`MAX_TEXT_BYTES`] at a char boundary.
fn bounded(text: &str) -> String {
    if text.len() <= MAX_TEXT_BYTES {
        return text.to_string();
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Posts `text` at `level` from `source` to the world's center (inserting it when missing).
pub fn post(world: &mut World, level: NotificationLevel, source: &str, text: &str) -> NotificationId {
    world
        .get_resource_or_insert_with(Notifications::default)
        .post(level, source, text)
}

// ---------------------------------------------------------------------------------------------
// Panels with status strings of their own

/// Mirrors the panels' `toast` strings into the center ([`Notifications::adopt`]), once per
/// frame. The panels keep their strings because their agent methods report them.
#[tracing::instrument(skip_all)]
pub fn adopt_panel_toasts(world: &mut World) {
    fn text<R: Resource>(world: &World, read: impl Fn(&R) -> &str) -> String {
        world
            .get_resource::<R>()
            .map(|r| read(r).to_string())
            .unwrap_or_default()
    }
    let lines = [
        (
            "matgraph",
            text::<crate::matgraph_editor::MatGraphEditor>(world, |r| &r.toast),
        ),
        (
            "rig_graph",
            text::<crate::rig_graph_panel::RigGraphEditor>(world, |r| &r.toast),
        ),
        (
            "conversation",
            text::<crate::conversation_panel::ConvEditor>(world, |r| &r.toast),
        ),
        (
            "state_tree",
            text::<crate::state_tree_editor::StEditor>(world, |r| &r.toast),
        ),
        (
            "behavior_tree",
            text::<crate::bt_editor::BtEditor>(world, |r| &r.toast),
        ),
        (
            "utility",
            text::<crate::utility_editor::UtilityEditor>(world, |r| &r.toast),
        ),
        (
            "procgen",
            text::<crate::procgen::doc::ProcGraphDoc>(world, |r| &r.toast),
        ),
        (
            "mm_db",
            text::<crate::mm_db_editor::MmDbEditor>(world, |r| &r.toast),
        ),
        ("anim", text::<crate::anim::AnimEditor>(world, |r| &r.toast)),
        (
            "anim_viewport",
            text::<crate::anim::viewport_tools::AnimViewportTools>(world, |r| &r.toast),
        ),
        (
            "logic",
            text::<crate::logic_graph_editor::LogicEditor>(world, |r| &r.toast),
        ),
        (
            "prefab",
            text::<crate::prefab_edit::PrefabEditMode>(world, |r| &r.toast),
        ),
        (
            "goap",
            text::<crate::goap_editor::GoapEditor>(world, |r| &r.toast),
        ),
    ];
    // Live asset reload: each cook or reload error since the last frame (the status bar keeps
    // showing the latest result as its live status).
    let errors: Vec<String> = world
        .get_resource::<regia_asset::AssetWatchStatus>()
        .map(|status| {
            let total = status.reloads.saturating_add(status.errors);
            let seen = world
                .get_resource::<Notifications>()
                .map_or(0, |center| center.asset_watch_seen);
            let fresh = usize::try_from(total.saturating_sub(seen)).unwrap_or(usize::MAX);
            status
                .recent
                .iter()
                .rev()
                .take(fresh)
                .filter(|entry| matches!(entry.outcome, regia_asset::WatchOutcome::Error(_)))
                .map(regia_asset::WatchEntry::toast)
                .collect()
        })
        .unwrap_or_default();
    let watched = world
        .get_resource::<regia_asset::AssetWatchStatus>()
        .map(|status| status.reloads.saturating_add(status.errors));
    {
        // End the `Notifications` borrow before the launch-code observer takes the world.
        let mut center = world.get_resource_or_insert_with(Notifications::default);
        for (source, line) in &lines {
            center.adopt(source, line);
        }
        for error in errors.iter().rev() {
            center.error("asset_watch", error);
        }
        if let Some(total) = watched {
            center.asset_watch_seen = total;
        }
    }
    observe_launch_code_reload(world);
    observe_code_reload(world);
    crate::screenshot::sync_notifications(world);
}

/// Posts one `Info` or `Error` notification (source `"hot_reload"`) whenever an in-editor
/// game-code hot-reload finishes or fails. Tracked by `CodeReloadStatus::report_serial` so
/// each outcome posts strictly once.
pub fn observe_code_reload(world: &mut World) {
    // Read the serial first. Copying `CodeReloadStatus` every editor frame would clone the
    // finished error or toast string for the rest of the session.
    let serial = world
        .get_resource::<crate::code_reload::CodeReloadStatus>()
        .map(|status| status.report_serial);
    let Some(serial) = serial else {
        return;
    };
    if serial == 0 {
        return;
    }
    let already_seen = world
        .get_resource::<Notifications>()
        .is_some_and(|center| center.code_reload_seen == Some(serial));
    if already_seen {
        return;
    }
    let Some(state) = world
        .get_resource::<crate::code_reload::CodeReloadStatus>()
        .and_then(|status| status.state.clone())
    else {
        return;
    };
    let (level, text) = match state {
        crate::hot_reload::CompileState::Reloaded(toast) => {
            let text = if toast.trim().is_empty() {
                "Game code reloaded".to_string()
            } else {
                toast
            };
            (NotificationLevel::Info, text)
        }
        crate::hot_reload::CompileState::Error(err) => {
            let text = if err.trim().is_empty() {
                "Game code reload failed".to_string()
            } else {
                err
            };
            (NotificationLevel::Error, text)
        }
        crate::hot_reload::CompileState::Idle | crate::hot_reload::CompileState::Compiling(_) => return,
    };
    let mut center = world.get_resource_or_insert_with(Notifications::default);
    center.code_reload_seen = Some(serial);
    center.post(level, "hot_reload", &text);
}

/// Posts one `Info` or `Error` notification (source `"launch"`) whenever a launched-game code
/// reload finishes or fails (COD-01, ADR-14892). Tracked by `(launch_id, reloads + failed)` so
/// each outcome posts strictly once.
pub fn observe_launch_code_reload(world: &mut World) {
    let Some(outcome) = world
        .get_resource::<crate::launch::Launcher>()
        .and_then(crate::launch::Launcher::code_reload_outcome)
    else {
        return;
    };
    if outcome.phase != crate::launch::CodeReloadPhase::Idle {
        return;
    }
    let total = outcome.reloads.saturating_add(outcome.failed);
    if total == 0 {
        if let Some(mut center) = world.get_resource_mut::<Notifications>() {
            center.launch_code_reload_seen = Some((outcome.launch_id, 0));
        }
        return;
    }
    let already_seen = world
        .get_resource::<Notifications>()
        .is_some_and(|center| center.launch_code_reload_seen == Some((outcome.launch_id, total)));
    if already_seen {
        return;
    }
    let (level, text) = if let Some(error) = &outcome.error {
        let text = match &outcome.first_diagnostic {
            Some(diag) => tr!(
                "ed-notifications-launch-code-reload-failed-diag",
                "Launched code reload failed: { $diagnostic }",
                diagnostic = diag.format_log_line()
            ),
            None => tr!(
                "ed-notifications-launch-code-reload-failed",
                "Launched code reload failed: { $error }",
                error = error.as_str()
            ),
        };
        (NotificationLevel::Error, text)
    } else {
        let text = match (outcome.ms, outcome.carried) {
            (Some(ms), Some(true)) => tr!(
                "ed-notifications-launch-code-reload-ok-carried",
                "Launched code reloaded in { $ms } ms (state carried)",
                ms = ms
            ),
            (Some(ms), _) => tr!(
                "ed-notifications-launch-code-reload-ok",
                "Launched code reloaded in { $ms } ms",
                ms = ms
            ),
            (None, _) => tr!(
                "ed-notifications-launch-code-reload-done",
                "Launched code reloaded"
            ),
        };
        (NotificationLevel::Info, text)
    };
    let mut center = world.get_resource_or_insert_with(Notifications::default);
    center.launch_code_reload_seen = Some((outcome.launch_id, total));
    center.post(level, "launch", &text);
}

// ---------------------------------------------------------------------------------------------
// UI

/// Ticks the toasts and mirrors the panels once per frame, then draws the toast stack at the
/// bottom right above the status bar (`status_bar_height` points tall).
#[tracing::instrument(skip_all)]
pub fn frame_ui(ctx: &egui::Context, world: &mut World, status_bar_height: f32) {
    suggestion_actions(world);
    let frame = ctx.cumulative_frame_nr();
    let first = world
        .get_resource_or_insert_with(Notifications::default)
        .first_pass(frame);
    if first {
        adopt_panel_toasts(world);
        let dt = ctx.input(|i| i.stable_dt);
        world.resource_mut::<Notifications>().tick(dt);
    }
    toast_stack(ctx, world, status_bar_height);
    history_window(ctx, world);
}

/// What a toast's or history row's controls asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowClick {
    Dismiss(NotificationId),
    Action(NotificationId, String),
}

fn toast_stack(ctx: &egui::Context, world: &mut World, status_bar_height: f32) {
    let seat_off = regia_agent::seat::current(world) == regia_agent::seat::Seat::Off;
    let toasts: Vec<Notification> = world
        .resource::<Notifications>()
        .visible_toasts()
        .filter(|n| {
            !seat_off || !matches!(n.source.as_str(), "agent" | "agent-suggestion" | "agent_sessions")
        })
        .cloned()
        .collect();
    // A recording shows no toasts; the history window still lists them.
    if toasts.is_empty() || crate::clean_capture::is_on(world) {
        world.resource_mut::<Notifications>().set_hovered(None);
        return;
    }
    let tokens = crate::theme::ui_tokens(ctx);
    let margin = ctx.global_style().spacing.window_margin.rightf();
    let mut click = None;
    let mut hovered = None;
    egui::Area::new(egui::Id::new("regia_editor::notification-toasts"))
        .anchor(
            egui::Align2::RIGHT_BOTTOM,
            egui::vec2(-margin, -(status_bar_height + margin)),
        )
        // Under the dialogs' veil while one is open (ADR-16010), over the dock otherwise.
        .order(if crate::dialog_stack::any_open(world) {
            egui::Order::Middle
        } else {
            egui::Order::Foreground
        })
        .show(ctx, |ui| {
            ui.set_max_width(ui.spacing().tooltip_width);
            // Newest at the bottom, nearest the status bar.
            for toast in toasts.iter().rev() {
                let response = egui::Frame::popup(ui.style())
                    .stroke(egui::Stroke::new(1.0, toast.level.color(&tokens)))
                    .show(ui, |ui| {
                        if let Some(row) = toast_body(ui, toast, &tokens) {
                            click = Some(row);
                        }
                    })
                    .response;
                if response.contains_pointer() {
                    hovered = Some(toast.id);
                }
            }
        });
    // Visible toasts time out (frame-paced), so keep frames coming while any shows.
    ctx.request_repaint_after(std::time::Duration::from_millis(250));
    let mut center = world.resource_mut::<Notifications>();
    center.set_hovered(hovered);
    apply_click(&mut center, click);
}

fn apply_click(center: &mut Notifications, click: Option<RowClick>) {
    match click {
        Some(RowClick::Dismiss(id)) => {
            center.dismiss(id);
        }
        Some(RowClick::Action(id, action)) => {
            center.trigger_action(id, &action);
        }
        None => {}
    }
}

/// The text a toast's or row's Copy puts on the clipboard.
#[must_use]
pub fn copy_text(n: &Notification) -> String {
    format!("[{}] {}: {}", n.level.name(), n.source, n.text)
}

fn toast_body(ui: &mut egui::Ui, n: &Notification, tokens: &crate::theme::ThemeTokens) -> Option<RowClick> {
    let mut click = None;
    ui.horizontal(|ui| {
        ui.colored_label(n.level.color(tokens), n.level.label());
        ui.weak(n.source.as_str());
        if n.count > 1 {
            ui.weak(tr!("ed-notifications-count", "×{ $count }", count = n.count));
        }
    });
    ui.add(egui::Label::new(n.text.as_str()).wrap());
    if let Some(progress) = n.progress {
        ui.add(egui::ProgressBar::new(progress).show_percentage());
    }
    ui.horizontal_wrapped(|ui| {
        for action in &n.actions {
            let control = if n.source == "agent-seat" && action.id.starts_with("disconnect:") {
                &parity::SEAT_DISCONNECT
            } else if n.source == "agent-seat" && action.id.starts_with("allow:") {
                &parity::SEAT_ALLOW
            } else {
                &parity::NOTIFY_ACTION
            };
            if parity::action_button_text(ui, control, action.label.as_str()).clicked() {
                click = Some(RowClick::Action(n.id, action.id.clone()));
            }
        }
        if parity::action_button(ui, &parity::NOTIFY_COPY).clicked() {
            ui.ctx().copy_text(copy_text(n));
        }
        if parity::action_button(ui, &parity::NOTIFY_DISMISS).clicked() {
            click = Some(RowClick::Dismiss(n.id));
        }
    });
    click
}

/// The status bar's Notifications button: the unread count in the worst unread level's color;
/// a click opens or closes the history window.
pub fn status_button(ui: &mut egui::Ui, world: &mut World) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let center = world.get_resource_or_insert_with(Notifications::default);
    let unread = center.unread_count();
    let mut text = egui::RichText::new(tr!(
        "ed-notifications-status",
        "Notifications: { $count }",
        count = unread
    ));
    if let Some(level) = center.worst_unread() {
        text = text.color(level.color(&tokens));
    }
    let silenced = center.silenced();
    let response = parity::action_button_text(ui, &parity::STATUS_NOTIFICATIONS, text);
    let tip = if silenced {
        tr!(
            "ed-notifications-status-silenced-tip",
            "Notification history (toasts silenced)"
        )
    } else {
        tr!("ed-notifications-status-tip", "Notification history")
    };
    if response.on_hover_text(tip).clicked() {
        let mut center = world.resource_mut::<Notifications>();
        center.history_open = !center.history_open;
        if center.history_open {
            center.mark_all_read();
        }
    }
}

fn history_window(ctx: &egui::Context, world: &mut World) {
    if !world.resource::<Notifications>().history_open {
        return;
    }
    let tokens = crate::theme::ui_tokens(ctx);
    let mut open = true;
    let mut silenced = world.resource::<Notifications>().silenced();
    let mut clear = false;
    let mut click = None;
    let seat_off = regia_agent::seat::current(world) == regia_agent::seat::Seat::Off;
    let rows: Vec<Notification> = world
        .resource::<Notifications>()
        .history()
        .filter(|n| {
            !seat_off || !matches!(n.source.as_str(), "agent" | "agent-suggestion" | "agent_sessions")
        })
        .cloned()
        .collect();
    egui::Window::new(tr!("ed-notifications-history-title", "Notifications"))
        .id(egui::Id::new("regia_editor::notification-history"))
        .open(&mut open)
        .default_width(ctx.global_style().spacing.tooltip_width * 1.5)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                parity::action_toggle(ui, &parity::NOTIFY_SILENCE, &mut silenced);
                if parity::action_enabled(ui, !rows.is_empty(), &parity::NOTIFY_CLEAR, None).clicked() {
                    clear = true;
                }
            });
            ui.separator();
            if rows.is_empty() {
                ui.weak(tr!("ed-notifications-history-empty", "No notifications yet"));
                return;
            }
            let row_height = ui.spacing().interact_size.y * 2.0 + ui.spacing().item_spacing.y;
            egui::ScrollArea::vertical()
                .id_salt("notification-history-rows")
                .auto_shrink([false, true])
                .show_rows(ui, row_height, rows.len(), |ui, range| {
                    for n in &rows[range] {
                        if let Some(row) = history_row(ui, n, &tokens) {
                            click = Some(row);
                        }
                    }
                });
        });
    let mut center = world.resource_mut::<Notifications>();
    center.history_open = open;
    if silenced != center.silenced() {
        center.set_silenced(silenced);
    }
    if clear {
        center.clear();
    }
    apply_click(&mut center, click);
}

fn history_row(ui: &mut egui::Ui, n: &Notification, tokens: &crate::theme::ThemeTokens) -> Option<RowClick> {
    let mut click = None;
    ui.horizontal(|ui| {
        ui.colored_label(n.level.color(tokens), n.level.label());
        ui.weak(n.source.as_str());
        if n.count > 1 {
            ui.weak(tr!("ed-notifications-count", "×{ $count }", count = n.count));
        }
        if let Some(progress) = n.progress {
            ui.weak(tr!(
                "ed-notifications-progress",
                "{ $percent } %",
                percent = (progress * 100.0).round()
            ));
        }
        for action in &n.actions {
            let control = if n.source == "agent-seat" && action.id.starts_with("disconnect:") {
                &parity::SEAT_DISCONNECT
            } else if n.source == "agent-seat" && action.id.starts_with("allow:") {
                &parity::SEAT_ALLOW
            } else {
                &parity::NOTIFY_ACTION
            };
            if parity::action_button_text(ui, control, action.label.as_str()).clicked() {
                click = Some(RowClick::Action(n.id, action.id.clone()));
            }
        }
        if parity::action_button(ui, &parity::NOTIFY_COPY).clicked() {
            ui.ctx().copy_text(copy_text(n));
        }
        if n.toast && parity::action_button(ui, &parity::NOTIFY_DISMISS).clicked() {
            click = Some(RowClick::Dismiss(n.id));
        }
    });
    ui.add(egui::Label::new(n.text.as_str()).truncate())
        .on_hover_text(n.text.as_str());
    click
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(RpcError::wrong_type(key, "a string")),
    }
}

fn opt_u64(params: &Value, key: &str) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| RpcError::wrong_type(key, "a non-negative integer")),
    }
}

fn opt_level(params: &Value) -> Result<Option<NotificationLevel>, RpcError> {
    opt_str(params, "level")?
        .map(|name| {
            NotificationLevel::parse(name).ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "`level` must be \"info\", \"warning\" or \"error\", got {name:?}"
                ))
            })
        })
        .transpose()
}

fn not_found(id: u64) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "notification_not_found",
        format!("no notification {id} in the history"),
        "take ids from editor.notifications",
    )
}

fn required_id(params: &Value) -> Result<NotificationId, RpcError> {
    opt_u64(params, "id")?
        .map(NotificationId)
        .ok_or_else(|| RpcError::invalid_params("`id` is required"))
}

/// The JSON form of one notification.
#[must_use]
pub fn notification_json(n: &Notification, hovered: Option<NotificationId>) -> Value {
    json!({
        "id": n.id.0,
        "level": n.level.name(),
        "source": n.source,
        "text": n.text,
        "count": n.count,
        "progress": n.progress,
        "actions": n.actions.iter().map(|a| json!({ "id": a.id, "label": a.label })).collect::<Vec<_>>(),
        "toast": n.toast,
        "paused": n.toast && (hovered == Some(n.id) || n.progress.is_some()),
        "read": n.read,
    })
}

/// `editor.notifications`.
fn list_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let level = opt_level(params)?;
    let source = opt_str(params, "source")?;
    let limit = opt_u64(params, "limit")?.map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(usize::MAX));
    let toasts_only = crate::data_panels::opt_bool(params, "toasts")?.unwrap_or(false);
    let center = world.get_resource_or_insert_with(Notifications::default);
    let hovered = center.hovered();
    let rows: Vec<Value> = center
        .history()
        .filter(|n| level.is_none_or(|l| n.level == l))
        .filter(|n| source.is_none_or(|s| n.source == s))
        .filter(|n| !toasts_only || n.toast)
        .take(limit)
        .map(|n| notification_json(n, hovered))
        .collect();
    Ok(json!({
        "silenced": center.silenced(),
        "unread": center.unread_count(),
        "total": center.len(),
        "history_open": center.history_open,
        "notifications": rows,
    }))
}

#[derive(Clone)]
enum SuggestionTarget {
    Open(regia_agent::open_in_editor::OpenTarget),
    Panel(crate::shell::Panel),
}

impl SuggestionTarget {
    fn parse(world: &World, value: &Value) -> Result<Self, RpcError> {
        if let Some(panel) = value.get("panel") {
            if ["entity", "asset", "file"]
                .iter()
                .any(|key| value.get(key).is_some())
            {
                return Err(RpcError::invalid_params("Show me needs one target"));
            }
            return panel
                .as_str()
                .and_then(crate::shell::Panel::from_id)
                .map(Self::Panel)
                .ok_or_else(|| RpcError::invalid_params("Unknown Show me panel"));
        }
        regia_agent::open_in_editor::parse_target(world, value).map(Self::Open)
    }
}

#[derive(Resource, Default)]
struct SuggestionTargets(std::collections::BTreeMap<u64, SuggestionTarget>);

/// Opens a suggestion target after the maker selects its Show me action.
pub(crate) fn suggestion_actions(world: &mut World) {
    let actions = world
        .get_resource_mut::<Notifications>()
        .map(|mut n| n.take_triggered("agent-suggestion"))
        .unwrap_or_default();
    for action in actions {
        if action.action == "show_me" {
            let target = world
                .get_resource::<SuggestionTargets>()
                .and_then(|t| t.0.get(&action.notification.0))
                .cloned();
            match target {
                Some(SuggestionTarget::Open(target)) => {
                    let _ = crate::agent_changes::open_target(world, &target, false);
                }
                Some(SuggestionTarget::Panel(panel)) => {
                    let command = format!("{}{}", crate::command_palette::OPEN_PANEL_PREFIX, panel.id());
                    let _ = crate::command_palette::run(world, &command);
                }
                None => {}
            }
        }
    }
}

/// `editor.notifications_post`.
fn post_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let text = opt_str(params, "text")?
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params("`text` is required and not empty"))?;
    let target = params
        .get("show_me")
        .map(|value| SuggestionTarget::parse(world, value))
        .transpose()?;
    let level = opt_level(params)?.unwrap_or_default();
    let source = if target.is_some() || world.contains_resource::<regia_agent::seat::AssistantContext>() {
        "agent-suggestion"
    } else {
        opt_str(params, "source")?.unwrap_or("agent")
    };
    let progress = crate::data_panels::opt_f32(params, "progress")?;
    let mut center = world.get_resource_or_insert_with(Notifications::default);
    let id = center.post(level, source, text);
    if progress.is_some() {
        center.set_progress(id, progress);
    }
    let count = center.get(id).map_or(1, |n| n.count);
    if let Some(target) = target {
        center.add_action(id, "show_me", "Show me");
        let live: std::collections::BTreeSet<_> = center.history().map(|n| n.id.0).collect();
        let mut targets = world.get_resource_or_insert_with::<SuggestionTargets>(Default::default);
        targets.0.retain(|id, _| live.contains(id));
        targets.0.insert(id.0, target);
    }
    Ok(json!({ "id": id.0, "count": count }))
}

/// `editor.notifications_update`.
fn update_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = required_id(params)?;
    let text = opt_str(params, "text")?;
    let level = opt_level(params)?;
    let progress = crate::data_panels::opt_f32(params, "progress")?;
    let done = crate::data_panels::opt_bool(params, "done")?.unwrap_or(false);
    if done && progress.is_some() {
        return Err(RpcError::invalid_params("`done` and `progress` are exclusive"));
    }
    let mut center = world.get_resource_or_insert_with(Notifications::default);
    if center.get(id).is_none() {
        return Err(not_found(id.0));
    }
    if let Some(text) = text {
        center.update(id, text);
    }
    if let Some(level) = level {
        center.set_level(id, level);
    }
    if progress.is_some() || done {
        center.set_progress(id, progress);
    }
    let hovered = center.hovered();
    Ok(center
        .get(id)
        .map_or(Value::Null, |n| notification_json(n, hovered)))
}

/// `editor.notifications_dismiss`.
fn dismiss_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = opt_u64(params, "id")?;
    let all = crate::data_panels::opt_bool(params, "all")?.unwrap_or(false);
    let clear = crate::data_panels::opt_bool(params, "clear")?.unwrap_or(false);
    if usize::from(id.is_some()) + usize::from(all) + usize::from(clear) != 1 {
        return Err(RpcError::invalid_params(
            "give exactly one of `id`, `all: true` or `clear: true`",
        ));
    }
    let mut center = world.get_resource_or_insert_with(Notifications::default);
    let dismissed = if let Some(id) = id {
        let showing = center.get(NotificationId(id)).ok_or_else(|| not_found(id))?.toast;
        center.dismiss(NotificationId(id));
        usize::from(showing)
    } else if all {
        center.dismiss_all()
    } else {
        center.clear()
    };
    Ok(json!({ "dismissed": dismissed, "total": center.len() }))
}

/// `editor.notifications_silence`.
fn silence_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut center = world.get_resource_or_insert_with(Notifications::default);
    if let Some(silenced) = crate::data_panels::opt_bool(params, "silenced")? {
        center.set_silenced(silenced);
    }
    if let Some(open) = crate::data_panels::opt_bool(params, "history_open")? {
        center.history_open = open;
        if open {
            center.mark_all_read();
        }
    }
    Ok(json!({ "silenced": center.silenced(), "history_open": center.history_open }))
}

/// `editor.notifications_action`.
fn action_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = required_id(params)?;
    let action =
        opt_str(params, "action")?.ok_or_else(|| RpcError::invalid_params("`action` is required"))?;
    if world.contains_resource::<regia_agent::seat::AssistantContext>()
        && world
            .get_resource::<Notifications>()
            .and_then(|n| n.get(id))
            .is_some_and(|n| n.source == "agent-seat")
    {
        return Err(regia_agent::seat::error(
            "seat_owner_only",
            "The maker controls connected clients",
        ));
    }
    let mut center = world.get_resource_or_insert_with(Notifications::default);
    if center.get(id).is_none() {
        return Err(not_found(id.0));
    }
    if !center.trigger_action(id, action) {
        return Err(RpcError::new(
            NOT_FOUND,
            "notification_action_not_found",
            format!("notification {} has no action {action:?}", id.0),
            "take action ids from editor.notifications (actions[].id)",
        ));
    }
    Ok(json!({ "triggered": true }))
}

const LEVEL_PARAM: ParamSchema = ParamSchema {
    name: "level",
    kind: "string",
    required: false,
    description: "\"info\", \"warning\" or \"error\".",
};

const ID_PARAM: ParamSchema = ParamSchema {
    name: "id",
    kind: "number",
    required: true,
    description: "The notification id (editor.notifications).",
};

/// The notification center's agent methods, installed by `agent_ext::all_methods`.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.notifications",
                tool: "editor_notifications",
                description: "The notification center's history, newest first: every toast the editor and its panels posted this session (level, source panel, text, merged repeat count, progress, action buttons, whether its toast shows and whether it is paused), plus whether toasts are silenced and the unread count.",
                params: &[
                    ParamSchema {
                        name: "level",
                        kind: "string",
                        required: false,
                        description: "Only this level: \"info\", \"warning\" or \"error\".",
                    },
                    ParamSchema {
                        name: "source",
                        kind: "string",
                        required: false,
                        description: "Only notifications this source posted (a panel id such as material_editor).",
                    },
                    ParamSchema {
                        name: "limit",
                        kind: "number",
                        required: false,
                        description: "At most this many rows (default all, up to 500).",
                    },
                    ParamSchema {
                        name: "toasts",
                        kind: "boolean",
                        required: false,
                        description: "true lists only notifications whose toast shows.",
                    },
                ],
                result: "{ silenced, unread, total, history_open, notifications: [{ id, level, source, text, count, progress, actions: [{ id, label }], toast, paused, read }] }",
                mutating: false,
                permission: Permission::Read,
            },
            list_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.notifications_post",
                tool: "editor_notifications_post",
                description: "Posts a notification (a toast and a history row). The same level, source and text as a notification in the history merges into it and raises its count.",
                params: &[
                    ParamSchema {
                        name: "text",
                        kind: "string",
                        required: true,
                        description: "The message.",
                    },
                    ParamSchema {
                        name: "show_me",
                        kind: "object",
                        required: false,
                        description: "Optional Show me target: panel id, entity, asset, or file with line.",
                    },
                    LEVEL_PARAM,
                    ParamSchema {
                        name: "source",
                        kind: "string",
                        required: false,
                        description: "Who posts it; default \"agent\".",
                    },
                    ParamSchema {
                        name: "progress",
                        kind: "number",
                        required: false,
                        description: "Progress 0..1: the toast shows a bar and stays until editor.notifications_update { done: true }.",
                    },
                ],
                result: "{ id, count }",
                mutating: true,
                permission: Permission::EditScene,
            },
            post_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.notifications_update",
                tool: "editor_notifications_update",
                description: "Changes a notification's text, level or progress; done: true ends its progress and starts its toast's time-out.",
                params: &[
                    ID_PARAM,
                    ParamSchema {
                        name: "text",
                        kind: "string",
                        required: false,
                        description: "The new message.",
                    },
                    LEVEL_PARAM,
                    ParamSchema {
                        name: "progress",
                        kind: "number",
                        required: false,
                        description: "Progress 0..1.",
                    },
                    ParamSchema {
                        name: "done",
                        kind: "boolean",
                        required: false,
                        description: "true ends the progress (not with progress).",
                    },
                ],
                result: "{ id, level, source, text, count, progress, actions: [{ id, label }], toast, paused, read }",
                mutating: true,
                permission: Permission::EditScene,
            },
            update_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.notifications_dismiss",
                tool: "editor_notifications_dismiss",
                description: "A toast's Dismiss (id), every toast's (all: true; the history keeps them) or the history window's Clear (clear: true empties the history). Give exactly one.",
                params: &[
                    ParamSchema {
                        name: "id",
                        kind: "number",
                        required: false,
                        description: "The notification whose toast closes.",
                    },
                    ParamSchema {
                        name: "all",
                        kind: "boolean",
                        required: false,
                        description: "true closes every toast.",
                    },
                    ParamSchema {
                        name: "clear",
                        kind: "boolean",
                        required: false,
                        description: "true empties the history.",
                    },
                ],
                result: "{ dismissed, total }",
                mutating: true,
                permission: Permission::EditScene,
            },
            dismiss_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.notifications_silence",
                tool: "editor_notifications_silence",
                description: "The history window's Silence toggle (silenced: true closes the toasts and shows no new ones; the history still records every post) and the status bar's Notifications button (history_open opens or closes the history window and marks every notification read). No parameters reads both.",
                params: &[
                    ParamSchema {
                        name: "silenced",
                        kind: "boolean",
                        required: false,
                        description: "true silences toasts, false shows them again.",
                    },
                    ParamSchema {
                        name: "history_open",
                        kind: "boolean",
                        required: false,
                        description: "Open (true) or close (false) the history window.",
                    },
                ],
                result: "{ silenced, history_open }",
                mutating: true,
                permission: Permission::EditScene,
            },
            silence_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.notifications_action",
                tool: "editor_notifications_action",
                description: "Clicks an action button on a notification (its poster runs the action on its next frame) and closes its toast.",
                params: &[
                    ID_PARAM,
                    ParamSchema {
                        name: "action",
                        kind: "string",
                        required: true,
                        description: "The action id (actions[].id in editor.notifications).",
                    },
                ],
                result: "{ triggered }",
                mutating: true,
                permission: Permission::EditScene,
            },
            action_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_repeat_merges_with_count() {
        let mut center = Notifications::default();
        let a = center.info("material_editor", "Saved");
        let b = center.warning("material_editor", "Slow compile");
        let again = center.info("material_editor", "Saved");
        assert_eq!(a, again);
        assert_ne!(a, b);
        assert_eq!(center.len(), 2);
        let newest = center.history().next().map(|n| (n.id, n.count));
        assert_eq!(newest, Some((a, 2)));
        // A different source or level is a different notification.
        center.info("anim", "Saved");
        center.error("material_editor", "Saved");
        assert_eq!(center.len(), 4);
    }

    #[test]
    fn notify_merge_reshows_a_dismissed_toast() {
        let mut center = Notifications::default();
        let id = center.info("a", "x");
        center.dismiss(id);
        assert!(center.visible_toasts().next().is_none());
        center.info("a", "x");
        assert_eq!(
            center.visible_toasts().map(|n| n.id).collect::<Vec<_>>(),
            vec![id]
        );
    }

    #[test]
    fn notify_toasts_stack_newest_first_and_cap() {
        let mut center = Notifications::default();
        let ids: Vec<_> = (0..8).map(|i| center.info("s", &format!("m{i}"))).collect();
        let shown: Vec<_> = center.visible_toasts().map(|n| n.id).collect();
        assert_eq!(shown.len(), TOAST_STACK);
        assert_eq!(shown[0], ids[7]);
        assert_eq!(shown[TOAST_STACK - 1], ids[8 - TOAST_STACK]);
    }

    #[test]
    fn notify_toast_times_out_by_level_and_pauses_on_hover() {
        let mut center = Notifications::default();
        let info = center.info("s", "info");
        let error = center.error("s", "error");
        let hovered = center.info("s", "hovered");
        center.set_hovered(Some(hovered));
        // 5 s in 0.25 s steps: past info's 4 s, short of error's 10 s.
        for _ in 0..20 {
            center.tick(0.25);
        }
        let shown: Vec<_> = center.visible_toasts().map(|n| n.id).collect();
        assert!(!shown.contains(&info));
        assert!(shown.contains(&error));
        assert!(shown.contains(&hovered), "hover pauses the time-out");
        // One huge step is clamped to 0.25 s.
        center.set_hovered(None);
        center.tick(1000.0);
        assert!(center.visible_toasts().any(|n| n.id == hovered));
        // History keeps the timed-out toast.
        assert!(center.get(info).is_some());
    }

    #[test]
    fn notify_progress_toast_stays_until_done() {
        let mut center = Notifications::default();
        let id = center.info("bake", "Baking");
        assert!(center.set_progress(id, Some(1.5)));
        assert_eq!(center.get(id).and_then(|n| n.progress), Some(1.0));
        for _ in 0..100 {
            center.tick(0.25);
        }
        assert!(center.visible_toasts().any(|n| n.id == id));
        center.set_progress(id, None);
        for _ in 0..20 {
            center.tick(0.25);
        }
        assert!(!center.visible_toasts().any(|n| n.id == id));
    }

    #[test]
    fn notify_silence_keeps_history() {
        let mut center = Notifications::default();
        let shown = center.info("s", "before");
        center.set_silenced(true);
        assert!(center.get(shown).is_some_and(|n| !n.toast()));
        let quiet = center.error("s", "while silenced");
        assert!(center.visible_toasts().next().is_none());
        assert!(center.get(quiet).is_some());
        assert_eq!(center.unread_count(), 2);
        assert_eq!(center.worst_unread(), Some(NotificationLevel::Error));
        center.mark_all_read();
        assert_eq!(center.unread_count(), 0);
        center.set_silenced(false);
        center.info("s", "after");
        assert_eq!(center.visible_toasts().count(), 1);
    }

    #[test]
    fn notify_history_is_capped() {
        let mut center = Notifications::default();
        let first = center.info("s", "0");
        for i in 1..=HISTORY_CAP {
            center.info("s", &i.to_string());
        }
        assert_eq!(center.len(), HISTORY_CAP);
        assert!(center.get(first).is_none());
    }

    #[test]
    fn notify_update_actions_and_dismiss() {
        let mut center = Notifications::default();
        let id = center.info("screenshot", "Saved shot");
        assert!(center.update(id, "Saved shot.png"));
        assert!(center.add_action(id, "open_folder", "Open folder"));
        assert!(!center.trigger_action(id, "missing"));
        assert!(center.trigger_action(id, "open_folder"));
        assert!(center.take_triggered("other").is_empty());
        let taken = center.take_triggered("screenshot");
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].action, "open_folder");
        assert!(center.take_triggered("screenshot").is_empty());
        assert!(!center.get(id).is_some_and(Notification::toast));
        assert!(!center.dismiss(NotificationId(999)));
        center.info("s", "a");
        center.info("s", "b");
        assert_eq!(center.dismiss_all(), 2);
        assert_eq!(center.clear(), 3);
        assert!(center.is_empty());
    }

    #[test]
    fn notify_adopt_posts_changed_text_once() {
        let mut center = Notifications::default();
        assert!(center.adopt("anim", "").is_none());
        let id = center.adopt("anim", "Compiled graph");
        assert!(id.is_some());
        assert!(
            center.adopt("anim", "Compiled graph").is_none(),
            "unchanged text posts once"
        );
        let failed = center.adopt("anim", "Compile failed: no output");
        assert_eq!(
            failed.and_then(|id| center.get(id)).map(|n| n.level),
            Some(NotificationLevel::Error)
        );
        center.adopt("anim", "");
        let again = center.adopt("anim", "Compile failed: no output");
        assert_eq!(again.and_then(|id| center.get(id)).map(|n| n.count), Some(2));
    }

    #[test]
    fn notify_text_is_bounded() {
        let mut center = Notifications::default();
        let long = "é".repeat(MAX_TEXT_BYTES);
        let id = center.info("s", &long);
        let text = center.get(id).map(|n| n.text.len()).unwrap_or_default();
        assert!(text <= MAX_TEXT_BYTES && text > 0);
    }

    #[test]
    fn notify_agent_methods_list_post_dismiss() {
        let mut world = World::new();
        let posted =
            post_method(&mut world, &json!({ "text": "Hello", "level": "warning" })).unwrap_or_default();
        let id = posted["id"].as_u64().unwrap_or_default();
        assert!(id > 0);
        let again =
            post_method(&mut world, &json!({ "text": "Hello", "level": "warning" })).unwrap_or_default();
        assert_eq!(again["count"], 2);
        post(
            &mut world,
            NotificationLevel::Error,
            "material_editor",
            "Shader failed",
        );
        let list = list_method(&mut world, &json!({})).unwrap_or_default();
        assert_eq!(list["total"], 2);
        assert_eq!(list["notifications"][0]["source"], "material_editor");
        assert_eq!(list["notifications"][0]["level"], "error");
        assert_eq!(list["notifications"][1]["count"], 2);
        let only = list_method(&mut world, &json!({ "level": "warning" })).unwrap_or_default();
        assert_eq!(only["notifications"].as_array().map(Vec::len), Some(1));
        let dismissed = dismiss_method(&mut world, &json!({ "id": id })).unwrap_or_default();
        assert_eq!(dismissed["dismissed"], 1);
        let toasts = list_method(&mut world, &json!({ "toasts": true })).unwrap_or_default();
        assert_eq!(toasts["notifications"].as_array().map(Vec::len), Some(1));
        let missing = dismiss_method(&mut world, &json!({ "id": 9999 }));
        let code = missing.err().and_then(|e| e.data).map(|d| d["code"].clone());
        assert_eq!(code, Some(json!("notification_not_found")));
        assert!(dismiss_method(&mut world, &json!({})).is_err());
        assert!(dismiss_method(&mut world, &json!({ "all": true, "clear": true })).is_err());
        assert!(post_method(&mut world, &json!({ "text": "x", "level": "loud" })).is_err());
        assert!(post_method(&mut world, &json!({ "text": "  " })).is_err());
    }

    #[test]
    fn notify_agent_update_progress_silence_action() {
        let mut world = World::new();
        // The first update goes through the handler registered under the method name agents call.
        let update = methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.notifications_update")
            .map(|(_, handler)| handler);
        let Some(update) = update else {
            panic!("editor.notifications_update is not registered");
        };
        let posted =
            post_method(&mut world, &json!({ "text": "Baking", "progress": 0.25 })).unwrap_or_default();
        let id = posted["id"].as_u64().unwrap_or_default();
        let row = update(
            &mut world,
            &json!({ "id": id, "progress": 0.5, "text": "Baking 2/4" }),
        )
        .unwrap_or_default();
        assert_eq!(row["progress"], json!(0.5));
        assert_eq!(row["text"], "Baking 2/4");
        assert_eq!(row["paused"], true);
        let done = update_method(&mut world, &json!({ "id": id, "done": true })).unwrap_or_default();
        assert_eq!(done["progress"], Value::Null);
        assert!(update_method(&mut world, &json!({ "id": id, "done": true, "progress": 1.0 })).is_err());
        world
            .resource_mut::<Notifications>()
            .add_action(NotificationId(id), "retry", "Retry");
        let bad = action_method(&mut world, &json!({ "id": id, "action": "nope" }));
        let code = bad.err().and_then(|e| e.data).map(|d| d["code"].clone());
        assert_eq!(code, Some(json!("notification_action_not_found")));
        let ok = action_method(&mut world, &json!({ "id": id, "action": "retry" })).unwrap_or_default();
        assert_eq!(ok["triggered"], true);
        assert_eq!(
            world
                .resource_mut::<Notifications>()
                .take_triggered("agent")
                .len(),
            1
        );
        let silenced = silence_method(&mut world, &json!({ "silenced": true, "history_open": true }))
            .unwrap_or_default();
        assert_eq!(silenced["silenced"], true);
        assert_eq!(world.resource::<Notifications>().unread_count(), 0);
        let list = list_method(&mut world, &json!({})).unwrap_or_default();
        assert_eq!(list["silenced"], true);
        assert_eq!(list["history_open"], true);
    }

    #[test]
    fn notify_panel_toasts_are_adopted() {
        let mut world = World::new();
        world.insert_resource(crate::anim::AnimEditor::default());
        world.resource_mut::<crate::anim::AnimEditor>().toast = "Clip saved".into();
        adopt_panel_toasts(&mut world);
        adopt_panel_toasts(&mut world);
        let center = world.resource::<Notifications>();
        assert_eq!(center.len(), 1);
        assert_eq!(center.latest("anim").map(|n| n.text.as_str()), Some("Clip saved"));
    }

    #[test]
    fn notify_asset_watch_errors_post_once() {
        let mut world = World::new();
        let mut status = regia_asset::AssetWatchStatus::default();
        let entry = |outcome| regia_asset::WatchEntry {
            path: "assets/a.png".into(),
            kind: regia_asset::SourceKind::Texture,
            millis: 3,
            outcome,
        };
        status.record(entry(regia_asset::WatchOutcome::Reloaded));
        status.record(entry(regia_asset::WatchOutcome::Error("bad header".into())));
        world.insert_resource(status);
        adopt_panel_toasts(&mut world);
        adopt_panel_toasts(&mut world);
        let center = world.resource::<Notifications>();
        assert_eq!(center.len(), 1);
        let latest = center.latest("asset_watch").map(|n| (n.level, n.text.clone()));
        assert_eq!(
            latest,
            Some((
                NotificationLevel::Error,
                "cook error in assets/a.png: bad header".to_string()
            ))
        );
    }

    /// Draws the toast stack and the status button in a headless context and answers the text.
    fn draw(world: &mut World, frame_input: egui::RawInput, ctx: &egui::Context) -> Vec<String> {
        let mut output = ctx.run_ui(frame_input, |ui| {
            egui::Panel::bottom("status").show(ui, |ui| status_button(ui, world));
            frame_ui(ui.ctx(), world, 24.0);
        });
        // No renderer applies the font atlas upload; epaint panics on dropping an unapplied delta.
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                texts.push(text.galley.text().to_string());
            }
        }
        texts
    }

    #[test]
    fn notify_ui_draws_toast_and_status_count() {
        let mut world = World::new();
        post(
            &mut world,
            NotificationLevel::Error,
            "material_editor",
            "Shader failed",
        );
        post(
            &mut world,
            NotificationLevel::Error,
            "material_editor",
            "Shader failed",
        );
        let ctx = egui::Context::default();
        // An area is measured invisibly the first time it shows; the second frame draws it.
        draw(&mut world, egui::RawInput::default(), &ctx);
        let texts = draw(&mut world, egui::RawInput::default(), &ctx);
        assert!(texts.iter().any(|t| t == "Shader failed"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "×2"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Notifications: 1"), "{texts:?}");
        // Silenced: no toast, the status count stays.
        world.resource_mut::<Notifications>().set_silenced(true);
        let texts = draw(&mut world, egui::RawInput::default(), &ctx);
        assert!(!texts.iter().any(|t| t == "Shader failed"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Notifications: 1"), "{texts:?}");
    }

    #[test]
    fn kib_editor_notification_services_screenshot_routes_to_center_without_own_toast() {
        let dir = regia_test_utils::unique_temp_dir("kib-notify-screenshot");
        let mut world = World::new();
        world.insert_resource(crate::screenshot::ScreenshotDialog {
            open: false,
            toast: Some(("Saved shot-0001.png (64 x 64)".to_string(), Some(dir.clone()))),
            ..Default::default()
        });
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                crate::screenshot::window(ui.ctx(), &mut world);
            });
            output.textures_delta.clear();
            texts.clear();
            for clipped in &output.shapes {
                if let egui::Shape::Text(t) = &clipped.shape {
                    texts.push(t.galley.text().to_string());
                }
            }
        }
        assert!(
            !texts.iter().any(|t| t.contains("Saved shot-0001.png")),
            "screenshot::window must not draw its own toast area: {texts:?}"
        );
        adopt_panel_toasts(&mut world);
        adopt_panel_toasts(&mut world);
        let success_id = {
            let center = world.resource::<Notifications>();
            let latest = center
                .latest("screenshot")
                .expect("screenshot message must route to Notifications");
            assert_eq!(latest.level, NotificationLevel::Info);
            assert_eq!(
                latest.count, 1,
                "repeated frames must not duplicate notifications"
            );
            assert!(
                latest.actions.iter().any(|a| a.id == "open_folder"),
                "screenshot toast should carry open_folder action"
            );
            latest.id
        };

        // Failure routes as Error without open_folder action, and no duplicates on extra frames.
        world.resource_mut::<crate::screenshot::ScreenshotDialog>().toast =
            Some(("Screenshot failed: no project".to_string(), None));
        adopt_panel_toasts(&mut world);
        adopt_panel_toasts(&mut world);
        let failure_id = {
            let center = world.resource::<Notifications>();
            let latest = center.latest("screenshot").expect("failure notification");
            assert_eq!(latest.level, NotificationLevel::Error);
            assert_eq!(latest.count, 1);
            assert!(latest.actions.is_empty());
            latest.id
        };

        // Render notification center UI and check AccessKit + expiry behavior.
        let mut a11y_labels = Vec::new();
        for _ in 0..2 {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::Panel::bottom("status").show(ui, |ui| status_button(ui, &mut world));
                frame_ui(ui.ctx(), &mut world, 24.0);
            });
            out.textures_delta.clear();
            if let Some(tree) = out.platform_output.accesskit_update {
                a11y_labels = tree
                    .nodes
                    .iter()
                    .filter_map(|(_, n)| n.label().map(str::to_string))
                    .collect();
            }
        }
        assert!(
            a11y_labels.iter().any(|l| l.contains("Notifications: 2")),
            "status button must expose unread count accessibly: {a11y_labels:?}"
        );

        // Info expires after >4 s while Error stays visible until >10 s; both remain in history.
        {
            let mut center = world.resource_mut::<Notifications>();
            for _ in 0..20 {
                center.tick(0.25);
            }
            assert!(!center.get(success_id).is_some_and(Notification::toast));
            assert!(center.get(failure_id).is_some_and(Notification::toast));
        }

        // `editor.screenshot { close: true }` dismisses the active screenshot toast too.
        let (_, handler) = crate::agent_ext::all_methods()
            .into_iter()
            .find(|(m, _)| m.name == "editor.screenshot")
            .expect("editor.screenshot registered");
        let closed = handler(&mut world, &json!({ "close": true })).expect("close");
        assert_eq!(closed["closed"], true);
        assert!(
            !world
                .resource::<Notifications>()
                .get(failure_id)
                .is_some_and(Notification::toast),
            "editor.screenshot close:true must dismiss active screenshot notification"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kib_editor_notification_services_xr_settings_routes_to_center_without_inline_toast() {
        let root = regia_test_utils::unique_temp_dir("kib-notify-xr");
        std::fs::create_dir_all(root.join("config")).expect("config dir");
        std::fs::write(
            root.join(regia_xr::XR_CONFIG_PATH),
            "(format_version: 1, bad_field: true)",
        )
        .expect("write broken xr.ron");
        let mut world = World::new();
        let mut state = crate::xr_settings::XrSettings::default();
        let ctx = egui::Context::default();
        for frame_idx in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                crate::xr_settings::xr_settings_section(ui, &mut state, &root);
            });
            output.textures_delta.clear();
            let drawn: Vec<String> = output
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                    _ => None,
                })
                .collect();
            assert!(
                !drawn.iter().any(|t| t.contains("bad_field")),
                "xr_settings_section must not draw load error inline: {drawn:?}"
            );
            let note = state.take_notification();
            if frame_idx == 0 {
                let (level, text) = note.expect("broken xr.ron must emit one error notification");
                assert_eq!(level, NotificationLevel::Error);
                assert!(text.contains("bad_field"), "{text}");
                post(&mut world, level, "xr_settings", &text);
            } else {
                assert!(note.is_none(), "second frame must not duplicate load error");
            }
        }
        let _ = std::fs::remove_file(root.join(regia_xr::XR_CONFIG_PATH));
        state.load(&root).expect("load defaults");
        state.save(&root).expect("save xr.ron");
        let (level, text) = state
            .take_notification()
            .expect("save must emit info notification");
        assert_eq!(level, NotificationLevel::Info);
        assert_eq!(text, "saved config/xr.ron");
        assert!(
            state.take_notification().is_none(),
            "take_notification must drain without duplicates"
        );
        post(&mut world, level, "xr_settings", &text);

        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::xr_settings::xr_settings_section(ui, &mut state, &root);
        });
        output.textures_delta.clear();
        let drawn: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            !drawn.iter().any(|t| t.contains("saved config/xr.ron")),
            "xr_settings_section must not draw save toast inline: {drawn:?}"
        );
        assert_eq!(world.resource::<Notifications>().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn xr_settings_load_recovers_when_the_broken_file_is_removed() {
        let root = regia_test_utils::unique_temp_dir("kib-notify-xr-retry");
        std::fs::create_dir_all(root.join("config")).expect("config dir");
        std::fs::write(
            root.join(regia_xr::XR_CONFIG_PATH),
            "(format_version: 1, bad_field: true)",
        )
        .expect("write broken xr.ron");
        let mut state = crate::xr_settings::XrSettings::default();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::xr_settings::xr_settings_section(ui, &mut state, &root);
        });
        output.textures_delta.clear();
        let (level, text) = state.take_notification().expect("broken xr.ron must notify once");
        assert_eq!(level, NotificationLevel::Error);
        assert!(text.contains("bad_field"), "{text}");
        assert!(state.config().is_none(), "a parse error leaves the page unloaded");

        std::fs::remove_file(root.join(regia_xr::XR_CONFIG_PATH)).expect("remove broken xr.ron");
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::xr_settings::xr_settings_section(ui, &mut state, &root);
        });
        output.textures_delta.clear();
        assert!(
            state.config().is_some(),
            "an absent xr.ron is the default configuration and must load on the next draw"
        );
        assert!(
            state.take_notification().is_none(),
            "recovery must not post a second notification"
        );
        let drawn: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(
            drawn.iter().any(|t| t.contains("Backend")),
            "the XR section must draw after the file recovers: {drawn:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kib_editor_notification_services_physics_matrix_error_routes_to_center_without_inline_error() {
        let root = regia_test_utils::unique_temp_dir("kib-notify-physics");
        std::fs::create_dir_all(root.join("config")).expect("config dir");
        std::fs::write(root.join("config/physics.ron"), "(version: 99, layers: [])")
            .expect("write broken physics.ron");
        let ctx = egui::Context::default();
        let mut undo = Vec::new();
        let mut notes = Vec::new();
        let mut world = World::new();
        for frame_idx in 0..2 {
            notes.clear();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                crate::physics_matrix::matrix_section_with_notifications(ui, &root, &mut undo, &mut notes);
            });
            output.textures_delta.clear();
            let drawn: Vec<String> = output
                .shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(t) => Some(t.galley.text().to_string()),
                    _ => None,
                })
                .collect();
            assert!(
                drawn.is_empty(),
                "physics_matrix::matrix_section must not draw error labels inline: {drawn:?}"
            );
            if frame_idx == 0 {
                assert_eq!(notes.len(), 1, "broken physics.ron must emit one error");
                assert_eq!(notes[0].0, NotificationLevel::Error);
                post(&mut world, notes[0].0, "physics_matrix", &notes[0].1);
            } else {
                assert!(notes.is_empty(), "repeated frames must not duplicate load error");
            }
        }
        assert_eq!(world.resource::<Notifications>().len(), 1);
        assert_eq!(
            world
                .resource::<Notifications>()
                .latest("physics_matrix")
                .map(|n| n.level),
            Some(NotificationLevel::Error)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kib_editor_notification_services_hot_reload_report_routes_to_center_without_duplicates() {
        let mut world = World::new();
        // Compiling state does not emit a premature report notification.
        world.insert_resource(crate::code_reload::CodeReloadStatus {
            game: Some("demo".to_string()),
            state: Some(crate::hot_reload::CompileState::Compiling(1.2)),
            report_serial: 0,
        });
        adopt_panel_toasts(&mut world);
        assert!(world.resource::<Notifications>().latest("hot_reload").is_none());

        world.insert_resource(crate::code_reload::CodeReloadStatus {
            game: Some("demo".to_string()),
            state: Some(crate::hot_reload::CompileState::Reloaded(
                "Reloaded in 0.9 s (2 types)".to_string(),
            )),
            report_serial: 1,
        });
        adopt_panel_toasts(&mut world);
        adopt_panel_toasts(&mut world);
        let ok_id = {
            let center = world.resource::<Notifications>();
            let latest = center
                .latest("hot_reload")
                .expect("hot-reload success report must route to Notifications");
            assert_eq!(latest.level, NotificationLevel::Info);
            assert_eq!(latest.count, 1, "same report_serial must not duplicate");
            assert!(latest.text.contains("Reloaded in 0.9 s"));
            latest.id
        };

        world.insert_resource(crate::code_reload::CodeReloadStatus {
            game: Some("demo".to_string()),
            state: Some(crate::hot_reload::CompileState::Error(
                "error[E0308]: mismatched types".to_string(),
            )),
            report_serial: 2,
        });
        adopt_panel_toasts(&mut world);
        adopt_panel_toasts(&mut world);
        let err_id = {
            let center = world.resource::<Notifications>();
            let err = center
                .latest("hot_reload")
                .expect("hot-reload error report must route to Notifications");
            assert_eq!(err.level, NotificationLevel::Error);
            assert_eq!(err.count, 1);
            assert!(err.text.contains("E0308"));
            assert_eq!(center.len(), 2);
            err.id
        };

        // Expiry check: Info times out after >4 s while Error stays visible until >10 s.
        let mut center = world.resource_mut::<Notifications>();
        for _ in 0..20 {
            center.tick(0.25);
        }
        assert!(!center.get(ok_id).is_some_and(Notification::toast));
        assert!(center.get(err_id).is_some_and(Notification::toast));
        for _ in 0..25 {
            center.tick(0.25);
        }
        assert!(!center.get(err_id).is_some_and(Notification::toast));
        assert_eq!(
            center.len(),
            2,
            "expired hot-reload notifications stay in history"
        );
    }

    #[test]
    fn a_recording_shows_no_toast_and_keeps_the_history() {
        let mut world = World::new();
        let clean = crate::clean_capture::CleanCapture::default();
        world.insert_resource(clean.clone());
        post(&mut world, NotificationLevel::Error, "cook", "Cook failed");
        let ctx = egui::Context::default();
        draw(&mut world, egui::RawInput::default(), &ctx);
        let texts = draw(&mut world, egui::RawInput::default(), &ctx);
        assert!(texts.iter().any(|t| t == "Cook failed"), "{texts:?}");

        clean.0.store(true, std::sync::atomic::Ordering::Release);
        let texts = draw(&mut world, egui::RawInput::default(), &ctx);
        assert!(!texts.iter().any(|t| t == "Cook failed"), "{texts:?}");
        assert_eq!(world.resource::<Notifications>().len(), 1, "still in the history");
    }
}
