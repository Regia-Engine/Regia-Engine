// SPDX-License-Identifier: MPL-2.0
//! Project upgrade confirmation with source archive backup (P-327, ADR-11497).

use std::path::{Path, PathBuf};

use regia_ecs::prelude::*;
use regia_project_upgrade::upgrade_project::{
    ProjectUpgradePlan, ProjectUpgradeResult, inspect_project, upgrade_for_editor,
};
use serde_json::{Value, json};

#[derive(Resource)]
struct PendingUpgrade {
    root: PathBuf,
    backup: bool,
    /// What the upgrade changes, from the inspection.
    plan: ProjectUpgradePlan,
    error: String,
    load_startup_mods: bool,
    /// False until the dialog has been drawn once. The frame that opened the project (an Enter
    /// in the project browser or the samples browser) must not also confirm or cancel it.
    armed: bool,
    worker: Option<crossbeam_channel::Receiver<Result<ProjectUpgradeResult, String>>>,
}

/// The upgrade that opened the current project from the dialog. The dialog shows it until the
/// user closes it: where the backup is, and which release notes to read.
#[derive(Resource)]
struct FinishedUpgrade(ProjectUpgradeResult);

/// Inspects an open request once and stages a confirmation when an upgrade is needed.
///
/// # Errors
/// Invalid/newer project requirements, unreadable files, or `upgrade_required` while waiting
/// for confirmation. Inspection never writes project content.
pub fn prepare(world: &mut World, root: &Path) -> Result<(), String> {
    let _span = tracing::info_span!("project_upgrade_inspect").entered();
    if in_progress(world) {
        return Err("upgrade_in_progress: wait for the confirmed upgrade to finish".into());
    }
    let plan = inspect_project(root).map_err(|err| err.to_string())?;
    if plan.required {
        world.insert_resource(PendingUpgrade {
            root: root.to_path_buf(),
            backup: true,
            plan,
            error: String::new(),
            load_startup_mods: false,
            armed: false,
            worker: None,
        });
        return Err("upgrade_required: confirm the project upgrade".into());
    }
    cancel(world);
    Ok(())
}

/// Whether a confirmed GUI upgrade still owns a completion channel.
pub(crate) fn in_progress(world: &World) -> bool {
    world
        .get_resource::<PendingUpgrade>()
        .is_some_and(|pending| pending.worker.is_some())
}

/// Opens the startup project, removing its provisional root if opening fails or awaits approval.
///
/// # Errors
/// The project cannot be opened, or an upgrade confirmation is pending. Canceling that
/// confirmation leaves the startup browser visible.
pub fn open_initial_project(world: &mut World, root: &Path) -> Result<crate::project::OpenedProject, String> {
    let result = crate::project::open_project(world, root);
    match &result {
        Ok(_) => {
            world.remove_resource::<StartupRefusal>();
        }
        Err(err) => {
            if let Some(mut pending) = world.get_resource_mut::<PendingUpgrade>() {
                pending.load_startup_mods = true;
            }
            world.remove_resource::<crate::guarded_save::ProjectSession>();
            world.insert_resource(crate::agent_ext::EditorProject { root: None });
            world.insert_resource(StartupRefusal(err.clone()));
        }
    }
    result
}

/// Why the startup `--project` did not open, kept until a startup open succeeds.
#[derive(Resource)]
struct StartupRefusal(String);

/// The error of the startup `--project` open, when it was refused or awaits an upgrade
/// confirmation. The headless editor has no dialog, so it exits with this error instead of
/// running on with no project open.
#[must_use]
pub fn startup_refusal(world: &World) -> Option<&str> {
    world
        .get_resource::<StartupRefusal>()
        .map(|refusal| refusal.0.as_str())
}

pub(crate) fn finish_open(world: &mut World, root: &Path) -> Result<crate::project::OpenedProject, String> {
    let load_mods = world
        .get_resource::<PendingUpgrade>()
        .is_some_and(|pending| pending.load_startup_mods);
    let opened = crate::project::open_project(world, root)?;
    if load_mods && !crate::safe_mode::enabled(world) && !crate::guarded_save::is_read_only(world) {
        crate::lua_mods::load_project_mods(world, &opened.root);
    }
    Ok(opened)
}

