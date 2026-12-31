// SPDX-License-Identifier: MPL-2.0
//! Window identity, startup display policy and explicit reopening after an unclean exit.

use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::window_state::{MonitorInfo, Placement, WindowRecord};

#[derive(Resource, Default)]
struct ProjectName {
    root: Option<PathBuf>,
    revision: u64,
    name: String,
}

/// The name the manifest of the project at `root` gives it; `None` when it cannot be read or gives
/// no name.
pub(crate) fn manifest_project_name(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(crate::project_settings::manifest_path(root)).ok()?;
    let table: toml::Value = toml::from_str(&text).ok()?;
    let name = table.get("project")?.get("name")?.as_str()?;
    (!name.trim().is_empty()).then(|| name.to_owned())
}

/// The project name, cached until the project or saved manifest revision changes.
#[must_use]
pub fn project_name(world: &mut World) -> String {
    let root = crate::mesh_source::project_root(world);
    if root.is_none() {
        return tr!("ed-window-session-no-project", "No project");
    }
    let revision = crate::closure_settings::manifest_revision();
    let cached = world.get_resource::<ProjectName>();
    if cached.is_none_or(|cache| cache.root != root || cache.revision != revision) {
        let name = root
            .as_deref()
            .and_then(manifest_project_name)
            .unwrap_or_else(|| {
                root.as_deref().and_then(Path::file_name).map_or_else(
                    || tr!("ed-window-session-no-project", "No project"),
                    |name| name.to_string_lossy().into_owned(),
                )
            });
        world.insert_resource(ProjectName { root, revision, name });
    }
    world
        .get_resource::<ProjectName>()
        .map(|cache| cache.name.clone())
        .unwrap_or_default()
}

/// Whether any open level, asset or shell document has unsaved edits.
#[must_use]
pub fn unsaved(world: &mut World) -> bool {
    crate::doc_autosave::install(world);
    let _span = tracing::trace_span!("editor.window_unsaved").entered();
    world
        .get_resource::<crate::command::UndoStack>()
        .is_some_and(crate::command::UndoStack::is_dirty)
        || crate::prefab_edit::is_dirty(world)
        || world
            .get_resource::<crate::prefab_edit::PrefabEditMode>()
            .is_some_and(|mode| mode.has_dirty_stashed_level())
        || !crate::doc_autosave::dirty_documents(world).is_empty()
        || world
            .get_resource::<crate::save_all_dialog::ShellDocuments>()
            .is_some_and(|docs| !docs.rows.is_empty())
}

/// The main OS window title and the agent's title, composed from the same current state.
#[must_use]
pub fn main_title(world: &mut World) -> String {
    let _span = tracing::trace_span!("editor.window_title").entered();
    let project = project_name(world);
    let level = world
        .get_resource::<crate::prefab_edit::PrefabEditMode>()
        .and_then(crate::prefab_edit::PrefabEditMode::stashed_open_level)
        .or_else(|| world.get_resource::<crate::level_io::OpenLevel>())
        .and_then(|open| open.path.as_deref())
        .and_then(Path::file_name)
        .map_or_else(
            || tr!("ed-window-session-untitled-level", "Untitled level"),
            |name| name.to_string_lossy().into_owned(),
        );
    let marker = if unsaved(world) { " *" } else { "" };
    tr!(
        "ed-window-session-main-title",
        "{ $project } — { $level }{ $marker } — Regia Engine Editor",
        project = project,
        level = level,
        marker = marker
    )
}

/// A floating OS window's title, using localized panel names supplied by its shell.
#[must_use]
pub fn floating_title(panels: &str, project: &str) -> String {
    tr!(
        "ed-window-session-floating-title",
        "{ $panels } — { $project } — Regia Engine Editor",
        panels = panels,
        project = project
    )
}

fn preference(world: &World, key: &str, fallback: &str) -> String {
    world
        .get_resource::<EditorPreferences>()
        .and_then(|prefs| prefs.get(key))
        .and_then(|value| match value {
            PrefValue::Text(text) => Some(text),
            _ => None,
        })
        .unwrap_or_else(|| fallback.to_owned())
}

/// Whether confirmation rows put their accepting action before the other actions.
#[must_use]
pub fn accept_first(world: &World) -> bool {
    match preference(world, "ui.dialog_button_order", "platform").as_str() {
        "accept_first" => true,
        "accept_last" => false,
        _ => cfg!(windows),
    }
}

