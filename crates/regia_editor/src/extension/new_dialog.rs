// SPDX-License-Identifier: MPL-2.0
//! The Extensions panel's New extension form and `editor.extension_new` (ADR-13147).
//!
//! The form takes an id, a display name, a kind (code or content) and the project folder the
//! extension directory goes in. Each field is checked as it changes with the checks
//! `regia plugin new` runs (`regia_agent::extension_scaffold`), and Create stays disabled while any
//! check fails. Create writes the same files the command does, adds the new extension to the
//! discovered set so the panel lists it as `available` at once, and selects it, so it can be
//! enabled without a terminal.

use std::path::{Path, PathBuf};

use regia_agent::extension_scaffold::{self, ScaffoldError, ScaffoldField, ScaffoldKind, ScaffoldRequest};
use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::extension::ExtensionRegistry;
use serde_json::{Value, json};

/// The form's state: open or closed, the fields, and the checks of the fields last drawn.
#[derive(Resource, Debug, Clone)]
pub struct NewExtensionForm {
    /// Whether the form shows.
    pub open: bool,
    /// The fields.
    pub request: ScaffoldRequest,
    /// `request` as last checked, and its problems: the checks run again only when a field changes.
    checked: Option<(ScaffoldRequest, Vec<ScaffoldError>)>,
}

impl Default for NewExtensionForm {
    fn default() -> Self {
        Self {
            open: false,
            request: ScaffoldRequest::new("", ScaffoldKind::Code),
            checked: None,
        }
    }
}

impl NewExtensionForm {
    /// The form open with `request` in its fields.
    #[must_use]
    pub fn opened(request: ScaffoldRequest) -> Self {
        Self {
            open: true,
            request,
            checked: None,
        }
    }
}

/// The project root the editor has open.
fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
        .or_else(|| {
            world
                .get_resource::<ExtensionRegistry>()
                .and_then(|registry| registry.inputs().project_dir.clone())
        })
}

/// The `extension_paths` entries and the ids already discovered.
fn roots_and_taken(world: &World) -> (Vec<String>, Vec<String>) {
    world
        .get_resource::<ExtensionRegistry>()
        .map(|registry| {
            let roots = registry.config().extension_paths.clone();
            let taken = registry
                .inputs()
                .discovery
                .manifests
                .iter()
                .map(|found| found.manifest.id.clone())
                .collect();
            (roots, taken)
        })
        .unwrap_or_default()
}

/// Every problem of `request` in the open project (`no_project` when none is open).
#[must_use]
pub fn check(world: &World, request: &ScaffoldRequest) -> Vec<ScaffoldError> {
    let Some(root) = project_root(world) else {
        return vec![no_project()];
    };
    let (roots, taken) = roots_and_taken(world);
    extension_scaffold::check(&root, request, &roots, &taken)
}

fn no_project() -> ScaffoldError {
    ScaffoldError {
        code: "no_project",
        field: None,
        message: "open a project first".to_owned(),
    }
}

/// Creates the extension `request` describes in the open project, adds it to the discovered set
/// (listed as `available`) and selects it in the Extensions panel. Returns its directory.
///
/// # Errors
///
/// `no_project`, the first problem [`check`] finds, or `extension_new_write_failed`.
pub fn create(world: &mut World, request: &ScaffoldRequest) -> Result<PathBuf, ScaffoldError> {
    let _span = tracing::info_span!(target: "regia_editor", "extension_new").entered();
    let root = project_root(world).ok_or_else(no_project)?;
    let (roots, taken) = roots_and_taken(world);
    let dir = extension_scaffold::scaffold(&root, request, &roots, &taken)?;
    match regia_framework::extension::discover::read_extension_dir(&dir) {
        Ok(found) => {
            if let Some(mut registry) = world.get_resource_mut::<ExtensionRegistry>() {
                registry.note_discovered(found);
            }
        }
        Err(diagnostic) => {
            tracing::warn!(target: "regia_editor", "new extension {}: {}", dir.display(), diagnostic.message);
        }
    }
    world
        .get_resource_or_insert_with(super::panel::ExtensionsPanelState::default)
        .selected = Some(request.id.clone());
    Ok(dir)
}