/// The pending confirmation for the agent, or `None` when no upgrade is offered.
#[must_use]
pub fn prompt(world: &World) -> Option<Value> {
    world.get_resource::<PendingUpgrade>().map(|pending| {
        json!({
            "root": pending.root.display().to_string(),
            "upgrade_required": true,
            "backup": pending.backup,
            "files": pending.plan.files,
            "engine_from": pending.plan.engine_from,
            "engine_to": pending.plan.engine_to,
            "project_files": pending.plan.project_files,
            "release_notes": pending.plan.release_notes,
            "warnings": pending.plan.warnings,
            "upgrading": pending.worker.is_some(),
        })
    })
}

/// Cancels an offered upgrade without changing project files.
pub fn cancel(world: &mut World) {
    if !in_progress(world) {
        world.remove_resource::<PendingUpgrade>();
    }
}

/// Applies the confirmed upgrade before opening the project, using the CLI's migrators.
///
/// # Errors
/// Backup, migration, or opening the upgraded project failed. A backup failure makes no
/// migration writes. A completed archive is retained if a later step fails.
pub fn confirm(world: &mut World, root: &Path, backup: bool) -> Result<Value, String> {
    if in_progress(world) {
        return Err("upgrade_in_progress: wait for the confirmed upgrade to finish".into());
    }
    let root = root.canonicalize().map_err(|err| err.to_string())?;
    let session = if crate::guarded_save::try_has_state(&root)? {
        Some(crate::guarded_save::for_open(world, &root)?)
    } else {
        None
    };
    let done = apply(&root, backup, session)?;
    let opened =
        finish_open(world, &root).map_err(|err| format!("{err}; backup archive: {}", archive_text(&done)))?;
    cancel(world);
    Ok(json!({
        "root": opened.root.display().to_string(),
        "warning": opened.warning,
        "backup_archive": done.archive.map(|path| path.display().to_string()),
        "engine_to": done.plan.engine_to,
        "project_files": done.plan.project_files,
        "release_notes": done.plan.release_notes,
    }))
}

/// Upgrades the project at `root` under `session`, its writer lease. A project no editor has
/// opened for writing has none ([`crate::guarded_save::try_has_state`]): making it here would leave it
/// behind when the upgrade is refused, and would keep the state folder of an older engine from
/// taking its new name.
fn apply(
    root: &Path,
    backup: bool,
    session: Option<crate::guarded_save::ProjectSession>,
) -> Result<ProjectUpgradeResult, String> {
    if let Some(session) = &session {
        session.check_revision().map_err(|e| e.to_string())?;
    }
    upgrade_for_editor(root, backup).map_err(|err| err.to_string())
}

/// [`confirm`]'s upgrade without a world, for the dialog's worker thread.
pub(crate) fn apply_in_background(root: &Path, backup: bool) -> Result<ProjectUpgradeResult, String> {
    let session = if crate::guarded_save::try_has_state(root)? {
        Some(crate::guarded_save::ProjectSession::open(root).map_err(|e| e.to_string())?)
    } else {
        None
    };
    apply(root, backup, session)
}

/// The backup archive's path for a message.
#[doc(hidden)]
#[must_use]
pub fn archive_text(done: &ProjectUpgradeResult) -> String {
    done.archive
        .as_ref()
        .map_or_else(|| "disabled".to_owned(), |path| path.display().to_string())
}

/// Stable upgrade errors over the editor dispatcher.
pub(crate) fn rpc_error(message: String) -> regia_agent::protocol::RpcError {
    let prefix = message.split(':').next().unwrap_or("");
    let code = match prefix {
        "backup_failed"
        | "format_newer"
        | "engine_too_old"
        | "engine_pin_unmovable"
        | "engine_dep_layout"
        | "upgrade_unsupported"
        | "manifest_invalid"
        | "engine_requirement_invalid"
        | "upgrade_in_progress"
        | "project_read_only"
        | "project_revision_conflict"
        | "project_save_failed" => prefix,
        _ => "project_upgrade_failed",
    };
    regia_agent::protocol::RpcError::new(
        regia_agent::protocol::INVALID_PARAMS,
        code,
        &message,
        "review the upgrade prompt and check project permissions and free disk space",
    )
}