/// Publishes the dialog-order preference for widgets that receive an egui context without a world.
pub fn sync_dialog_order(ctx: &egui::Context, world: &World) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::new("editor.dialog_accept_first"), accept_first(world)));
}

/// Effective confirmation order for an editor widget without direct access to the edit world.
#[must_use]
pub fn accept_first_in(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(egui::Id::new("editor.dialog_accept_first")))
        .unwrap_or(cfg!(windows))
}

/// OS displays observed by the window host during startup.
#[derive(Resource, Clone, Debug, Default)]
pub struct AvailableMonitors {
    /// Display names, desktop rectangles and the primary-display flag.
    pub monitors: Vec<MonitorInfo>,
}

/// Places the next main window using the user's startup display preference.
#[must_use]
pub fn preferred_placement(world: &World, record: &WindowRecord, monitors: &[MonitorInfo]) -> Placement {
    let mut record = record.clone();
    let mut center_fixed = false;
    match preference(world, "window.start_monitor", "last_used").as_str() {
        "primary" => record.monitor = None,
        "fixed" => {
            let monitor = preference(world, "window.fixed_monitor", "");
            center_fixed = record.position.is_none() || record.monitor.as_deref() != Some(monitor.as_str());
            record.monitor = Some(monitor);
        }
        _ => {}
    }
    let mut placement = crate::window_state::place(&record, monitors);
    if center_fixed && let Some(monitor) = placement.monitor.and_then(|index| monitors.get(index)) {
        placement.position = Some(crate::window_state::centered_position(monitor, placement.size));
    }
    placement
}

/// Logical geometry for the main window's first frame (ADR-16562).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchGeometry {
    /// Inner size, logical points.
    pub size: (u32, u32),
    /// Outer position, logical points. `None` leaves placement to the window system.
    pub position: Option<(i32, i32)>,
    /// Minimum inner size, logical points.
    pub min_inner: (u32, u32),
    /// Index into `monitors` (`None` when none were known).
    pub monitor: Option<usize>,
    /// Open maximized.
    pub maximized: bool,
    /// Open full screen on `monitor`.
    pub fullscreen: bool,
    /// No monitor was known, so the host should correct the size on the first configure.
    pub monitor_unknown: bool,
}

/// Logical size and position for the next main window.
///
/// `scales[i]` is the physical-pixels-per-point of `monitors[i]`. The startup-display preference
/// picks the monitor the same way [`preferred_placement`] does. The size itself comes from
/// [`crate::window_state::launch_window`], in logical points.
#[must_use]
pub fn initial_launch(
    world: &World,
    record: Option<&crate::window_state::WindowRecord>,
    monitors: &[crate::window_state::MonitorInfo],
    scales: &[f64],
) -> LaunchGeometry {
    use crate::window_state::{LaunchInput, SavedPhysical, WindowRecord, launch_window, place};
    let blank = WindowRecord {
        monitor: None,
        position: None,
        size: (1, 1),
        fullscreen: false,
        maximized: false,
        level: None,
        asset_tabs: Vec::new(),
    };
    let source = record.unwrap_or(&blank);
    let mut probe = source.clone();
    let mut force_center = false;
    match preference(world, "window.start_monitor", "last_used").as_str() {
        "primary" => {
            probe.monitor = None;
            force_center = record.is_some();
        }
        "fixed" => {
            let monitor = preference(world, "window.fixed_monitor", "");
            force_center = probe.position.is_none() || probe.monitor.as_deref() != Some(monitor.as_str());
            probe.monitor = Some(monitor);
        }
        _ => {}
    }
    let placed = place(&probe, monitors);
    let named_hit = probe
        .monitor
        .as_ref()
        .is_some_and(|name| monitors.iter().any(|monitor| monitor.name.as_ref() == Some(name)));
    if record.is_some() && !named_hit && !monitors.is_empty() {
        force_center = true;
    }
    let monitor = placed.monitor.and_then(|index| monitors.get(index));
    let scale = placed
        .monitor
        .and_then(|index| scales.get(index).copied())
        .unwrap_or(1.0);
    let saved = record.map(|saved| SavedPhysical {
        size_px: saved.size,
        position_px: if force_center { None } else { saved.position },
        force_center,
    });
    let output = launch_window(LaunchInput {
        monitor_px: monitor.map(|monitor| monitor.size),
        monitor_origin_px: monitor.map(|monitor| monitor.position).unwrap_or((0, 0)),
        scale,
        saved,
    });
    LaunchGeometry {
        size: output.size,
        position: output.position,
        min_inner: output.min_inner,
        monitor: placed.monitor,
        maximized: record.is_some_and(|saved| saved.maximized),
        fullscreen: record.is_some_and(|saved| saved.fullscreen),
        monitor_unknown: monitor.is_none(),
    }
}

