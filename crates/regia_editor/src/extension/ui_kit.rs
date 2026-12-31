// SPDX-License-Identifier: MPL-2.0
//! The tool UI kit extension code builds editor tools from (ADR-13288):
//!
//! - [`start_progress`]: a long task's row in the background tasks (the status bar's jobs list,
//!   `editor.status_bar`), with a Cancel button and `editor.cancel_task`. The [`ProgressTask`]
//!   handle is `Send`: a worker thread sets progress and polls cancel, and [`sync`] mirrors it
//!   into the row once a frame.
//! - [`confirm`]: a message or confirm box with buttons and a default answer. A headless editor
//!   (`crate::headless::HeadlessEditor` present) answers it with its default in the next frame;
//!   in the window, Enter picks the default and Escape the last button. Permission-gated boxes
//!   wait for an explicit answer in headless runs.
//! - [`form`]: a parameter dialog drawn from a reflected, serde struct (the inspector's widgets).
//!   OK hands the edited value to the callback, Cancel hands `None`. A form waits for a person or
//!   an agent in every run, headless included.
//! - [`asset_picker`]: the asset field the inspector uses for `@AssetFilter` strings, as a
//!   standalone widget: a text box that takes a Content Browser drop of the right kind and a
//!   search list over the project's matching assets.
//!
//! Agents see open dialogs with `editor.dialogs`, answer them with `editor.dialog_answer`
//! (a button key for a box, field values for a form) and list picker choices with
//! `editor.asset_picker`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use regia_agent::AgentPermissions;
use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_agent::scope::current_caller;
use regia_ecs::prelude::*;
use regia_ecs::reflect::AppTypeRegistry;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::dnd::ContentKind;
use crate::tasks::{BackgroundTasks, CancelToken, TaskRow};

/// Why a UI kit call refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiKitError {
    /// The id is empty, has no `.`, or is a built-in task id.
    BadId(String),
    /// A task or dialog with this id is still open.
    Busy(String),
    /// A box without buttons, or a default that is not one of its buttons.
    BadButtons(String),
}

impl UiKitError {
    /// The lowercase code (`ui_kit_bad_id`, `ui_kit_busy`, `ui_kit_bad_buttons`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadId(_) => "ui_kit_bad_id",
            Self::Busy(_) => "ui_kit_busy",
            Self::BadButtons(_) => "ui_kit_bad_buttons",
        }
    }
}