/// Draws the staged confirmation. Idle frames never scan or read project files.
///
/// Enter confirms, Escape cancels, and Tab/Space reach the backup checkbox and buttons. Keys
/// take effect from the dialog's second frame, so the Enter that opened the project does not
/// also confirm its upgrade.
/// Uses the editor's current egui theme for every control. After the upgrade the same place shows
/// what was done until it is closed.
pub fn window(ctx: &egui::Context, world: &mut World) -> Option<crate::project::OpenedProject> {
    finished_window(ctx, world);
    let accept_first = crate::window_session::accept_first(world);
    let mut pending = world.get_resource_mut::<PendingUpgrade>()?;
    let _span = tracing::info_span!(target: "regia_editor", "project_upgrade_dialog").entered();
    let completed = pending
        .worker
        .as_ref()
        .and_then(|receiver| match receiver.try_recv() {
            Ok(result) => Some(result),
            Err(crossbeam_channel::TryRecvError::Empty) => None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                Some(Err("project_upgrade_failed: upgrade worker disconnected".into()))
            }
        });
    if let Some(result) = completed {
        pending.worker = None;
        match result {
            Ok(done) => {
                let root = pending.root.clone();
                match finish_open(world, &root) {
                    Ok(opened) => {
                        world.insert_resource(FinishedUpgrade(done));
                        ctx.request_repaint();
                        return Some(opened);
                    }
                    Err(err) => {
                        world.insert_resource(PendingUpgrade {
                            root,
                            backup: true,
                            plan: ProjectUpgradePlan::default(),
                            error: format!("{err}; backup archive: {}", archive_text(&done)),
                            load_startup_mods: false,
                            armed: false,
                            worker: None,
                        });
                        return None;
                    }
                }
            }
            Err(err) => pending.error = err,
        }
    }
    let busy = pending.worker.is_some();
    // Keys count from the dialog's second frame on, and only fresh presses (not a held key's
    // repeats): a confirmed migration cannot be canceled.
    let armed = std::mem::replace(&mut pending.armed, true);
    let mut apply = false;
    let mut dismiss = false;
    egui::Modal::new(egui::Id::new("project_upgrade_confirmation")).show(ctx, |ui| {
        ui.heading(tr!("ed-project-upgrade-title", "Upgrade project"));
        ui.label(tr!(
            "ed-project-upgrade-target",
            "{ $path } needs an upgrade for engine { $engine }.",
            path = pending.root.display(),
            engine = regia_core::engine_version::CURRENT
        ));
        ui.label(tr!(
            "ed-project-upgrade-count",
            "Content documents to migrate: { $count }. Upgrades may change project files.",
            count = pending.plan.files
        ));
        plan_details(ui, &pending.plan);
        ui.add_enabled_ui(!busy, |ui| {
            ui.checkbox(
                &mut pending.backup,
                tr!(
                    "ed-project-upgrade-backup",
                    "Back up project sources before upgrading"
                ),
            );
        });
        ui.weak(tr!(
            "ed-project-upgrade-archive",
            "The .tar archive is saved beside the project. Build output and caches are excluded."
        ));
        if !pending.error.is_empty() {
            ui.colored_label(ui.visuals().error_fg_color, &pending.error);
        }
        if busy {
            let running = tr!("ed-project-upgrade-running", "Upgrading project…");
            crate::brand_motion::working(ui, "project_upgrade", Some(&running));
            ctx.request_repaint();
        } else {
            ui.horizontal(|ui| {
                for accepting in if accept_first { [true, false] } else { [false, true] } {
                    if accepting {
                        apply = ui
                            .button(tr!("ed-project-upgrade-confirm", "Upgrade and open"))
                            .clicked();
                    } else {
                        dismiss = ui.button(tr!("ed-project-upgrade-cancel", "Cancel")).clicked();
                    }
                }
            });
            if armed {
                ui.input(|input| {
                    let fresh = |wanted: egui::Key| {
                        input.events.iter().any(|event| {
                            matches!(event, egui::Event::Key { key, pressed: true, repeat: false, .. } if *key == wanted)
                        })
                    };
                    dismiss |= fresh(egui::Key::Escape);
                    apply |= !dismiss && fresh(egui::Key::Enter);
                });
            }
        }
    });
    let root = pending.root.clone();
    let backup = pending.backup;
    if dismiss {
        cancel(world);
    } else if apply {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        match std::thread::Builder::new()
            .name("project-upgrade".into())
            .spawn(move || {
                let _ = sender.send(apply_in_background(&root, backup));
            }) {
            Ok(_) => {
                if let Some(mut pending) = world.get_resource_mut::<PendingUpgrade>() {
                    pending.worker = Some(receiver);
                }
                ctx.request_repaint();
            }
            Err(err) => {
                if let Some(mut pending) = world.get_resource_mut::<PendingUpgrade>() {
                    pending.error = format!("project_upgrade_failed: {err}");
                }
            }
        }
    }
    None
}

