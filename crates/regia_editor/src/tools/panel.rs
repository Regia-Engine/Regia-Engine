// SPDX-License-Identifier: MPL-2.0
//! The Tools panel (`Panel::Tool`, ADR-1523): the tool list with launch and stop on the left,
//! the selected tool on the right (tasks, its own view, log, provided methods). It draws the
//! [`ToolHost`] resource the `editor.tool_*` methods change, so a person and an agent see one
//! state.

use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regia_ecs::prelude::*;

use super::host::{TaskState, ToolHost, ToolRuntime, ToolStatus, ViewItem};
use super::manifest::DiscoveredTool;

/// How often the panel repaints while a tool runs a task or has a call in flight.
const BUSY_REPAINT: Duration = Duration::from_millis(250);

/// Interns a tool id as `&'static str` once per distinct id for `Panel::ToolView`.
#[must_use]
pub fn intern_tool_id(id: &str) -> &'static str {
    static INTERNED: OnceLock<Mutex<BTreeSet<&'static str>>> = OnceLock::new();
    let mut set = INTERNED
        .get_or_init(|| Mutex::new(BTreeSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&existing) = set.get(id) {
        return existing;
    }
    let leaked: &'static str = Box::leak(id.to_owned().into_boxed_str());
    set.insert(leaked);
    leaked
}

/// The dock tab title for `Panel::ToolView(id)`: the manifest title when installed, otherwise
/// `<id> (not installed)` (or `<id> (invalid)` for a refused manifest).
#[must_use]
pub fn tool_view_tab_title(world: &World, id: &str) -> String {
    let Some(host) = world.get_resource::<ToolHost>() else {
        return format!("{id} (not installed)");
    };
    match host.find(id) {
        Some(tool) => match &tool.manifest {
            Ok(manifest) => manifest.title().to_owned(),
            Err(_) => format!("{id} (invalid)"),
        },
        None => format!("{id} (not installed)"),
    }
}

/// What a click in the panel asks for; applied after drawing (a launch needs the world).
enum Action {
    Select(String),
    Launch(String),
    Stop(String, bool),
    Click(String, String),
    OpenTab(String),
    OpenExtensions,
    Change(String, String, Value),
    Refresh,
    /// `true` stores a yes for the pending grant and launches; `false` stores a no.
    Grant(bool),
}

#[derive(Resource, Default)]
struct ViewUi {
    images: super::images::ImageCache,
    effects: FrameEffects,
}

#[derive(Default)]
struct FrameEffects {
    frame: Option<u64>,
    seen: BTreeSet<(String, String)>,
}

impl FrameEffects {
    fn take(&mut self, frame: u64, key: (String, String)) -> bool {
        if self.frame != Some(frame) {
            self.frame = Some(frame);
            self.seen.clear();
        }
        self.seen.insert(key)
    }
}

impl Action {
    fn key(&self) -> (String, String) {
        match self {
            Self::Select(id) => (id.clone(), "select".into()),
            Self::Launch(id) => (id.clone(), "launch".into()),
            Self::Stop(id, _) => (id.clone(), "stop".into()),
            Self::Click(id, item) | Self::Change(id, item, _) => (id.clone(), format!("item:{item}")),
            Self::OpenTab(id) => (id.clone(), "open_tab".into()),
            Self::OpenExtensions => (String::new(), "open_extensions".into()),
            Self::Refresh => (String::new(), "refresh".into()),
            Self::Grant(_) => (String::new(), "grant".into()),
        }
    }
}

/// Draws the Tools panel.
pub fn tools_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::trace_span!(target: "regia_editor", "tools_panel").entered();
    let mut state = world.remove_resource::<ViewUi>().unwrap_or_default();
    crate::generative_asset::entry(ui, world);
    let project = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone());
    let mut actions = Vec::new();
    {
        let mut host = world.get_resource_or_insert_with(ToolHost::default);
        host.ensure_discovered(project.as_deref());
        if host.selected.is_none() {
            host.selected = host.discovered().first().map(DiscoveredTool::id);
        }
        draw(ui, &host, &mut actions, &mut state.images);
        if host.is_busy() {
            ui.ctx().request_repaint_after(BUSY_REPAINT);
        }
    }
    if !ui.is_sizing_pass() {
        for action in actions {
            if state.effects.take(ui.ctx().cumulative_frame_nr(), action.key()) {
                apply(world, action, project.as_deref());
            }
        }
    }
    world.insert_resource(state);
}

