// SPDX-License-Identifier: MPL-2.0
//! The Extensions panel (`specs/57` § 6): every discovered extension with state, version,
//! publisher, license, requested versus granted capabilities, dependencies, diagnostics and the
//! enable and disable controls. It reads the JSON the `plugin.list` and `plugin.info` methods
//! answer and acts through the same functions, so a person and an agent see one state and no
//! action exists here that the protocol lacks.

use regia_ecs::prelude::*;
use regia_framework::extension::ExtensionRegistry;
use regia_framework::extension::manifest::IMPLICIT_CAPABILITIES;
use serde_json::{Value, json};

use super::context::{EditorExtensions, InspectorDraw};

/// The banner the panel always shows (spec § 2.7: never "sandboxed" or "safe").
pub const TRUST_BANNER: crate::l10n::EdStr = ed_str!(
    "ed-extension-trust-banner",
    "In-process extensions are trusted native code with the editor's full privileges. Capabilities are a review aid, not a sandbox. Install extensions only from a source you trust."
);

/// The panel's own state: the selected extension and the last answer.
#[derive(Resource, Default)]
pub struct ExtensionsPanelState {
    /// The selected extension.
    pub selected: Option<String>,
    /// The last action's outcome, shown under the toolbar.
    pub message: String,
    /// The frame whose sample Open click was already applied.
    sample_frame: u64,
    /// The frame whose New extension Create click was already applied.
    create_frame: u64,
    /// Local directory or archive path entered for the Update button (no network / no marketplace).
    update_source: String,
}

/// What a click asks for; applied after drawing (the handlers need the world).
#[derive(Debug, Clone, PartialEq)]
enum Action {
    Select(String),
    Enable(String, Vec<String>),
    Disable(String),
    AddonSetEnabled(String, bool),
    AddonUpdate(String, String),
    AddonToggleStartOnOpen(String, bool),
    Reload(String),
    /// Copy a bundled sample (its `editor.samples` id) into the Samples folder and open the copy.
    OpenSample(String),
}