/// Rows of the dialog's lists before they scroll.
const LIST_HEIGHT: f32 = 140.0;

/// One path or note per line, scrolling when there are many.
fn list(ui: &mut egui::Ui, id: &str, rows: &[String]) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .max_height(LIST_HEIGHT)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for row in rows {
                ui.monospace(row);
            }
        });
}

/// What the upgrade changes beside the content documents.
fn plan_details(ui: &mut egui::Ui, plan: &ProjectUpgradePlan) {
    if let Some(to) = &plan.engine_to {
        ui.label(tr!(
            "ed-project-upgrade-engine",
            "The engine dependencies move from { $from } to { $to }.",
            from = plan.engine_from.join(", "),
            to = to
        ));
    }
    if !plan.project_files.is_empty() {
        ui.label(tr!("ed-project-upgrade-files", "Project files that change:"));
        list(ui, "project_upgrade_files", &plan.project_files);
    }
    for warning in &plan.warnings {
        ui.colored_label(ui.visuals().warn_fg_color, warning);
    }
}

/// The result of an upgrade confirmed in the dialog: the backup and the release notes to read.
fn finished_window(ctx: &egui::Context, world: &mut World) {
    let Some(FinishedUpgrade(done)) = world.get_resource::<FinishedUpgrade>() else {
        return;
    };
    let mut close = false;
    let response = egui::Modal::new(egui::Id::new("project_upgrade_finished")).show(ctx, |ui| {
        ui.heading(tr!("ed-project-upgrade-done", "Project upgraded"));
        finished_details(ui, done);
        close = ui.button(tr!("ed-project-upgrade-close", "Close")).clicked();
    });
    if close || response.should_close() {
        world.remove_resource::<FinishedUpgrade>();
    }
}

