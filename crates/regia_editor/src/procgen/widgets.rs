// SPDX-License-Identifier: MPL-2.0
//! Typed setting widgets of the procedural graph panel (spec 67 § 2.1, node settings): numbers
//! with ranges and drag, toggles, vectors and ranges as drag fields, enums, a small curve editor,
//! an asset picker and name lists, each generated from the node schema's `SettingType`. A value is
//! checked against the compiler before it is written ([`check_setting`]); an invalid one is shown
//! in red with the message and not written.

use regia_ecs::prelude::*;
use regia_procgen::SettingValue;
use regia_procgen::nodes::{SettingDesc, SettingType};
use regia_procgen::world::{ProcGenSettings, ProcGraphSource};

use super::doc::{self, DocError, EditCtx, ProcGraphDoc};

/// The widget a setting type draws with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WidgetKind {
    /// A drag number (with the schema's range).
    Number {
        /// Whole numbers only.
        integer: bool,
    },
    /// A checkbox.
    Toggle,
    /// Three drag numbers.
    Vec3,
    /// Two drag numbers `[lo, hi]`.
    Range2,
    /// Two rows of three drag numbers.
    Vec3Range,
    /// A dropdown of the schema's identifiers.
    Enum,
    /// The small curve editor.
    Curve,
    /// A path field with a project file picker.
    Asset,
    /// A text field.
    Name,
    /// A list of text fields with add and remove.
    NameList,
    /// RON text (types the node checks itself).
    Text,
}

impl WidgetKind {
    /// The agent name (`number`, `integer`, `toggle`, `vec3`, `range2`, `vec3_range`, `enum`,
    /// `curve`, `asset`, `name`, `name_list`, `text`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Number { integer: false } => "number",
            Self::Number { integer: true } => "integer",
            Self::Toggle => "toggle",
            Self::Vec3 => "vec3",
            Self::Range2 => "range2",
            Self::Vec3Range => "vec3_range",
            Self::Enum => "enum",
            Self::Curve => "curve",
            Self::Asset => "asset",
            Self::Name => "name",
            Self::NameList => "name_list",
            Self::Text => "text",
        }
    }
}

/// The widget of a setting type.
#[must_use]
pub fn widget_kind(ty: SettingType) -> WidgetKind {
    match ty {
        SettingType::Float => WidgetKind::Number { integer: false },
        SettingType::Int => WidgetKind::Number { integer: true },
        SettingType::Bool => WidgetKind::Toggle,
        SettingType::Vec3 => WidgetKind::Vec3,
        SettingType::Range2 => WidgetKind::Range2,
        SettingType::Vec3Range => WidgetKind::Vec3Range,
        SettingType::Enum(_) => WidgetKind::Enum,
        SettingType::Curve => WidgetKind::Curve,
        SettingType::Asset => WidgetKind::Asset,
        SettingType::Name | SettingType::Selector => WidgetKind::Name,
        SettingType::NameList => WidgetKind::NameList,
        SettingType::Any => WidgetKind::Text,
    }
}

fn pair(v: &SettingValue) -> Option<[f64; 2]> {
    match v.as_items()? {
        [a, b] => Some([a.as_f64()?, b.as_f64()?]),
        _ => None,
    }
}

/// The `(x, y)` keys of a curve value, in file order.
#[must_use]
pub fn curve_keys(v: &SettingValue) -> Option<Vec<[f64; 2]>> {
    v.as_items()?.iter().map(pair).collect()
}

/// A curve value from keys (`[(x, y), ...]`).
#[must_use]
pub fn curve_value(keys: &[[f64; 2]]) -> SettingValue {
    SettingValue::List(
        keys.iter()
            .map(|k| SettingValue::Tuple(vec![SettingValue::Float(k[0]), SettingValue::Float(k[1])]))
            .collect(),
    )
}

/// Inserts a key keeping the keys sorted by x (after any key with the same x); returns its index.
pub fn curve_insert(keys: &mut Vec<[f64; 2]>, key: [f64; 2]) -> usize {
    let at = keys.partition_point(|k| k[0] <= key[0]);
    keys.insert(at, key);
    at
}

/// Moves key `index` to `to`, its x held between its neighbors' so the keys stay sorted.
pub fn curve_move(keys: &mut [[f64; 2]], index: usize, to: [f64; 2]) {
    if index >= keys.len() {
        return;
    }
    let lo = if index > 0 {
        keys[index - 1][0]
    } else {
        f64::NEG_INFINITY
    };
    let hi = keys.get(index + 1).map_or(f64::INFINITY, |k| k[0]);
    keys[index] = [to[0].clamp(lo, hi), to[1]];
}