/// The capabilities `plugin.enable` must be passed for an extension, from its `plugin.info`.
#[must_use]
pub fn grants_needed(info: &Value) -> Vec<String> {
    let granted: Vec<&str> = info["granted"]
        .as_array()
        .map(|rows| rows.iter().filter_map(|r| r["capability"].as_str()).collect())
        .unwrap_or_default();
    info["requested"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .filter(|c| !IMPLICIT_CAPABILITIES.contains(c) && !granted.contains(c))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Draws the Extensions panel.
pub fn extensions_panel(ui: &mut egui::Ui, world: &mut World) {
    // The theme's warning color (ADR-8589: the fixed gold was unreadable on the light theme).
    let warn = ui.visuals().warn_fg_color;
    ui.colored_label(warn, TRUST_BANNER.text());
    ui.separator();
    let list = world
        .get_resource::<ExtensionRegistry>()
        .map(|registry| registry.list_json(None));
    let managed = crate::addon_manager::list_managed_addons(world);
    if list.is_none() && managed.is_empty() {
        ui.weak(tr!(
            "ed-extension-open-a-project-to-see",
            "(open a project to see its extensions)"
        ));
        return;
    }
    let list = list.unwrap_or_else(|| json!({ "extensions": [], "restart_required": [] }));
    let selected = world
        .get_resource_or_insert_with(ExtensionsPanelState::default)
        .selected
        .clone();
    let info = selected.as_deref().and_then(|id| {
        world
            .get_resource::<ExtensionRegistry>()
            .and_then(|registry| registry.info_json(id))
    });
    let selected_addon = selected
        .as_deref()
        .and_then(|id| managed.iter().find(|addon| addon.id == id))
        .cloned();
    let mut update_source = world
        .get_resource_or_insert_with(ExtensionsPanelState::default)
        .update_source
        .clone();
    let mut actions = Vec::new();
    // The samples the selected extension bundles (`<extension>/samples/<name>/`).
    let samples = match (&selected, &info) {
        (Some(id), Some(info)) => info["path"]
            .as_str()
            .and_then(|path| std::path::Path::new(path).parent())
            .map(|dir| crate::samples_browser::extension_samples(id, dir))
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut folder = world
        .get_resource_or_insert_with(crate::samples_browser::SamplesWindow::default)
        .folder
        .clone();
    let message = world
        .get_resource::<ExtensionsPanelState>()
        .map(|state| state.message.clone())
        .unwrap_or_default();
    // The New extension form (ADR-13147). Opening and Cancel set a state, so a second UI pass in
    // the same frame changes nothing.
    let form_open = world
        .get_resource_or_insert_with(super::new_dialog::NewExtensionForm::default)
        .open;
    if !form_open
        && ui
            .button(tr!("ed-extension-new-extension-button", "New extension…"))
            .on_hover_text(tr!(
                "ed-extension-new-extension-tip",
                "Create an extension in this project, as regia plugin new does"
            ))
            .clicked()
    {
        world.resource_mut::<super::new_dialog::NewExtensionForm>().open = true;
    }
    let create = super::new_dialog::new_extension_form(ui, world);
    ui.separator();
    ui.columns(2, |columns| {
        draw_list(
            &mut columns[0],
            &list,
            &managed,
            selected.as_deref(),
            &mut actions,
        );
        let ui = &mut columns[1];
        if !message.is_empty() {
            ui.label(&message);
            ui.separator();
        }
        match (&info, &selected_addon) {
            (Some(info), addon) => {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    draw_info(ui, info, &mut actions);
                    if let Some(addon) = addon {
                        draw_addon_extras(ui, addon, &mut update_source, &mut actions);
                    }
                    if let Some(id) =
                        crate::samples_browser::extension_samples_section(ui, &mut folder, &samples)
                    {
                        actions.push(Action::OpenSample(id));
                    }
                });
            }
            (None, Some(addon)) => {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    draw_installed_addon_info(ui, addon, &mut update_source, &mut actions);
                });
            }
            (None, None) => {
                ui.weak(tr!("ed-extension-select-an-extension", "(select an extension)"));
            }
        }
    });
    world.resource_mut::<ExtensionsPanelState>().update_source = update_source;
    world
        .resource_mut::<crate::samples_browser::SamplesWindow>()
        .folder = folder;
    // egui can run a panel's UI twice in one frame: a click is applied once per frame.
    let frame = ui.ctx().cumulative_frame_nr();
    let fresh = world
        .get_resource_or_insert_with(ExtensionsPanelState::default)
        .sample_frame
        != frame;
    for action in actions {
        if matches!(action, Action::OpenSample(_)) {
            if !fresh {
                continue;
            }
            world.resource_mut::<ExtensionsPanelState>().sample_frame = frame;
        }
        apply(world, action);
    }
    if let Some(request) = create
        && world.resource::<ExtensionsPanelState>().create_frame != frame
    {
        world.resource_mut::<ExtensionsPanelState>().create_frame = frame;
        let message = super::new_dialog::apply_create(world, &request);
        world.resource_mut::<ExtensionsPanelState>().message = message;
    }
}

fn state_color(ui: &egui::Ui, state: &str) -> egui::Color32 {
    match state {
        "active" | "enabled" => crate::theme::ui_tokens(ui.ctx()).accents.ok,
        "failed" | "incompatible" => crate::theme::ui_tokens(ui.ctx()).accents.error_text,
        _ => ui.visuals().weak_text_color(),
    }
}

fn version_check_badge(ui: &mut egui::Ui, check: &crate::addon_manager::VersionCheck) {
    use crate::addon_manager::VersionCheckStatus;
    match check.status {
        VersionCheckStatus::Compatible => {
            ui.colored_label(crate::theme::ui_tokens(ui.ctx()).accents.ok, "✓")
                .on_hover_text(tr!(
                    "ed-extension-version-compatible",
                    "Compatible with this editor version"
                ));
        }
        VersionCheckStatus::Incompatible => {
            let reason = check
                .reason
                .as_deref()
                .unwrap_or("Outside declared Regia version range");
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).accents.error_text,
                tr!("ed-extension-version-incompatible-badge", "incompatible"),
            )
            .on_hover_text(reason);
        }
        VersionCheckStatus::Unchecked => {}
    }
}