/// Draws one tool's view in its own dock tab (`Panel::ToolView(id)`, ADR-15350). When no tool
/// manifest with `id` is installed, draws a "not installed" stub with Refresh and Extensions links.
pub fn tool_view_panel(ui: &mut egui::Ui, world: &mut World, id: &str) {
    let mut state = world.remove_resource::<ViewUi>().unwrap_or_default();
    let project = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone());
    let mut actions = Vec::new();
    {
        let mut host = world.get_resource_or_insert_with(ToolHost::default);
        host.ensure_discovered(project.as_deref());
        if let Some(error) = &host.last_error {
            let color = crate::theme::tone(
                ui.ctx(),
                crate::theme::Tone::Error,
                egui::Color32::from_rgb(220, 90, 80),
            );
            ui.colored_label(
                color,
                crate::controls::status_line(crate::theme::Tone::Error, error),
            );
            ui.separator();
        }
        match host.find(id) {
            Some(tool) => {
                egui::ScrollArea::vertical()
                    .id_salt(("tool-view-scroll", id))
                    .show(ui, |ui| {
                        draw_tool(ui, &host, tool, &mut actions, false, &mut state.images);
                    });
            }
            None => {
                draw_missing_tool_stub(ui, id, &mut actions);
            }
        }
        if host.is_busy() {
            ui.ctx().request_repaint_after(BUSY_REPAINT);
        }
    }
    if !ui.is_sizing_pass() {
        for action in actions {
            if state.effects.take(ui.ctx().cumulative_frame_nr(), action.key()) {
                apply(world, action, project.as_deref());
            }
        }
    }
    world.insert_resource(state);
}

