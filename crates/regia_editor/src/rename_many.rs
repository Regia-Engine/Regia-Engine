// SPDX-License-Identifier: MPL-2.0
//! Rename many entities at once (ADR-13300): the Outliner's Rename selected… dialog and
//! `editor.outliner_rename_many`.
//!
//! A [`RenameSpec`] turns each entity's current name into a new one:
//!
//! 1. The replacement text is expanded per entity: `{name}` (the current name), `{parent}` (the
//!    parent's name, empty for a root), `{kind}` (the kind the Outliner row shows) and `{n}` (a
//!    counter: `start`, then `start + step`, … in selection order, zero-padded to `padding`
//!    digits). Other text in braces stays as it is.
//! 2. With an empty search, the expanded replacement becomes the whole name (an empty
//!    replacement keeps the name). Otherwise every match of the search, plain text or a regular
//!    expression, case-sensitive or not, is replaced by it; a regular expression's replacement
//!    may use `$1` or `${group}` for its capture groups.
//! 3. The case change (keep, lower, upper, title) applies last.
//!
//! [`plan_rename_many`] is the live preview: one [`RenameRow`] per entity with its error, if any
//! (`rename_empty` for a blank result, `rename_unnamed` for an entity without a level name,
//! `unique_name_taken` when a unique-named entity (ADR-7772) would share its new name with
//! another unique-named entity, in or outside the batch). [`rename_many`] refuses the whole batch
//! while any row has an error, and otherwise renames every changed row as one undo step.

use std::collections::{HashMap, HashSet};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_scene::prelude::Name;
use regia_scene::unique_name::UniqueName;
use serde_json::{Value, json};

use crate::command::{EditorCommand, SetProperty, UndoStack};
use crate::hierarchy_ops::CommandBatch;

/// The case change applied after the replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseChange {
    /// Leave the case as it is.
    #[default]
    Keep,
    /// all lower case.
    Lower,
    /// ALL UPPER CASE.
    Upper,
    /// Each Word Capitalized.
    Title,
}

impl CaseChange {
    /// Every case change, in menu order.
    pub const ALL: [Self; 4] = [Self::Keep, Self::Lower, Self::Upper, Self::Title];

    /// The protocol name (`keep`, `lower`, `upper`, `title`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Lower => "lower",
            Self::Upper => "upper",
            Self::Title => "title",
        }
    }

    /// The case change a protocol name stands for.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|case| case.name() == name)
    }

    /// The menu label.
    fn label(self) -> String {
        match self {
            Self::Keep => tr!("ed-rename-many-case-keep", "Keep case"),
            Self::Lower => tr!("ed-rename-many-case-lower", "lower case"),
            Self::Upper => tr!("ed-rename-many-case-upper", "UPPER CASE"),
            Self::Title => tr!("ed-rename-many-case-title", "Title Case"),
        }
    }

    fn apply(self, text: &str) -> String {
        match self {
            Self::Keep => text.to_string(),
            Self::Lower => text.to_lowercase(),
            Self::Upper => text.to_uppercase(),
            Self::Title => {
                let mut out = String::with_capacity(text.len());
                let mut start = true;
                for ch in text.chars() {
                    if ch.is_alphanumeric() {
                        if start {
                            out.extend(ch.to_uppercase());
                        } else {
                            out.extend(ch.to_lowercase());
                        }
                        start = false;
                    } else {
                        out.push(ch);
                        start = true;
                    }
                }
                out
            }
        }
    }
}

/// How the names change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameSpec {
    /// What to replace; empty = the whole name.
    pub search: String,
    /// What replaces it, with `{name}`, `{parent}`, `{kind}` and `{n}` expanded.
    pub replace: String,
    /// The search is a regular expression.
    pub regex: bool,
    /// The search is case-sensitive.
    pub match_case: bool,
    /// The counter's first value.
    pub counter_start: i64,
    /// What the counter adds per entity.
    pub counter_step: i64,
    /// The counter's minimum digit count (zero-padded).
    pub counter_padding: usize,
    /// The case change applied last.
    pub case: CaseChange,
}

impl Default for RenameSpec {
    fn default() -> Self {
        Self {
            search: String::new(),
            replace: String::new(),
            regex: false,
            match_case: true,
            counter_start: 1,
            counter_step: 1,
            counter_padding: 0,
            case: CaseChange::Keep,
        }
    }
}