fn draw_list(
    ui: &mut egui::Ui,
    list: &Value,
    managed: &[crate::addon_manager::ManagedAddon],
    selected: Option<&str>,
    actions: &mut Vec<Action>,
) {
    if managed.is_empty() {
        let rows = list["extensions"].as_array().map_or(&[][..], Vec::as_slice);
        if rows.is_empty() {
            ui.weak(tr!("ed-extension-no-extensions-found", "(no extensions found)"));
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for row in rows {
                let id = row["id"].as_str().unwrap_or_default();
                let state = row["state"].as_str().unwrap_or_default();
                let publisher = row["publisher"].as_str().unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.colored_label(state_color(ui, state), "●").on_hover_text(state);
                    let version = row["version"].as_str().unwrap_or_default();
                    let text = if publisher.is_empty() {
                        format!("{id} {version}")
                    } else {
                        format!("{id} {version} · {publisher}")
                    };
                    if ui.selectable_label(selected == Some(id), text).clicked() {
                        actions.push(Action::Select(id.to_owned()));
                    }
                });
            }
        });
    } else {
        egui::ScrollArea::vertical().show(ui, |ui| {
            for addon in managed {
                ui.horizontal(|ui| {
                    ui.colored_label(state_color(ui, &addon.state), "●")
                        .on_hover_text(&addon.state);
                    let text = if addon.publisher.is_empty() {
                        format!("{} {}", addon.id, addon.version)
                    } else {
                        format!("{} {} · {}", addon.id, addon.version, addon.publisher)
                    };
                    if ui
                        .selectable_label(selected == Some(addon.id.as_str()), text)
                        .clicked()
                    {
                        actions.push(Action::Select(addon.id.clone()));
                    }
                    version_check_badge(ui, &addon.version_check);
                });
            }
        });
    }
    let pending = list["restart_required"].as_array().map_or(0, Vec::len);
    if pending > 0 {
        ui.separator();
        ui.colored_label(
            ui.visuals().warn_fg_color,
            tr!(
                "ed-extension-restart-the-editor-code-change",
                "Restart the editor: { $pending ->\n    [one] { $pending } code change\n   *[other] { $pending } code changes\n} pending",
                pending = pending
            ),
        );
    }
}

fn draw_version_check_row(ui: &mut egui::Ui, check: &crate::addon_manager::VersionCheck) {
    use crate::addon_manager::VersionCheckStatus;
    ui.horizontal_wrapped(|ui| {
        ui.weak(tr!("ed-extension-version-check-label", "Version check"));
        match check.status {
            VersionCheckStatus::Compatible => {
                ui.colored_label(
                    crate::theme::ui_tokens(ui.ctx()).accents.ok,
                    tr!("ed-extension-version-check-compatible", "Compatible"),
                );
            }
            VersionCheckStatus::Incompatible => {
                let text = match &check.reason {
                    Some(reason) => format!("Incompatible: {reason}"),
                    None => "Incompatible".to_owned(),
                };
                ui.colored_label(crate::theme::ui_tokens(ui.ctx()).accents.error_text, text);
            }
            VersionCheckStatus::Unchecked => {
                ui.weak(tr!("ed-extension-version-check-unchecked", "Unchecked"));
            }
        }
    });
}

fn draw_addon_extras(
    ui: &mut egui::Ui,
    addon: &crate::addon_manager::ManagedAddon,
    update_source: &mut String,
    actions: &mut Vec<Action>,
) {
    ui.separator();
    draw_version_check_row(ui, &addon.version_check);
    ui.horizontal_wrapped(|ui| {
        ui.weak(tr!("ed-extension-source-label", "Source"));
        ui.label(addon.source.as_str());
    });
    if !addon.editor_tools.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.weak(tr!("ed-extension-editor-tools-label", "Editor tools"));
            ui.label(addon.editor_tools.join(", "));
        });
    }
    if addon.source == crate::addon_manager::AddonSource::Installed {
        let mut starts = addon.start_on_open;
        if ui
            .checkbox(
                &mut starts,
                tr!("ed-extension-start-on-open", "Start on project open"),
            )
            .changed()
        {
            actions.push(Action::AddonToggleStartOnOpen(addon.id.clone(), starts));
        }
        draw_update_controls(ui, &addon.id, update_source, actions);
    }
}