/// Window ▸ Tools: opens any discovered out-of-process tool in its own dock tab
/// (`Panel::ToolView(id)`).
pub fn window_menu(ui: &mut egui::Ui, world: &mut World) {
    crate::agent_parity::menu(ui, "Tools", |ui| {
        let project = world
            .get_resource::<crate::agent_ext::EditorProject>()
            .and_then(|project| project.root.clone());
        let entries: Vec<(String, String)> = match world.get_resource_mut::<ToolHost>() {
            Some(mut host) => {
                host.ensure_discovered(project.as_deref());
                host.discovered()
                    .iter()
                    .map(|tool| {
                        let id = tool.id();
                        let title = match &tool.manifest {
                            Ok(manifest) => manifest.title().to_owned(),
                            Err(_) => format!("{id} (invalid)"),
                        };
                        (id, title)
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        if entries.is_empty() {
            ui.weak(tr!("ed-tools-no-tools-installed", "(no tools installed)"));
            return;
        }
        for (id, title) in entries {
            if crate::agent_parity::action_button_text(ui, &crate::agent_parity::WINDOW_TOOL_VIEW, title)
                .clicked()
            {
                crate::editor_layout::LayoutRequests::push(
                    world,
                    crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::ToolView(intern_tool_id(
                        &id,
                    ))),
                );
                ui.close();
            }
        }
    });
}

fn draw_missing_tool_stub(ui: &mut egui::Ui, id: &str, actions: &mut Vec<Action>) {
    ui.heading(id);
    ui.colored_label(
        ui.visuals().warn_fg_color,
        tr!(
            "ed-tools-not-installed",
            "Tool \"{ $id }\" is not installed.",
            id = id
        ),
    );
    ui.weak(tr!(
        "ed-tools-not-installed-hint",
        "Install this out-of-process add-on or place { $id }.tool.toml in the tools folder, then refresh.",
        id = id
    ));
    ui.separator();
    ui.horizontal(|ui| {
        if ui.button(tr!("ed-tools-refresh", "Refresh")).clicked() {
            actions.push(Action::Refresh);
        }
        if ui
            .button(tr!("ed-tools-open-extensions", "Open Extensions"))
            .clicked()
        {
            actions.push(Action::OpenExtensions);
        }
    });
}

fn apply(world: &mut World, action: Action, project: Option<&std::path::Path>) {
    let result = match action {
        Action::Select(id) => {
            world.resource_mut::<ToolHost>().selected = Some(id);
            Ok(())
        }
        Action::Launch(id) => super::agent::launch_tool_for_person(world, &id),
        Action::Stop(id, force) => world.resource_mut::<ToolHost>().stop(&id, force, Instant::now()),
        Action::Click(id, item) => super::agent::request_click(world, &id, &item).map(|_| ()),
        Action::Change(id, item, value) => world
            .resource_mut::<ToolHost>()
            .change(&id, &item, value)
            .map(|_| ()),
        Action::OpenTab(id) => {
            crate::editor_layout::LayoutRequests::push(
                world,
                crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::ToolView(intern_tool_id(&id))),
            );
            Ok(())
        }
        Action::OpenExtensions => {
            crate::editor_layout::LayoutRequests::push(
                world,
                crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::Extensions),
            );
            Ok(())
        }
        Action::Refresh => {
            world.resource_mut::<ToolHost>().refresh(project);
            Ok(())
        }
        Action::Grant(allow) => world.resource_mut::<ToolHost>().answer_grant(allow),
    };
    world.resource_mut::<ToolHost>().last_error = result.err().map(|e| format!("{} ({})", e.message, e.code));
}

fn status_color(ui: &egui::Ui, status: &ToolStatus) -> egui::Color32 {
    match status {
        ToolStatus::Running => egui::Color32::from_rgb(90, 190, 110),
        ToolStatus::Stopping => egui::Color32::from_rgb(220, 180, 70),
        ToolStatus::Failed(_) | ToolStatus::Crashed(_) => egui::Color32::from_rgb(220, 90, 80),
        ToolStatus::Stopped | ToolStatus::Exited(_) => ui.visuals().weak_text_color(),
    }
}

fn draw(
    ui: &mut egui::Ui,
    host: &ToolHost,
    actions: &mut Vec<Action>,
    images: &mut super::images::ImageCache,
) {
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-tools-tools", "Tools"));
        ui.weak(tr!(
            "ed-tools-found",
            "{ $len } found",
            len = host.discovered().len()
        ));
        if ui
            .add(crate::controls::floor_button(
                ui,
                tr!("ed-tools-refresh", "Refresh"),
            ))
            .clicked()
        {
            actions.push(Action::Refresh);
        }
    });
    if let Some(error) = &host.last_error {
        let kib_status_color_1 = crate::theme::tone(
            ui.ctx(),
            crate::theme::Tone::Error,
            egui::Color32::from_rgb(220, 90, 80),
        );
        ui.colored_label(
            kib_status_color_1,
            crate::controls::status_line(crate::theme::Tone::Error, error),
        );
    }
    if let Some(prompt) = &host.pending_grant {
        ui.group(|ui| {
            ui.label(prompt.text.as_str());
            ui.horizontal(|ui| {
                if ui.button(tr!("ed-tools-grant-allow", "Allow")).clicked() {
                    actions.push(Action::Grant(true));
                }
                if ui.button(tr!("ed-tools-grant-refuse", "Refuse")).clicked() {
                    actions.push(Action::Grant(false));
                }
            });
        });
    }
    ui.separator();
    if host.discovered().is_empty() {
        ui.weak(tr!("ed-tools-no-tool-manifests-put-an", "No tool manifests. Put an <id>.tool.toml in <project>/.regia/tools/, the user tools folder, or a REGIA_TOOL_PATH folder."));
        return;
    }
    ui.columns_const(|[left, right]: &mut [egui::Ui; 2]| {
        egui::ScrollArea::vertical()
            .id_salt("tools-list")
            .show(left, |ui| {
                for tool in host.discovered() {
                    let id = tool.id();
                    let status = host.status(&id);
                    let title = match &tool.manifest {
                        Ok(manifest) => manifest.title().to_string(),
                        Err(_) => format!("{id} (invalid)"),
                    };
                    ui.horizontal(|ui| {
                        ui.colored_label(status_color(ui, &status), "●");
                        let selected = host.selected.as_deref() == Some(id.as_str());
                        if ui.selectable_label(selected, title).clicked() {
                            actions.push(Action::Select(id.clone()));
                        }
                        ui.weak(status.name());
                    });
                }
            });
        let selected = host.selected.as_deref().and_then(|id| host.find(id));
        match selected {
            Some(tool) => draw_tool(right, host, tool, actions, true, images),
            None => {
                right.weak(tr!("ed-tools-select-a-tool", "Select a tool."));
            }
        }
    });
}