/// Longest counter padding accepted (keeps a typo from building megabyte names).
pub const MAX_PADDING: usize = 16;

/// One entity's planned rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameRow {
    /// The entity.
    pub entity: Entity,
    /// Its current name.
    pub old: String,
    /// The name it gets.
    pub new: String,
    /// Why it cannot get it (`rename_empty`, `rename_unnamed`, `unique_name_taken`).
    pub error: Option<&'static str>,
}

impl RenameRow {
    /// Whether applying the row changes the name.
    #[must_use]
    pub fn changes(&self) -> bool {
        self.error.is_none() && self.old != self.new
    }
}

/// Why a batch rename was refused as a whole.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RenameManyError {
    /// No entities were given and the selection is empty.
    #[error("no entities given and the selection is empty")]
    NoEntities,
    /// An entity does not exist.
    #[error("entity {0} does not exist")]
    EntityMissing(u64),
    /// The search is not a valid regular expression.
    #[error("the search is not a valid regular expression: {0}")]
    BadRegex(String),
    /// The counter padding is out of range.
    #[error("the counter padding is more than {MAX_PADDING} digits")]
    BadPadding,
    /// At least one row has an error; nothing was renamed.
    #[error("{count} of the names cannot be used (first: entity {entity}, {code})")]
    Rows {
        /// The first row error code.
        code: &'static str,
        /// The first row's entity id.
        entity: u64,
        /// How many rows have an error.
        count: usize,
    },
    /// An undo command could not be built.
    #[error("rename failed: {0}")]
    Command(String),
}

impl RenameManyError {
    /// The stable protocol error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoEntities => "rename_many_no_entities",
            Self::EntityMissing(_) => "rename_many_entity_missing",
            Self::BadRegex(_) => "rename_many_bad_regex",
            Self::BadPadding => "rename_many_bad_padding",
            Self::Rows { .. } => "rename_many_rows_invalid",
            Self::Command(_) => "rename_failed",
        }
    }
}

/// The search compiled once per plan.
fn matcher(spec: &RenameSpec) -> Result<Option<regex::Regex>, RenameManyError> {
    if spec.search.is_empty() {
        return Ok(None);
    }
    let pattern = if spec.regex {
        spec.search.clone()
    } else {
        regex::escape(&spec.search)
    };
    regex::RegexBuilder::new(&pattern)
        .case_insensitive(!spec.match_case)
        .size_limit(1 << 20)
        .build()
        .map(Some)
        .map_err(|err| RenameManyError::BadRegex(err.to_string()))
}

/// The counter value for the `index`th entity, zero-padded.
fn counter(spec: &RenameSpec, index: usize) -> String {
    let index = i64::try_from(index).unwrap_or(i64::MAX);
    let value = spec
        .counter_start
        .saturating_add(spec.counter_step.saturating_mul(index));
    format!("{value:0width$}", width = spec.counter_padding)
}

/// `template` with the tokens expanded; `escape_dollar` doubles `$` in the token values (a
/// regular expression replacement reads `$` as a capture reference).
fn expand(template: &str, tokens: &[(&str, &str)], escape_dollar: bool) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    'scan: while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        // Dollar pairs are literal; only an unmatched dollar starts a braced capture.
        let dollars = rest[..open]
            .bytes()
            .rev()
            .take_while(|&byte| byte == b'$')
            .count();
        if escape_dollar
            && !dollars.is_multiple_of(2)
            && let Some(close) = tail.find('}')
        {
            out.push_str(&tail[..=close]);
            rest = &tail[close + 1..];
            continue;
        }
        for (token, value) in tokens {
            if let Some(after) = tail.strip_prefix(token) {
                if escape_dollar {
                    out.push_str(&value.replace('$', "$$"));
                } else {
                    out.push_str(value);
                }
                rest = after;
                continue 'scan;
            }
        }
        out.push('{');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// The kind the Outliner row shows (`light`, `mesh`, …), else `entity`.
fn kind_of(world: &World, entity: Entity) -> String {
    let icon = crate::kind_icons::row_icon(world, entity);
    icon.kind
        .or_else(|| icon.role.map(|role| role.name().to_string()))
        .unwrap_or_else(|| "entity".to_string())
}