/// Removes key `index`; a curve keeps at least two keys.
pub fn curve_remove(keys: &mut Vec<[f64; 2]>, index: usize) {
    if keys.len() > 2 && index < keys.len() {
        keys.remove(index);
    }
}

/// The names of a name-list value.
#[must_use]
pub fn name_list(v: &SettingValue) -> Option<Vec<String>> {
    v.as_items()?
        .iter()
        .map(|x| x.as_text().map(str::to_string))
        .collect()
}

/// A name-list value.
#[must_use]
pub fn name_list_value(names: &[String]) -> SettingValue {
    SettingValue::List(names.iter().map(|n| SettingValue::Str(n.clone())).collect())
}

/// A 3-vector value `(x, y, z)`.
#[must_use]
pub fn vec3_value(v: [f64; 3]) -> SettingValue {
    SettingValue::Tuple(v.iter().map(|c| SettingValue::Float(*c)).collect())
}

/// A pair value `[lo, hi]`.
#[must_use]
pub fn pair_value(v: [f64; 2]) -> SettingValue {
    SettingValue::List(v.iter().map(|c| SettingValue::Float(*c)).collect())
}

/// Checks a setting value against the compiler without writing it (what the widgets do before
/// they write).
///
/// # Errors
///
/// `procgen_not_open`, `procgen_unknown_node`, or the compiler's setting code
/// (`unknown_setting`, `setting_type`, `setting_out_of_range`, ...).
pub fn check_setting(world: &World, node: u32, setting: &str, value: &SettingValue) -> Result<(), DocError> {
    let registry = doc::registry(world);
    let d = world
        .get_resource::<ProcGraphDoc>()
        .ok_or_else(|| DocError::new("procgen_not_open", "no procedural graph is open"))?;
    let mut graph = d.graph.clone();
    let mut ctx = EditCtx {
        graph: &mut graph,
        overrides: None,
        registry: &registry,
    };
    doc::set_setting(&mut ctx, node, setting, value.clone())
}

/// Most entries the asset picker lists.
pub const ASSET_CHOICES_MAX: usize = 200;

/// Project files whose path contains `search` (case-insensitive) for the asset picker, sorted:
/// files under the graph source directory, else under the agent's project directory (hidden
/// directories and `target` skipped, at most 20 000 entries walked, [`ASSET_CHOICES_MAX`] listed).
#[must_use]
pub fn asset_choices(world: &World, search: &str) -> Vec<String> {
    let needle = search.to_lowercase();
    let keep = |p: &str| needle.is_empty() || p.to_lowercase().contains(&needle);
    let root = match world.get_resource::<ProcGenSettings>().map(|s| &s.source) {
        Some(ProcGraphSource::Dir(root)) => Some(root.clone()),
        Some(ProcGraphSource::Memory(files)) => {
            let from_agent = world
                .get_resource::<regia_agent::AgentSettings>()
                .and_then(|a| a.project_dir.clone());
            if from_agent.is_none() {
                let mut out: Vec<String> = files.keys().filter(|k| keep(k)).cloned().collect();
                out.truncate(ASSET_CHOICES_MAX);
                return out;
            }
            from_agent
        }
        None => world
            .get_resource::<regia_agent::AgentSettings>()
            .and_then(|a| a.project_dir.clone()),
    };
    let Some(root) = root else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut stack = vec![root.clone()];
    let mut seen = 0usize;
    'walk: while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            seen += 1;
            if seen > 20_000 {
                break 'walk;
            }
            let p = entry.path();
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.starts_with('.') {
                continue;
            }
            if p.is_dir() {
                if name != "target" {
                    stack.push(p);
                }
            } else if let Ok(rel) = p.strip_prefix(&root) {
                let rel = rel.to_string_lossy().replace('\\', "/");
                if keep(&rel) {
                    out.push(rel);
                }
            }
        }
    }
    out.sort();
    out.truncate(ASSET_CHOICES_MAX);
    out
}