fn draw_tool(
    ui: &mut egui::Ui,
    host: &ToolHost,
    tool: &DiscoveredTool,
    actions: &mut Vec<Action>,
    show_open_tab: bool,
    images: &mut super::images::ImageCache,
) {
    let id = tool.id();
    let status = host.status(&id);
    let manifest = match &tool.manifest {
        Ok(manifest) => manifest,
        Err(error) => {
            ui.strong(id.as_str());
            let kib_status_color_2 = crate::theme::tone(
                ui.ctx(),
                crate::theme::Tone::Error,
                egui::Color32::from_rgb(220, 90, 80),
            );
            ui.colored_label(
                kib_status_color_2,
                crate::controls::status_line(crate::theme::Tone::Error, error),
            );
            ui.weak(tool.path.display().to_string());
            return;
        }
    };
    ui.horizontal(|ui| {
        ui.heading(manifest.title());
        if !manifest.version.is_empty() {
            ui.weak(&manifest.version);
        }
    });
    if !manifest.description.is_empty() {
        ui.label(&manifest.description);
    }
    ui.weak(format!("{} · {}", tool.source.name(), tool.path.display()));
    ui.horizontal(|ui| {
        let live = status.is_live();
        if ui
            .add_enabled(!live, egui::Button::new(tr!("ed-tools-launch", "Launch")))
            .clicked()
        {
            actions.push(Action::Launch(id.clone()));
        }
        if ui
            .add_enabled(
                status == ToolStatus::Running,
                egui::Button::new(tr!("ed-tools-stop", "Stop")),
            )
            .clicked()
        {
            actions.push(Action::Stop(id.clone(), false));
        }
        if status == ToolStatus::Stopping && ui.button(tr!("ed-tools-kill", "Kill")).clicked() {
            actions.push(Action::Stop(id.clone(), true));
        }
        if show_open_tab && ui.button(tr!("ed-tools-open-tab", "Open in tab")).clicked() {
            actions.push(Action::OpenTab(id.clone()));
        }
        // A crashed tool waiting for its relaunch: Stop cancels the relaunch.
        let restarting = host.runtime(&id).and_then(ToolRuntime::restart_at).is_some();
        if restarting
            && ui
                .button(tr!("ed-tools-cancel-restart", "Cancel restart"))
                .clicked()
        {
            actions.push(Action::Stop(id.clone(), false));
        }
        ui.colored_label(status_color(ui, &status), status_text(&status));
        if let Some(url) = &manifest.panel.url {
            ui.hyperlink_to(tr!("ed-tools-open-in-browser", "Open in browser"), url);
        }
    });
    let Some(runtime) = host.runtime(&id) else {
        return;
    };
    ui.separator();
    draw_crash(ui, runtime);
    draw_tasks(ui, runtime);
    draw_view(ui, runtime, &id, actions, images);
    egui::CollapsingHeader::new(tr!(
        "ed-tools-log-lines",
        "Log ({ $len } lines)",
        len = runtime.log_tail(super::host::LOG_LINES).len()
    ))
    .id_salt(("tool-log", &id))
    .show(ui, |ui| {
        egui::ScrollArea::vertical()
            .id_salt(("tool-log-scroll", &id))
            .max_height(200.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in runtime.log_tail(super::host::LOG_LINES) {
                    ui.monospace(line);
                }
            });
    });
    if !manifest.provides.is_empty() {
        egui::CollapsingHeader::new(tr!(
            "ed-tools-methods",
            "Methods ({ $len })",
            len = manifest.provides.len()
        ))
        .id_salt(("tool-methods", &id))
        .show(ui, |ui| {
            for method in &manifest.provides {
                ui.horizontal(|ui| {
                    ui.monospace(&method.name);
                    ui.weak(&method.permission);
                    ui.label(&method.description);
                });
            }
        });
    }
}

fn status_text(status: &ToolStatus) -> String {
    match status {
        ToolStatus::Exited(Some(code)) => format!("exited ({code})"),
        ToolStatus::Failed(message) => format!("failed: {message}"),
        ToolStatus::Crashed(reason) => format!("crashed: {reason}"),
        other => other.name().to_string(),
    }
}