/// The planned rename of each of `entities` (in order, duplicates dropped).
///
/// # Errors
/// When no entity is given, one is missing, the search is not a valid regular expression or the
/// padding is out of range. Per-entity problems are row errors, not an `Err`.
pub fn plan_rename_many(
    world: &World,
    entities: &[Entity],
    spec: &RenameSpec,
) -> Result<Vec<RenameRow>, RenameManyError> {
    let _span = tracing::info_span!("rename_many::plan", entities = entities.len()).entered();
    if entities.is_empty() {
        return Err(RenameManyError::NoEntities);
    }
    if spec.counter_padding > MAX_PADDING {
        return Err(RenameManyError::BadPadding);
    }
    let search = matcher(spec)?;
    let mut seen = HashSet::with_capacity(entities.len());
    let mut rows = Vec::with_capacity(entities.len());
    for &entity in entities {
        if world.get_entity(entity).is_err() || crate::visibility::is_hidden(world, entity) {
            return Err(RenameManyError::EntityMissing(entity.to_bits()));
        }
        if !seen.insert(entity) {
            continue;
        }
        let Some(old) = world.get::<Name>(entity).map(|n| n.as_str().to_string()) else {
            rows.push(RenameRow {
                entity,
                old: crate::outliner::display_name(world, entity),
                new: crate::outliner::display_name(world, entity),
                error: Some("rename_unnamed"),
            });
            continue;
        };
        let parent = world
            .get::<ChildOf>(entity)
            .map(|c| crate::outliner::display_name(world, c.parent()))
            .unwrap_or_default();
        let kind = kind_of(world, entity);
        let n = counter(spec, rows.len());
        let tokens = [
            ("{name}", old.as_str()),
            ("{parent}", parent.as_str()),
            ("{kind}", kind.as_str()),
            ("{n}", n.as_str()),
        ];
        let replaced = match &search {
            None if spec.replace.is_empty() => old.clone(),
            None => expand(&spec.replace, &tokens, false),
            Some(re) if spec.regex => re
                .replace_all(&old, expand(&spec.replace, &tokens, true).as_str())
                .into_owned(),
            Some(re) => re
                .replace_all(&old, regex::NoExpand(&expand(&spec.replace, &tokens, false)))
                .into_owned(),
        };
        let new = spec.case.apply(&replaced);
        let error = new.trim().is_empty().then_some("rename_empty");
        rows.push(RenameRow {
            entity,
            old,
            new,
            error,
        });
    }
    mark_unique_conflicts(world, &mut rows);
    Ok(rows)
}

/// Sets `unique_name_taken` on each row of a unique-named entity whose new name another
/// unique-named entity holds after the batch (one outside it, or another row).
fn mark_unique_conflicts(world: &World, rows: &mut [RenameRow]) {
    let in_batch: HashSet<Entity> = rows.iter().map(|r| r.entity).collect();
    let mut holders: HashMap<String, usize> = HashMap::new();
    for entity_ref in world.iter_entities() {
        if in_batch.contains(&entity_ref.id()) || !entity_ref.contains::<UniqueName>() {
            continue;
        }
        if let Some(name) = entity_ref.get::<Name>() {
            *holders.entry(name.as_str().to_string()).or_default() += 1;
        }
    }
    let marked: Vec<bool> = rows
        .iter()
        .map(|r| world.get::<UniqueName>(r.entity).is_some())
        .collect();
    for (row, &is_marked) in rows.iter().zip(&marked) {
        if is_marked {
            *holders.entry(row.new.clone()).or_default() += 1;
        }
    }
    for (row, &is_marked) in rows.iter_mut().zip(&marked) {
        if is_marked && row.error.is_none() && holders.get(&row.new).is_some_and(|count| *count > 1) {
            row.error = Some("unique_name_taken");
        }
    }
}

/// Renames `entities` by `spec` as one undo step; nothing is pushed when no name changes.
/// Returns the plan it carried out.
///
/// # Errors
/// As [`plan_rename_many`], and [`RenameManyError::Rows`] (nothing renamed) when a row has an
/// error.
pub fn rename_many(
    world: &mut World,
    entities: &[Entity],
    spec: &RenameSpec,
) -> Result<Vec<RenameRow>, RenameManyError> {
    let rows = plan_rename_many(world, entities, spec)?;
    let errors: Vec<&RenameRow> = rows.iter().filter(|r| r.error.is_some()).collect();
    if let Some(first) = errors.first() {
        return Err(RenameManyError::Rows {
            code: first.error.unwrap_or("rename_failed"),
            entity: first.entity.to_bits(),
            count: errors.len(),
        });
    }
    apply_rows(world, &rows, "Rename")?;
    Ok(rows)
}