/// Draft state of the widgets (asset searches and new list entries), by `(node, setting)`.
#[derive(Default)]
pub(crate) struct WidgetDrafts {
    asset_search: std::collections::BTreeMap<(u32, String), String>,
    new_name: std::collections::BTreeMap<(u32, String), String>,
    /// The text being typed into a field, by `(node, setting, entry)`.
    text: std::collections::BTreeMap<(u32, String, usize), String>,
    /// The curve key being dragged: `(node, setting, index)`.
    dragging: Option<(u32, String, usize)>,
    /// The keyboard list of each curve setting's keys (KI-AU-012).
    curve_lists: std::collections::BTreeMap<(u32, String), crate::canvas_keys::ListKeys>,
}

/// A text field over `current`. What is typed is kept in `drafts` while the field has the focus and
/// answered once when it is left (Enter or a click elsewhere); Escape drops it.
fn text_field(
    ui: &mut egui::Ui,
    drafts: &mut std::collections::BTreeMap<(u32, String, usize), String>,
    key: (u32, String, usize),
    current: &str,
    width: f32,
) -> Option<String> {
    let mut text = drafts.get(&key).cloned().unwrap_or_else(|| current.to_string());
    let response = ui.add(crate::controls::floor_singleline(ui, &mut text).desired_width(width));
    if response.has_focus() {
        drafts.insert(key, text);
        return None;
    }
    drafts.remove(&key);
    let done = response.lost_focus() && !ui.input(|i| i.key_pressed(egui::Key::Escape));
    (done && text != current).then_some(text)
}

fn drag_numbers(ui: &mut egui::Ui, values: &mut [f64], lo: f64, hi: f64) -> bool {
    let mut changed = false;
    for v in values {
        changed |= ui
            .add(egui::DragValue::new(v).speed(0.01).range(lo..=hi))
            .changed();
    }
    changed
}