impl std::fmt::Display for UiKitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadId(id) => write!(f, "`{id}` is not an `<extension>.<name>` id"),
            Self::Busy(id) => write!(f, "`{id}` is still open"),
            Self::BadButtons(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for UiKitError {}

fn check_id(id: &str) -> Result<(), UiKitError> {
    let ok = id
        .split_once('.')
        .is_some_and(|(ext, name)| !ext.is_empty() && !name.is_empty());
    if ok {
        Ok(())
    } else {
        Err(UiKitError::BadId(id.to_owned()))
    }
}

/// No progress value yet (the row shows a spinner).
const NO_PROGRESS: u32 = u32::MAX;

#[derive(Debug)]
struct ProgressShared {
    label: Mutex<String>,
    /// `f32` bits of the done fraction, or [`NO_PROGRESS`].
    progress: AtomicU32,
    done: AtomicBool,
}

/// A long task's handle: cheap to clone, `Send`, usable from a worker thread.
#[derive(Debug, Clone)]
pub struct ProgressTask {
    id: String,
    cancel: CancelToken,
    shared: Arc<ProgressShared>,
}

impl ProgressTask {
    /// The row id (`editor.cancel_task { id }`).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Sets the done fraction, clamped to `0..=1`.
    pub fn set_progress(&self, fraction: f32) {
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.shared.progress.store(fraction.to_bits(), Ordering::Relaxed);
    }

    /// Replaces the row's text.
    pub fn set_label(&self, label: impl Into<String>) {
        if let Ok(mut text) = self.shared.label.lock() {
            *text = label.into();
        }
    }

    /// Whether the Cancel button or `editor.cancel_task` asked the task to stop.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Ends the task; its row goes in the next frame.
    pub fn finish(&self) {
        self.shared.done.store(true, Ordering::Relaxed);
    }

    fn row(&self) -> TaskRow {
        let bits = self.shared.progress.load(Ordering::Relaxed);
        TaskRow {
            id: self.id.clone(),
            label: self
                .shared
                .label
                .lock()
                .map(|label| label.clone())
                .unwrap_or_default(),
            progress: (bits != NO_PROGRESS).then(|| f32::from_bits(bits)),
            cancel: self.cancel.clone(),
        }
    }
}

/// The open UI kit tasks and dialogs (an edit-world resource).
#[derive(Resource, Default)]
pub struct ToolUi {
    tasks: Vec<ProgressTask>,
    dialogs: Vec<Dialog>,
    /// Answers waiting to run in [`sync`]: dialog id and answer.
    answers: Vec<(String, Answer)>,
}

/// Publishes a long task's row (`id` is `<extension>.<task>`) and answers its handle.
///
/// # Errors
///
/// `ui_kit_bad_id`; `ui_kit_busy` while a task with `id` runs.
pub fn start_progress(
    world: &mut World,
    id: &str,
    label: impl Into<String>,
) -> Result<ProgressTask, UiKitError> {
    check_id(id)?;
    let mut ui = world.get_resource_or_insert_with(ToolUi::default);
    if ui.tasks.iter().any(|task| task.id == id) {
        return Err(UiKitError::Busy(id.to_owned()));
    }
    let task = ProgressTask {
        id: id.to_owned(),
        cancel: CancelToken::new(),
        shared: Arc::new(ProgressShared {
            label: Mutex::new(label.into()),
            progress: AtomicU32::new(NO_PROGRESS),
            done: AtomicBool::new(false),
        }),
    };
    ui.tasks.push(task.clone());
    world
        .get_resource_or_insert_with(BackgroundTasks::default)
        .publish(task.row());
    Ok(task)
}

/// One button of a box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogButton {
    /// What the callback and `editor.dialog_answer` get (`yes`, `no`, `ok`).
    pub key: String,
    /// What the button shows.
    pub label: String,
}

impl DialogButton {
    /// A button.
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
        }
    }
}

/// A message or confirm box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRequest {
    /// `<extension>.<dialog>`.
    pub id: String,
    /// The window title.
    pub title: String,
    /// The text.
    pub message: String,
    /// The buttons, left to right.
    pub buttons: Vec<DialogButton>,
    /// The key of the button a headless run and Enter pick.
    pub default: String,
}

impl ConfirmRequest {
    /// A box with an OK button only.
    pub fn message(id: impl Into<String>, title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            message: message.into(),
            buttons: vec![DialogButton::new("ok", tr!("ed-extension-ui-kit-ok", "OK"))],
            default: "ok".to_owned(),
        }
    }

    /// A Yes / No box; `default` is `yes` or `no`.
    pub fn yes_no(
        id: impl Into<String>,
        title: impl Into<String>,
        message: impl Into<String>,
        default_yes: bool,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            message: message.into(),
            buttons: vec![
                DialogButton::new("yes", tr!("ed-extension-ui-kit-yes", "Yes")),
                DialogButton::new("no", tr!("ed-extension-ui-kit-no", "No")),
            ],
            default: if default_yes { "yes" } else { "no" }.to_owned(),
        }
    }
}

/// Gets the picked button's key.
pub type ConfirmAnswer = Box<dyn FnOnce(&mut World, &str) + Send + Sync>;

/// A form's value, type-erased.
trait FormValue: Send + Sync {
    fn reflect_mut(&mut self) -> &mut dyn PartialReflect;
    fn to_json(&self) -> Value;
    fn merge(&mut self, values: &Value) -> Result<(), String>;
    fn submit(self: Box<Self>, world: &mut World, ok: bool);
}

/// Deferred submission of a typed form.
type FormSubmit<T> = Box<dyn FnOnce(&mut World, Option<T>) + Send + Sync>;

struct Form<T> {
    value: T,
    on_submit: FormSubmit<T>,
}