/// Gives every changed row of a plan without errors its new name, as one undo step labelled
/// "`verb` N entities"; nothing is pushed when no name changes. Returns how many were renamed.
pub(crate) fn apply_rows(
    world: &mut World,
    rows: &[RenameRow],
    verb: &str,
) -> Result<usize, RenameManyError> {
    let mut commands: Vec<Box<dyn EditorCommand>> = Vec::new();
    for row in rows.iter().filter(|r| r.changes()) {
        let mut command = SetProperty::capture(
            world,
            row.entity,
            "Name",
            "",
            Box::new(Name::new(row.new.clone())),
        )
        .map_err(|err| RenameManyError::Command(err.to_string()))?;
        command.coalesce = false;
        commands.push(Box::new(command));
    }
    let count = commands.len();
    if count == 0 {
        return Ok(0);
    }
    let label = format!("{verb} {count} entities");
    let mut batch = CommandBatch { label, commands };
    batch.apply_or_unwind(world);
    let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    stack.seal();
    stack.push(Box::new(batch));
    stack.seal();
    Ok(count)
}

/// The open Rename selected… dialog.
#[derive(Resource, Debug, Clone, Default)]
pub struct RenameManyDialog {
    /// The entities it renames (the selection when it opened).
    pub entities: Vec<Entity>,
    /// The spec being edited.
    pub spec: RenameSpec,
    /// The preview for `preview_spec`.
    preview: Option<Result<Vec<RenameRow>, RenameManyError>>,
    /// The spec `preview` was planned for.
    preview_spec: Option<RenameSpec>,
    /// The last refusal of the Rename button.
    error: Option<String>,
}

/// Opens the dialog on `entities` (the Outliner selection).
pub fn open(world: &mut World, entities: Vec<Entity>) {
    if entities.is_empty() {
        return;
    }
    world.insert_resource(RenameManyDialog {
        entities,
        ..RenameManyDialog::default()
    });
}

/// Opens the dialog on the editor selection (the `outliner.rename_many` palette command).
pub fn open_on_selection(world: &mut World) -> String {
    let selected: Vec<Entity> = world
        .get_resource::<crate::selection::Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    if selected.is_empty() {
        return "Nothing selected".to_owned();
    }
    let count = selected.len();
    open(world, selected);
    format!("Renaming {count}")
}