/// The small curve editor: keys on a grid, drag a key, double-click empty space to add one,
/// right-click a key to remove it. Returns the new keys when they changed.
fn curve_ui(
    ui: &mut egui::Ui,
    keys: &[[f64; 2]],
    key: (u32, &str),
    drafts: &mut WidgetDrafts,
) -> Option<Vec<[f64; 2]>> {
    let size = egui::vec2(ui.available_width().clamp(120.0, 220.0), 90.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    let (mut x0, mut x1, mut y0, mut y1) = (0.0_f64, 1.0_f64, 0.0_f64, 1.0_f64);
    for k in keys {
        x0 = x0.min(k[0]);
        x1 = x1.max(k[0]);
        y0 = y0.min(k[1]);
        y1 = y1.max(k[1]);
    }
    let to_screen = |k: [f64; 2]| {
        egui::pos2(
            rect.left() + ((k[0] - x0) / (x1 - x0).max(1e-9)) as f32 * rect.width(),
            rect.bottom() - ((k[1] - y0) / (y1 - y0).max(1e-9)) as f32 * rect.height(),
        )
    };
    let from_screen = |p: egui::Pos2| {
        [
            x0 + f64::from((p.x - rect.left()) / rect.width()) * (x1 - x0),
            y0 + f64::from((rect.bottom() - p.y) / rect.height()) * (y1 - y0),
        ]
    };
    let line = egui::Stroke::new(1.5, ui.visuals().text_color());
    for w in keys.windows(2) {
        painter.line_segment([to_screen(w[0]), to_screen(w[1])], line);
    }
    let pointer = response.interact_pointer_pos().or(response.hover_pos());
    let near = |p: egui::Pos2| keys.iter().position(|k| to_screen(*k).distance(p) <= 6.0);
    let focused = drafts
        .curve_lists
        .get(&(key.0, key.1.to_string()))
        .and_then(crate::canvas_keys::ListKeys::focused);
    for (i, k) in keys.iter().enumerate() {
        let hot = drafts
            .dragging
            .as_ref()
            .is_some_and(|(n, s, d)| (*n, s.as_str(), *d) == (key.0, key.1, i));
        let fill = if hot {
            ui.visuals().selection.bg_fill
        } else {
            ui.visuals().text_color()
        };
        let at = to_screen(*k);
        painter.circle_filled(at, 3.5, fill);
        // The key list's keyboard focus (ADR-10283). The list below owns the focus.
        if focused == Some(i) {
            crate::canvas_keys::focus_ring(&painter, egui::Rect::from_center_size(at, egui::vec2(7.0, 7.0)));
        }
    }
    let mut out = None;
    if response.drag_started()
        && let Some(i) = pointer.and_then(near)
    {
        drafts.dragging = Some((key.0, key.1.to_string(), i));
    }
    if response.dragged()
        && let (Some((n, s, i)), Some(p)) = (drafts.dragging.clone(), pointer)
        && (n, s.as_str()) == key
    {
        let mut next = keys.to_vec();
        curve_move(&mut next, i, from_screen(p));
        out = Some(next);
    }
    if response.drag_stopped() {
        drafts.dragging = None;
    }
    if response.double_clicked()
        && let Some(p) = pointer
        && near(p).is_none()
    {
        let mut next = keys.to_vec();
        curve_insert(&mut next, from_screen(p));
        out = Some(next);
    }
    if response.secondary_clicked()
        && let Some(i) = pointer.and_then(near)
    {
        let mut next = keys.to_vec();
        curve_remove(&mut next, i);
        out = Some(next);
    }
    crate::canvas_keys::name_canvas(
        ui.ctx(),
        response.id,
        &format!(
            "{} curve, {} keys. The keys list below edits them",
            key.1,
            keys.len()
        ),
    );
    response.on_hover_text(tr!(
        "ed-procgen-drag-a-key-double-click",
        "Drag a key; double-click to add one; right-click a key to remove it"
    ));
    let list = drafts.curve_lists.entry((key.0, key.1.to_string())).or_default();
    if let Some(next) = curve_keys_list(ui, keys, key, list) {
        out = Some(next);
    }
    out.filter(|next| next.as_slice() != keys)
}

/// The name of key `i` of the curve setting `setting` in the keyboard list.
#[must_use]
pub fn curve_key_row_name(setting: &str, i: usize, key: [f64; 2]) -> String {
    format!("{setting} key {i} at x {:.3}, y {:.3}", key[0], key[1])
}

/// What one key of the keyboard list does to the curve `keys` (`None`: nothing, or the edit is
/// refused). Left / Right move a key in x and Alt+Up / Alt+Down in y by a hundredth of the
/// curve's span (Shift: ten times that; x stays between the neighbors), Ctrl+Shift+A adds a key
/// after the row (halfway to the next, else a tenth of the span on) and Delete removes it (a curve
/// keeps two keys). Enter only selects.
#[must_use]
pub fn curve_key_edit(keys: &[[f64; 2]], event: crate::canvas_keys::RowKey) -> Option<Vec<[f64; 2]>> {
    use crate::canvas_keys::RowKey;
    let span = |axis: usize| {
        let (lo, hi) = keys
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), k| {
                (lo.min(k[axis]), hi.max(k[axis]))
            });
        if hi > lo { (hi - lo) / 100.0 } else { 0.01 }
    };
    let mut next = keys.to_vec();
    match event {
        RowKey::Activate(_) | RowKey::Connect(_) => return None,
        RowKey::Delete(i) => curve_remove(&mut next, i),
        RowKey::Palette(i) => {
            let at = *keys.get(i)?;
            let x = keys
                .get(i + 1)
                .map_or(at[0] + span(0) * 10.0, |n| (at[0] + n[0]) / 2.0);
            curve_insert(&mut next, [x, at[1]]);
        }
        RowKey::Arrow {
            row,
            dx,
            dy,
            alt,
            coarse,
        } => {
            let at = *keys.get(row)?;
            let scale = if coarse { 10.0 } else { 1.0 };
            let to = match (alt, dx, dy) {
                (_, dx, _) if dx != 0 => [at[0] + f64::from(dx) * span(0) * scale, at[1]],
                (true, _, dy) if dy != 0 => [at[0], at[1] - f64::from(dy) * span(1) * scale],
                _ => return None,
            };
            curve_move(&mut next, row, to);
        }
    }
    (next != keys).then_some(next)
}

/// The focusable list of a curve setting's keys (KI-AU-012, the `canvas_keys` convention): one row
/// per key, edited as [`curve_key_edit`] says. Returns the new keys when a press changed them.
fn curve_keys_list(
    ui: &mut egui::Ui,
    keys: &[[f64; 2]],
    key: (u32, &str),
    list: &mut crate::canvas_keys::ListKeys,
) -> Option<Vec<[f64; 2]>> {
    let name = |i: usize| {
        keys.get(i)
            .map(|k| curve_key_row_name(key.1, i, *k))
            .unwrap_or_default()
    };
    let events = crate::canvas_keys::list_rows(
        ui,
        ("procgen-curve-keys", key.0, key.1),
        list,
        keys.len(),
        90.0,
        None,
        &name,
    );
    let mut current = keys.to_vec();
    let mut changed = false;
    for event in events {
        if let Some(next) = curve_key_edit(&current, event) {
            current = next;
            changed = true;
        }
    }
    changed.then_some(current)
}