/// The body of [`finished_window`].
fn finished_details(ui: &mut egui::Ui, done: &ProjectUpgradeResult) {
    if let Some(to) = &done.plan.engine_to {
        ui.label(tr!(
            "ed-project-upgrade-done-engine",
            "The engine dependencies are now { $to }. The next build fetches it.",
            to = to
        ));
    }
    match &done.archive {
        Some(path) => ui.label(tr!(
            "ed-project-upgrade-done-backup",
            "Backup: { $path }",
            path = path.display()
        )),
        None => ui.label(tr!(
            "ed-project-upgrade-done-no-backup",
            "No backup archive was made. Migrated files have a .bak copy beside them."
        )),
    };
    if !done.plan.release_notes.is_empty() {
        ui.label(tr!(
            "ed-project-upgrade-done-notes",
            "Release notes to read, in the engine's repository:"
        ));
        list(ui, "project_upgrade_notes", &done.plan.release_notes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: egui::Key, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn key_up(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// One editor frame of the dialog with `events`.
    fn frame(
        ctx: &egui::Context,
        world: &mut World,
        events: Vec<egui::Event>,
    ) -> Option<crate::project::OpenedProject> {
        let mut opened = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| opened = window(ui.ctx(), world),
        );
        output.textures_delta.clear();
        opened
    }

    fn old_project(tag: &str) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(tag);
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"Keys\"\nengine = \"0.6\"\n",
        )
        .expect("manifest");
        dir
    }

    /// The Enter that opened a recent project (or a sample) reaches the dialog in the same
    /// frame. It must not start the migration, which cannot be canceled once begun.
    #[test]
    fn the_enter_that_opened_the_project_does_not_confirm_the_upgrade() {
        let dir = old_project("upgrade-same-frame-enter");
        let manifest = std::fs::read(dir.join("Regia.toml")).expect("manifest");
        let mut world = World::new();
        assert!(
            prepare(&mut world, &dir)
                .expect_err("confirmation")
                .starts_with("upgrade_required:")
        );
        let ctx = egui::Context::default();
        assert!(frame(&ctx, &mut world, vec![key(egui::Key::Enter, false)]).is_none());
        assert!(!in_progress(&world), "the opening Enter started the upgrade");
        // A held Enter repeats on the next frames; only a new press confirms.
        assert!(frame(&ctx, &mut world, vec![key(egui::Key::Enter, true)]).is_none());
        assert!(!in_progress(&world), "a repeated Enter started the upgrade");
        // Escape in the opening frame is ignored too; the user still sees the dialog.
        cancel_and_reopen_after_escape(&ctx, &mut world, &dir);
        assert_eq!(
            prompt(&world).map(|p| p["upgrading"].clone()),
            Some(Value::Bool(false))
        );
        assert_eq!(
            std::fs::read(dir.join("Regia.toml")).expect("manifest"),
            manifest,
            "no project file changes before a confirmation"
        );
        // egui rewrites `repeat` from whether the key is already down, so the Escape that
        // was ignored on the opening frame is still held. Releasing it must not cancel.
        // A new press on a later frame must.
        assert!(frame(&ctx, &mut world, vec![key_up(egui::Key::Escape)]).is_none());
        assert!(prompt(&world).is_some(), "releasing Escape must not cancel");
        assert!(frame(&ctx, &mut world, vec![key(egui::Key::Escape, false)]).is_none());
        assert!(prompt(&world).is_none());
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    fn cancel_and_reopen_after_escape(ctx: &egui::Context, world: &mut World, dir: &Path) {
        cancel(world);
        assert!(prompt(world).is_none());
        assert!(prepare(world, dir).is_err());
        assert!(frame(ctx, world, vec![key(egui::Key::Escape, false)]).is_none());
        assert!(
            prompt(world).is_some(),
            "the Escape of the opening frame must not dismiss the new dialog"
        );
    }

    #[test]
    fn keyboard_confirmation_runs_worker_and_finishes_opening() {
        let dir = regia_test_utils::unique_temp_dir("upgrade-keyboard-worker");
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"Worker\"\nengine = \"0.6\"\n",
        )
        .expect("manifest");
        let recent = regia_test_utils::unique_temp_dir("upgrade-worker-recent");
        crate::project::set_recent_file_for_tests(recent.join("recent.ron"));
        let mut world = World::new();
        assert!(
            prepare(&mut world, &dir)
                .expect_err("confirmation")
                .starts_with("upgrade_required:")
        );
        // Opt out here: archive publication and the default-on choice are covered through
        // the dispatcher. This test exercises the GUI worker and its deterministic completion.
        world.resource_mut::<PendingUpgrade>().backup = false;
        let ctx = egui::Context::default();
        // The dialog's first frame shows it; a key press needs a frame of its own (the Enter
        // that opened the project must not also confirm the upgrade).
        assert!(frame(&ctx, &mut world, Vec::new()).is_none());
        let mut opened = frame(&ctx, &mut world, vec![key(egui::Key::Enter, false)]);
        if opened.is_none() {
            assert!(in_progress(&world));
            assert!(
                confirm(&mut world, &dir, false)
                    .expect_err("busy")
                    .starts_with("upgrade_in_progress:")
            );
            cancel(&mut world);
            assert!(
                in_progress(&world),
                "a confirmed upgrade keeps its receiver until completion"
            );
            let receiver = world
                .resource::<PendingUpgrade>()
                .worker
                .as_ref()
                .expect("worker")
                .clone();
            let result = receiver.recv().expect("worker completed");
            assert!(result.is_ok(), "{result:?}");
            // Put the completed reply back for the UI's normal polling path, with no sleeps or
            // clock budget. The receive above synchronizes with the worker's final action.
            let (sender, receiver) = crossbeam_channel::bounded(1);
            sender.send(result).expect("completion");
            world.resource_mut::<PendingUpgrade>().worker = Some(receiver);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                if let Some(root) = window(ui.ctx(), &mut world) {
                    opened = Some(root);
                }
            });
            output.textures_delta.clear();
        }
        assert_eq!(
            opened.map(|project| project.root),
            Some(dir.canonicalize().expect("canonical"))
        );
        assert!(prompt(&world).is_none());
        // What was done stays on screen until it is closed.
        let done = world.resource::<FinishedUpgrade>();
        assert!(!done.0.plan.release_notes.is_empty());
        assert!(frame(&ctx, &mut world, Vec::new()).is_none());
        assert!(world.contains_resource::<FinishedUpgrade>());
        assert!(frame(&ctx, &mut world, vec![key(egui::Key::Escape, false)]).is_none());
        assert!(!world.contains_resource::<FinishedUpgrade>());
        std::fs::remove_dir_all(dir).expect("cleanup");
        std::fs::remove_dir_all(recent).expect("recent cleanup");
    }
}