/// Draws the Rename selected… dialog while it is open.
pub fn window(ctx: &egui::Context, world: &mut World) {
    let Some(mut dialog) = world.remove_resource::<RenameManyDialog>() else {
        return;
    };
    let _span = tracing::info_span!("rename_many::window").entered();
    if dialog.preview_spec.as_ref() != Some(&dialog.spec) {
        dialog.preview = Some(plan_rename_many(world, &dialog.entities, &dialog.spec));
        dialog.preview_spec = Some(dialog.spec.clone());
    }
    let mut close = false;
    let mut apply = false;
    egui::Window::new(tr!("ed-rename-many-title", "Rename selected"))
        .collapsible(false)
        .resizable(true)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            let spec = &mut dialog.spec;
            egui::Grid::new("rename-many-fields")
                .num_columns(2)
                .show(ui, |ui| {
                    let label = ui.label(tr!("ed-rename-many-search", "Search"));
                    ui.add(crate::controls::floor_text_line(ui, &mut spec.search))
                        .labelled_by(label.id);
                    ui.end_row();
                    let label = ui.label(tr!("ed-rename-many-replace", "Replace with"));
                    ui.add(crate::controls::floor_text_line(ui, &mut spec.replace))
                        .labelled_by(label.id);
                    ui.end_row();
                });
            ui.weak(tr!(
                "ed-rename-many-tokens",
                "Tokens: { $tokens }. An empty search replaces the whole name.",
                tokens = "{name} {parent} {kind} {n}"
            ));
            ui.horizontal(|ui| {
                ui.checkbox(&mut spec.regex, tr!("ed-rename-many-regex", "Regular expression"));
                ui.checkbox(
                    &mut spec.match_case,
                    tr!("ed-rename-many-match-case", "Match case"),
                );
            });
            ui.horizontal(|ui| {
                let start = tr!("ed-rename-many-counter-start", "Counter start");
                ui.label(start.clone());
                let response = ui.add(egui::DragValue::new(&mut spec.counter_start));
                crate::a11y_audit::named_drag_value(response, &start, spec.counter_start as f64);
                let step = tr!("ed-rename-many-counter-step", "Step");
                ui.label(step.clone());
                let response = ui.add(egui::DragValue::new(&mut spec.counter_step));
                crate::a11y_audit::named_drag_value(response, &step, spec.counter_step as f64);
                let padding = tr!("ed-rename-many-counter-padding", "Digits");
                ui.label(padding.clone());
                let response = ui.add(egui::DragValue::new(&mut spec.counter_padding).range(0..=MAX_PADDING));
                crate::a11y_audit::named_drag_value(response, &padding, spec.counter_padding as f64);
            });
            let case_label = tr!("ed-rename-many-case", "Case");
            egui::ComboBox::from_label(case_label)
                .selected_text(spec.case.label())
                .show_ui(ui, |ui| {
                    for case in CaseChange::ALL {
                        ui.selectable_value(&mut spec.case, case, case.label());
                    }
                });
            ui.separator();
            let mut blocked = true;
            match &dialog.preview {
                Some(Ok(rows)) => {
                    blocked = rows.iter().any(|r| r.error.is_some()) || !rows.iter().any(RenameRow::changes);
                    preview_rows(ui, rows);
                }
                Some(Err(err)) => {
                    ui.colored_label(ui.visuals().error_fg_color, err.to_string())
                        .on_hover_text(tr!(
                            "ed-rename-many-agent-error-code",
                            "Agent error code: { $code }",
                            code = err.code()
                        ));
                }
                None => {}
            }
            if let Some(error) = &dialog.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.horizontal(|ui| {
                if crate::agent_parity::action_enabled(
                    ui,
                    !blocked,
                    &crate::agent_parity::RENAME_MANY_APPLY,
                    None,
                )
                .clicked()
                {
                    apply = true;
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::RENAME_MANY_CANCEL).clicked()
                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    close = true;
                }
            });
        });
    if apply {
        match rename_many(world, &dialog.entities, &dialog.spec) {
            Ok(_) => close = true,
            Err(err) => {
                dialog.error = Some(format!("{err} ({})", err.code()));
                dialog.preview_spec = None;
            }
        }
    }
    if !close {
        world.insert_resource(dialog);
    }
}

/// The preview table: only the rows on screen are laid out.
fn preview_rows(ui: &mut egui::Ui, rows: &[RenameRow]) {
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + ui.spacing().item_spacing.y;
    egui::ScrollArea::vertical()
        .max_height(row_height * 14.0)
        .auto_shrink([false, true])
        .show_rows(ui, row_height, rows.len(), |ui, range| {
            for row in &rows[range] {
                ui.horizontal(|ui| {
                    let text = tr!(
                        "ed-rename-many-row",
                        "{ $old } → { $new }",
                        old = row.old.as_str(),
                        new = row.new.as_str()
                    );
                    let response = match row.error {
                        None if row.old == row.new => ui.weak(text.clone()),
                        None => ui.label(text.clone()),
                        Some(code) => {
                            let response = ui.colored_label(ui.visuals().error_fg_color, text.clone());
                            ui.colored_label(ui.visuals().error_fg_color, error_text(code));
                            response
                        }
                    };
                    crate::a11y_audit::name(response, egui::WidgetType::Label, &text);
                });
            }
        });
}

/// The inline text of a row error.
fn error_text(code: &str) -> String {
    match code {
        "rename_empty" => tr!("ed-rename-many-error-empty", "the name is blank"),
        "rename_unnamed" => tr!("ed-rename-many-error-unnamed", "has no level name"),
        "unique_name_taken" => tr!(
            "ed-rename-many-error-unique",
            "another unique-named entity has this name"
        ),
        other => other.to_string(),
    }
}

/// The JSON of a plan's rows.
fn rows_json(rows: &[RenameRow]) -> Value {
    Value::Array(
        rows.iter()
            .map(|r| {
                json!({
                    "entity": r.entity.to_bits(),
                    "old": r.old,
                    "new": r.new,
                    "error": r.error,
                })
            })
            .collect(),
    )
}