impl<T> FormValue for Form<T>
where
    T: Reflect + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    fn reflect_mut(&mut self) -> &mut dyn PartialReflect {
        self.value.as_partial_reflect_mut()
    }

    fn to_json(&self) -> Value {
        serde_json::to_value(&self.value).unwrap_or(Value::Null)
    }

    fn merge(&mut self, values: &Value) -> Result<(), String> {
        let Value::Object(fields) = values else {
            return Err("`values` is an object of field values".to_owned());
        };
        let mut merged = self.to_json();
        let Value::Object(current) = &mut merged else {
            return Err("the form value is not a struct".to_owned());
        };
        for (name, value) in fields {
            if !current.contains_key(name) {
                return Err(format!("the form has no field `{name}`"));
            }
            current.insert(name.clone(), value.clone());
        }
        self.value = serde_json::from_value(merged).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn submit(self: Box<Self>, world: &mut World, ok: bool) {
        let Form { value, on_submit } = *self;
        on_submit(world, ok.then_some(value));
    }
}

enum DialogBody {
    Confirm {
        request: ConfirmRequest,
        on_answer: ConfirmAnswer,
    },
    Form {
        value: Box<dyn FormValue>,
    },
}

struct Dialog {
    id: String,
    /// The extension that opened it: the answer runs as its code.
    owner: Option<std::sync::Arc<str>>,
    title: String,
    body: DialogBody,
    /// An additional permission required when an agent answers this dialog.
    answer_permission: Option<Permission>,
    /// The egui frame that first drew it: keys pressed in that frame belong to whatever opened
    /// it, so Enter and Escape answer it only in a later frame.
    first_frame: Option<u64>,
}

/// How a dialog ended.
enum Answer {
    Button(String),
    Form(bool),
}

fn open_dialog(world: &mut World, mut dialog: Dialog) -> Result<(), UiKitError> {
    check_id(&dialog.id)?;
    dialog.owner = super::origin::active_extension(world);
    let mut ui = world.get_resource_or_insert_with(ToolUi::default);
    if ui.dialogs.iter().any(|open| open.id == dialog.id) {
        return Err(UiKitError::Busy(dialog.id));
    }
    ui.dialogs.push(dialog);
    Ok(())
}

/// Opens a message or confirm box; `on_answer` gets the picked button's key in a later frame.
///
/// # Errors
///
/// `ui_kit_bad_id`; `ui_kit_busy` while a dialog with this id is open; `ui_kit_bad_buttons` for
/// no buttons, a repeated key, or a default that is not a button.
pub fn confirm(
    world: &mut World,
    request: ConfirmRequest,
    on_answer: impl FnOnce(&mut World, &str) + Send + Sync + 'static,
) -> Result<(), UiKitError> {
    confirm_with_permission(world, request, None, on_answer)
}

/// Opens a confirmation whose RPC answers also require `answer_permission`.
pub(crate) fn confirm_with_permission(
    world: &mut World,
    request: ConfirmRequest,
    answer_permission: Option<Permission>,
    on_answer: impl FnOnce(&mut World, &str) + Send + Sync + 'static,
) -> Result<(), UiKitError> {
    if request.buttons.is_empty() {
        return Err(UiKitError::BadButtons(format!("`{}` has no buttons", request.id)));
    }
    for (i, button) in request.buttons.iter().enumerate() {
        if request.buttons[..i].iter().any(|b| b.key == button.key) {
            return Err(UiKitError::BadButtons(format!(
                "`{}` has two `{}` buttons",
                request.id, button.key
            )));
        }
    }
    if !request.buttons.iter().any(|b| b.key == request.default) {
        return Err(UiKitError::BadButtons(format!(
            "`{}`: the default `{}` is not one of its buttons",
            request.id, request.default
        )));
    }
    open_dialog(
        world,
        Dialog {
            id: request.id.clone(),
            owner: None,
            title: request.title.clone(),
            answer_permission,
            first_frame: None,
            body: DialogBody::Confirm {
                request,
                on_answer: Box::new(on_answer),
            },
        },
    )
}

/// Opens a parameter form over `initial`, drawn from its reflected fields; `on_submit` gets the
/// edited value on OK and `None` on Cancel, in a later frame.
///
/// # Errors
///
/// `ui_kit_bad_id`; `ui_kit_busy` while a dialog with this id is open.
pub fn form<T>(
    world: &mut World,
    id: &str,
    title: impl Into<String>,
    initial: T,
    on_submit: impl FnOnce(&mut World, Option<T>) + Send + Sync + 'static,
) -> Result<(), UiKitError>
where
    T: Reflect + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    open_dialog(
        world,
        Dialog {
            id: id.to_owned(),
            owner: None,
            title: title.into(),
            answer_permission: None,
            first_frame: None,
            body: DialogBody::Form {
                value: Box::new(Form {
                    value: initial,
                    on_submit: Box::new(on_submit),
                }),
            },
        },
    )
}