/// Previous process outcome, installed before project startup loading.
#[derive(Resource, Clone, Copy, Debug, Default)]
pub struct PreviousSession {
    /// The previous editor process failed to finish orderly teardown.
    pub unclean: bool,
}

pub(crate) fn previous_session_unclean(world: &World) -> bool {
    world
        .get_resource::<PreviousSession>()
        .is_some_and(|previous| previous.unclean)
        || world
            .get_resource::<crate::safe_mode::StartupAttempt>()
            .is_some_and(crate::safe_mode::StartupAttempt::previous_unclean)
}

/// Whether automatic document opens are permitted for this process.
#[must_use]
pub fn automatic_reopen_allowed(world: &World) -> bool {
    !crate::safe_mode::enabled(world) && !previous_session_unclean(world)
}

/// A saved session deferred until the user chooses to reopen it after an unclean exit.
#[derive(Resource, Clone, Debug)]
pub(crate) struct ReopenOffer {
    pub(crate) root: PathBuf,
    pub(crate) record: WindowRecord,
}

#[derive(Resource, Default)]
struct ResolvedSessions(std::collections::BTreeSet<PathBuf>);

pub(crate) fn prepare_offer(world: &mut World, root: &Path) {
    if !previous_session_unclean(world) {
        return;
    }
    let config = world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .and_then(|paths| paths.dir.clone());
    if let Some(config) = config
        && let Some(record) = crate::window_state::read_record(&config, root)
    {
        offer(world, root, record);
    }
}

pub(crate) fn offer(world: &mut World, root: &Path, mut record: WindowRecord) {
    if world
        .get_resource::<ResolvedSessions>()
        .is_some_and(|resolved| resolved.0.contains(root))
    {
        return;
    }
    record.asset_tabs.truncate(crate::window_state::MAX_ASSET_TABS);
    if record.level.is_some() || !record.asset_tabs.is_empty() {
        world.remove_resource::<SessionNotice>();
        world.insert_resource(ReopenOffer {
            root: root.to_owned(),
            record,
        });
    }
}

#[derive(Resource, Default)]
struct SessionNotice {
    status: Option<String>,
    pending: bool,
}

pub(crate) fn take_notice(world: &mut World) -> Option<String> {
    let mut notice = world.get_resource_mut::<SessionNotice>()?;
    if !std::mem::take(&mut notice.pending) {
        return None;
    }
    notice.status.clone()
}

fn current_offer(world: &World) -> Option<&ReopenOffer> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()?
        .root
        .as_deref()?;
    world
        .get_resource::<ReopenOffer>()
        .filter(|offer| offer.root == root)
}

fn offer_state(world: &World) -> Value {
    let offer = current_offer(world);
    json!({ "offered": offer.is_some(), "level": offer.and_then(|offer| offer.record.level.as_ref()),
        "asset_tabs": offer.map(|offer| offer.record.asset_tabs.as_slice()).unwrap_or_default(),
        "safe_mode": crate::safe_mode::enabled(world), "status": world.get_resource::<SessionNotice>().and_then(|notice| notice.status.as_ref()) })
}

fn refusal(reason: &str) -> RpcError {
    let (message, hint) = match reason {
        "session_restore_dirty" => (
            "Open documents have unsaved edits.",
            "Save or close the unsaved documents before reopening the previous session.",
        ),
        "session_restore_safe_mode" => (
            "Session reopening is disabled in safe mode.",
            "Restart normally before choosing to reopen the previous session.",
        ),
        _ => (
            "No previous-session offer is pending for this project.",
            "Read editor.reopen_session to inspect the current offer.",
        ),
    };
    let mut error = RpcError::new(regia_agent::protocol::INVALID_PARAMS, reason, message, hint);
    if let Some(data) = &mut error.data {
        data["reason"] = json!(reason);
    }
    error
}

