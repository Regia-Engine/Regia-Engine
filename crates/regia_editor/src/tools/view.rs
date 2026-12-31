// SPDX-License-Identifier: MPL-2.0
//! Typed declarative views for out-of-process add-ons (ADR-15397).

use serde_json::{Value, json};

use super::host::{MAX_TEXT_BYTES, MAX_VIEW_ITEMS};
use super::manifest::MAX_NAME_BYTES;

/// One item of a tool's declarative panel view (`editor.tool_set_view`).
#[derive(Debug, Clone, PartialEq)]
pub enum ViewItem {
    /// A section heading.
    Heading(String),
    /// A line of text.
    Label(String),
    /// A label and a value side by side.
    Value {
        /// The label.
        label: String,
        /// The value.
        value: String,
    },
    /// A progress bar.
    Progress {
        /// The text on the bar.
        label: String,
        /// 0 to 1.
        fraction: f32,
    },
    /// A button; a press is delivered to the tool as a `click` event.
    Button {
        /// The id the click event carries.
        id: String,
        /// The text on the button.
        label: String,
        /// Ask for confirmation before delivering the click.
        confirm: bool,
    },
    /// A link the panel opens in the browser.
    Link {
        /// The link text.
        label: String,
        /// An `http` or `https` URL.
        url: String,
    },
    /// A confined local image, decoded on a worker thread.
    Image {
        /// Project-relative path, or an absolute path under the project or tool folder.
        path: String,
        /// Preferred width in logical points; aspect ratio is preserved.
        width: Option<f32>,
    },
    /// A text edit that sends a string-valued change event.
    TextInput {
        /// Event item id.
        id: String,
        /// Accessible field label.
        label: String,
        /// Current text.
        value: String,
    },
    /// A bounded number edit that sends a number-valued change event.
    NumberInput {
        /// Event item id.
        id: String,
        /// Accessible field label.
        label: String,
        /// Current number.
        value: f64,
        /// Inclusive minimum.
        min: f64,
        /// Inclusive maximum.
        max: f64,
        /// Positive drag increment.
        step: f64,
    },
    /// A checkbox that sends a boolean-valued change event.
    Toggle {
        /// Event item id.
        id: String,
        /// Accessible checkbox label.
        label: String,
        /// Checked state.
        value: bool,
    },
    /// A dropdown that sends the selected option string in a change event.
    Choice {
        /// Event item id.
        id: String,
        /// Accessible dropdown label.
        label: String,
        /// Distinct option strings, at most 256.
        options: Vec<String>,
        /// Selected option, which must occur in `options`.
        value: String,
    },
    /// One horizontal row of text cells and action buttons.
    Row {
        /// Cell strings; each counts toward the view's item budget.
        cells: Vec<String>,
        /// Row actions; each counts toward the view's item budget.
        buttons: Vec<ViewButton>,
    },
    /// An unrecognized kind, logged and removed when installing the view.
    Unknown(String),
    /// A horizontal line.
    Separator,
}

/// A button within a view row.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewButton {
    /// Event item id, unique among the view's buttons and controls.
    pub id: String,
    /// Accessible button text.
    pub label: String,
    /// Whether the editor asks before delivering the click.
    pub confirm: bool,
}

fn identifier(item: &Value) -> Result<String, String> {
    let id = item.get("id").and_then(Value::as_str).ok_or("`id` is required")?;
    if id.is_empty() || id.len() > MAX_NAME_BYTES {
        return Err("`id` must be 1-64 bytes".into());
    }
    Ok(id.to_owned())
}

fn boolean(item: &Value, key: &str, default: Option<bool>) -> Result<bool, String> {
    match item.get(key) {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| format!("`{key}` must be a boolean")),
        None => default.ok_or_else(|| format!("`{key}` is required")),
    }
}

fn number(item: &Value, key: &str) -> Result<f64, String> {
    item.get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("`{key}` must be a finite number"))
}

fn strings(item: &Value, key: &str) -> Result<Vec<String>, String> {
    let list = item
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("`{key}` must be an array"))?;
    if list.len() > MAX_VIEW_ITEMS {
        return Err(format!("`{key}` allows at most {MAX_VIEW_ITEMS} entries"));
    }
    list.iter()
        .map(|v| {
            v.as_str()
                .map(|v| super::host::cut(v.to_owned()))
                .ok_or_else(|| format!("`{key}` entries must be strings"))
        })
        .collect()
}

impl ViewButton {
    fn parse(item: &Value) -> Result<Self, String> {
        let id = identifier(item)?;
        let label = text_field(item, "label", false)?;
        Ok(Self {
            label: if label.is_empty() { id.clone() } else { label },
            id,
            confirm: boolean(item, "confirm", Some(false))?,
        })
    }

    pub(super) fn to_json(&self) -> Value {
        let mut value = json!({"id": self.id, "label": self.label});
        if self.confirm {
            value["confirm"] = json!(true);
        }
        value
    }
}