/// The last crash: what happens next (the relaunch countdown, or why there is none) and the
/// log lines before it, open while the tool is crashed.
fn draw_crash(ui: &mut egui::Ui, runtime: &ToolRuntime) {
    let Some(crash) = runtime.last_crash() else {
        return;
    };
    let crashed = matches!(runtime.status(), ToolStatus::Crashed(_));
    let next = if let Some(at) = runtime.restart_at() {
        let secs = at.saturating_duration_since(Instant::now()).as_secs_f32().ceil();
        // The countdown needs a frame each second while it runs.
        ui.ctx().request_repaint_after(Duration::from_millis(250));
        tr!(
            "ed-tools-restart-in",
            "Restarting in { $secs } s (restart { $n } of { $max })",
            secs = format!("{secs:.0}"),
            n = runtime.restarts() + 1,
            max = super::host::RESTART_BACKOFF.len()
        )
    } else if crash.gave_up {
        tr!(
            "ed-tools-restart-gave-up",
            "Not restarting: it crashed after { $max } restarts in a row. Launch it again when it is fixed.",
            max = super::host::RESTART_BACKOFF.len()
        )
    } else if runtime.restart_policy() == super::manifest::RestartPolicy::Never {
        tr!(
            "ed-tools-restart-off",
            "Automatic restart is off; in a format-2 manifest, restart = on-crash under launch turns it on."
        )
    } else {
        String::new()
    };
    egui::CollapsingHeader::new(tr!(
        "ed-tools-last-crash",
        "Last crash (launch { $launch }): { $reason }",
        launch = crash.launch,
        reason = crash.reason.clone()
    ))
    .id_salt(("tool-crash", crash.launch))
    .default_open(crashed)
    .show(ui, |ui| {
        if crashed && !next.is_empty() {
            ui.label(next);
        }
        for line in &crash.log {
            ui.monospace(line);
        }
    });
}

fn draw_tasks(ui: &mut egui::Ui, runtime: &ToolRuntime) {
    for task in runtime.tasks() {
        ui.horizontal(|ui| {
            match task.fraction {
                Some(fraction) => {
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .show_percentage()
                            .text(task.label.clone())
                            .desired_width(220.0),
                    );
                }
                // The kit's indeterminate bar: a block stepping across, parked when not running
                // or under reduced motion (ADR-8705).
                None if task.state == TaskState::Running => {
                    ui.label(task.label.as_str());
                    crate::brand_motion::progress_block(ui, ("tool_task", &task.label), 160.0);
                }
                None => {
                    ui.add(
                        egui::ProgressBar::new(0.0)
                            .text(task.label.clone())
                            .desired_width(220.0),
                    );
                }
            }
            ui.weak(task.state.name());
            if !task.message.is_empty() {
                ui.label(&task.message);
            }
        });
    }
}