fn draw_installed_addon_info(
    ui: &mut egui::Ui,
    addon: &crate::addon_manager::ManagedAddon,
    update_source: &mut String,
    actions: &mut Vec<Action>,
) {
    ui.strong(&addon.name);
    for (label, value) in [
        ("Version", addon.version.as_str()),
        ("State", addon.state.as_str()),
        ("Source", addon.source.as_str()),
        ("Publisher", addon.publisher.as_str()),
        ("License", addon.licence.as_str()),
        ("Description", addon.description.as_str()),
    ] {
        if !value.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.weak(label);
                ui.label(value);
            });
        }
    }
    draw_version_check_row(ui, &addon.version_check);
    if !addon.editor_tools.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.weak(tr!("ed-extension-editor-tools-label", "Editor tools"));
            ui.label(addon.editor_tools.join(", "));
        });
    }
    ui.separator();
    let incompatible = addon.version_check.status == crate::addon_manager::VersionCheckStatus::Incompatible;
    ui.horizontal(|ui| {
        if addon.enabled {
            if ui.button(tr!("ed-extension-disable", "Disable")).clicked() {
                actions.push(Action::AddonSetEnabled(addon.id.clone(), false));
            }
        } else if ui
            .add_enabled(
                !incompatible,
                egui::Button::new(tr!("ed-extension-enable", "Enable")),
            )
            .clicked()
        {
            actions.push(Action::AddonSetEnabled(addon.id.clone(), true));
        }
    });
    let mut starts = addon.start_on_open;
    if ui
        .add_enabled(
            !incompatible,
            egui::Checkbox::new(
                &mut starts,
                tr!("ed-extension-start-on-open", "Start on project open"),
            ),
        )
        .changed()
    {
        actions.push(Action::AddonToggleStartOnOpen(addon.id.clone(), starts));
    }
    draw_update_controls(ui, &addon.id, update_source, actions);
}

fn draw_update_controls(ui: &mut egui::Ui, id: &str, update_source: &mut String, actions: &mut Vec<Action>) {
    ui.separator();
    ui.strong(tr!("ed-extension-update-heading", "Local update"));
    ui.horizontal(|ui| {
        ui.add(
            crate::controls::floor_singleline(ui, update_source)
                .hint_text(tr!(
                    "ed-extension-update-hint",
                    "Local package directory or archive path"
                ))
                .desired_width(220.0),
        );
        if ui
            .add_enabled(
                !update_source.trim().is_empty(),
                egui::Button::new(tr!("ed-extension-update", "Update")),
            )
            .clicked()
        {
            actions.push(Action::AddonUpdate(id.to_owned(), update_source.clone()));
        }
    });
}

fn line(ui: &mut egui::Ui, label: &str, value: &Value) {
    if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
        ui.horizontal_wrapped(|ui| {
            ui.weak(label);
            ui.label(text);
        });
    }
}