fn text_field(item: &Value, key: &str, required: bool) -> Result<String, String> {
    match item.get(key) {
        Some(Value::String(text)) => Ok(super::host::cut(text.clone())),
        Some(_) => Err(format!("`{key}` must be a string")),
        None if required => Err(format!("`{key}` is required")),
        None => Ok(String::new()),
    }
}

impl ViewItem {
    /// Parses a typed item. Unrecognized kinds become `Unknown` and are skipped by the host.
    ///
    /// # Errors
    ///
    /// What is wrong with the item.
    pub fn parse(item: &Value) -> Result<Self, String> {
        let kind = item
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("`kind` is required")?;
        Ok(match kind {
            "heading" => Self::Heading(text_field(item, "text", true)?),
            "label" => Self::Label(text_field(item, "text", true)?),
            "value" => Self::Value {
                label: text_field(item, "label", true)?,
                value: text_field(item, "value", true)?,
            },
            "progress" => {
                let fraction = item
                    .get("fraction")
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite())
                    .ok_or("`fraction` must be a finite number")?;
                Self::Progress {
                    label: text_field(item, "label", false)?,
                    fraction: fraction.clamp(0.0, 1.0) as f32,
                }
            }
            "button" => {
                let button = ViewButton::parse(item)?;
                Self::Button {
                    id: button.id,
                    label: button.label,
                    confirm: button.confirm,
                }
            }
            "image" => {
                // Paths are identities: truncating one could select a different file.
                let path = item
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("`path` is required")?;
                if path.is_empty() || path.len() > MAX_TEXT_BYTES {
                    return Err("`path` must be 1-4096 bytes".into());
                }
                let width = item.get("width").map(|_| number(item, "width")).transpose()?;
                if width.is_some_and(|v| v <= 0.0 || v > 4096.0) {
                    return Err("`width` must be greater than 0 and at most 4096".into());
                }
                Self::Image {
                    path: path.to_owned(),
                    width: width.map(|v| v as f32),
                }
            }
            "text_input" => Self::TextInput {
                id: identifier(item)?,
                label: text_field(item, "label", true)?,
                value: text_field(item, "value", true)?,
            },
            "number_input" => {
                let (value, min, max, step) = (
                    number(item, "value")?,
                    number(item, "min")?,
                    number(item, "max")?,
                    number(item, "step")?,
                );
                if min > max || value < min || value > max || step <= 0.0 {
                    return Err("number requires min <= value <= max and step > 0".into());
                }
                Self::NumberInput {
                    id: identifier(item)?,
                    label: text_field(item, "label", true)?,
                    value,
                    min,
                    max,
                    step,
                }
            }
            "toggle" => Self::Toggle {
                id: identifier(item)?,
                label: text_field(item, "label", true)?,
                value: boolean(item, "value", None)?,
            },
            "choice" => {
                let options = strings(item, "options")?;
                let value = text_field(item, "value", true)?;
                let distinct: std::collections::BTreeSet<_> = options.iter().collect();
                if options.is_empty() || distinct.len() != options.len() || !options.contains(&value) {
                    return Err("choice requires distinct options and a value from those options".into());
                }
                Self::Choice {
                    id: identifier(item)?,
                    label: text_field(item, "label", true)?,
                    options,
                    value,
                }
            }
            "row" => {
                let cells = strings(item, "cells")?;
                let buttons = item
                    .get("buttons")
                    .and_then(Value::as_array)
                    .ok_or("`buttons` must be an array")?;
                if 1 + cells.len() + buttons.len() > MAX_VIEW_ITEMS {
                    return Err("row exceeds the 256-item view budget".into());
                }
                Self::Row {
                    cells,
                    buttons: buttons.iter().map(ViewButton::parse).collect::<Result<_, _>>()?,
                }
            }
            "link" => {
                let url = text_field(item, "url", true)?;
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err("`url` must start with http:// or https://".into());
                }
                let label = text_field(item, "label", false)?;
                Self::Link {
                    label: if label.is_empty() { url.clone() } else { label },
                    url,
                }
            }
            "separator" => Self::Separator,
            other => Self::Unknown(super::host::cut(other.to_owned())),
        })
    }

    pub(super) fn cost(&self) -> usize {
        match self {
            Self::Row { cells, buttons } => 1 + cells.len() + buttons.len(),
            _ => 1,
        }
    }

    pub(super) fn ids(&self) -> Vec<&str> {
        match self {
            Self::Button { id, .. }
            | Self::TextInput { id, .. }
            | Self::NumberInput { id, .. }
            | Self::Toggle { id, .. }
            | Self::Choice { id, .. } => vec![id],
            Self::Row { buttons, .. } => buttons.iter().map(|b| b.id.as_str()).collect(),
            _ => Vec::new(),
        }
    }

    pub(super) fn button(&self, item: &str) -> Option<(&str, bool)> {
        match self {
            Self::Button { id, label, confirm } if id == item => Some((label, *confirm)),
            Self::Row { buttons, .. } => buttons
                .iter()
                .find(|b| b.id == item)
                .map(|b| (b.label.as_str(), b.confirm)),
            _ => None,
        }
    }

    pub(super) fn change(&mut self, item: &str, next: &Value) -> Result<bool, String> {
        let changed = match self {
            Self::TextInput { id, value, .. } if id == item => {
                let text = next
                    .as_str()
                    .filter(|s| s.len() <= MAX_TEXT_BYTES)
                    .ok_or("text value must be a string of at most 4096 bytes")?;
                let changed = value.as_str() != text;
                *value = text.to_owned();
                changed
            }
            Self::NumberInput {
                id, value, min, max, ..
            } if id == item => {
                let n = next
                    .as_f64()
                    .filter(|n| n.is_finite() && *n >= *min && *n <= *max)
                    .ok_or("number value is outside its range")?;
                let changed = *value != n;
                *value = n;
                changed
            }
            Self::Toggle { id, value, .. } if id == item => {
                let checked = next.as_bool().ok_or("toggle value must be a boolean")?;
                let changed = *value != checked;
                *value = checked;
                changed
            }
            Self::Choice {
                id, value, options, ..
            } if id == item => {
                let option = next
                    .as_str()
                    .filter(|s| options.iter().any(|o| o == s))
                    .ok_or("choice value must be one of its options")?;
                let changed = value.as_str() != option;
                *value = option.to_owned();
                changed
            }
            _ => return Err("view has no editable control with that id".into()),
        };
        Ok(changed)
    }

    /// The item as `editor.tool_status` lists it (the shape [`Self::parse`] reads).
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Heading(text) => json!({ "kind": "heading", "text": text }),
            Self::Label(text) => json!({ "kind": "label", "text": text }),
            Self::Value { label, value } => json!({ "kind": "value", "label": label, "value": value }),
            Self::Progress { label, fraction } => {
                json!({ "kind": "progress", "label": label, "fraction": fraction })
            }
            Self::Button { id, label, confirm } => {
                let mut value = json!({"kind":"button", "id":id, "label":label});
                if *confirm {
                    value["confirm"] = json!(true);
                }
                value
            }
            Self::Image { path, width } => {
                let mut value = json!({"kind":"image", "path":path});
                if let Some(width) = width {
                    value["width"] = json!(width);
                }
                value
            }
            Self::TextInput { id, label, value } => {
                json!({"kind":"text_input", "id":id, "label":label, "value":value})
            }
            Self::NumberInput {
                id,
                label,
                value,
                min,
                max,
                step,
            } => {
                json!({"kind":"number_input", "id":id, "label":label, "value":value, "min":min, "max":max, "step":step})
            }
            Self::Toggle { id, label, value } => {
                json!({"kind":"toggle", "id":id, "label":label, "value":value})
            }
            Self::Choice {
                id,
                label,
                options,
                value,
            } => json!({"kind":"choice", "id":id, "label":label, "options":options, "value":value}),
            Self::Row { cells, buttons } => {
                json!({"kind":"row", "cells":cells, "buttons":buttons.iter().map(ViewButton::to_json).collect::<Vec<_>>()})
            }
            Self::Unknown(kind) => json!({"kind":kind}),
            Self::Link { label, url } => json!({ "kind": "link", "label": label, "url": url }),
            Self::Separator => json!({ "kind": "separator" }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A view comes from another process: any JSON gives items or an error.
    #[test]
    fn mutated_view_items_never_panic() {
        let text = r#"[{"kind":"heading","text":"Map"},{"kind":"value","label":"a","value":"1"},
            {"kind":"progress","fraction":0.5,"label":"x"},{"kind":"image","path":"a.png"},
            {"kind":"text_input","id":"t","label":"T","value":"v"},
            {"kind":"number_input","id":"n","label":"N","value":2,"min":0,"max":4,"step":1},
            {"kind":"toggle","id":"g","label":"G","value":true},
            {"kind":"choice","id":"c","label":"C","options":["a","b"],"value":"a"},
            {"kind":"row","cells":["x"],"buttons":[{"id":"b","label":"B","confirm":true}]},
            {"kind":"button","id":"go","label":"Go"},{"kind":"later"}]"#;
        let read = |text: &str| {
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
                return 0;
            };
            let parsed: Vec<ViewItem> = items.iter().filter_map(|i| ViewItem::parse(i).ok()).collect();
            for item in &parsed {
                let _ = (item.cost(), item.ids(), item.to_json());
            }
            parsed.len()
        };
        assert_eq!(read(text), 11, "the unchanged view parses");
        let bytes = text.as_bytes();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..2000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut copy = bytes.to_vec();
            let at = (state % copy.len() as u64) as usize;
            let pool = b"[]{}\":,.-+0129eaZ\\ \n";
            copy[at] = pool[(state >> 32) as usize % pool.len()];
            if let Ok(text) = std::str::from_utf8(&copy) {
                read(text);
            }
        }
    }
}