fn draw_view(
    ui: &mut egui::Ui,
    runtime: &ToolRuntime,
    id: &str,
    actions: &mut Vec<Action>,
    images: &mut super::images::ImageCache,
) {
    if runtime.view().is_empty() {
        return;
    }
    ui.separator();
    let running = *runtime.status() == ToolStatus::Running;
    for item in runtime.view() {
        match item {
            ViewItem::Heading(text) => {
                ui.strong(text);
            }
            ViewItem::Label(text) => {
                ui.label(text);
            }
            ViewItem::Value { label, value } => {
                ui.horizontal(|ui| {
                    ui.weak(label);
                    ui.label(value);
                });
            }
            ViewItem::Progress { label, fraction } => {
                ui.add(
                    egui::ProgressBar::new(*fraction)
                        .text(label.clone())
                        .desired_width(220.0),
                );
            }
            ViewItem::Button { id: item, label, .. } => {
                ui.push_id(("tool-control", id, item), |ui| {
                    if ui.add_enabled(running, egui::Button::new(label)).clicked() {
                        actions.push(Action::Click(id.to_string(), item.clone()));
                    }
                });
            }
            ViewItem::Link { label, url } => {
                ui.hyperlink_to(label, url);
            }
            ViewItem::Image { path, width } => images.show(ui, runtime.view_roots(), path, *width),
            ViewItem::TextInput {
                id: item,
                label,
                value,
            } => {
                let mut draft = value.clone();
                ui.push_id(("tool-control", id, item), |ui| {
                    ui.horizontal(|ui| {
                        let label = ui.label(label);
                        let response = ui
                            .add_enabled(running, crate::controls::floor_singleline(ui, &mut draft))
                            .labelled_by(label.id);
                        if response.changed() {
                            draft = super::host::cut(draft);
                            actions.push(Action::Change(id.to_owned(), item.clone(), json!(draft)));
                        }
                    });
                });
            }
            ViewItem::NumberInput {
                id: item,
                label,
                value,
                min,
                max,
                step,
            } => {
                let mut draft = *value;
                ui.push_id(("tool-control", id, item), |ui| {
                    ui.horizontal(|ui| {
                        let label = ui.label(label);
                        let response = ui
                            .add_enabled(
                                running,
                                egui::DragValue::new(&mut draft).range(*min..=*max).speed(*step),
                            )
                            .labelled_by(label.id);
                        if response.changed() && draft.is_finite() {
                            actions.push(Action::Change(id.to_owned(), item.clone(), json!(draft)));
                        }
                    });
                });
            }
            ViewItem::Toggle {
                id: item,
                label,
                value,
            } => {
                let mut draft = *value;
                ui.push_id(("tool-control", id, item), |ui| {
                    if ui
                        .add_enabled(running, egui::Checkbox::new(&mut draft, label))
                        .changed()
                    {
                        actions.push(Action::Change(id.to_owned(), item.clone(), json!(draft)));
                    }
                });
            }
            ViewItem::Choice {
                id: item,
                label,
                options,
                value,
            } => {
                let mut draft = value.clone();
                ui.add_enabled_ui(running, |ui| {
                    ui.push_id(("tool-control", id, item), |ui| {
                        egui::ComboBox::from_label(label)
                            .selected_text(&draft)
                            .show_ui(ui, |ui| {
                                for option in options {
                                    ui.selectable_value(&mut draft, option.clone(), option);
                                }
                            });
                    });
                });
                if draft != *value {
                    actions.push(Action::Change(id.to_owned(), item.clone(), json!(draft)));
                }
            }
            ViewItem::Row { cells, buttons } => {
                ui.horizontal_wrapped(|ui| {
                    for cell in cells {
                        ui.label(cell);
                    }
                    for button in buttons {
                        ui.push_id(("tool-control", id, &button.id), |ui| {
                            if ui
                                .add_enabled(running, egui::Button::new(&button.label))
                                .clicked()
                            {
                                actions.push(Action::Click(id.to_owned(), button.id.clone()));
                            }
                        });
                    }
                });
            }
            ViewItem::Unknown(_) => {}
            ViewItem::Separator => {
                ui.separator();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_and_toggles_do_not_repeat_on_second_pass_or_idle_frames() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;

        let mut host = ToolHost::new();
        let manifest =
            super::super::manifest::ToolManifest::parse("format=1\nid='t'\n[launch]\nprogram='p'\n")
                .expect("manifest");
        let scope = host.attach_for_test(manifest);
        host.set_view(
            &scope,
            vec![
                ViewItem::parse(&json!({"kind":"text_input","id":"search","label":"Search","value":""}))
                    .expect("text"),
                ViewItem::parse(&json!({"kind":"toggle","id":"on","label":"Enabled","value":false}))
                    .expect("toggle"),
            ],
        )
        .expect("view");
        let mut world = World::new();
        world.insert_resource(host);
        let mut harness = Harness::new_ui_state(
            |ui, world: &mut World| {
                tools_panel(ui, world);
                if ui.ctx().current_pass_index() == 0 {
                    ui.ctx().request_discard("exercise a second tool-view pass");
                }
            },
            world,
        );
        harness.get_by_role(egui::accesskit::Role::TextInput).focus();
        harness.run();
        harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .type_text("needle");
        harness.run();
        assert_eq!(
            harness
                .state()
                .resource::<ToolHost>()
                .runtime("t")
                .expect("runtime")
                .view()[0]
                .to_json()["value"],
            "needle"
        );
        assert_eq!(
            harness
                .state()
                .resource::<ToolHost>()
                .runtime("t")
                .expect("runtime")
                .queued(),
            1
        );
        harness.run_steps(12);
        assert_eq!(
            harness
                .state()
                .resource::<ToolHost>()
                .runtime("t")
                .expect("runtime")
                .queued(),
            1
        );
        harness.get_by_label("Enabled").click();
        harness.run();
        assert_eq!(
            harness
                .state()
                .resource::<ToolHost>()
                .runtime("t")
                .expect("runtime")
                .view()[1]
                .to_json()["value"],
            true
        );
        assert_eq!(
            harness
                .state()
                .resource::<ToolHost>()
                .runtime("t")
                .expect("runtime")
                .queued(),
            2
        );
    }

    #[test]
    fn repeated_ui_passes_send_one_effect_per_control_per_frame() {
        let mut effects = FrameEffects::default();
        let key = ("tool".into(), "item:search".into());
        assert!(effects.take(7, key.clone()));
        assert!(!effects.take(7, key.clone()));
        assert!(effects.take(7, ("tool".into(), "item:other".into())));
        assert!(effects.take(8, key));
    }
}