/// Whether a dialog with `id` is open.
#[must_use]
pub fn dialog_open(world: &World, id: &str) -> bool {
    world
        .get_resource::<ToolUi>()
        .is_some_and(|ui| ui.dialogs.iter().any(|dialog| dialog.id == id))
}

/// Once a frame: mirrors the tasks into their background rows (and drops finished ones),
/// answers boxes with their default in a headless editor, and runs the answers given since the
/// last frame.
pub fn sync(world: &mut World) {
    if world
        .get_resource::<ToolUi>()
        .is_none_or(|ui| ui.tasks.is_empty() && ui.dialogs.is_empty() && ui.answers.is_empty())
    {
        return;
    }
    let Some(mut ui) = world.remove_resource::<ToolUi>() else {
        return;
    };
    let _span = tracing::info_span!("extension_ui_kit").entered();
    {
        let mut rows = world.get_resource_or_insert_with(BackgroundTasks::default);
        ui.tasks.retain(|task| {
            // Only this list still holds the handle: the extension dropped it without `finish`
            // (a worker that panicked or returned early), so nothing can end the row any more.
            let abandoned = Arc::strong_count(&task.shared) == 1;
            if abandoned || task.shared.done.load(Ordering::Relaxed) {
                rows.finish(&task.id);
                false
            } else {
                rows.publish(task.row());
                true
            }
        });
    }
    if world.contains_resource::<crate::headless::HeadlessEditor>() {
        for dialog in &ui.dialogs {
            if dialog.answer_permission.is_none()
                && let DialogBody::Confirm { request, .. } = &dialog.body
                && !ui.answers.iter().any(|(id, _)| *id == dialog.id)
            {
                ui.answers
                    .push((dialog.id.clone(), Answer::Button(request.default.clone())));
            }
        }
    }
    let answers = std::mem::take(&mut ui.answers);
    let mut done = Vec::new();
    for (id, answer) in answers {
        if let Some(index) = ui.dialogs.iter().position(|dialog| dialog.id == id) {
            done.push((ui.dialogs.remove(index), answer));
        }
    }
    world.insert_resource(ui);
    for (dialog, answer) in done {
        let id = dialog.id.clone();
        let owner = dialog.owner;
        let answered = |world: &mut World| match (dialog.body, answer) {
            (DialogBody::Confirm { on_answer, .. }, Answer::Button(key)) => {
                on_answer(world, &key);
            }
            (DialogBody::Form { value }, Answer::Form(ok)) => value.submit(world, ok),
            // Answers are checked against the dialog kind where they are given.
            _ => {}
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match owner {
            Some(owner) => super::origin::with_extension(world, &owner, answered),
            None => answered(world),
        }));
        if result.is_err() {
            tracing::warn!(target: "regia_editor", "dialog {id}: the answer callback panicked");
        }
    }
}