fn choose(world: &mut World, choice: &str) -> Result<(), RpcError> {
    if current_offer(world).is_none() {
        return Err(refusal("session_restore_unavailable"));
    }
    if choice == "reopen" {
        if crate::safe_mode::enabled(world) {
            return Err(refusal("session_restore_safe_mode"));
        }
        if unsaved(world) {
            return Err(refusal("session_restore_dirty"));
        }
    }
    if let Some(offer) = world.remove_resource::<ReopenOffer>() {
        world
            .get_resource_or_insert_with(ResolvedSessions::default)
            .0
            .insert(offer.root.clone());
        if choice == "reopen" {
            let status = crate::window_state::reopen_record(world, &offer.root, &offer.record)
                .unwrap_or_else(|| {
                    tr!(
                        "ed-window-session-no-documents-reopened",
                        "No documents from the previous session were reopened."
                    )
                });
            world.insert_resource(SessionNotice {
                pending: true,
                status: Some(status),
            });
        }
    }
    Ok(())
}

fn reopen_session(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let choice = match params.get("choice") {
        None | Some(Value::Null) => None,
        Some(Value::String(choice)) => Some(choice.as_str()),
        Some(_) => return Err(RpcError::invalid_params("choice must be a string")),
    };
    if let Some(choice) = choice {
        match choice {
            "reopen" | "skip" => choose(world, choice)?,
            _ => return Err(RpcError::invalid_params("choice must be reopen or skip")),
        }
    }
    Ok(offer_state(world))
}

fn window_state(world: &mut World, _: &Value) -> Result<Value, RpcError> {
    let title = main_title(world);
    let project = project_name(world);
    let windows: Vec<Value> = world
        .get_resource::<crate::os_windows::OsWindowStatus>()
        .map(|status| {
            status
                .windows
                .iter()
                .filter(|window| window.os_window)
                .map(|window| {
                    let panels = window
                        .tabs
                        .iter()
                        .map(|panel| panel.display_title())
                        .collect::<Vec<_>>()
                        .join(", ");
                    json!({ "serial": window.serial, "title": floating_title(&panels, &project) })
                })
                .collect()
        })
        .unwrap_or_default();
    let monitors: Vec<Value> = world.get_resource::<AvailableMonitors>().map(|inventory| {
        inventory.monitors.iter().map(|monitor| json!({"name": monitor.name, "position": monitor.position, "size": monitor.size, "primary": monitor.primary})).collect()
    }).unwrap_or_default();
    let metrics = world
        .get_resource::<crate::window_state::WindowMetrics>()
        .copied();
    let monitor = world
        .get_resource::<crate::window_state::ObservedWindow>()
        .and_then(|observed| observed.monitor.clone());
    Ok(
        json!({ "title": title, "unsaved": unsaved(world), "floating_windows": windows, "monitors": monitors,
        "start_monitor": preference(world, "window.start_monitor", "last_used"),
        "fixed_monitor": preference(world, "window.fixed_monitor", ""),
        "dialog_button_order": if accept_first(world) { "accept_first" } else { "accept_last" },
        "size": metrics.map(|metrics| json!([metrics.logical_size.0, metrics.logical_size.1])),
        "scale": metrics.map(|metrics| metrics.scale),
        "monitor": monitor }),
    )
}