/// A problem in the form's words.
fn problem_text(problem: &ScaffoldError, request: &ScaffoldRequest, roots: &[String]) -> String {
    match problem.code {
        "extension_new_bad_id" => tr!(
            "ed-extension-new-bad-id",
            "2 to 32 lowercase letters, digits and _, starting with a letter"
        ),
        "extension_new_reserved_id" => tr!(
            "ed-extension-new-reserved-id",
            "{ $id } is an engine namespace",
            id = request.id.as_str()
        ),
        "extension_new_taken_id" => tr!(
            "ed-extension-new-taken-id",
            "The project already has an extension { $id }",
            id = request.id.as_str()
        ),
        "extension_new_exists" => tr!(
            "ed-extension-new-exists",
            "The folder already holds { $id }",
            id = request.id.as_str()
        ),
        "extension_new_bad_name" => tr!(
            "ed-extension-new-bad-name",
            "At most { $max } characters, with no control characters",
            max = extension_scaffold::NAME_MAX
        ),
        "extension_new_bad_folder" => {
            let mut listed = vec![extension_scaffold::DEFAULT_FOLDER.to_owned()];
            listed.extend(roots.iter().cloned());
            tr!(
                "ed-extension-new-bad-folder",
                "A project folder extensions are found in: { $roots }, or a folder inside one",
                roots = listed.join(", ")
            )
        }
        "no_project" => tr!("ed-extension-new-no-project", "Open a project first"),
        _ => problem.message.clone(),
    }
}

/// One labeled text field with its problems under it. Returns whether the text changed.
fn field_row(
    ui: &mut egui::Ui,
    label: &str,
    hint: &str,
    text: &mut String,
    problems: &[String],
    error: egui::Color32,
) -> bool {
    let label = ui.label(label);
    let changed = ui
        .add(
            crate::controls::floor_singleline(ui, text)
                .hint_text(hint)
                .desired_width(ui.spacing().text_edit_width),
        )
        .labelled_by(label.id)
        .changed();
    ui.end_row();
    for problem in problems {
        ui.label("");
        ui.colored_label(error, problem.as_str());
        ui.end_row();
    }
    changed
}

/// Draws the New extension form when it is open. Returns the request to create when Create was
/// clicked with every check passing.
pub fn new_extension_form(ui: &mut egui::Ui, world: &mut World) -> Option<ScaffoldRequest> {
    let mut form = world
        .get_resource_or_insert_with(NewExtensionForm::default)
        .clone();
    if !form.open {
        return None;
    }
    let problems = match &form.checked {
        Some((checked, problems)) if *checked == form.request => problems.clone(),
        _ => {
            let problems = check(world, &form.request);
            form.checked = Some((form.request.clone(), problems.clone()));
            problems
        }
    };
    let (roots, _) = roots_and_taken(world);
    let error = crate::theme::ui_tokens(ui.ctx()).accents.error_text;
    // The request the problems belong to: Create makes this one, not an edit typed this frame.
    let shown = form.request.clone();
    let text_of = |field: Option<ScaffoldField>| -> Vec<String> {
        problems
            .iter()
            .filter(|p| p.field == field)
            .map(|p| problem_text(p, &shown, &roots))
            .collect()
    };
    let mut create = None;
    ui.group(|ui| {
        ui.strong(tr!("ed-extension-new-extension", "New extension"));
        egui::Grid::new("extension_new_form")
            .num_columns(2)
            .show(ui, |ui| {
                let mut request = form.request.clone();
                field_row(
                    ui,
                    &tr!("ed-extension-new-id", "Id"),
                    &tr!("ed-extension-new-id-hint", "my_extension"),
                    &mut request.id,
                    &text_of(Some(ScaffoldField::Id)),
                    error,
                );
                field_row(
                    ui,
                    &tr!("ed-extension-new-display-name", "Display name"),
                    &tr!("ed-extension-new-name-hint", "(the id)"),
                    &mut request.name,
                    &text_of(Some(ScaffoldField::Name)),
                    error,
                );
                let kind_label = ui.label(tr!("ed-extension-new-kind", "Kind"));
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut request.kind,
                        ScaffoldKind::Code,
                        tr!("ed-extension-new-code", "Code"),
                    )
                    .on_hover_text(tr!(
                        "ed-extension-new-code-hint",
                        "A Rust crate the game loads (needs a restart once enabled)"
                    ))
                    .labelled_by(kind_label.id);
                    ui.radio_value(
                        &mut request.kind,
                        ScaffoldKind::Content,
                        tr!("ed-extension-new-content", "Content"),
                    )
                    .on_hover_text(tr!(
                        "ed-extension-new-content-hint",
                        "Assets only, no code (loads without a restart)"
                    ))
                    .labelled_by(kind_label.id);
                });
                ui.end_row();
                field_row(
                    ui,
                    &tr!("ed-extension-new-folder", "Folder"),
                    extension_scaffold::DEFAULT_FOLDER,
                    &mut request.folder,
                    &text_of(Some(ScaffoldField::Folder)),
                    error,
                );
                form.request = request;
            });
        for problem in text_of(None) {
            ui.colored_label(error, problem);
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    problems.is_empty(),
                    egui::Button::new(tr!("ed-extension-new-create", "Create")),
                )
                .on_disabled_hover_text(tr!(
                    "ed-extension-new-fix-the-fields",
                    "Fix the fields marked above first"
                ))
                .clicked()
            {
                create = Some(shown.clone());
            }
            if ui.button(tr!("ed-extension-new-cancel", "Cancel")).clicked() {
                form.open = false;
            }
        });
    });
    world.insert_resource(form);
    create
}