/// Draws the open dialogs as windows (the shell's modal pass).
pub fn window(ctx: &egui::Context, world: &mut World) {
    let Some(mut ui) = world.remove_resource::<ToolUi>() else {
        return;
    };
    if ui.dialogs.is_empty() {
        world.insert_resource(ui);
        return;
    }
    let _span = tracing::info_span!("extension_ui_kit_window").entered();
    let registry = world.get_resource::<AppTypeRegistry>().cloned();
    let assets = world
        .get_resource::<crate::inspector::AssetCatalog>()
        .map(|catalog| Arc::clone(&catalog.entries));
    let mut answers = Vec::new();
    let frame = ctx.cumulative_frame_nr();
    // Enter and Escape go to the top of the editor's dialog stack only (ADR-16010), and are
    // consumed there, so one key press never answers two dialogs or also fires an editor
    // shortcut.
    for dialog in &mut ui.dialogs {
        if ui.answers.iter().any(|(id, _)| *id == dialog.id) {
            continue;
        }
        let first_frame = *dialog.first_frame.get_or_insert(frame);
        let stack = crate::dialog_stack::begin(ctx, world, &dialog.id, &dialog.title);
        let keys = stack.top && frame > first_frame;
        let window = egui::Window::new(dialog.title.as_str())
            .id(egui::Id::new(("ext_ui_kit_dialog", dialog.id.as_str())))
            .order(stack.order())
            .collapsible(false)
            .resizable(matches!(dialog.body, DialogBody::Form { .. }))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO);
        let layer: Option<egui::LayerId>;
        match &mut dialog.body {
            DialogBody::Confirm { request, .. } => {
                let mut picked = None;
                layer = window
                    .show(ctx, |ui| {
                        ui.label(request.message.as_str());
                        ui.separator();
                        ui.horizontal(|ui| {
                            for button in &request.buttons {
                                let response = ui.button(button.label.as_str());
                                // The default takes focus only when nothing has it, so Tab still
                                // moves between the buttons.
                                if button.key == request.default && ui.memory(|m| m.focused().is_none()) {
                                    response.request_focus();
                                }
                                if response.clicked() {
                                    picked = Some(button.key.clone());
                                }
                            }
                        });
                    })
                    .map(|shown| shown.response.layer_id);
                if picked.is_none() && keys && consume_key(ctx, egui::Key::Escape) {
                    picked = request.buttons.last().map(|button| button.key.clone());
                }
                // A focused button takes Enter as its own click; otherwise Enter picks the
                // default (the stack already dropped any focus outside this dialog).
                if picked.is_none() && keys && consume_key(ctx, egui::Key::Enter) {
                    picked = Some(request.default.clone());
                }
                if let Some(key) = picked {
                    answers.push((dialog.id.clone(), Answer::Button(key)));
                }
            }
            DialogBody::Form { value } => {
                let mut ended = None;
                layer = window
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(ui.spacing().interact_size.y * 20.0)
                            .show(ui, |ui| match &registry {
                                Some(registry) => {
                                    let registry = registry.read();
                                    let mut context =
                                        crate::inspector::InspectorContext::new(dialog.id.clone());
                                    if let Some(assets) = &assets {
                                        context.assets = Arc::clone(assets);
                                    }
                                    crate::inspector::InspectorUi::new(&registry, &mut context)
                                        .ui_for_reflect(value.reflect_mut(), ui);
                                }
                                None => {
                                    ui.weak(tr!("ed-extension-ui-kit-no-registry", "No type registry"));
                                }
                            });
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button(tr!("ed-extension-ui-kit-ok", "OK")).clicked() {
                                ended = Some(true);
                            }
                            if ui.button(tr!("ed-extension-ui-kit-cancel", "Cancel")).clicked() {
                                ended = Some(false);
                            }
                        });
                    })
                    .map(|shown| shown.response.layer_id);
                if ended.is_none() && keys && consume_key(ctx, egui::Key::Escape) {
                    ended = Some(false);
                }
                if let Some(ok) = ended {
                    answers.push((dialog.id.clone(), Answer::Form(ok)));
                }
            }
        }
        crate::dialog_stack::end(ctx, world, &dialog.id, stack, layer);
    }
    ui.answers.extend(answers);
    world.insert_resource(ui);
}

/// Takes one unmodified press of `key` out of this frame's input; `true` when there was one.
fn consume_key(ctx: &egui::Context, key: egui::Key) -> bool {
    ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key))
}