/// Draws the session recovery choice with keyboard-focusable named actions.
pub fn recovery_dialog(ctx: &egui::Context, world: &mut World) {
    if current_offer(world).is_none() {
        return;
    }
    let first = accept_first(world);
    let dirty = unsaved(world);
    let safe = crate::safe_mode::enabled(world);
    let mut choice = None;
    crate::dialog_chrome::dialog(tr!("ed-window-session-reopen-documents", "Reopen previous documents?"))
        .show(ctx, |ui| {
            ui.label(tr!("ed-window-session-unclean-exit", "The previous session ended unexpectedly. Reopen its saved documents or continue without reopening them."));
            if safe { ui.label(tr!("ed-window-session-safe-mode-reopen", "Reopening is disabled in safe mode. Restart normally to reopen these documents.")); }
            if dirty { ui.label(tr!("ed-window-session-save-before-reopen", "Save or close unsaved documents before reopening the previous session.")); }
            crate::dialog_chrome::footer(ui, |ui| {
                let actions = if first { ["reopen", "skip"] } else { ["skip", "reopen"] };
                for action in actions {
                    let (definition, kind) = if action == "reopen" { (&crate::agent_parity::SESSION_REOPEN, crate::controls::ButtonKind::Primary) } else { (&crate::agent_parity::SESSION_SKIP, crate::controls::ButtonKind::Secondary) };
                    let enabled = action != "reopen" || (!dirty && !safe);
                    if ui.add_enabled_ui(enabled, |ui| crate::agent_parity::action_button_styled(ui, definition, kind, None)).inner.clicked() { choice = Some(action); }
                }
            });
        });
    if let Some(choice) = choice {
        let _ = choose(world, choice);
    }
}

/// Agent inspection and session choice shared with the window UI.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.window_state",
                tool: "editor_window_state",
                description: "Read the main and floating OS window titles, logical size, scale and effective window preferences.",
                params: &[],
                result: "{ title, unsaved, floating_windows, monitors, start_monitor, fixed_monitor, dialog_button_order, size, scale, monitor }",
                mutating: false,
                permission: Permission::Read,
            },
            window_state,
        ),
        (
            MethodSchema {
                name: "editor.reopen_session",
                tool: "editor_reopen_session",
                description: "Inspect or resolve the saved-document offer after an unclean exit.",
                params: &[ParamSchema {
                    name: "choice",
                    kind: "string",
                    required: false,
                    description: "reopen or skip; absent only reads the pending offer.",
                }],
                result: "{ offered, level, asset_tabs, safe_mode, status }",
                mutating: true,
                permission: Permission::Tools,
            },
            reopen_session,
        ),
    ]
}