fn draw_info(ui: &mut egui::Ui, info: &Value, actions: &mut Vec<Action>) {
    let id = info["id"].as_str().unwrap_or_default().to_owned();
    ui.strong(info["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(&id));
    for (label, key) in [
        ("Version", "version"),
        ("State", "state"),
        ("Kind", "kind"),
        ("Publisher", "publisher"),
        ("License", "licence"),
        ("Description", "description"),
    ] {
        line(ui, label, &info[key]);
    }

    ui.separator();
    ui.strong(tr!("ed-extension-capabilities", "Capabilities"));
    let needed = grants_needed(info);
    for capability in info["requested"].as_array().map_or(&[][..], Vec::as_slice) {
        let name = capability.as_str().unwrap_or_default();
        let grant = info["granted"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["capability"] == *capability))
            .and_then(|row| row["grant"].as_str())
            .unwrap_or("not granted");
        ui.label(format!("{name}: {grant}"));
    }

    let dependencies = info["dependencies"].as_array().map_or(&[][..], Vec::as_slice);
    if !dependencies.is_empty() {
        ui.separator();
        ui.strong(tr!("ed-extension-dependencies", "Dependencies"));
        for dep in dependencies {
            ui.label(tr!(
                "ed-extension-found",
                "{ $unwrap_or_default } { $unwrap_or_default2 } (found { $n })",
                unwrap_or_default = dep["id"].as_str().unwrap_or_default(),
                unwrap_or_default2 = dep["version"].as_str().unwrap_or_default(),
                n = dep["resolved"].as_str().unwrap_or("nothing")
            ));
        }
    }

    if let Some(registrations) = info["registrations"].as_object().filter(|map| !map.is_empty()) {
        ui.separator();
        ui.strong(tr!("ed-extension-registered", "Registered"));
        for (kind, names) in registrations {
            ui.label(format!("{kind}: {}", join(names)));
        }
    }

    let diagnostics = info["diagnostics"].as_array().map_or(&[][..], Vec::as_slice);
    if !diagnostics.is_empty() {
        ui.separator();
        ui.strong(tr!("ed-extension-diagnostics", "Diagnostics"));
        for diagnostic in diagnostics {
            ui.label(format!(
                "{} ({}): {}",
                diagnostic["code"].as_str().unwrap_or_default(),
                diagnostic["severity"].as_str().unwrap_or_default(),
                diagnostic["message"].as_str().unwrap_or_default(),
            ));
        }
    }

    ui.separator();
    ui.horizontal(|ui| {
        let state = info["state"].as_str().unwrap_or_default();
        if matches!(state, "available" | "disabled") {
            let label = if needed.is_empty() {
                "Enable".to_owned()
            } else {
                format!("Grant {} and enable", needed.join(", "))
            };
            if ui.button(label).clicked() {
                actions.push(Action::Enable(id.clone(), needed.clone()));
            }
        } else if ui.button(tr!("ed-extension-disable", "Disable")).clicked() {
            actions.push(Action::Disable(id.clone()));
        }
        if !info["dynamic"].is_null() && ui.button(tr!("ed-extension-reload", "Reload")).clicked() {
            actions.push(Action::Reload(id.clone()));
        }
    });
}

fn join(names: &Value) -> String {
    names
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn outcome(result: Result<Value, regia_agent::protocol::RpcError>) -> String {
    match result {
        Ok(answer) if answer["restart_required"] == true => {
            "Done. Restart the editor to apply it.".to_owned()
        }
        Ok(answer) => match answer["generation"].as_u64() {
            Some(generation) => format!("Reloaded (generation {generation})."),
            None => "Done.".to_owned(),
        },
        Err(error) => error.message,
    }
}

/// Extensions panel → a sample's Open: the copy goes into the Samples window's folder.
fn open_sample(world: &mut World, id: &str) -> String {
    let folder = world
        .get_resource_or_insert_with(crate::samples_browser::SamplesWindow::default)
        .folder
        .clone();
    let result = crate::samples_browser::create_and_open(
        world,
        &crate::samples_browser::Roots::detect(),
        id,
        std::path::Path::new(&folder),
        None,
        true,
    );
    crate::samples_browser::outcome_line(&result)
}

fn apply(world: &mut World, action: Action) {
    let message = match action {
        Action::Select(id) => {
            world.resource_mut::<ExtensionsPanelState>().selected = Some(id);
            return;
        }
        Action::Enable(id, grant) => outcome(regia_agent::plugins::enable(
            world,
            &json!({ "id": id, "grant": grant }),
        )),
        Action::Disable(id) => outcome(regia_agent::plugins::disable(world, &json!({ "id": id }))),
        Action::AddonSetEnabled(id, enabled) => {
            outcome(crate::addon_manager::set_addon_enabled(world, &id, enabled))
        }
        Action::AddonUpdate(id, source) => match crate::addon_manager::update_addon(world, &id, &source) {
            Ok(updated) => {
                if updated.warnings.is_empty() {
                    format!(
                        "Updated {id} ({} -> {}).",
                        updated.old_version, updated.new_version
                    )
                } else {
                    format!(
                        "Updated {id} ({} -> {}); warnings: {}.",
                        updated.old_version,
                        updated.new_version,
                        updated.warnings.join(", ")
                    )
                }
            }
            Err(error) => format!("{}: {}", error.code, error.message),
        },
        Action::AddonToggleStartOnOpen(id, start) => {
            let project = world
                .get_resource::<crate::agent_ext::EditorProject>()
                .and_then(|p| p.root.clone());
            match project {
                None => "Open a project to edit start_on_open in Regia.toml.".to_owned(),
                Some(root) => {
                    let (mut ids, _) =
                        crate::addon_manager::read_project_start_on_open(&root).unwrap_or_default();
                    if start {
                        if !ids.contains(&id) {
                            ids.push(id.clone());
                        }
                    } else {
                        ids.retain(|entry| entry != &id);
                    }
                    match crate::addon_manager::write_project_start_on_open(&root, &ids) {
                        Ok(()) => {
                            if start {
                                format!("Added `{id}` to start_on_open.")
                            } else {
                                format!("Removed `{id}` from start_on_open.")
                            }
                        }
                        Err(error) => format!("{}: {}", error.code, error.message),
                    }
                }
            }
        }
        Action::Reload(id) => outcome(super::host::reload(world, &json!({ "id": id }))),
        Action::OpenSample(id) => open_sample(world, &id),
    };
    world.resource_mut::<ExtensionsPanelState>().message = message;
}

/// Draws an extension's panel tab.
pub fn extension_tab(ui: &mut egui::Ui, world: &mut World, id: &str) {
    let found = world.get_resource::<EditorExtensions>().and_then(|editor| {
        editor
            .panels()
            .find(|(_, panel)| panel.id == id)
            .map(|(owner, panel)| (owner.to_owned(), std::sync::Arc::clone(&panel.draw)))
    });
    match found {
        Some((owner, draw)) => super::origin::with_extension(world, &owner, |world| draw(ui, world)),
        None => {
            ui.weak(tr!(
                "ed-extension-this-extension-is-not-loaded",
                "(this extension is not loaded)"
            ));
        }
    }
}

/// Which extension tabs to open (id and title, leaked once per panel; bounded by the panels
/// extensions register) and which of `open` to close, given the live registrations.
#[must_use]
pub fn tab_changes(
    world: &World,
    open: &[&'static str],
) -> (Vec<(&'static str, &'static str)>, Vec<&'static str>) {
    use regia_framework::extension::registry::RegistrationKind;
    let live: Vec<(&str, &str)> = match (
        world.get_resource::<EditorExtensions>(),
        world.get_resource::<ExtensionRegistry>(),
    ) {
        (Some(editor), Some(registry)) => editor
            .panels()
            .filter(|(owner, panel)| {
                registry.owner_of(RegistrationKind::EditorPanel, &panel.id) == Some(*owner)
            })
            .map(|(_, panel)| (panel.id.as_str(), panel.title_key.as_str()))
            .collect(),
        _ => Vec::new(),
    };
    let add = live
        .iter()
        .filter(|(id, _)| !open.contains(id))
        .map(|(id, title)| -> (&'static str, &'static str) {
            (
                Box::leak((*id).to_owned().into_boxed_str()),
                Box::leak((*title).to_owned().into_boxed_str()),
            )
        })
        .collect();
    let remove = open
        .iter()
        .filter(|id| !live.iter().any(|(live_id, _)| live_id == *id))
        .copied()
        .collect();
    (add, remove)
}

/// The customization an active extension registered for `type_path`, with its owner.
#[must_use]
pub fn inspector_for(world: &World, type_path: &str) -> Option<(String, InspectorDraw)> {
    use regia_framework::extension::registry::RegistrationKind;
    let editor = world.get_resource::<EditorExtensions>()?;
    let (owner, customization) = editor.inspector(type_path)?;
    let registry = world.get_resource::<ExtensionRegistry>()?;
    (registry.owner_of(RegistrationKind::Inspector, type_path) == Some(owner))
        .then(|| (owner.to_owned(), std::sync::Arc::clone(&customization.draw)))
}

/// The field paths the active customization of `type_path` registered with
/// [`crate::extension::context::ToolExtensionContext::register_field_labels`]; `None` when there
/// is no active customization or its owner registered none.
#[must_use]
pub fn inspector_fields(world: &World, type_path: &str) -> Option<Vec<String>> {
    use regia_framework::extension::registry::RegistrationKind;
    let editor = world.get_resource::<EditorExtensions>()?;
    let (owner, paths) = editor.field_labels(type_path)?;
    let (drawer, _) = editor.inspector(type_path)?;
    let registry = world.get_resource::<ExtensionRegistry>()?;
    (owner == drawer && registry.owner_of(RegistrationKind::Inspector, type_path) == Some(owner))
        .then(|| paths.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_needed_skip_implicit_and_granted() {
        let info = json!({
            "requested": ["systems", "agent_method", "process", "settings"],
            "granted": [
                { "capability": "systems", "grant": "implicit" },
                { "capability": "agent_method", "grant": "explicit" },
                { "capability": "settings", "grant": "implicit" },
            ],
        });
        assert_eq!(grants_needed(&info), ["process"]);
    }

    #[test]
    fn the_banner_never_promises_safety() {
        let text = TRUST_BANNER.en.to_lowercase();
        assert!(text.contains("not a sandbox"));
        assert!(!text.contains("sandboxed"));
        assert!(!text.contains(" safe"));
    }

    #[test]
    fn the_panel_draws_without_a_project() {
        let mut world = World::new();
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| extensions_panel(ui, &mut world));
        output.textures_delta.clear();
    }

    /// KI-ED-043: the info page's row is "License" (US spelling; the JSON field keeps its name).
    #[test]
    fn the_info_page_labels_the_license_row_in_us_english() {
        let info = json!({ "id": "demo", "name": "Demo", "licence": "MIT" });
        let context = egui::Context::default();
        let mut actions = Vec::new();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| draw_info(ui, &info, &mut actions));
        output.textures_delta.clear();
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) => Some(text.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t == "License"), "{texts:?}");
        assert!(!texts.iter().any(|t| t == "Licence"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "MIT"), "{texts:?}");
    }
}