/// The asset field of `@AssetFilter` strings as a standalone widget: a text box that takes a
/// Content Browser drop matching `filter` (comma-separated globs or kind names, as
/// [`crate::inspector::impls::asset_matches`] reads them) and a search list over `assets`
/// (`crate::inspector::AssetCatalog::entries`). `name` is the accessible name. Returns whether
/// `value` changed.
pub fn asset_picker(
    ui: &mut egui::Ui,
    name: &str,
    filter: &str,
    value: &mut String,
    assets: &[(String, ContentKind)],
) -> bool {
    use crate::inspector::impls::{asset_choices, asset_drop_verdict};
    let id = ui.make_persistent_id(("ext_asset_picker", name));
    let refusal_id = id.with("refused");
    let search_id = id.with("search");
    let mut changed = false;
    ui.horizontal(|ui| {
        let response = ui.add(
            crate::controls::floor_singleline(ui, value)
                .hint_text(filter)
                .desired_width(ui.spacing().text_edit_width),
        );
        let response = crate::a11y_audit::name(response, egui::WidgetType::TextEdit, name);
        if response.changed() {
            changed = true;
            ui.data_mut(|data| data.remove::<String>(refusal_id));
        }
        if let Some(drag) = response.dnd_release_payload::<crate::dnd::ContentDrag>() {
            match asset_drop_verdict(filter, &drag.path, drag.kind) {
                Ok(()) => {
                    if *value != drag.path {
                        value.clone_from(&drag.path);
                        changed = true;
                    }
                    ui.data_mut(|data| data.remove::<String>(refusal_id));
                }
                Err(reason) => {
                    ui.data_mut(|data| data.insert_temp(refusal_id, reason));
                }
            }
        }
        let picker = ui
            .menu_button("\u{1f50d}", |ui| {
                let mut search = ui
                    .data(|data| data.get_temp::<String>(search_id))
                    .unwrap_or_default();
                let field = ui.add(
                    crate::controls::floor_singleline(ui, &mut search)
                        .hint_text(tr!("ed-extension-ui-kit-search", "search")),
                );
                crate::a11y_audit::name(
                    field,
                    egui::WidgetType::TextEdit,
                    &tr!("ed-extension-ui-kit-search-name", "Search { $name }", name = name),
                );
                ui.data_mut(|data| data.insert_temp(search_id, search.clone()));
                let choices = asset_choices(filter, &search, assets);
                if choices.is_empty() {
                    ui.weak(tr!(
                        "ed-extension-ui-kit-no-assets",
                        "no { $filter } assets",
                        filter = filter
                    ));
                }
                let mut picked = None;
                crate::virtual_list::rows(
                    ui,
                    id.with("rows"),
                    choices.len(),
                    crate::virtual_list::DROP_DOWN_HEIGHT,
                    |ui, i| {
                        let path = choices[i];
                        if ui.selectable_label(path == value.as_str(), path).clicked() {
                            picked = Some(path.to_owned());
                        }
                    },
                );
                if let Some(path) = picked {
                    if *value != path {
                        *value = path;
                        changed = true;
                    }
                    ui.data_mut(|data| data.remove::<String>(refusal_id));
                    ui.close();
                }
            })
            .response;
        crate::a11y_audit::name(picker, egui::WidgetType::Button, name).on_hover_text(tr!(
            "ed-extension-ui-kit-pick-asset",
            "Pick a { $filter } asset",
            filter = filter
        ));
    });
    if let Some(reason) = ui.data(|data| data.get_temp::<String>(refusal_id)) {
        ui.colored_label(ui.visuals().error_fg_color, reason);
    }
    changed
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn dialog_not_found(id: &str) -> RpcError {
    RpcError::new(
        protocol::NOT_FOUND,
        "dialog_not_found",
        format!("no open dialog `{id}`"),
        "list the open ones with editor.dialogs",
    )
}

fn dialog_bad_answer(message: String) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        "dialog_bad_answer",
        message,
        "a box takes `answer` (one of its button keys); a form takes `values` (an object of field values) or `cancel: true`",
    )
}

fn dialogs(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let mut reply = json!({ "dialogs": [] });
    // The editor's whole dialog stack, Save all included (ADR-16010).
    for (key, value) in crate::dialog_stack::agent_state(world) {
        reply[key] = value;
    }
    let Some(ui) = world.get_resource::<ToolUi>() else {
        return Ok(reply);
    };
    let dialogs: Vec<Value> = ui
        .dialogs
        .iter()
        .filter(|dialog| !ui.answers.iter().any(|(id, _)| *id == dialog.id))
        .map(|dialog| match &dialog.body {
            DialogBody::Confirm { request, .. } => json!({
                "id": dialog.id,
                "kind": "confirm",
                "title": dialog.title,
                "message": request.message,
                "buttons": request.buttons.iter().map(|b| json!({ "key": b.key, "label": b.label })).collect::<Vec<_>>(),
                "default": request.default,
            }),
            DialogBody::Form { value } => json!({
                "id": dialog.id,
                "kind": "form",
                "title": dialog.title,
                "values": value.to_json(),
            }),
        })
        .collect();
    reply["dialogs"] = json!(dialogs);
    Ok(reply)
}