/// An optional string parameter (default empty).
fn string_param(params: &Value, key: &str) -> Result<String, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(RpcError::wrong_type(key, "a string")),
    }
}

/// An optional boolean parameter.
pub(crate) fn bool_param(params: &Value, key: &str, default: bool) -> Result<bool, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(RpcError::wrong_type(key, "a boolean")),
    }
}

/// An optional integer parameter.
fn int_param(params: &Value, key: &str, default: i64) -> Result<i64, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_i64()
            .ok_or_else(|| RpcError::wrong_type(key, "an integer")),
    }
}

/// The error an agent gets for a refused batch.
pub(crate) fn rename_rpc_error(err: &RenameManyError, rows: Option<&[RenameRow]>) -> RpcError {
    let mut error = RpcError::invalid_params(format!("{err}"));
    if let Some(data) = error.data.as_mut() {
        data["outliner_error"] = json!(err.code());
        if let Some(rows) = rows {
            data["rows"] = rows_json(rows);
        }
    } else {
        error.data = Some(json!({
            "outliner_error": err.code(),
            "rows": rows.map(rows_json),
        }));
    }
    error
}

/// The spec from the method's parameters.
fn spec_param(params: &Value) -> Result<RenameSpec, RpcError> {
    let defaults = RenameSpec::default();
    let case = match params.get("case") {
        None | Some(Value::Null) => CaseChange::Keep,
        Some(Value::String(name)) => CaseChange::from_name(name)
            .ok_or_else(|| RpcError::invalid_params("`case` is one of keep, lower, upper, title"))?,
        Some(_) => return Err(RpcError::wrong_type("case", "a string")),
    };
    let padding = int_param(params, "counter_padding", 0)?;
    Ok(RenameSpec {
        search: string_param(params, "search")?,
        replace: string_param(params, "replace")?,
        regex: bool_param(params, "regex", defaults.regex)?,
        match_case: bool_param(params, "match_case", defaults.match_case)?,
        counter_start: int_param(params, "counter_start", defaults.counter_start)?,
        counter_step: int_param(params, "counter_step", defaults.counter_step)?,
        counter_padding: usize::try_from(padding).unwrap_or(usize::MAX),
        case,
    })
}

/// `editor.outliner_rename_many`: preview or apply a batch rename.
fn rename_many_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = crate::hierarchy_agent::entities_param(world, params)?;
    crate::hierarchy_ops::validate_entities(world, &entities)
        .map_err(|err| crate::hierarchy_agent::hierarchy_rpc_error(&err))?;
    let spec = spec_param(params)?;
    let preview = bool_param(params, "preview", false)?;
    let rows = if preview {
        plan_rename_many(world, &entities, &spec).map_err(|err| rename_rpc_error(&err, None))?
    } else {
        match rename_many(world, &entities, &spec) {
            Ok(rows) => rows,
            Err(err @ RenameManyError::Rows { .. }) => {
                let rows = plan_rename_many(world, &entities, &spec).ok();
                return Err(rename_rpc_error(&err, rows.as_deref()));
            }
            Err(err) => return Err(rename_rpc_error(&err, None)),
        }
    };
    let renamed = if preview {
        0
    } else {
        rows.iter().filter(|r| r.changes()).count()
    };
    Ok(json!({
        "rows": rows_json(&rows),
        "renamed": renamed,
        "preview": preview,
        "undoable": world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth),
    }))
}