/// Draws the typed widget of one setting; returns a new value when the user changed it.
pub(crate) fn setting_ui(
    ui: &mut egui::Ui,
    world: &World,
    node: u32,
    desc: &SettingDesc,
    current: &SettingValue,
    drafts: &mut WidgetDrafts,
    text_draft: &mut String,
) -> Option<SettingValue> {
    let lo = desc.min.unwrap_or(f64::NEG_INFINITY);
    let hi = desc.max.unwrap_or(f64::INFINITY);
    let key = (node, desc.name.to_string());
    match widget_kind(desc.ty) {
        WidgetKind::Number { integer } => {
            let mut v = current.as_f64().unwrap_or(0.0);
            let mut drag = egui::DragValue::new(&mut v).speed(0.01).range(lo..=hi);
            if integer {
                drag = drag.speed(0.2).fixed_decimals(0);
            }
            ui.add(drag).changed().then(|| {
                if integer {
                    SettingValue::Int(v.round() as i64)
                } else {
                    SettingValue::Float(v)
                }
            })
        }
        WidgetKind::Toggle => {
            let mut b = matches!(current, SettingValue::Bool(true));
            crate::a11y_audit::bare_checkbox(ui, &mut b, desc.name)
                .changed()
                .then_some(SettingValue::Bool(b))
        }
        WidgetKind::Vec3 => {
            let mut v = current.as_vec3().unwrap_or([0.0; 3]);
            drag_numbers(ui, &mut v, lo, hi).then(|| vec3_value(v))
        }
        WidgetKind::Range2 => {
            let mut v = pair(current).unwrap_or([0.0, 1.0]);
            drag_numbers(ui, &mut v, lo, hi).then(|| pair_value(v))
        }
        WidgetKind::Vec3Range => {
            let items = current.as_items().unwrap_or(&[]);
            let mut a = items.first().and_then(SettingValue::as_vec3).unwrap_or([0.0; 3]);
            let mut b = items.get(1).and_then(SettingValue::as_vec3).unwrap_or([0.0; 3]);
            let changed = ui
                .vertical(|ui| {
                    let ca = ui.horizontal(|ui| drag_numbers(ui, &mut a, lo, hi)).inner;
                    let cb = ui.horizontal(|ui| drag_numbers(ui, &mut b, lo, hi)).inner;
                    ca || cb
                })
                .inner;
            changed.then(|| SettingValue::List(vec![vec3_value(a), vec3_value(b)]))
        }
        WidgetKind::Enum => {
            let SettingType::Enum(options) = desc.ty else {
                return None;
            };
            let cur = current.as_text().unwrap_or("");
            let mut picked = None;
            let combo = egui::ComboBox::from_id_salt(("procgen-enum", node, desc.name))
                .selected_text(cur)
                .show_ui(ui, |ui| {
                    for o in options {
                        if ui.selectable_label(cur == *o, *o).clicked() && cur != *o {
                            picked = Some(SettingValue::Ident((*o).to_string()));
                        }
                    }
                });
            // Its accessible name is the setting's (ADR-7383).
            crate::a11y_audit::name(combo.response, egui::WidgetType::ComboBox, desc.name);
            picked
        }
        WidgetKind::Curve => {
            let keys = curve_keys(current).unwrap_or_else(|| vec![[0.0, 0.0], [1.0, 1.0]]);
            curve_ui(ui, &keys, (node, desc.name), drafts).map(|k| curve_value(&k))
        }
        WidgetKind::Asset => {
            let text = current.as_text().unwrap_or("");
            let mut out = None;
            ui.vertical(|ui| {
                let field = (node, desc.name.to_string(), 0);
                out = text_field(ui, &mut drafts.text, field, text, 160.0).map(SettingValue::Str);
                let search = drafts.asset_search.entry(key.clone()).or_default();
                egui::ComboBox::from_id_salt(("procgen-asset", node, desc.name))
                    .selected_text(tr!("ed-procgen-pick", "Pick…"))
                    .show_ui(ui, |ui| {
                        ui.add(
                            crate::controls::floor_singleline(ui, search)
                                .hint_text(tr!("ed-procgen-search", "search")),
                        );
                        // Listed only while the list is open (a project walk).
                        for path in asset_choices(world, search) {
                            if ui.selectable_label(path == text, &path).clicked() {
                                out = Some(SettingValue::Str(path));
                            }
                        }
                    });
            });
            out
        }
        WidgetKind::Name => {
            let text = current.as_text().unwrap_or("");
            let field = (node, desc.name.to_string(), 0);
            text_field(ui, &mut drafts.text, field, text, 140.0).map(SettingValue::Str)
        }
        WidgetKind::NameList => {
            let mut names = name_list(current).unwrap_or_default();
            let mut changed = false;
            ui.vertical(|ui| {
                let mut remove = None;
                for (i, n) in names.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        let field = (node, desc.name.to_string(), i);
                        if let Some(text) = text_field(ui, &mut drafts.text, field, n, 120.0) {
                            *n = text;
                            changed = true;
                        }
                        if ui.add(crate::controls::floor_button(ui, "×")).clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    names.remove(i);
                    // The entries after it move up: a kept text would land on another one.
                    drafts
                        .text
                        .retain(|(n, setting, _), _| *n != node || setting != desc.name);
                    changed = true;
                }
                ui.horizontal(|ui| {
                    let draft = drafts.new_name.entry(key.clone()).or_default();
                    ui.add(
                        crate::controls::floor_singleline(ui, draft)
                            .hint_text(tr!("ed-procgen-add-2", "add"))
                            .desired_width(120.0),
                    );
                    if ui.add(crate::controls::floor_button(ui, "+")).clicked() && !draft.is_empty() {
                        names.push(std::mem::take(draft));
                        changed = true;
                    }
                });
            });
            let value = name_list_value(&names);
            (changed && value != *current).then_some(value)
        }
        WidgetKind::Text => {
            let parsed = SettingValue::parse(text_draft);
            let color = if parsed.is_ok() {
                ui.visuals().text_color()
            } else {
                egui::Color32::from_rgb(230, 80, 70)
            };
            let r = crate::a11y_audit::name(
                ui.add(crate::controls::floor_singleline(ui, text_draft).text_color(color)),
                egui::WidgetType::TextEdit,
                desc.name,
            );
            match parsed {
                Ok(v) if r.lost_focus() && v != *current => Some(v),
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas_keys::RowKey;

    fn arrow(row: usize, dx: i32, dy: i32, alt: bool, coarse: bool) -> RowKey {
        RowKey::Arrow {
            row,
            dx,
            dy,
            alt,
            coarse,
        }
    }

    const KEYS: [[f64; 2]; 3] = [[0.0, 0.0], [0.5, 0.25], [1.0, 1.0]];

    /// KI-AU-012 (ADR-10283): every key of the list is an edit the mouse also makes, and a move
    /// never leaves the neighbors, a curve keeps two keys.
    #[test]
    fn the_key_list_edits_a_curve_without_the_mouse() {
        let moved = curve_key_edit(&KEYS, arrow(1, 1, 0, false, false)).expect("x");
        assert!(
            (moved[1][0] - 0.51).abs() < 1e-9,
            "a hundredth of the x span: {moved:?}"
        );
        let coarse = curve_key_edit(&KEYS, arrow(1, -1, 0, false, true)).expect("x");
        assert!((coarse[1][0] - 0.4).abs() < 1e-9, "Shift: ten steps: {coarse:?}");
        let up = curve_key_edit(&KEYS, arrow(1, 0, -1, true, false)).expect("y");
        assert!((up[1][1] - 0.26).abs() < 1e-9, "Alt+Up raises y: {up:?}");
        // A move stops at the next key's x, so the keys stay sorted.
        let near = [[0.0, 0.0], [0.95, 0.5], [1.0, 1.0]];
        let held = curve_key_edit(&near, arrow(1, 1, 0, false, true)).expect("x");
        assert_eq!(held[1][0], 1.0, "{held:?}");
        assert_eq!(
            curve_key_edit(&KEYS, arrow(1, 0, 1, false, false)),
            None,
            "plain Up and Down are focus moves"
        );
        let added = curve_key_edit(&KEYS, RowKey::Palette(0)).expect("add");
        assert_eq!(added, vec![[0.0, 0.0], [0.25, 0.0], [0.5, 0.25], [1.0, 1.0]]);
        let removed = curve_key_edit(&KEYS, RowKey::Delete(1)).expect("remove");
        assert_eq!(removed, vec![[0.0, 0.0], [1.0, 1.0]]);
        assert_eq!(curve_key_edit(&removed, RowKey::Delete(0)), None, "two keys stay");
        assert_eq!(curve_key_edit(&KEYS, RowKey::Activate(1)), None);
    }

    fn frame(
        ctx: &egui::Context,
        keys: &[[f64; 2]],
        drafts: &mut WidgetDrafts,
        events: Vec<egui::Event>,
    ) -> (egui::accesskit::TreeUpdate, Option<Vec<[f64; 2]>>) {
        let mut out = None;
        let update = crate::canvas_keys::test_input::frame(ctx, [400.0, 400.0], events, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                if let Some(next) = curve_ui(ui, keys, (7, "falloff"), drafts) {
                    out = Some(next);
                }
            });
        });
        (update, out)
    }

    /// The painted curve is a named canvas; Tab reaches a key row and Right moves that key.
    #[test]
    fn the_curve_widget_has_a_named_canvas_and_a_focusable_key_list() {
        use crate::canvas_keys::test_input::{key, labels_of, tab_to};
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let mut drafts = WidgetDrafts::default();
        frame(&ctx, &KEYS, &mut drafts, vec![]);
        let (first, _) = frame(&ctx, &KEYS, &mut drafts, vec![]);
        assert_eq!(
            labels_of(&first, egui::accesskit::Role::Canvas),
            vec!["falloff curve, 3 keys. The keys list below edits them".to_string()]
        );
        tab_to(
            &ctx,
            [400.0, 400.0],
            "falloff key 1 at x 0.500, y 0.250",
            false,
            20,
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    curve_ui(ui, &KEYS, (7, "falloff"), &mut drafts);
                });
            },
        );
        let (_, next) = frame(
            &ctx,
            &KEYS,
            &mut drafts,
            vec![key(Key::ArrowRight, Modifiers::NONE)],
        );
        let next = next.expect("Right moved the key");
        assert!((next[1][0] - 0.51).abs() < 1e-9, "{next:?}");
    }

    /// Types `typed` over the first field of a `ty` setting holding `current`, one frame per event,
    /// and returns every value the widget answered.
    fn type_over(ty: SettingType, current: &SettingValue, typed: &str) -> Vec<SettingValue> {
        use crate::canvas_keys::test_input::{frame, key, text};
        use egui::{Key, Modifiers};
        let desc = SettingDesc {
            name: "field",
            ty,
            default: "None",
            min: None,
            max: None,
            doc: "",
        };
        let world = World::new();
        let ctx = egui::Context::default();
        let mut drafts = WidgetDrafts::default();
        let mut text_draft = String::new();
        let mut out = Vec::new();
        let mut steps = vec![
            vec![],
            vec![key(Key::Tab, Modifiers::NONE)],
            vec![],
            vec![key(Key::A, Modifiers::COMMAND)],
        ];
        steps.extend(typed.chars().map(|c| vec![text(&c.to_string())]));
        steps.push(vec![]);
        let before_enter = steps.len();
        steps.extend([vec![key(Key::Enter, Modifiers::NONE)], vec![], vec![]]);
        for (i, events) in steps.into_iter().enumerate() {
            frame(&ctx, [400.0, 400.0], events, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    out.extend(setting_ui(
                        ui,
                        &world,
                        7,
                        &desc,
                        current,
                        &mut drafts,
                        &mut text_draft,
                    ));
                });
            });
            if i < before_enter {
                assert!(out.is_empty(), "nothing is written while typing: {out:?}");
            }
        }
        out
    }

    /// The text fields of asset, name, selector and name list settings keep what is typed until
    /// Enter and then answer it once.
    #[test]
    fn text_settings_keep_the_typed_text_and_commit_it_once() {
        let old = SettingValue::Str("old".into());
        for ty in [SettingType::Asset, SettingType::Name, SettingType::Selector] {
            assert_eq!(
                type_over(ty, &old, "rock"),
                vec![SettingValue::Str("rock".into())],
                "{ty:?}"
            );
            assert!(type_over(ty, &old, "old").is_empty(), "{ty:?}: unchanged text");
        }
        let names = name_list_value(&["one".to_string(), "two".to_string()]);
        assert_eq!(
            type_over(SettingType::NameList, &names, "six"),
            vec![name_list_value(&["six".to_string(), "two".to_string()])]
        );
    }
}