/// Answers a confirmation carrying exactly the requested extra permission.
/// This keeps a specialized answer method from submitting an ordinary extension form.
pub(crate) fn answer_with_permission(
    world: &mut World,
    id: &str,
    answer: &str,
    permission: Permission,
) -> Result<Value, RpcError> {
    let matches = world.get_resource::<ToolUi>().is_some_and(|ui| {
        ui.dialogs
            .iter()
            .any(|dialog| dialog.id == id && dialog.answer_permission == Some(permission))
    });
    if !matches {
        return Err(dialog_not_found(id));
    }
    dialog_answer(world, &json!({"id":id,"answer":answer}))
}

fn dialog_answer(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("editor.dialog_answer: `id` (string) is required"))?
        .to_owned();
    // A mistyped `cancel` must not fall through to a submit.
    let cancel = match params.get("cancel") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(cancel)) => *cancel,
        Some(_) => {
            return Err(RpcError::invalid_params(
                "editor.dialog_answer: `cancel` is a boolean",
            ));
        }
    };
    if let Some(permission) = world.get_resource::<ToolUi>().and_then(|ui| {
        ui.dialogs
            .iter()
            .find(|dialog| dialog.id == id)
            .and_then(|dialog| dialog.answer_permission)
    }) {
        let profile = world
            .get_resource::<AgentPermissions>()
            .cloned()
            .unwrap_or_default();
        if !profile.allows(permission) {
            return Err(profile.denied_error(permission));
        }
        if let Some(scope) = current_caller(world)
            && !scope.allows_permission(permission)
        {
            return Err(scope.denied_error("editor.dialog_answer", permission));
        }
    }
    let mut ui = world.get_resource_or_insert_with(ToolUi::default);
    if ui.answers.iter().any(|(open, _)| *open == id) {
        return Err(dialog_not_found(&id));
    }
    let dialog = ui
        .dialogs
        .iter_mut()
        .find(|dialog| dialog.id == id)
        .ok_or_else(|| dialog_not_found(&id))?;
    let (answer, result) = match &mut dialog.body {
        DialogBody::Confirm { request, .. } => {
            let key = params.get("answer").and_then(Value::as_str).ok_or_else(|| {
                dialog_bad_answer(format!("`{id}` is a box: give `answer`, one of its button keys"))
            })?;
            if !request.buttons.iter().any(|b| b.key == key) {
                return Err(dialog_bad_answer(format!("`{key}` is not a button of `{id}`")));
            }
            (Answer::Button(key.to_owned()), json!({ "id": id, "answer": key }))
        }
        DialogBody::Form { value } => {
            if cancel {
                (Answer::Form(false), json!({ "id": id, "submitted": false }))
            } else {
                if let Some(values) = params.get("values") {
                    value.merge(values).map_err(|why| {
                        dialog_bad_answer(format!("`{id}`: the values do not fit the form: {why}"))
                    })?;
                }
                (
                    Answer::Form(true),
                    json!({ "id": id, "submitted": true, "values": value.to_json() }),
                )
            }
        }
    };
    ui.answers.push((id, answer));
    Ok(result)
}

fn asset_picker_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let filter = params
        .get("filter")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("editor.asset_picker: `filter` (string) is required"))?;
    let search = params.get("search").and_then(Value::as_str).unwrap_or("");
    let assets = world
        .get_resource::<crate::inspector::AssetCatalog>()
        .map(|catalog| Arc::clone(&catalog.entries))
        .unwrap_or_else(|| Arc::from(Vec::new()));
    let choices = crate::inspector::impls::asset_choices(filter, search, &assets);
    Ok(json!({ "filter": filter, "search": search, "choices": choices }))
}