/// Applies a Create click: makes the extension, closes and clears the form, and answers the
/// panel's message line.
pub fn apply_create(world: &mut World, request: &ScaffoldRequest) -> String {
    match create(world, request) {
        Ok(dir) => {
            world.insert_resource(NewExtensionForm::default());
            let restart = request.kind == ScaffoldKind::Code;
            if restart {
                tr!(
                    "ed-extension-new-created-code",
                    "Created { $path }. Enable it, then build and restart the editor to load its code.",
                    path = dir.display().to_string()
                )
            } else {
                tr!(
                    "ed-extension-new-created-content",
                    "Created { $path }. Enable it to load its content.",
                    path = dir.display().to_string()
                )
            }
        }
        Err(problem) => {
            let (roots, _) = roots_and_taken(world);
            problem_text(&problem, request, &roots)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Agent protocol

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn problem_json(problem: &ScaffoldError) -> Value {
    json!({
        "code": problem.code,
        "field": problem.field.map(ScaffoldField::name),
        "message": problem.message,
    })
}

fn rpc(problem: &ScaffoldError) -> RpcError {
    let code = match problem.code {
        "no_project" => protocol::NOT_FOUND,
        "extension_new_write_failed" => protocol::INTERNAL_ERROR,
        _ => protocol::INVALID_PARAMS,
    };
    RpcError::new(
        code,
        problem.code,
        problem.message.clone(),
        "editor.extension_new with check: true lists every field's problem without writing",
    )
}

fn request_of(params: &Value) -> Result<ScaffoldRequest, RpcError> {
    let text = |name: &str| -> Result<Option<String>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(RpcError::invalid_params(format!(
                "editor.extension_new: `{name}` is a string"
            ))),
        }
    };
    let id = text("id")?.ok_or_else(|| {
        RpcError::invalid_params("editor.extension_new: `id` (string) is required".to_owned())
    })?;
    let kind = match text("kind")? {
        None => ScaffoldKind::Code,
        Some(kind) => ScaffoldKind::parse(&kind).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "editor.extension_new: `kind` is `code` or `content`, not `{kind}`"
            ))
        })?,
    };
    let mut request = ScaffoldRequest::new(&id, kind);
    if let Some(name) = text("name")? {
        request.name = name;
    }
    if let Some(folder) = text("folder")? {
        request.folder = folder;
    }
    Ok(request)
}

fn extension_new(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let request = request_of(params)?;
    if crate::data_panels::opt_bool(params, "check")?.unwrap_or(false) {
        let problems = check(world, &request);
        return Ok(json!({
            "ok": problems.is_empty(),
            "problems": problems.iter().map(problem_json).collect::<Vec<_>>(),
        }));
    }
    let dir = create(world, &request).map_err(|problem| rpc(&problem))?;
    let state = world
        .get_resource::<ExtensionRegistry>()
        .and_then(|registry| registry.state(&request.id))
        .map_or("available", |state| state.name());
    Ok(json!({
        "id": request.id,
        "name": request.display_name(),
        "kind": request.kind.name(),
        "path": display_path(&dir),
        "state": state,
    }))
}

fn display_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// The agent method of the New extension form, installed with the other extension methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.extension_new",
            tool: "editor_extension_new",
            description: "Creates a new extension in the open project, as the Extensions panel's New extension form does: <folder>/<id>/regia_extension.toml, plus Cargo.toml and src/lib.rs for code or an empty content/ for content (the files `regia plugin new` writes). The new extension lists as available at once, ready for plugin.enable. With check: true nothing is written and every field's problem is listed. Errors: extension_new_bad_id, extension_new_reserved_id, extension_new_taken_id, extension_new_bad_name, extension_new_bad_folder, extension_new_exists, extension_new_write_failed, no_project.",
            params: &[
                ParamSchema {
                    name: "id",
                    kind: "string",
                    required: true,
                    description: "The extension id: 2 to 32 of a-z, 0-9 and _, starting with a letter.",
                },
                ParamSchema {
                    name: "name",
                    kind: "string",
                    required: false,
                    description: "The display name (default: the id).",
                },
                ParamSchema {
                    name: "kind",
                    kind: "string",
                    required: false,
                    description: "code (default) or content.",
                },
                ParamSchema {
                    name: "folder",
                    kind: "string",
                    required: false,
                    description: "The project folder the extension directory goes in (default extensions; an [extensions] extension_paths entry or a folder inside one also works).",
                },
                ParamSchema {
                    name: "check",
                    kind: "boolean",
                    required: false,
                    description: "Only check the fields and list the problems; write nothing.",
                },
            ],
            result: "{ id, name, kind, path, state } or, with check, { ok, problems: [{ code, field, message }] }",
            mutating: true,
            permission: Permission::EditScene,
        },
        extension_new as Handler,
    )]
}