/// A localized label for the window preference choices; other keys keep their existing labels.
#[must_use]
pub fn choice_label(key: &str, value: &str) -> String {
    match (key, value) {
        ("window.start_monitor", "last_used") => tr!("ed-window-session-last-display", "Last used display"),
        ("window.start_monitor", "primary") => tr!("ed-window-session-primary-display", "Primary display"),
        ("window.start_monitor", "fixed") => tr!("ed-window-session-fixed-display", "Fixed display"),
        ("ui.dialog_button_order", "platform") => tr!("ed-window-session-platform-order", "Platform order"),
        ("ui.dialog_button_order", "accept_first") => tr!(
            "ed-window-session-accept-before",
            "Accepting action before other actions"
        ),
        ("ui.dialog_button_order", "accept_last") => tr!(
            "ed-window-session-accept-after",
            "Accepting action after other actions"
        ),
        (k, value) if k == crate::level_storage::LEVEL_ENTITY_FILES_PREF => {
            crate::level_storage::choice_label_for_pref(value).unwrap_or_else(|| value.to_owned())
        }
        _ => crate::editor_prefs::PREFS
            .iter()
            .find(|def| def.key == key)
            .and_then(|def| match def.kind {
                crate::editor_prefs::PrefKind::Choice(choices) => choices.iter().find(|c| **c == value),
                _ => None,
            })
            .map_or_else(
                || value.to_owned(),
                |choice| crate::l10n::table_text(&crate::l10n::table_key("ed-pref-choice", choice), choice),
            ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world(root: &Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.to_owned()),
        });
        world.init_resource::<EditorPreferences>();
        world
    }

    fn set(world: &mut World, key: &str, value: &str) {
        world
            .resource_mut::<EditorPreferences>()
            .set(key, &PrefValue::Text(value.to_owned()))
            .expect("preference");
    }

    fn record() -> WindowRecord {
        WindowRecord {
            monitor: Some("Left".into()),
            position: Some((80, 40)),
            size: (1280, 720),
            fullscreen: false,
            maximized: false,
            level: None,
            asset_tabs: vec!["assets/missing.material.ron".into()],
        }
    }

    #[test]
    fn monitor_preferences_choose_last_primary_fixed_and_missing_fallback() {
        let mut world = world(Path::new("project"));
        let monitors = [
            MonitorInfo {
                name: Some("Left".into()),
                position: (0, 0),
                size: (1920, 1080),
                primary: false,
            },
            MonitorInfo {
                name: Some("Main".into()),
                position: (1920, 0),
                size: (1920, 1080),
                primary: true,
            },
        ];
        let saved = record();
        assert_eq!(
            preferred_placement(&world, &saved, &monitors).position,
            Some((80, 40))
        );
        set(&mut world, "window.start_monitor", "primary");
        let primary = preferred_placement(&world, &saved, &monitors);
        assert_eq!(primary.monitor, Some(1));
        assert_eq!(primary.position, Some((2240, 180)));
        set(&mut world, "window.start_monitor", "fixed");
        set(&mut world, "window.fixed_monitor", "Left");
        assert_eq!(preferred_placement(&world, &saved, &monitors).monitor, Some(0));
        set(&mut world, "window.fixed_monitor", "Gone");
        assert_eq!(preferred_placement(&world, &saved, &monitors), primary);
        assert_eq!(preferred_placement(&world, &saved, &[]).monitor, None);
    }

    #[test]
    fn initial_launch_centers_a_fixed_monitor_in_logical_points() {
        let world = world(Path::new("project"));
        let monitors = [MonitorInfo {
            name: Some("Main".into()),
            position: (0, 0),
            size: (3024, 1964),
            primary: true,
        }];
        let fresh = initial_launch(&world, None, &monitors, &[2.0]);
        assert_eq!(fresh.size, (1280, 800));
        assert_eq!(fresh.position, Some((116, 91)));
        assert!(!fresh.monitor_unknown);
        assert_eq!(fresh.min_inner, (904, 240));

        let mut saved = record();
        saved.monitor = Some("Main".into());
        saved.size = (2560, 1600);
        saved.position = Some((200, 100));
        let kept = initial_launch(&world, Some(&saved), &monitors, &[2.0]);
        assert_eq!(kept.size, (1280, 800));
        assert_eq!(kept.position, Some((100, 50)));

        let unknown = initial_launch(&world, None, &[], &[]);
        assert!(unknown.monitor_unknown);
        assert_eq!(unknown.size, (1440, 900));
        assert_eq!(unknown.position, None);
    }

    #[test]
    fn button_order_defaults_to_the_host_and_explicit_choices_apply_immediately() {
        let mut world = world(Path::new("project"));
        assert_eq!(accept_first(&world), cfg!(windows));
        let ctx = egui::Context::default();
        set(&mut world, "ui.dialog_button_order", "accept_first");
        sync_dialog_order(&ctx, &world);
        assert!(accept_first(&world));
        assert!(accept_first_in(&ctx));
        set(&mut world, "ui.dialog_button_order", "accept_last");
        sync_dialog_order(&ctx, &world);
        assert!(!accept_first(&world));
        assert!(!accept_first_in(&ctx));
    }

    #[test]
    fn reopen_choices_preserve_unsaved_work_safe_mode_and_project_boundaries() {
        let root = Path::new("project");
        let mut world = world(root);
        offer(&mut world, root, record());
        world.insert_resource(crate::save_all_dialog::ShellDocuments {
            rows: vec![crate::save_all_dialog::DirtyDoc {
                id: "settings".into(),
                kind: "settings".into(),
                label: "Settings".into(),
                path: None,
                can_save: false,
                note: None,
            }],
            ..Default::default()
        });
        let dirty = reopen_session(&mut world, &json!({"choice": "reopen"})).expect_err("dirty refusal");
        assert_eq!(dirty.data.expect("reason")["reason"], "session_restore_dirty");
        assert_eq!(offer_state(&world)["offered"], true);
        world.remove_resource::<crate::save_all_dialog::ShellDocuments>();
        world.insert_resource(crate::safe_mode::SafeMode::new(true, false));
        assert!(!automatic_reopen_allowed(&world));
        let safe = reopen_session(&mut world, &json!({"choice": "reopen"})).expect_err("safe refusal");
        assert_eq!(safe.data.expect("reason")["reason"], "session_restore_safe_mode");
        world.remove_resource::<crate::safe_mode::SafeMode>();
        world.resource_mut::<crate::agent_ext::EditorProject>().root = Some("another-project".into());
        assert_eq!(offer_state(&world)["offered"], false);
        assert!(reopen_session(&mut world, &json!({"choice": "reopen"})).is_err());
        world.resource_mut::<crate::agent_ext::EditorProject>().root = Some(root.into());
        assert_eq!(
            reopen_session(&mut world, &json!({"choice": "skip"})).expect("skip")["offered"],
            false
        );
        assert!(world.get_resource::<crate::window_state::ReopenQueue>().is_none());
    }

    #[test]
    fn wrong_typed_or_unknown_session_choices_preserve_the_offer() {
        let root = Path::new("project");
        let mut world = world(root);
        offer(&mut world, root, record());
        for params in [json!({"choice": 7}), json!({"choice": "unknown"})] {
            assert!(reopen_session(&mut world, &params).is_err());
            assert_eq!(offer_state(&world)["offered"], true);
        }
        assert_eq!(
            reopen_session(&mut world, &json!({})).expect("read")["offered"],
            true
        );
    }
    #[test]
    fn recovery_buttons_are_named_and_keyboard_operable_at_two_scales() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        for scale in [1.0, 1.75] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let root = Path::new("project");
            let mut world = world(root);
            offer(&mut world, root, record());
            frame(&ctx, [1000.0, 700.0], vec![], |ui| {
                recovery_dialog(ui.ctx(), &mut world)
            });
            tab_to(&ctx, [1000.0, 700.0], "Skip", false, 12, |ui| {
                recovery_dialog(ui.ctx(), &mut world)
            });
            frame(
                &ctx,
                [1000.0, 700.0],
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                |ui| recovery_dialog(ui.ctx(), &mut world),
            );
            assert_eq!(offer_state(&world)["offered"], false);
        }
    }
    #[test]
    fn save_confirmation_buttons_follow_the_preference_in_the_accessibility_tree() {
        use crate::canvas_keys::test_input::frame;
        for first in [true, false] {
            let ctx = egui::Context::default();
            let mut world = world(Path::new("project"));
            set(
                &mut world,
                "ui.dialog_button_order",
                if first { "accept_first" } else { "accept_last" },
            );
            crate::save_all_dialog::open_dialog(&mut world, crate::save_all_dialog::SavePurpose::SaveAll);
            let extra = vec![crate::save_all_dialog::DirtyDoc {
                id: "shell:document".into(),
                kind: "settings".into(),
                label: "Document".into(),
                path: None,
                can_save: false,
                note: None,
            }];
            frame(&ctx, [1000.0, 700.0], vec![], |ui| {
                crate::save_all_dialog::dialog_window(ui.ctx(), &mut world, &extra)
            });
            let tree = frame(&ctx, [1000.0, 700.0], vec![], |ui| {
                crate::save_all_dialog::dialog_window(ui.ctx(), &mut world, &extra)
            });
            let position = |name: &str| {
                tree.nodes
                    .iter()
                    .find_map(|(_, node)| {
                        (node.role() == egui::accesskit::Role::Button && node.label() == Some(name))
                            .then(|| node.bounds().map(|rect| rect.x0))
                            .flatten()
                    })
                    .unwrap_or_else(|| panic!("missing button {name}"))
            };
            let save = position("Save selected");
            assert_eq!(save < position("Cancel"), first);
            assert_eq!(save < position("Don't save"), first);
        }
    }
    #[test]
    fn safe_mode_keeps_the_offer_visible_with_reopen_disabled() {
        use crate::canvas_keys::test_input::frame;
        let ctx = egui::Context::default();
        let root = Path::new("project");
        let mut world = world(root);
        world.insert_resource(crate::safe_mode::SafeMode::new(true, false));
        offer(&mut world, root, record());
        frame(&ctx, [1000.0, 700.0], vec![], |ui| {
            recovery_dialog(ui.ctx(), &mut world)
        });
        let tree = frame(&ctx, [1000.0, 700.0], vec![], |ui| {
            recovery_dialog(ui.ctx(), &mut world)
        });
        let reopen = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == egui::accesskit::Role::Button && node.label() == Some("Reopen"))
            .expect("reopen action");
        assert!(reopen.1.is_disabled());
        let skip = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == egui::accesskit::Role::Button && node.label() == Some("Skip"))
            .expect("skip action");
        assert!(!skip.1.is_disabled());
        assert_eq!(offer_state(&world)["offered"], true);
    }
}