/// The agent methods of the tool UI kit, installed by `agent_ext::all_methods`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.dialogs",
                tool: "editor_dialogs",
                description: "The message, confirm and form dialogs extensions have open: a box lists its buttons and default; a form lists its field values. Answer one with editor.dialog_answer. `open` lists every dialog on the editor's stack bottom to top (the Save all dialog's key is `save_all`, an extension dialog's is its id), `top` is the key of the one that takes Enter and Escape (null when none is open), and `veil` is true while the dim under it blocks clicks on everything behind. A dialog opened this frame becomes the top on the next one.",
                params: &[],
                result: "{ dialogs: [{ id, kind: confirm|form, title, message?, buttons?: [{ key, label }], default?, values? }], open: [{ key, title, top }], top, veil }",
                mutating: false,
                permission: Permission::Read,
            },
            dialogs as Handler,
        ),
        (
            MethodSchema {
                name: "editor.dialog_answer",
                tool: "editor_dialog_answer",
                description: "Answers an open extension dialog as a click would: a box takes `answer` (a button key); a form takes `values` (field values merged over the current ones) and submits, or `cancel: true`. The extension's callback runs in the next frame. Errors: dialog_not_found, dialog_bad_answer.",
                params: &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: true,
                        description: "The dialog id editor.dialogs lists.",
                    },
                    ParamSchema {
                        name: "answer",
                        kind: "string",
                        required: false,
                        description: "A box: the key of the button to pick.",
                    },
                    ParamSchema {
                        name: "values",
                        kind: "object",
                        required: false,
                        description: "A form: field values to set before it submits.",
                    },
                    ParamSchema {
                        name: "cancel",
                        kind: "boolean",
                        required: false,
                        description: "A form: cancel instead of submitting.",
                    },
                ],
                result: "{ id, answer? , submitted?, values? }",
                mutating: true,
                permission: Permission::EditScene,
            },
            dialog_answer as Handler,
        ),
        (
            MethodSchema {
                name: "editor.asset_picker",
                tool: "editor_asset_picker",
                description: "What an asset picker with `filter` offers: comma-separated globs (*.ogg) or kind names (mesh, level, prefab, material, texture, audio), the built-in meshes first for a mesh filter, narrowed to paths containing `search`.",
                params: &[
                    ParamSchema {
                        name: "filter",
                        kind: "string",
                        required: true,
                        description: "Globs or kind names, comma-separated.",
                    },
                    ParamSchema {
                        name: "search",
                        kind: "string",
                        required: false,
                        description: "Keep paths containing this (case-insensitive).",
                    },
                ],
                result: "{ filter, search, choices: [string] }",
                mutating: false,
                permission: Permission::Read,
            },
            asset_picker_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_need_an_extension_prefix() {
        assert!(check_id("ext.task").is_ok());
        for bad in ["", "task", ".task", "ext."] {
            assert_eq!(check_id(bad).map_err(|e| e.code()), Err("ui_kit_bad_id"));
        }
    }

    #[test]
    fn a_task_row_follows_its_handle_and_goes_when_finished() {
        let mut world = World::new();
        let task = start_progress(&mut world, "ext.scan", "scanning").expect("start");
        assert_eq!(
            start_progress(&mut world, "ext.scan", "again").map(|_| ()),
            Err(UiKitError::Busy("ext.scan".into()))
        );
        task.set_progress(0.5);
        sync(&mut world);
        let rows = world.resource::<BackgroundTasks>().rows().to_vec();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].progress, Some(0.5));
        assert!(crate::tasks::cancel(&world, "ext.scan"));
        assert!(task.is_cancelled());
        task.finish();
        sync(&mut world);
        assert!(world.resource::<BackgroundTasks>().rows().is_empty());
    }

    #[test]
    fn a_task_row_goes_when_its_handle_is_dropped_unfinished() {
        let mut world = World::new();
        let task = start_progress(&mut world, "ext.scan", "scanning").expect("start");
        sync(&mut world);
        assert_eq!(world.resource::<BackgroundTasks>().rows().len(), 1);
        drop(task);
        sync(&mut world);
        assert!(world.resource::<BackgroundTasks>().rows().is_empty());
        assert!(start_progress(&mut world, "ext.scan", "again").is_ok());
    }

    #[test]
    fn a_box_refuses_a_default_that_is_not_a_button() {
        let mut world = World::new();
        let mut request = ConfirmRequest::yes_no("ext.ask", "Ask", "Go?", true);
        request.default = "maybe".into();
        let refused = confirm(&mut world, request, |_, _| {});
        assert_eq!(refused.map_err(|e| e.code()), Err("ui_kit_bad_buttons"));
    }
}