/// The batch rename (`editor.outliner_rename_many`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.outliner_rename_many",
            tool: "outliner_rename_many",
            description: "Rename many entities at once, as the Outliner's Rename selected… dialog does: search and \
                replace (plain text or a regular expression), tokens {name} {parent} {kind} {n} in the \
                replacement, a counter and a case change. Applies as one undo step, or with preview: true \
                only returns the rows. Refused as a whole (data.outliner_error rename_many_rows_invalid, \
                with data.rows) while any row has an error: rename_empty, rename_unnamed, \
                unique_name_taken. Invalid entities carry data.hierarchy_error.",
            params: &[
                ParamSchema {
                    name: "entities",
                    kind: "array",
                    required: false,
                    description: "Entity ids, in counter order; absent = the editor selection.",
                },
                ParamSchema {
                    name: "search",
                    kind: "string",
                    required: false,
                    description: "What to replace; empty or absent = the whole name.",
                },
                ParamSchema {
                    name: "replace",
                    kind: "string",
                    required: false,
                    description: "The replacement, with {name}, {parent}, {kind} and {n} expanded ($1 for a regex group).",
                },
                ParamSchema {
                    name: "regex",
                    kind: "boolean",
                    required: false,
                    description: "The search is a regular expression (default false).",
                },
                ParamSchema {
                    name: "match_case",
                    kind: "boolean",
                    required: false,
                    description: "The search is case-sensitive (default true).",
                },
                ParamSchema {
                    name: "counter_start",
                    kind: "integer",
                    required: false,
                    description: "The first {n} (default 1).",
                },
                ParamSchema {
                    name: "counter_step",
                    kind: "integer",
                    required: false,
                    description: "What {n} adds per entity (default 1).",
                },
                ParamSchema {
                    name: "counter_padding",
                    kind: "integer",
                    required: false,
                    description: "Minimum digits of {n}, zero-padded (0 to 16, default 0).",
                },
                ParamSchema {
                    name: "case",
                    kind: "string",
                    required: false,
                    description: "keep (default), lower, upper or title.",
                },
                ParamSchema {
                    name: "preview",
                    kind: "boolean",
                    required: false,
                    description: "Only plan: return the rows, rename nothing (default false).",
                },
            ],
            result: "{ rows: [{ entity, old, new, error }], renamed, preview, undoable }",
            mutating: true,
            permission: Permission::EditScene,
        },
        rename_many_method as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{redo_world, undo_world};
    use regia_scene::prelude::{EntityGuid, Transform};

    fn app() -> regia_app::App {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.init_resource::<UndoStack>();
        app
    }

    fn spawn(world: &mut World, name: &str, parent: Option<Entity>) -> Entity {
        let entity = world
            .spawn((
                Name::new(name.to_string()),
                Transform::default(),
                EntityGuid::new_random(),
            ))
            .id();
        if let Some(parent) = parent {
            world.entity_mut(entity).insert(ChildOf(parent));
        }
        entity
    }

    fn name(world: &World, entity: Entity) -> String {
        world
            .get::<Name>(entity)
            .map(|n| n.as_str().to_string())
            .unwrap_or_default()
    }

    /// OUT-03: a regex search and replace with tokens, a padded counter and a case change renames
    /// the selection as one undo step, and the unique-name rule refuses the whole batch with the
    /// clashing rows marked in the preview.
    #[test]
    fn rename_many_is_one_undo_step_and_respects_unique_names() {
        let mut app = app();
        let world = app.world_mut();
        let room = spawn(world, "Room", None);
        let a = spawn(world, "crate_old", Some(room));
        let b = spawn(world, "Crate_old", Some(room));
        let c = spawn(world, "barrel", None);

        let spec = RenameSpec {
            search: "^(crate)_old$".to_string(),
            replace: "{parent} $1 {n}".to_string(),
            regex: true,
            match_case: false,
            counter_start: 3,
            counter_step: 2,
            counter_padding: 2,
            case: CaseChange::Title,
        };
        let rows = plan_rename_many(world, &[a, b, c], &spec).expect("plan");
        let planned: Vec<(&str, Option<&str>)> = rows.iter().map(|r| (r.new.as_str(), r.error)).collect();
        assert_eq!(
            planned,
            [("Room Crate 03", None), ("Room Crate 05", None), ("Barrel", None)],
            "regex groups, tokens, counter (start 3, step 2, two digits) and title case"
        );

        let depth = world.resource::<UndoStack>().undo_depth();
        rename_many(world, &[a, b, c], &spec).expect("rename");
        assert_eq!(
            (name(world, a), name(world, b), name(world, c)),
            (
                "Room Crate 03".to_string(),
                "Room Crate 05".to_string(),
                "Barrel".to_string()
            )
        );
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            depth + 1,
            "one undo step"
        );
        assert!(undo_world(world));
        assert_eq!(
            (name(world, a), name(world, b), name(world, c)),
            (
                "crate_old".to_string(),
                "Crate_old".to_string(),
                "barrel".to_string()
            ),
            "one undo restores every name"
        );

        // Unique names (ADR-7772): two marked entities cannot both become "Door", and a marked
        // entity cannot take a name a marked entity outside the batch holds.
        let door = spawn(world, "Door", None);
        world.entity_mut(door).insert(UniqueName);
        let x = spawn(world, "x", None);
        let y = spawn(world, "y", None);
        world.entity_mut(x).insert(UniqueName);
        world.entity_mut(y).insert(UniqueName);
        let whole = RenameSpec {
            replace: "Door".to_string(),
            ..RenameSpec::default()
        };
        let rows = plan_rename_many(world, &[x, y, c], &whole).expect("plan");
        let errors: Vec<Option<&str>> = rows.iter().map(|r| r.error).collect();
        assert_eq!(
            errors,
            [Some("unique_name_taken"), Some("unique_name_taken"), None],
            "an unmarked entity may share a name"
        );
        let depth = world.resource::<UndoStack>().undo_depth();
        let refused = rename_many(world, &[x, y, c], &whole);
        assert!(
            matches!(
                refused,
                Err(RenameManyError::Rows {
                    code: "unique_name_taken",
                    count: 2,
                    ..
                })
            ),
            "{refused:?}"
        );
        assert_eq!(
            name(world, c),
            "barrel".to_string(),
            "the name restored by undo survives refusal"
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);

        // A marked entity cannot take the name another marked entity outside the batch holds.
        let door_to_x = RenameSpec {
            search: "^Door$".to_string(),
            regex: true,
            replace: "x".to_string(),
            ..RenameSpec::default()
        };
        let x_to_door = RenameSpec {
            search: "x".to_string(),
            replace: "Door".to_string(),
            ..RenameSpec::default()
        };
        assert!(
            plan_rename_many(world, &[door], &door_to_x).expect("plan")[0]
                .error
                .is_some()
        );
        assert!(
            plan_rename_many(world, &[x], &x_to_door).expect("plan")[0]
                .error
                .is_some()
        );

        assert_eq!(
            plan_rename_many(
                world,
                &[c],
                &RenameSpec {
                    search: "(".into(),
                    regex: true,
                    ..RenameSpec::default()
                }
            )
            .map_err(|e| e.code()),
            Err("rename_many_bad_regex")
        );
        let blank = RenameSpec {
            search: "barrel".into(),
            ..RenameSpec::default()
        };
        assert_eq!(
            plan_rename_many(world, &[c], &blank).expect("plan")[0].error,
            Some("rename_empty")
        );
    }

    #[test]
    fn expand_keeps_unknown_braces_and_escapes_dollars_for_regex() {
        let tokens = [("{name}", "a$b"), ("{n}", "7")];
        assert_eq!(expand("{name}-{n}-{x}{", &tokens, false), "a$b-7-{x}{");
        assert_eq!(expand("{name}", &tokens, true), "a$$b");
        assert_eq!(expand("${name}-{name}", &tokens, true), "${name}-a$$b");
        assert_eq!(expand("$${name}", &tokens, true), "$$a$$b");
        assert_eq!(expand("$$${name}", &tokens, true), "$$${name}");
        let regex = regex::Regex::new("(?P<name>a)").expect("regex");
        for (template, expected) in [
            ("${name}-{name}", "a-a$b"),
            ("$${name}", "$a$b"),
            ("$$${name}", "$a"),
        ] {
            let replacement = expand(template, &tokens, true);
            assert_eq!(regex.replace("a", replacement.as_str()), expected);
        }
    }

    #[test]
    fn unique_names_can_exchange_and_duplicate_inputs_do_not_advance_the_counter() {
        let mut app = app();
        let world = app.world_mut();
        let a = spawn(world, "Slot_1", None);
        let b = spawn(world, "Slot_2", None);
        world.entity_mut(a).insert(UniqueName);
        world.entity_mut(b).insert(UniqueName);
        let spec = RenameSpec {
            replace: "Slot_{n}".into(),
            counter_start: 2,
            counter_step: -1,
            ..RenameSpec::default()
        };
        let rows = rename_many(world, &[a, b, a], &spec).expect("valid final unique names");
        assert_eq!(rows.len(), 2, "a duplicate input has no second counter position");
        assert_eq!(
            (name(world, a), name(world, b)),
            ("Slot_2".to_string(), "Slot_1".to_string())
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        assert!(undo_world(world));
        assert_eq!(
            (name(world, a), name(world, b)),
            ("Slot_1".to_string(), "Slot_2".to_string())
        );
        assert!(redo_world(world));
        assert_eq!(
            (name(world, a), name(world, b)),
            ("Slot_2".to_string(), "Slot_1".to_string())
        );
    }
}
