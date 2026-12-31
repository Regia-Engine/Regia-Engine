// SPDX-License-Identifier: MPL-2.0
//! Editor preferences (`docs/specs/19-editor.md` § 2 "Editor Preferences", ADR-2321): typed per-user
//! settings with search, reset to default and a versioned file.
//!
//! [`PREFS`] is the registry: every setting has a stable dotted key, a category, a label, a kind
//! (bool, integer or float range, or a fixed choice) and a default equal to the editor's behavior
//! before preferences existed, so an editor with no preferences file looks and acts as it did.
//! [`EditorPreferences`] (a world resource) holds only the values that differ from the defaults;
//! [`EditorPreferences::reset`] drops one, [`EditorPreferences::reset_all`] drops them all.
//!
//! The file is `<user config>/regia/editor_prefs.ron` ([`user_config_dir`]):
//!
//! ```ron
//! (
//!     format_version: 1,
//!     values: { "appearance.ui_scale": Float(1.25), "camera.fly_speed": Float(12.0) },
//! )
//! ```
//!
//! Reading migrates older versions through `migrate_prefs` (version 1 is the first; a file with
//! no `format_version` reads as version 1), refuses a newer version without touching the file, keeps
//! keys this build does not know (a newer editor's settings survive a save by an older one) and
//! drops values of the wrong kind or out of range with a diagnostic, so they fall back to the
//! default. Writes are atomic (temp file, then rename).
//!
//! The editor only reads and writes these files when the host inserted [`EditorConfigPaths`]
//! (the editor binary does, with [`EditorConfigPaths::user`]); a world without it keeps the
//! preferences for the session, which keeps tests hermetic.
//!
//! The agent surface is `editor.prefs_get`, `editor.prefs_set` and `editor.prefs_reset`
//! (`book/agents/editor-preferences.md`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_core::user_config::UserConfigError;
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

/// Current version of `editor_prefs.ron`.
pub const EDITOR_PREFS_FORMAT_VERSION: u32 = 1;
/// The preferences file name inside the user config directory.
pub const PREFS_FILE: &str = "editor_prefs.ron";
/// The keymap file name inside the user config directory (`crate::editor_keymap`).
pub const KEYMAP_FILE: &str = "editor_keymap.ron";
/// The user's default dock layout inside the user config directory (`crate::editor_layout`).
pub const USER_LAYOUT_FILE: &str = "editor_layout.ron";
/// Preference key storing persisted per-workspace editor mode overrides as a JSON object
/// (`{ "<workspace id>": "<mode id>" }`, ADR-14111).
pub const WORKSPACE_MODES_PREF: &str = "layout.workspace_modes";

/// Preference key of the graphics backend the editor window starts on (ADR-16870). Read once, when
/// the window opens ([`graphics_backend_choice`]).
pub const GRAPHICS_BACKEND_PREF: &str = "graphics.backend";
/// The names [`GRAPHICS_BACKEND_PREF`] takes, those of
/// [`BackendChoice::NATIVE`](regia_render::startup_ladder::BackendChoice::NATIVE).
const GRAPHICS_BACKEND_CHOICES: &[&str] = &["auto", "vulkan", "dx12", "metal"];
/// The launch flag that starts the window on a backend whatever [`GRAPHICS_BACKEND_PREF`] holds:
/// `--graphics-backend <auto|vulkan|dx12|metal>`.
pub const GRAPHICS_BACKEND_FLAG: &str = "--graphics-backend";

/// The start-up ladder's backend choice for these preferences: the backend the user set, or
/// `Auto` while [`GRAPHICS_BACKEND_PREF`] is at its default.
#[must_use]
pub fn graphics_backend_choice(prefs: &EditorPreferences) -> regia_render::startup_ladder::BackendChoice {
    regia_render::startup_ladder::BackendChoice::parse(prefs.text_ref(GRAPHICS_BACKEND_PREF))
        .unwrap_or_default()
}

pub(crate) const SHOW_ADVANCED_PREF: &str = "inspector.show_advanced";

/// One stored value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PrefValue {
    /// A switch.
    Bool(bool),
    /// A whole number.
    Int(i64),
    /// A number.
    Float(f64),
    /// Text (the value of a choice).
    Text(String),
}

impl PrefValue {
    /// The value as JSON.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Bool(b) => serde_json::Value::Bool(*b),
            Self::Int(i) => serde_json::Value::from(*i),
            Self::Float(f) => serde_json::Value::from(*f),
            Self::Text(t) => serde_json::Value::String(t.clone()),
        }
    }

    /// A JSON value as a [`PrefValue`] (`None` for arrays, objects and null).
    #[must_use]
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        match value {
            serde_json::Value::Bool(b) => Some(Self::Bool(*b)),
            serde_json::Value::Number(n) => n.as_i64().map(Self::Int).or_else(|| n.as_f64().map(Self::Float)),
            serde_json::Value::String(s) => Some(Self::Text(s.clone())),
            _ => None,
        }
    }
}

/// What a setting holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PrefKind {
    /// On or off.
    Bool,
    /// A whole number in `min..=max`.
    Int {
        /// Smallest value.
        min: i64,
        /// Largest value.
        max: i64,
    },
    /// A finite number in `min..=max`.
    Float {
        /// Smallest value.
        min: f64,
        /// Largest value.
        max: f64,
    },
    /// One of a fixed list of names.
    Choice(&'static [&'static str]),
    /// Free text of at most `max` bytes, one line.
    Text {
        /// Longest value, bytes.
        max: usize,
    },
}

impl PrefKind {
    /// The kind's wire name: `bool`, `int`, `float`, `choice` or `text`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int { .. } => "int",
            Self::Float { .. } => "float",
            Self::Choice(_) => "choice",
            Self::Text { .. } => "text",
        }
    }
}

/// A setting's default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PrefDefault {
    /// A switch.
    Bool(bool),
    /// A whole number.
    Int(i64),
    /// A number.
    Float(f64),
    /// A choice name.
    Text(&'static str),
}

impl PrefDefault {
    /// The default as a stored value.
    #[must_use]
    pub fn value(self) -> PrefValue {
        match self {
            Self::Bool(b) => PrefValue::Bool(b),
            Self::Int(i) => PrefValue::Int(i),
            Self::Float(f) => PrefValue::Float(f),
            Self::Text(t) => PrefValue::Text(t.to_owned()),
        }
    }
}

/// One registered setting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrefDef {
    /// Stable dotted key (`appearance.ui_scale`), the file and agent name.
    pub key: &'static str,
    /// The Preferences window section.
    pub category: &'static str,
    /// The row label.
    pub label: &'static str,
    /// What the setting does.
    pub description: &'static str,
    /// What it holds.
    pub kind: PrefKind,
    /// The value with no preference set.
    pub default: PrefDefault,
    /// Whether the Preferences window lists the setting by default or behind "Show advanced"
    /// (ADR-13317). Search finds both tiers.
    pub tier: PrefTier,
}

/// Which list a setting belongs to in the Preferences window (ADR-13317).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrefTier {
    /// Listed by default: the settings most people change.
    Basic,
    /// Listed when "Show advanced" is on, or when a search matches it.
    Advanced,
}

impl PrefTier {
    /// The stable name: `basic` or `advanced` (agent JSON).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Advanced => "advanced",
        }
    }
}

impl PrefDef {
    /// The row label in the editor's language (`ed-pref-<key>-label`, spec 126 § 5.2); `label`
    /// is the English source text.
    #[must_use]
    pub fn label_text(&self) -> String {
        crate::l10n::table_text(
            &format!("{}-label", crate::l10n::table_key("ed-pref", self.key)),
            self.label,
        )
    }

    /// The description in the editor's language (`ed-pref-<key>-description`).
    #[must_use]
    pub fn description_text(&self) -> String {
        crate::l10n::table_text(
            &format!("{}-description", crate::l10n::table_key("ed-pref", self.key)),
            self.description,
        )
    }

    /// The section name in the editor's language (`ed-pref-category-<category>`).
    #[must_use]
    pub fn category_text(&self) -> String {
        crate::l10n::table_text(
            &crate::l10n::table_key("ed-pref-category", self.category),
            self.category,
        )
    }

    /// Checks `value` against the kind and range: an integer is accepted for a float setting.
    ///
    /// # Errors
    ///
    /// A message naming what the setting accepts.
    pub fn check(&self, value: &PrefValue) -> Result<PrefValue, String> {
        if self.key == "agents.commands"
            && let PrefValue::Text(text) = value
            && crate::agent_sessions::sensitive(text)
        {
            return Err(
                "Keep credentials in the external agent's environment, never in Agent commands".into(),
            );
        }
        match (self.kind, value) {
            (PrefKind::Bool, PrefValue::Bool(b)) => Ok(PrefValue::Bool(*b)),
            (PrefKind::Int { min, max }, PrefValue::Int(i)) => {
                if (min..=max).contains(i) {
                    Ok(PrefValue::Int(*i))
                } else {
                    Err(format!("{} takes a whole number from {min} to {max}", self.key))
                }
            }
            (PrefKind::Float { min, max }, PrefValue::Float(_) | PrefValue::Int(_)) => {
                let f = match value {
                    PrefValue::Float(f) => *f,
                    PrefValue::Int(i) => *i as f64,
                    _ => f64::NAN,
                };
                if f.is_finite() && (min..=max).contains(&f) {
                    Ok(PrefValue::Float(f))
                } else {
                    Err(format!("{} takes a number from {min} to {max}", self.key))
                }
            }
            (PrefKind::Choice(choices), PrefValue::Text(t)) => {
                if choices.contains(&t.as_str()) {
                    Ok(PrefValue::Text(t.clone()))
                } else {
                    Err(format!("{} takes one of {}", self.key, choices.join(", ")))
                }
            }
            (PrefKind::Text { max }, PrefValue::Text(t)) => {
                if t.len() <= max && !t.chars().any(char::is_control) {
                    check_text_value(self.key, t)?;
                    Ok(PrefValue::Text(t.clone()))
                } else {
                    Err(format!("{} takes one line of at most {max} bytes", self.key))
                }
            }
            (kind, _) => Err(format!("{} takes a {} value", self.key, kind.name())),
        }
    }

    /// The text the search matches: `Category: Label key description tier`.
    fn haystack(&self) -> String {
        format!(
            "{}: {} {} {} {}",
            self.category,
            self.label,
            self.key,
            self.description,
            self.tier.name()
        )
    }
}

/// The Theme choices: the editor's own looks (`default` is Piercing Graphite, then AMOLED Night,
/// Paper and the high-contrast theme, `crate::theme::BUILTIN_EDITOR_THEMES`) and the two built-in
/// UI themes.
pub const THEME_CHOICES: &[&str] = &[
    "default",
    "amoled-night",
    "paper",
    "high-contrast",
    "regia-dark",
    "regia-light",
];

/// The preference naming the saved custom theme in use (empty: the Theme choice).
pub const CUSTOM_THEME_PREF: &str = "appearance.custom_theme";
/// The theme choice preference.
pub const THEME_PREF: &str = "appearance.theme";
/// The text scale preference (egui text sizes, separate from the whole-UI scale).
pub const TEXT_SCALE_PREF: &str = "appearance.text_scale";
/// The diagnostic color preferences, `#rrggbb` or empty for the theme's color: error, warning,
/// info, success.
pub const DIAGNOSTIC_COLOR_PREFS: [&str; 4] = [
    "appearance.color_error",
    "appearance.color_warning",
    "appearance.color_info",
    "appearance.color_success",
];

/// The selection and gizmo color preferences, `#rrggbb` or empty for the theme's: selection
/// outline, hover ring, locked selection outline, hovered gizmo handle.
pub const OVERLAY_COLOR_PREFS: [&str; 4] = [
    "appearance.color_selection",
    "appearance.color_selection_hover",
    "appearance.color_selection_locked",
    "appearance.color_gizmo_hover",
];
/// The transform gizmo size preference in points (0 keeps the theme's).
pub const GIZMO_SIZE_PREF: &str = "appearance.gizmo_size";
/// The transform gizmo opacity preference for handles the pointer is not on (0 keeps the theme's).
pub const GIZMO_OPACITY_PREF: &str = "appearance.gizmo_opacity";

/// Whether `key` is an override laid over the loaded theme (diagnostic, selection and gizmo look),
/// reapplied without reloading the theme file.
fn is_theme_override_key(key: &str) -> bool {
    DIAGNOSTIC_COLOR_PREFS.contains(&key)
        || OVERLAY_COLOR_PREFS.contains(&key)
        || key == GIZMO_SIZE_PREF
        || key == GIZMO_OPACITY_PREF
}

/// Whether a change of `key` recomposes the editor theme ([`apply_appearance`]).
fn is_appearance_color_key(key: &str) -> bool {
    key == THEME_PREF || key == CUSTOM_THEME_PREF || is_theme_override_key(key)
}

/// Extra checks of text preferences whose kind alone is too loose: a diagnostic color is empty or
/// `#rrggbb`, a custom theme is empty or a valid theme name.
fn check_text_value(key: &str, text: &str) -> Result<(), String> {
    if DIAGNOSTIC_COLOR_PREFS.contains(&key) || OVERLAY_COLOR_PREFS.contains(&key) {
        let ok = text.is_empty()
            || (text.len() == 7 && text.starts_with('#') && text[1..].chars().all(|c| c.is_ascii_hexdigit()));
        if !ok {
            return Err(format!(
                "{key} takes a color \"#rrggbb\", or \"\" for the theme's"
            ));
        }
    }
    if key == crate::l10n::runtime::LANGUAGE_PREF && !crate::l10n::runtime::valid_language_pref(text) {
        return Err(format!(
            "{key} takes \"system\" or a language tag such as \"fr\" or \"pt-BR\""
        ));
    }
    if key == CUSTOM_THEME_PREF && !text.is_empty() && !crate::theme::valid_theme_name(text) {
        return Err(format!(
            "{key} takes a saved theme name (letters, digits, spaces, - and _), or \"\" for none"
        ));
    }
    if key == WORKSPACE_MODES_PREF
        && !text.is_empty()
        && crate::workspaces::validate_workspace_modes_json(text).is_err()
    {
        return Err(format!(
            "{key} takes a JSON object mapping workspace ids to mode ids (world, terrain, tiles2d, animation, ui_design, modeling), or \"\" for none"
        ));
    }
    if key == crate::brush_stroke::STROKE_PREFS_KEY {
        crate::brush_stroke::check_pref(text)?;
    }
    if key == "agents.session_budget" && !crate::agent_usage::session_budget_ok(text) {
        return Err(format!(
            "{key} takes \"\" or a JSON object of 3-letter currency codes to decimal amount strings, such as {{\"USD\":\"1.00\"}}"
        ));
    }
    Ok(())
}

/// Every editor preference, in the Preferences window's order.
pub const PREFS: &[PrefDef] = &[
    PrefDef {
        key: "window.start_monitor",
        category: "Appearance",
        label: "Startup display",
        description: "Open on the last used, primary or fixed display at the next start.",
        kind: PrefKind::Choice(&["last_used", "primary", "fixed"]),
        default: PrefDefault::Text("last_used"),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "window.fixed_monitor",
        category: "Appearance",
        label: "Fixed display name",
        description: "Exact OS display name used by the fixed startup display choice. A missing display falls back to the primary display.",
        kind: PrefKind::Text { max: 256 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "ui.dialog_button_order",
        category: "Appearance",
        label: "Dialog button order",
        description: "Use the platform order, or put the accepting action before or after the other confirmation buttons. Applies to the next editor confirmation.",
        kind: PrefKind::Choice(&["platform", "accept_first", "accept_last"]),
        default: PrefDefault::Text("platform"),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: THEME_PREF,
        category: "Appearance",
        label: "Theme",
        description: "The editor's colors: Piercing Graphite (default), AMOLED Night, Paper, high contrast, or one of the built-in UI themes. Until you choose one, the OS high contrast setting picks the high-contrast theme.",
        kind: PrefKind::Choice(THEME_CHOICES),
        default: PrefDefault::Text("default"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "appearance.ui_scale",
        category: "Appearance",
        label: "UI scale",
        description: "Zoom of the whole editor interface, on top of the display's scale.",
        kind: PrefKind::Float { min: 0.5, max: 3.0 },
        default: PrefDefault::Float(1.0),
        tier: PrefTier::Basic,
    },
    // Appearance: text scale, saved theme and diagnostic colors (spec addendum § 21, ADR-7838).
    PrefDef {
        key: TEXT_SCALE_PREF,
        category: "Appearance",
        label: "Text scale",
        description: "Size of the editor's text, separate from the UI scale (which also grows spacing and icons). Until you set it, it follows the OS text size.",
        kind: PrefKind::Float { min: 0.8, max: 2.0 },
        default: PrefDefault::Float(1.0),
        tier: PrefTier::Basic,
    },
    // Editor language (spec 126 § 7.4, § 8).
    PrefDef {
        key: crate::l10n::runtime::LANGUAGE_PREF,
        category: "Appearance",
        label: "Language",
        description: "The editor's interface language: system follows the operating system, or a language tag such as fr. The --editor-language flag and REGIA_EDITOR_LANGUAGE win over it.",
        kind: PrefKind::Text {
            max: crate::l10n::runtime::MAX_TAG_LEN,
        },
        default: PrefDefault::Text(crate::l10n::runtime::SYSTEM_LANGUAGE),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::l10n::runtime::TEST_LOCALES_PREF,
        category: "Appearance",
        label: "Show test languages",
        description: "List the test languages in the language picker: en-XA (accented and longer), en-XD (keys) and ar-XB (right to left).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    // Motion and density (BRAND-GUIDE 9, ADR-8705; `crate::brand_motion`).
    PrefDef {
        key: crate::brand_motion::REDUCED_MOTION_PREF,
        category: "Appearance",
        label: "Reduce motion",
        description: "No overlay fades, a static … instead of the spinner, and a parked progress block. Until you set it, it follows the OS setting.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::brand_motion::DENSITY_PREF,
        category: "Appearance",
        label: "Density",
        description: "compact (the desktop default: controls 24 points tall) or comfortable (44-point targets).",
        kind: PrefKind::Choice(crate::brand_motion::DENSITY_CHOICES),
        default: PrefDefault::Text("compact"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::brand_motion::TOOLTIP_DELAY_PREF,
        category: "Appearance",
        label: "Tooltip delay",
        description: "How long the pointer rests on a control before its tooltip shows: short (0.25 s), normal (0.5 s), long (1.5 s) or off.",
        kind: PrefKind::Choice(crate::brand_motion::TOOLTIP_DELAY_CHOICES),
        default: PrefDefault::Text("normal"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::overlay_backdrop::OVERLAY_BLUR_PREF,
        category: "Appearance",
        label: "Blur behind overlays",
        description: "Windows, menus, popups and tooltips show the editor behind them blurred, through a translucent fill. Off under Reduce motion.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: CUSTOM_THEME_PREF,
        category: "Appearance",
        label: "Custom theme",
        description: "A theme saved from the Theme page (themes/<name>.editor_theme.ron in the user config directory); empty uses the Theme choice.",
        kind: PrefKind::Text { max: 64 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "appearance.color_error",
        category: "Appearance",
        label: "Error color",
        description: "Color of errors in the Output Log, the Problems panel, status lines and badges, as #rrggbb; empty uses the theme's.",
        kind: PrefKind::Text { max: 7 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "appearance.color_warning",
        category: "Appearance",
        label: "Warning color",
        description: "Color of warnings in the Output Log, the Problems panel, status lines and badges, as #rrggbb; empty uses the theme's.",
        kind: PrefKind::Text { max: 7 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "appearance.color_info",
        category: "Appearance",
        label: "Info color",
        description: "Color of information lines in the Output Log and the Problems panel, as #rrggbb; empty uses the theme's.",
        kind: PrefKind::Text { max: 7 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "appearance.color_success",
        category: "Appearance",
        label: "Success color",
        description: "Color of passing checks and valid items, as #rrggbb; empty uses the theme's.",
        kind: PrefKind::Text { max: 7 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "appearance.color_selection",
        category: "Appearance",
        label: "Selection color",
        description: "Color of the selection outline in the viewport, as #rrggbb; empty uses the theme's.",
        kind: PrefKind::Text { max: 7 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "appearance.color_selection_hover",
        category: "Appearance",
        label: "Hover color",
        description: "Color of the ring around the entity under the pointer in the viewport (drawn at half strength), as #rrggbb; empty uses the theme's.",
        kind: PrefKind::Text { max: 7 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "appearance.color_selection_locked",
        category: "Appearance",
        label: "Locked selection color",
        description: "Color of the selection outline of a locked entity, as #rrggbb; empty uses the theme's.",
        kind: PrefKind::Text { max: 7 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "appearance.color_gizmo_hover",
        category: "Appearance",
        label: "Gizmo hover color",
        description: "Color of the transform gizmo handle under the pointer or being dragged, as #rrggbb; empty uses the theme's (the handle's own axis color).",
        kind: PrefKind::Text { max: 7 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: GIZMO_SIZE_PREF,
        category: "Appearance",
        label: "Gizmo size",
        description: "Size of the transform gizmo in points (20 to 300); 0 uses the theme's.",
        kind: PrefKind::Float { min: 0.0, max: 300.0 },
        default: PrefDefault::Float(0.0),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: GIZMO_OPACITY_PREF,
        category: "Appearance",
        label: "Gizmo opacity",
        description: "Opacity of the transform gizmo handles the pointer is not on (0.1 to 1); 0 uses the theme's.",
        kind: PrefKind::Float { min: 0.0, max: 1.0 },
        default: PrefDefault::Float(0.0),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: crate::chrome_color_vision::PREF_KEY,
        category: "Appearance",
        label: "Color vision",
        description: "Simulate or compensate a color-vision deficiency on the editor chrome and the viewport (View > Color Vision sets it too, and it is kept for the next session).",
        kind: PrefKind::Choice(crate::chrome_color_vision::PREF_CHOICES),
        default: PrefDefault::Text("off"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::icon_set::SATURATION_PREF,
        category: "Appearance",
        label: "Icon saturation",
        description: "How vivid the editor's colored icons are: 0 gray, 1 as designed, 2 twice as vivid. Icons stay readable on light themes at every value.",
        kind: PrefKind::Float {
            min: crate::icon_set::SATURATION_RANGE.0,
            max: crate::icon_set::SATURATION_RANGE.1,
        },
        default: PrefDefault::Float(1.0),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.fly_speed",
        category: "Camera",
        label: "Fly speed",
        description: "The viewport camera's fly speed in meters per second when a session starts (the scroll wheel still changes it).",
        kind: PrefKind::Float { min: 0.1, max: 500.0 },
        default: PrefDefault::Float(6.0),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.field_of_view",
        category: "Camera",
        label: "Field of view",
        description: "The viewport camera's vertical field of view in degrees.",
        kind: PrefKind::Float {
            min: 20.0,
            max: 120.0,
        },
        default: PrefDefault::Float(60.0),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "viewport.grid",
        category: "Viewport",
        label: "Show grid",
        description: "Whether the viewport grid shows when the editor starts.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "viewport.realtime",
        category: "Viewport",
        label: "Realtime viewport",
        description: "Whether the viewport redraws every frame when the editor starts. Off, the viewport redraws \
            on change and the editor idles (ADR-10809).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "viewport.matcap",
        category: "Viewport",
        label: "Matcap preset",
        description: "Built-in matcap preset used when a viewport pane switches to Matcap view (ADR-15975).",
        kind: PrefKind::Choice(&regia_render::MatcapPreset::NAMES),
        default: PrefDefault::Text("clay"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "autosave.interval_minutes",
        category: "Autosave",
        label: "Autosave interval (minutes)",
        description: "How often a level with unsaved edits is autosaved for crash recovery; 0 turns autosave off.",
        kind: PrefKind::Int { min: 0, max: 120 },
        default: PrefDefault::Int(5),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "history.keep_autosaves",
        category: "Autosave",
        label: "Autosave versions kept",
        description: "How many autosave versions File ▸ Version History keeps per level and document; 0 keeps none.",
        kind: PrefKind::Int { min: 0, max: 100 },
        default: PrefDefault::Int(10),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "history.keep_saves",
        category: "Autosave",
        label: "Saved versions kept",
        description: "How many manual-save versions File ▸ Version History keeps per level and document; 0 keeps none.",
        kind: PrefKind::Int { min: 0, max: 100 },
        default: PrefDefault::Int(10),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "history.max_mb",
        category: "Autosave",
        label: "Version history size cap (MB)",
        description: "The most disk space the project's version history may use; the oldest versions go first.",
        kind: PrefKind::Int { min: 1, max: 100_000 },
        default: PrefDefault::Int(512),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "layout.restore",
        category: "Layout",
        label: "Restore saved layout",
        description: "Open a project with its saved dock layout (or your default layout) instead of the built-in one.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "layout.save_on_exit",
        category: "Layout",
        label: "Save layout on exit",
        description: "Save the dock layout into the project when the editor closes.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: WORKSPACE_MODES_PREF,
        category: "Layout",
        label: "Workspace mode overrides",
        description: "Persisted editor mode overrides per workspace as a JSON map of workspace id to mode id (world, terrain, tiles2d, animation, ui_design, modeling).",
        kind: PrefKind::Text { max: 8192 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    // Tab appearance (`crate::tab_appearance`, ADR-13317): read every frame, so a change applies live.
    PrefDef {
        key: crate::tab_appearance::TINT_PREF,
        category: "Layout",
        label: "Tint tabs by asset kind",
        description: "Color each editor tab by the kind of asset it edits (materials, animation, audio, effects, interface, logic, data, terrain); tool tabs stay plain.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::tab_appearance::CLOSE_PREF,
        category: "Layout",
        label: "Tab close buttons",
        description: "Where tabs show a close button: on every tab, only on each group's active tab, or never (tabs still close from their menu).",
        kind: PrefKind::Choice(crate::tab_appearance::CLOSE_CHOICES),
        default: PrefDefault::Text("always"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::tab_appearance::LABEL_PREF,
        category: "Layout",
        label: "Tab labels",
        description: "What a tab shows: its name, its kind icon, or both. An icon-only tab keeps its full name for screen readers and its tooltip.",
        kind: PrefKind::Choice(crate::tab_appearance::LABEL_CHOICES),
        default: PrefDefault::Text("text"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "code.editor_command",
        category: "Code",
        label: "Code editor command",
        description: "What a click on file:line in the Output Log runs: code, zed, $EDITOR, or a command with {file}, {line} and {col}. Empty uses [editor] code_editor of .regia/agent.toml, then $VISUAL and $EDITOR. Agents cannot change it.",
        kind: PrefKind::Text { max: 1024 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::launch_code_watch::AUTO_RELOAD_PREF,
        category: "Code",
        label: "Auto-reload launched game code",
        description: "Automatically rebuild and reload Rust code into a running launched game when source files are saved or the IDE reload trigger file is created.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::launch_code_watch::DEBOUNCE_MS_PREF,
        category: "Code",
        label: "Launched code reload delay (ms)",
        description: "Quiet delay in milliseconds after the last Rust source save before automatically rebuilding and reloading a running launched game.",
        kind: PrefKind::Int {
            min: 0,
            max: crate::launch_code_watch::MAX_DEBOUNCE_MS as i64,
        },
        default: PrefDefault::Int(crate::launch_code_watch::DEFAULT_DEBOUNCE_MS as i64),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.path.terrain",
        category: "Procedural tools",
        label: "Path tool lands on terrain",
        description: "Whether the procedural Path tool's cursor ray may hit terrain (spec 67 § 5.3).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.path.meshes",
        category: "Procedural tools",
        label: "Path tool lands on meshes",
        description: "Whether the procedural Path tool's cursor ray may hit meshes.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.path.skip_generated",
        category: "Procedural tools",
        label: "Path tool skips generated output",
        description: "Whether the procedural Path tool ignores entities a generator made, so it never builds on its own output.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.path.physics_mask",
        category: "Procedural tools",
        label: "Path tool layer mask",
        description: "Render layers (one bit per layer) a mesh must be on for the procedural Path tool to land on it; 4294967295 is every layer.",
        kind: PrefKind::Int {
            min: 0,
            max: 4_294_967_295,
        },
        default: PrefDefault::Int(4_294_967_295),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.area.terrain",
        category: "Procedural tools",
        label: "Area tool lands on terrain",
        description: "Whether the procedural Area tool's cursor ray may hit terrain (spec 67 § 5.3).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.area.meshes",
        category: "Procedural tools",
        label: "Area tool lands on meshes",
        description: "Whether the procedural Area tool's cursor ray may hit meshes.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.area.skip_generated",
        category: "Procedural tools",
        label: "Area tool skips generated output",
        description: "Whether the procedural Area tool ignores entities a generator made, so it never builds on its own output.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.area.physics_mask",
        category: "Procedural tools",
        label: "Area tool layer mask",
        description: "Render layers (one bit per layer) a mesh must be on for the procedural Area tool to land on it; 4294967295 is every layer.",
        kind: PrefKind::Int {
            min: 0,
            max: 4_294_967_295,
        },
        default: PrefDefault::Int(4_294_967_295),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.paint.terrain",
        category: "Procedural tools",
        label: "Paint tool lands on terrain",
        description: "Whether the procedural Paint tool's cursor ray may hit terrain (spec 67 § 5.3).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.paint.meshes",
        category: "Procedural tools",
        label: "Paint tool lands on meshes",
        description: "Whether the procedural Paint tool's cursor ray may hit meshes.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.paint.skip_generated",
        category: "Procedural tools",
        label: "Paint tool skips generated output",
        description: "Whether the procedural Paint tool ignores entities a generator made, so it never builds on its own output.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.paint.physics_mask",
        category: "Procedural tools",
        label: "Paint tool layer mask",
        description: "Render layers (one bit per layer) a mesh must be on for the procedural Paint tool to land on it; 4294967295 is every layer.",
        kind: PrefKind::Int {
            min: 0,
            max: 4_294_967_295,
        },
        default: PrefDefault::Int(4_294_967_295),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.box.terrain",
        category: "Procedural tools",
        label: "Box tool lands on terrain",
        description: "Whether the procedural Box tool's cursor ray may hit terrain (spec 67 § 5.3).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.box.meshes",
        category: "Procedural tools",
        label: "Box tool lands on meshes",
        description: "Whether the procedural Box tool's cursor ray may hit meshes.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.box.skip_generated",
        category: "Procedural tools",
        label: "Box tool skips generated output",
        description: "Whether the procedural Box tool ignores entities a generator made, so it never builds on its own output.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "procgen.hit.box.physics_mask",
        category: "Procedural tools",
        label: "Box tool layer mask",
        description: "Render layers (one bit per layer) a mesh must be on for the procedural Box tool to land on it; 4294967295 is every layer.",
        kind: PrefKind::Int {
            min: 0,
            max: 4_294_967_295,
        },
        default: PrefDefault::Int(4_294_967_295),
        tier: PrefTier::Advanced,
    },
    // The separate play window (`crate::play_window`, ADR-7272): written when the window closes.
    PrefDef {
        key: "play.window_width",
        category: "Play",
        label: "Play window width",
        description: "Width of the separate play window in physical pixels (remembered from the last one).",
        kind: PrefKind::Int { min: 160, max: 16384 },
        default: PrefDefault::Int(1280),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "play.window_height",
        category: "Play",
        label: "Play window height",
        description: "Height of the separate play window in physical pixels (remembered from the last one).",
        kind: PrefKind::Int { min: 120, max: 16384 },
        default: PrefDefault::Int(720),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "play.window_placed",
        category: "Play",
        label: "Remember play window position",
        description: "Open the play window where the last one was; off lets the window system place it (Wayland always does).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "play.window_x",
        category: "Play",
        label: "Play window left edge",
        description: "Left edge of the play window on the desktop, physical pixels (used when the position is remembered).",
        kind: PrefKind::Int {
            min: -65536,
            max: 65536,
        },
        default: PrefDefault::Int(0),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "play.window_y",
        category: "Play",
        label: "Play window top edge",
        description: "Top edge of the play window on the desktop, physical pixels (used when the position is remembered).",
        kind: PrefKind::Int {
            min: -65536,
            max: 65536,
        },
        default: PrefDefault::Int(0),
        tier: PrefTier::Advanced,
    },
    // The play window's chosen resolution (`crate::play_window::PlayResolution`, ADR-7283).
    PrefDef {
        key: "play.resolution",
        category: "Play",
        label: "Play resolution",
        description: "Size the play world renders at in the play window, scaled to fit with bars: the window's own size, a preset (720p, 1080p, phone 9:16 or 9:19.5, tablet 3:4) or custom.",
        kind: PrefKind::Choice(crate::play_window::RESOLUTION_CHOICES),
        default: PrefDefault::Text("window"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "play.resolution_width",
        category: "Play",
        label: "Custom play width",
        description: "Width of the custom play resolution, pixels (used when the play resolution is custom).",
        kind: PrefKind::Int { min: 16, max: 16384 },
        default: PrefDefault::Int(1280),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "play.resolution_height",
        category: "Play",
        label: "Custom play height",
        description: "Height of the custom play resolution, pixels (used when the play resolution is custom).",
        kind: PrefKind::Int { min: 16, max: 16384 },
        default: PrefDefault::Int(720),
        tier: PrefTier::Advanced,
    },
    // The Play button's mode before any session starts (`crate::play_memory`, ADR-13366).
    PrefDef {
        key: "play.default_mode",
        category: "Play",
        label: "Play button default",
        description: "How the Play button starts play until a session has started (after that it repeats the last play mode): in the viewport, in a separate window or as Simulate.",
        kind: PrefKind::Choice(crate::play_memory::PLAY_LAUNCH_CHOICES),
        default: PrefDefault::Text("viewport"),
        tier: PrefTier::Basic,
    },
    // Where the play window opens and whether it stays above other windows (`crate::play_window`, ADR-13414).
    PrefDef {
        key: crate::play_window::PREF_PLACEMENT,
        category: "Play",
        label: "Play window placement",
        description: "Where the play window opens: remembered (where it was last closed, centered when that spot is on no monitor now), centered on the chosen monitor, or system (the window manager decides).",
        kind: PrefKind::Choice(crate::play_window::PLACEMENT_CHOICES),
        default: PrefDefault::Text(crate::play_window::PLACEMENT_REMEMBERED),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::play_window::PREF_MONITOR,
        category: "Play",
        label: "Play window monitor",
        description: "Monitor the play window centers on: -1 for the editor window's monitor, else the monitor's number from 0 (a number past the last monitor uses the editor's).",
        kind: PrefKind::Int { min: -1, max: 31 },
        default: PrefDefault::Int(-1),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::play_window::PREF_ON_TOP,
        category: "Play",
        label: "Play window always on top",
        description: "Keep the play window above other windows, the editor's included, while it is open.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    // What the dock does when play starts and stops (`crate::pie_dock`, ADR-13414).
    PrefDef {
        key: crate::pie_dock::PREF_TAB_ON_PLAY,
        category: "Play",
        label: "Tab to show on play",
        description: "Dock tab brought forward when a play session starts (none leaves the dock as it is).",
        kind: PrefKind::Choice(crate::pie_dock::TAB_CHOICES),
        default: PrefDefault::Text(crate::pie_dock::TAB_NONE),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::pie_dock::PREF_TAB_ON_STOP,
        category: "Play",
        label: "Tab to show on stop",
        description: "Dock tab brought forward when a play session ends (none leaves the dock as it is).",
        kind: PrefKind::Choice(crate::pie_dock::TAB_CHOICES),
        default: PrefDefault::Text(crate::pie_dock::TAB_NONE),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::pie_dock::PREF_CLEAR_LOG_ON_PLAY,
        category: "Play",
        label: "Clear the Output Log on play",
        description: "Empty the Output Log's lines when a play session starts, so it shows only the session's output.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    // Viewport navigation (ADR-7755): the session defaults of `camera_nav::CameraNav` and the clip planes.
    PrefDef {
        key: "camera.invert_orbit_x",
        category: "Camera",
        label: "Invert orbit X",
        description: "Horizontal orbit drags turn the camera the other way.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.invert_orbit_y",
        category: "Camera",
        label: "Invert orbit Y",
        description: "Vertical orbit drags tilt the camera the other way.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.invert_pan_x",
        category: "Camera",
        label: "Invert pan X",
        description: "Horizontal pan drags move the view the other way.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "camera.invert_pan_y",
        category: "Camera",
        label: "Invert pan Y",
        description: "Vertical pan drags move the view the other way.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "camera.invert_fly_y",
        category: "Camera",
        label: "Invert fly look Y",
        description: "Vertical look drags while flying (secondary button) tilt the other way.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "camera.invert_wheel",
        category: "Camera",
        label: "Invert wheel",
        description: "The wheel zooms (and changes the fly speed) the other way.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "camera.speed_with_distance",
        category: "Camera",
        label: "Speed scales with distance",
        description: "The fly speed grows with the distance to the orbit target (the set speed at 8 m).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "camera.orbit_selection",
        category: "Camera",
        label: "Orbit around selection",
        description: "Orbit drags turn around the selection's center without framing it first (the target when nothing is selected).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.zoom_to_cursor",
        category: "Camera",
        label: "Zoom toward cursor",
        description: "The wheel zooms toward the point under the pointer instead of the view center.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.trackpad_scroll",
        category: "Camera",
        label: "Trackpad scroll",
        description: "What two-finger trackpad scrolling does in the viewport: auto (pans on macOS, zooms like a wheel elsewhere), pan (pinch zooms), or zoom. A mouse wheel always zooms.",
        kind: PrefKind::Choice(crate::os_input::TRACKPAD_SCROLL_NAMES),
        default: PrefDefault::Text("auto"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.navigation_preset",
        category: "Camera",
        label: "Navigation preset",
        description: "Mouse chords and view keys: Regia default, three-button mouse emulation (Alt+Shift+left pans), or numpad emulation (the number row as a keypad for views).",
        kind: PrefKind::Choice(crate::camera_nav::NAV_PRESET_NAMES),
        default: PrefDefault::Text("regia_default"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.link_ortho",
        category: "Camera",
        label: "Link orthographic views",
        description: "Panning or zooming one orthographic view moves the others, so a point keeps the same column or row in every view.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.ortho_depth",
        category: "Camera",
        label: "Orthographic view depth",
        description: "What orthographic views show in depth: the whole level, or the selection (the level when nothing is selected). Both include at least 2 km on each side of the view center.",
        kind: PrefKind::Choice(crate::ortho_panes::ORTHO_DEPTH_FIT_NAMES),
        default: PrefDefault::Text("level"),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "camera.top_row_as_keypad",
        category: "Camera",
        label: "Number row as keypad",
        description: "The number-row digits act as numeric keypad keys in the viewport whatever the navigation preset: 5 front, 8 top, 2 bottom, 6 and 4 the sides, 0 perspective, 1 and 3 orbit left and right, 7 and 9 orbit up and down, Alt for the opposite view, Alt+1 or Alt+3 turns around, Alt+0 switches projection.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "camera.near_clip",
        category: "Camera",
        label: "Near clip plane",
        description: "The perspective viewport's near clip plane in meters when a session starts (each pane can change it; far stays at least ten times near).",
        kind: PrefKind::Float {
            min: 0.001,
            max: 100.0,
        },
        default: PrefDefault::Float(0.1),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "camera.far_clip",
        category: "Camera",
        label: "Far clip plane",
        description: "The perspective viewport's far clip plane in meters when a session starts (each pane can change it).",
        kind: PrefKind::Float {
            min: 1.0,
            max: 100000.0,
        },
        default: PrefDefault::Float(4000.0),
        tier: PrefTier::Advanced,
    },
    // The selected camera's picture-in-picture preview size (`crate::camera_preview`, ADR-7768).
    PrefDef {
        key: "viewport.camera_preview",
        category: "Viewport",
        label: "Camera preview",
        description: "Size of the selected scene camera's picture-in-picture preview in the viewport: off, small, medium or large.",
        kind: PrefKind::Choice(crate::camera_preview::SIZE_CHOICES),
        default: PrefDefault::Text("medium"),
        tier: PrefTier::Basic,
    },
    // Every pane's editor camera back to its pre-play pose when play ends
    // (`crate::play_cameras`, ADR-14929).
    PrefDef {
        key: crate::play_cameras::RESTORE_PREF,
        category: "Viewport",
        label: "Restore cameras after play",
        description: "When play stops, put every viewport pane's camera back where it was when play began; off keeps the view where play left it.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: SHOW_ADVANCED_PREF,
        category: "Inspector",
        label: "Always show advanced fields",
        description: "Show advanced fields directly in each Inspector category.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: GRAPHICS_BACKEND_PREF,
        category: "Viewport",
        label: "Graphics backend",
        description: "The graphics API the editor starts on, at the next start: auto (the platform's \
            default, with safer steps when it fails), vulkan, dx12 (Windows) or metal (macOS). \
            A backend you pick is never replaced on its own: when it fails, the editor says so \
            and stops, and --graphics-backend auto starts it again.",
        kind: PrefKind::Choice(GRAPHICS_BACKEND_CHOICES),
        default: PrefDefault::Text("auto"),
        tier: PrefTier::Advanced,
    },
    // Box and lasso selection rules (`crate::region_select`, ADR-13223); read where they act.
    PrefDef {
        key: "viewport.box_select_mode",
        category: "Viewport",
        label: "Box select mode",
        description: "Which objects a box or lasso drag selects: touching (any visible part inside), enclosed \
            (the whole object inside) or direction (a drag to the right encloses, a drag to the left touches).",
        kind: PrefKind::Choice(crate::region_select::MODE_CHOICES),
        default: PrefDefault::Text("touching"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "viewport.box_select_occluded",
        category: "Viewport",
        label: "Box select includes hidden-behind objects",
        description: "Whether a box or lasso drag also selects objects hidden behind others (by their bounds), \
            not only the objects it can see.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "inspector.linked_vectors",
        category: "Inspector",
        label: "Linked vector fields",
        description: "Vector fields whose components the inspector edits together (the chain toggle beside the field), as Component.field separated by commas: editing one axis scales the others by the same ratio.",
        kind: PrefKind::Text { max: 1024 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "color.swatches",
        category: "Color picker",
        label: "Saved swatches",
        description: "The color picker's saved swatches: #rrggbbaa colors separated by commas (Save swatch in any color field adds one).",
        kind: PrefKind::Text { max: 32 * 10 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "color.recent",
        category: "Color picker",
        label: "Recent colors",
        description: "The color picker's recent colors, newest first: #rrggbbaa colors separated by commas.",
        kind: PrefKind::Text { max: 12 * 10 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "content.filter_chips",
        category: "Content Browser",
        label: "Filter chips",
        description: "The Content Browser's own filter chips: a JSON list of { name, query, color } (Filter > Save search as chip adds one; color is signal, warn, error, strong or muted).",
        kind: PrefKind::Text { max: 16384 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: crate::content_external::TERMINAL_PREF,
        category: "Content Browser",
        label: "Terminal command",
        description: "What Open in terminal runs for a folder: a command where {dir} stands for the folder (the folder is also the working directory). Empty uses $TERMINAL or a terminal found on PATH on Linux, Windows Terminal or a console on Windows, Terminal on macOS. Agents cannot change it.",
        kind: PrefKind::Text { max: 1024 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::content_external::PROGRAMS_PREF,
        category: "Content Browser",
        label: "External programs",
        description: "What Open in external program runs, by file extension: entries like png,jpg=gimp {file} separated by semicolons ({file} stands for the file, else it is appended). Other extensions open with the system's default program. Agents cannot change it.",
        kind: PrefKind::Text { max: 4096 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "vcs.git_command",
        category: "Revision control",
        label: "Git program",
        description: "The git program the Revision Control window runs (a path or a name on PATH). Empty uses git from PATH. Agents cannot change it.",
        kind: PrefKind::Text { max: 1024 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "review.author",
        category: "Review",
        label: "Review author",
        description: "Review note author when git user.name is unavailable.",
        kind: PrefKind::Text { max: 256 },
        default: PrefDefault::Text("Reviewer"),
        tier: PrefTier::Basic,
    },
    // Floated panels as OS windows or inside the main window (ADR-7821).
    PrefDef {
        key: crate::os_windows::FLOATING_WINDOWS_PREF,
        category: "Appearance",
        label: "Floating windows",
        description: "Where a floated panel goes: os gives it its own window (it can move to another monitor); in_window keeps every panel inside the editor's one window.",
        kind: PrefKind::Choice(crate::os_windows::FLOAT_MODE_CHOICES),
        default: PrefDefault::Text(crate::os_windows::DEFAULT_FLOAT_MODE),
        tier: PrefTier::Basic,
    },
    // The play-mode tint (`crate::pie_controls::PREF_TINT`, ADR-7829).
    PrefDef {
        key: "play.tint",
        category: "Play",
        label: "Tint the editor while playing",
        description: "While a play session runs, border the play viewport and tint the play toolbar with the theme's play color (accents.play_mode; per network role with client worlds), so edits made in play are obvious.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "agents.commands",
        category: "Agents",
        label: "Agent commands",
        description: "JSON list of named commands: [{\"name\":\"Local\",\"command\":[\"agent\",\"--stdio\"]}]. No shell expansion. Keep credentials in the external agent's environment, never in this setting.",
        kind: PrefKind::Text { max: 16384 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: crate::history_markers::PREF_MARK_BEFORE_PLAN,
        category: "Agents",
        label: "Mark history before plan approval",
        description: "Automatically create a project history marker named after the plan's first step when approving a hosted agent plan.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "vcs.lock_on_edit",
        category: "Revision control",
        label: "Lock on edit",
        description: "What the first edit of a lockable file (git LFS) does: ask whether to lock it, always lock it, or never lock it.",
        kind: PrefKind::Choice(crate::vcs::locks::LOCK_ON_EDIT_CHOICES),
        default: PrefDefault::Text("ask"),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "vcs.lockable_read_only",
        category: "Revision control",
        label: "Show lockable files read-only",
        description: "Show lockable files (git LFS) that you do not lock with a read-only badge in the Content Browser.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    // Shortcut keys by position (`crate::editor_keymap::PHYSICAL_KEYS_PREF`, ADR-13317).
    PrefDef {
        key: crate::editor_keymap::PHYSICAL_KEYS_PREF,
        category: "Keyboard",
        label: "Match shortcuts by key position",
        description: "Record and match shortcuts by where a key sits on the keyboard, not by the letter the layout prints on it, so a binding fires on the same keys on any layout. Stored shortcuts name the key at that position on a US layout.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Advanced,
    },
    // Letter shortcuts by position (`crate::letter_keys::LETTER_POSITIONS_PREF`, ADR-16754).
    PrefDef {
        key: crate::letter_keys::LETTER_POSITIONS_PREF,
        category: "Keyboard",
        label: "Match letter shortcuts by key position",
        description: "On AZERTY, QWERTZ, Dvorak and other layouts, match letter shortcuts without Ctrl or Cmd (W/A/S/D, Q/W/E/R) by where the key sits, so they stay under the same fingers as on a US keyboard. Menus name the key your layout prints. Ctrl and Cmd shortcuts follow the printed letter.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Advanced,
    },
    // Radial menu hold mouse trigger and favorite commands (P-031, ADR-14139).
    PrefDef {
        key: crate::radial_menu::MOUSE_BUTTON_PREF,
        category: "Keyboard",
        label: "Radial menu mouse button",
        description: "Mouse button held to open the radial menu (release to run the highlighted command): none, middle, extra1, extra2 or secondary.",
        kind: PrefKind::Choice(crate::radial_menu::MOUSE_BUTTON_CHOICES),
        default: PrefDefault::Text("none"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::radial_menu::FAVORITES_PREF,
        category: "Keyboard",
        label: "Radial menu favorites",
        description: "Comma-separated command ids (2 to 12) shown on the radial menu; empty uses the default six commands.",
        kind: PrefKind::Text { max: 512 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "nav.auto_rebuild",
        category: "Navigation",
        label: "Rebuild navigation while editing",
        description: "While the navigation preview is shown, moving, adding or deleting static collision, terrain or a nav area volume marks the nav tiles it covers dirty and rebuilds the preview after the delay below, without pressing Bake.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: "nav.rebuild_delay_ms",
        category: "Navigation",
        label: "Navigation rebuild delay (ms)",
        description: "How long the level must stay unedited before dirty nav tiles rebuild, in milliseconds. Each edit restarts the wait.",
        kind: PrefKind::Int { min: 0, max: 10_000 },
        default: PrefDefault::Int(500),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "bake.lightmap_budget_mb",
        category: "Baking",
        label: "Lightmap memory budget (MiB)",
        description: "A lightmap bake of the open level whose estimated texel memory is above this many MiB is refused, with advice on the density that fits. Lay out (a dry run) is never refused.",
        kind: PrefKind::Int { min: 1, max: 65_536 },
        default: PrefDefault::Int(256),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "bake.gi_budget_mb",
        category: "Baking",
        label: "GI volume memory budget (MiB)",
        description: "A GI bake whose probe volume is estimated above this many MiB is refused, with advice on the probe spacing that fits. A dry run is never refused.",
        kind: PrefKind::Int { min: 1, max: 4096 },
        default: PrefDefault::Int(256),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: crate::meaning_search::ENABLED_PREF,
        category: "Search",
        label: "Meaning search",
        description: "Rank assets by what you describe in words (universal search d:, editor.meaning_search). The local provider runs on this machine and sends nothing anywhere.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::meaning_search::PROVIDER_PREF,
        category: "Search",
        label: "Meaning search provider",
        description: "What turns descriptions and asset names into meaning: local (built in, runs on this machine) or command (the program in Meaning search command, which receives asset paths and tags).",
        kind: PrefKind::Choice(crate::meaning_search::PROVIDER_CHOICES),
        default: PrefDefault::Text(crate::meaning_search::LOCAL_PROVIDER),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: crate::meaning_search::COMMAND_PREF,
        category: "Search",
        label: "Meaning search command",
        description: "The program the command provider runs, with its arguments (quote an argument that holds spaces). It reads a JSON request of texts on its input and writes one vector per text (book page Meaning search).",
        kind: PrefKind::Text { max: 1024 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    // Per-entity level directory storage default (`vcs.level_entity_files`, ADR-14901).
    PrefDef {
        key: crate::level_storage::LEVEL_ENTITY_FILES_PREF,
        category: "Revision control",
        label: "Default level storage",
        description: "Default storage layout for new levels: file (.level.ron), dir_readable (.level.d/ with readable <name>-<guid>.entity.ron files), or dir_guid (.level.d/ with bare guid filenames).",
        kind: PrefKind::Choice(crate::level_storage::LEVEL_STORAGE_MODE_CHOICES),
        default: PrefDefault::Text(crate::level_storage::DEFAULT_LEVEL_STORAGE_MODE),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::seq_timeline::shot_thumbs::SHOT_THUMBS_PREF,
        category: "Sequence",
        label: "Shot thumbnails",
        description: "Show rendered camera thumbnails on shot sections in the sequence timeline. Turning this off shrinks the cut row.",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(true),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::seq_timeline::shot_thumbs::SHOT_THUMB_SIZE_PREF,
        category: "Sequence",
        label: "Shot thumbnail size",
        description: "Height and resolution of shot thumbnails drawn on the sequence timeline cut row (small, medium or large).",
        kind: PrefKind::Choice(crate::seq_timeline::shot_thumbs::SHOT_THUMB_SIZES),
        default: PrefDefault::Text("medium"),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::remote_sessions::TRACY_PATH_PREF,
        category: "Profiling",
        label: "Tracy profiler executable",
        description: "Path to the external Tracy Profiler GUI executable (v0.14.1, matching tracy-client-sys 0.30.0) launched by Open in Tracy.",
        kind: PrefKind::Text { max: 4096 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: crate::remote_sessions::LAN_DISCOVERY_PREF,
        category: "Profiling",
        label: "LAN instance discovery",
        description: "Allow the Sessions browser to ping and discover running Regia instances on private local networks (off by default; never active on public networks).",
        kind: PrefKind::Bool,
        default: PrefDefault::Bool(false),
        tier: PrefTier::Basic,
    },
    PrefDef {
        key: crate::brush_stroke::STROKE_PREFS_KEY,
        category: "Brushes",
        label: "Stroke settings",
        description: "Per-brush stroke controls (spacing, stabilizer, lazy mouse, jitter, symmetry and pressure) as one JSON object. Empty keeps every brush at its previous dab placement.",
        kind: PrefKind::Text { max: 8192 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
    PrefDef {
        key: "agents.session_budget",
        category: "Agents",
        label: "Session budget",
        description: "Per-session reported-cost ceilings, one decimal amount per 3-letter currency. Empty means no ceiling. When a session's reported cost reaches a ceiling, that session's edits stop until Continue. The editor keeps working. This does not stop spending outside the protocol and stores no balance.",
        kind: PrefKind::Text { max: 1024 },
        default: PrefDefault::Text(""),
        tier: PrefTier::Advanced,
    },
];

/// Preferences only the owner sets: `editor.prefs_set` refuses them. The code editor command names a
/// program the editor runs, and a request must never pick the program; the meaning search provider
/// and its command decide where asset names may go and which program receives them.
pub const OWNER_ONLY_PREFS: &[&str] = &[
    "code.editor_command",
    "vcs.git_command",
    "agents.commands",
    crate::meaning_search::PROVIDER_PREF,
    crate::meaning_search::COMMAND_PREF,
    crate::content_external::TERMINAL_PREF,
    crate::content_external::PROGRAMS_PREF,
    crate::remote_sessions::TRACY_PATH_PREF,
    "agents.session_budget",
];

/// The setting called `key`.
#[must_use]
pub fn find_pref(key: &str) -> Option<&'static PrefDef> {
    PREFS.iter().find(|p| p.key == key)
}

/// Why a preference edit or a file read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefsError {
    /// No setting has the key.
    UnknownPref(String),
    /// The value does not fit the setting.
    BadValue(String),
    /// The file is not valid RON of the expected shape.
    Parse(String),
    /// The file was written by a newer editor (its version is above [`EDITOR_PREFS_FORMAT_VERSION`]).
    Newer {
        /// The file's version.
        found: u32,
    },
    /// Reading or writing the file failed.
    Io(String),
    /// No setting has the category (`editor.prefs_reset { category }`).
    UnknownCategory(String),
}

impl PrefsError {
    /// The agent error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownPref(_) => "unknown_pref",
            Self::BadValue(_) => "bad_pref_value",
            Self::Parse(_) => "prefs_parse",
            Self::Newer { .. } => "prefs_newer",
            Self::Io(_) => "prefs_io",
            Self::UnknownCategory(_) => "unknown_category",
        }
    }
}

impl std::fmt::Display for PrefsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownPref(key) => write!(f, "no preference is called {key:?}"),
            Self::UnknownCategory(name) => write!(
                f,
                "no preference category is called {name:?} (categories: {})",
                categories().join(", ")
            ),
            Self::BadValue(message) | Self::Parse(message) | Self::Io(message) => f.write_str(message),
            Self::Newer { found } => write!(
                f,
                "written by a newer editor (format_version {found}, this editor reads up to {EDITOR_PREFS_FORMAT_VERSION}); left untouched"
            ),
        }
    }
}

impl std::error::Error for PrefsError {}

/// The user's editor preferences: the values that differ from the defaults, and any value set for a
/// preference that follows the OS while unset ([`crate::os_accessibility::OS_FOLLOWING_PREFS`]).
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct EditorPreferences {
    values: BTreeMap<&'static str, PrefValue>,
    /// Keys this build does not know, kept so a save does not drop a newer editor's settings.
    unknown: BTreeMap<String, PrefValue>,
    /// Values in force over the user's own until they are cleared ([`set_session_prefs`]). They are
    /// never written to a file.
    session: BTreeMap<&'static str, PrefValue>,
    /// Bumped by every change ([`Self::generation`]).
    generation: u64,
}

/// Whether `value` is stored: it differs from the default, or `def` follows the OS while unset, so
/// a stored default overrides the OS.
fn keeps_value(def: &PrefDef, value: &PrefValue) -> bool {
    crate::os_accessibility::follows_os(def.key) || *value != def.default.value()
}

impl EditorPreferences {
    /// The value of `key` (the default when unset, whatever the OS says;
    /// [`crate::os_accessibility::effective`] adds the OS). `None` for an unknown key.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<PrefValue> {
        let def = find_pref(key)?;
        if let Some(value) = self.session.get(def.key) {
            return Some(value.clone());
        }
        Some(self.own(def))
    }

    /// The user's own value of `def`, whatever this session shows over it.
    fn own(&self, def: &PrefDef) -> PrefValue {
        self.values
            .get(def.key)
            .cloned()
            .unwrap_or_else(|| def.default.value())
    }

    /// A bool setting's value (`false` for an unknown key or another kind).
    #[must_use]
    pub fn bool(&self, key: &str) -> bool {
        matches!(self.get(key), Some(PrefValue::Bool(true)))
    }

    /// A float setting's value (0 for an unknown key or another kind).
    #[must_use]
    pub fn float(&self, key: &str) -> f64 {
        match self.get(key) {
            Some(PrefValue::Float(f)) => f,
            Some(PrefValue::Int(i)) => i as f64,
            _ => 0.0,
        }
    }

    /// An integer setting's value (0 for an unknown key or another kind).
    #[must_use]
    pub fn int(&self, key: &str) -> i64 {
        match self.get(key) {
            Some(PrefValue::Int(i)) => i,
            _ => 0,
        }
    }

    /// A choice setting's value (empty for an unknown key or another kind).
    #[must_use]
    pub fn text(&self, key: &str) -> String {
        match self.get(key) {
            Some(PrefValue::Text(t)) => t,
            _ => String::new(),
        }
    }

    /// Borrows text or its registered default (empty for an unknown key or another kind).
    #[must_use]
    pub(crate) fn text_ref(&self, key: &str) -> &str {
        let Some(def) = find_pref(key) else {
            return "";
        };
        match self.session.get(def.key).or_else(|| self.values.get(def.key)) {
            Some(PrefValue::Text(value)) => value,
            Some(_) => "",
            None => match def.default {
                PrefDefault::Text(value) => value,
                _ => "",
            },
        }
    }

    /// Whether `key` is unset, so it holds its default (or follows the OS).
    #[must_use]
    pub fn is_default(&self, key: &str) -> bool {
        !self.values.contains_key(key) && !self.session.contains_key(key)
    }

    /// Sets the user's own `key` to `value`. A value equal to the default is stored as "unset", except
    /// for a preference that follows the OS, where it is an override of the OS value. Returns whether
    /// anything changed.
    ///
    /// # Errors
    ///
    /// [`PrefsError::UnknownPref`] or [`PrefsError::BadValue`].
    pub fn set(&mut self, key: &str, value: &PrefValue) -> Result<bool, PrefsError> {
        let def = find_pref(key).ok_or_else(|| PrefsError::UnknownPref(key.to_owned()))?;
        let value = def.check(value).map_err(PrefsError::BadValue)?;
        let before = if keeps_value(def, &value) {
            self.values.insert(def.key, value.clone())
        } else {
            self.values.remove(def.key)
        };
        // An unset preference that follows the OS differs from one set to the default.
        let changed = match before {
            Some(before) => before != value,
            None => self.values.contains_key(def.key),
        };
        if changed {
            self.generation += 1;
        }
        Ok(changed)
    }

    /// Returns `key` to its default; whether it was set.
    ///
    /// # Errors
    ///
    /// [`PrefsError::UnknownPref`].
    pub fn reset(&mut self, key: &str) -> Result<bool, PrefsError> {
        let def = find_pref(key).ok_or_else(|| PrefsError::UnknownPref(key.to_owned()))?;
        let removed = self.values.remove(def.key).is_some();
        if removed {
            self.generation += 1;
        }
        Ok(removed)
    }

    /// Returns every setting to its default (unknown keys kept); how many were set.
    pub fn reset_all(&mut self) -> usize {
        let n = self.values.len();
        self.values.clear();
        if n > 0 {
            self.generation += 1;
        }
        n
    }

    /// Returns every setting of `category` (its Preferences section, case-insensitive) to its
    /// default; answers the keys that were set.
    ///
    /// # Errors
    ///
    /// [`PrefsError::UnknownCategory`].
    pub fn reset_category(&mut self, category: &str) -> Result<Vec<&'static str>, PrefsError> {
        let defs: Vec<&'static PrefDef> = PREFS
            .iter()
            .filter(|d| d.category.eq_ignore_ascii_case(category))
            .collect();
        if defs.is_empty() {
            return Err(PrefsError::UnknownCategory(category.to_owned()));
        }
        let reset: Vec<&'static str> = defs
            .iter()
            .filter(|d| self.values.remove(d.key).is_some())
            .map(|d| d.key)
            .collect();
        if !reset.is_empty() {
            self.generation += 1;
        }
        Ok(reset)
    }

    /// Combines these preferences with the preferences file `text` (ADR-7767, Preferences ▸
    /// Import): `merge` sets the file's values over the current ones, `replace` keeps only the
    /// file's. Unless `allow_owner_only`, the [`OWNER_ONLY_PREFS`] keep their current value (an agent
    /// import cannot pick the program the editor runs). Invalid values are dropped with a
    /// diagnostic, as on load; the file's unknown keys are kept.
    ///
    /// # Errors
    ///
    /// [`PrefsError::Parse`] or [`PrefsError::Newer`].
    pub fn import(
        &self,
        text: &str,
        mode: crate::editor_keymap::ImportMode,
        allow_owner_only: bool,
    ) -> Result<PrefsImport, PrefsError> {
        let (file, diagnostics) = Self::from_text(text)?;
        let mut next = match mode {
            crate::editor_keymap::ImportMode::Merge => {
                let mut next = self.clone();
                next.values.extend(file.values.clone());
                // A file value equal to its default is not stored, so merge leaves that key as is.
                next.unknown.extend(file.unknown.clone());
                next
            }
            crate::editor_keymap::ImportMode::Replace => Self {
                values: file.values.clone(),
                unknown: file.unknown.clone(),
                session: self.session.clone(),
                generation: self.generation,
            },
        };
        let mut skipped = Vec::new();
        if !allow_owner_only {
            for key in OWNER_ONLY_PREFS {
                let mine = self.values.get(key).cloned();
                if next.values.get(key) != mine.as_ref() {
                    skipped.push((*key).to_owned());
                    match (find_pref(key), mine) {
                        (Some(def), Some(v)) => {
                            next.values.insert(def.key, v);
                        }
                        _ => {
                            next.values.remove(key);
                        }
                    }
                }
            }
        }
        let mut applied: Vec<String> = file
            .values
            .keys()
            .filter(|k| !skipped.iter().any(|s| s == *k))
            .map(|k| (*k).to_owned())
            .collect();
        applied.sort();
        let changed: Vec<String> = PREFS
            .iter()
            .filter(|d| {
                self.own(d) != next.own(d)
                    || (crate::os_accessibility::follows_os(d.key)
                        && self.values.contains_key(d.key) != next.values.contains_key(d.key))
            })
            .map(|d| d.key.to_owned())
            .collect();
        if !changed.is_empty() {
            next.generation = self.generation + 1;
        }
        Ok(PrefsImport {
            prefs: next,
            applied,
            changed,
            skipped,
            diagnostics,
        })
    }

    /// A counter bumped by every change, for code that applies the settings.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The keys this build does not know, as read from the file.
    #[must_use]
    pub fn unknown_keys(&self) -> Vec<&str> {
        self.unknown.keys().map(String::as_str).collect()
    }

    /// A value kept under a key outside the registry: extension settings live here as
    /// `extension.<ext>.<name>` (ADR-7791), so they are saved with the file like a newer editor's
    /// keys.
    #[must_use]
    pub fn extra(&self, key: &str) -> Option<&PrefValue> {
        self.unknown.get(key)
    }

    /// Sets (`Some`) or removes (`None`) a value under a key outside the registry (see
    /// [`Self::extra`]). Returns whether it changed; a change bumps [`Self::generation`], so the
    /// file is saved.
    pub fn set_extra(&mut self, key: &str, value: Option<PrefValue>) -> bool {
        let changed = match value {
            Some(value) => self.unknown.insert(key.to_owned(), value.clone()) != Some(value),
            None => self.unknown.remove(key).is_some(),
        };
        if changed {
            self.generation += 1;
        }
        changed
    }

    /// The settings matching `query`, best first: a fuzzy match over `Category: Label`, then a
    /// plain substring of the key or description. An empty query lists all in registry order.
    #[must_use]
    pub fn search(query: &str) -> Vec<&'static PrefDef> {
        let query = query.trim();
        if query.is_empty() {
            return PREFS.iter().collect();
        }
        let lower = query.to_lowercase();
        let mut rows: Vec<(i32, usize, &'static PrefDef)> = PREFS
            .iter()
            .enumerate()
            .filter_map(|(i, def)| {
                let title = format!("{}: {}", def.category, def.label);
                if let Some((score, _)) = regia_ui::fuzzy::fuzzy_match(query, &title) {
                    return Some((score + 1000, i, def));
                }
                def.haystack()
                    .to_lowercase()
                    .contains(&lower)
                    .then_some((0, i, def))
            })
            .collect();
        rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        rows.into_iter().map(|(_, _, def)| def).collect()
    }

    /// The rows the Preferences window lists (ADR-13317): with an empty query, the basic settings
    /// (and the advanced ones when `show_advanced`); with a query, every match of
    /// [`Self::search`] whatever its tier, so search finds advanced settings with the toggle off.
    #[must_use]
    pub fn listed(query: &str, show_advanced: bool) -> Vec<&'static PrefDef> {
        let rows = Self::search(query);
        if show_advanced || !query.trim().is_empty() {
            return rows;
        }
        rows.into_iter()
            .filter(|def| def.tier == PrefTier::Basic)
            .collect()
    }

    /// Reads `editor_prefs.ron` text: migrates, validates and returns the preferences with the
    /// diagnostics of every value that was dropped.
    ///
    /// # Errors
    ///
    /// [`PrefsError::Parse`] for text that is not a preferences file, [`PrefsError::Newer`] for a
    /// file from a newer editor.
    pub fn from_text(text: &str) -> Result<(Self, Vec<String>), PrefsError> {
        let file = migrate_prefs(text)?;
        let mut diagnostics = Vec::new();
        let mut prefs = Self::default();
        for (key, value) in file.values {
            match find_pref(&key) {
                None => {
                    diagnostics.push(format!("{key}: unknown preference, kept as is"));
                    prefs.unknown.insert(key, value);
                }
                Some(def) => match def.check(&value) {
                    Ok(value) if !keeps_value(def, &value) => {}
                    Ok(value) => {
                        prefs.values.insert(def.key, value);
                    }
                    Err(message) => diagnostics.push(format!("{message}; using the default")),
                },
            }
        }
        Ok((prefs, diagnostics))
    }

    /// The file text (current version, keys sorted, unknown keys kept).
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut values: BTreeMap<String, PrefValue> = self.unknown.clone();
        for (key, value) in &self.values {
            values.insert((*key).to_owned(), value.clone());
        }
        let file = PrefsFileV1 {
            format_version: EDITOR_PREFS_FORMAT_VERSION,
            values,
        };
        ron::ser::to_string_pretty(&file, regia_core::ron_pretty())
            .unwrap_or_else(|_| format!("(format_version: {EDITOR_PREFS_FORMAT_VERSION}, values: {{}})"))
    }
}

/// What a preferences import did (or would do, for a dry run).
#[derive(Debug, Clone, PartialEq)]
pub struct PrefsImport {
    /// The preferences after the import.
    pub prefs: EditorPreferences,
    /// The keys the file set (non-default values), sorted.
    pub applied: Vec<String>,
    /// The keys whose effective value changed.
    pub changed: Vec<String>,
    /// Owner-only keys the import left alone.
    pub skipped: Vec<String>,
    /// Values the file reader dropped, and unknown keys.
    pub diagnostics: Vec<String>,
}

/// The Preferences window's categories, in registry order.
#[must_use]
pub fn categories() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for def in PREFS {
        if !out.contains(&def.category) {
            out.push(def.category);
        }
    }
    out
}

/// The file-name ending `editor.prefs_export` requires (`editor_prefs.ron`, `my.prefs.ron`).
pub const PREFS_EXPORT_SUFFIX: &str = "prefs.ron";

/// Version 1 of the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PrefsFileV1 {
    #[serde(default = "version_missing")]
    format_version: u32,
    #[serde(default)]
    values: BTreeMap<String, PrefValue>,
}

/// The version a file without `format_version` gets while probing (RON writes a plain `1`, which
/// does not read as an `Option`, so absence is a sentinel).
pub(crate) const VERSION_MISSING: u32 = u32::MAX;

/// The serde default of a `format_version` field: [`VERSION_MISSING`].
pub(crate) fn version_missing() -> u32 {
    VERSION_MISSING
}

/// Why [`read_versioned`] refused a file.
pub(crate) enum VersionedError {
    /// Not the expected shape.
    Parse(String),
    /// A newer version than this build reads.
    Newer(u32),
}

/// Reads a versioned editor file of the current shape: a missing `format_version` reads as the
/// current one, 0 is refused, a newer version is refused (whether or not its shape parses: when it
/// does not, the version alone is probed).
pub(crate) fn read_versioned<T: serde::de::DeserializeOwned>(
    text: &str,
    current: u32,
    version_of: fn(&T) -> u32,
) -> Result<T, VersionedError> {
    match ron::from_str::<T>(text) {
        Ok(value) => match version_of(&value) {
            VERSION_MISSING => Ok(value),
            0 => Err(VersionedError::Parse(
                "format_version 0 is not a valid version".to_owned(),
            )),
            found if found > current => Err(VersionedError::Newer(found)),
            _ => Ok(value),
        },
        Err(e) => match probe_version(text) {
            Ok(Some(found)) if found > current => Err(VersionedError::Newer(found)),
            _ => Err(VersionedError::Parse(e.to_string())),
        },
    }
}

/// Only the version field, read first to pick the migration path.
#[derive(Deserialize)]
struct VersionProbe {
    #[serde(default = "version_missing")]
    format_version: u32,
}

/// Reads the `format_version` of a versioned editor file (`None` when the field is missing).
///
/// # Errors
///
/// The text is not RON of a struct.
pub(crate) fn probe_version(text: &str) -> Result<Option<u32>, String> {
    ron::from_str::<VersionProbe>(text)
        .map(|probe| (probe.format_version != VERSION_MISSING).then_some(probe.format_version))
        .map_err(|e| e.to_string())
}

/// The `from` versions of the registered `editor_prefs.ron` migration steps (none: version 1 is
/// the first).
#[must_use]
pub fn prefs_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The serde shape of `editor_prefs.ron` (ADR-7902: the `editor-prefs` format).
#[must_use]
pub fn prefs_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<PrefsFileV1>(),
        regia_core::schema::serde_variant_names::<PrefValue>(),
        regia_core::schema::serde_variant_shapes::<PrefValue>(),
    ])
}

/// Migrates `editor_prefs.ron` text of any supported version to the current shape.
fn migrate_prefs(text: &str) -> Result<PrefsFileV1, PrefsError> {
    // Version 1 is the only shape (a file without the field reads as version 1); a step from an
    // older version goes here when the shape changes.
    let mut file = read_versioned(text, EDITOR_PREFS_FORMAT_VERSION, |f: &PrefsFileV1| {
        f.format_version
    })
    .map_err(|e| match e {
        VersionedError::Parse(m) => PrefsError::Parse(m),
        VersionedError::Newer(found) => PrefsError::Newer { found },
    })?;
    file.format_version = EDITOR_PREFS_FORMAT_VERSION;
    Ok(file)
}

/// The per-user editor configuration directory: [`regia_core::user_config::resolve_user_config_dir`],
/// which `regia setup` resolves too (spec 125 § 6.3, ADR-10187; the rules are documented there).
///
/// - `$REGIA_EDITOR_CONFIG_DIR` (and its pre-rename spelling) always wins.
/// - In a cargo test process: a temporary directory of the process's own, never the user's.
/// - On Windows: `%APPDATA%`, then `%USERPROFILE%`.
/// - Elsewhere: `$XDG_CONFIG_HOME`, then `$HOME/.config`, then `%APPDATA%`, then
///   `%USERPROFILE%` (ADR-4825).
///
/// The chosen base gets a `regia` sub-directory.
///
/// # Errors
/// [`UserConfigError`]: there is no such directory. No other one takes its place, so the caller writes no
/// per-user file (ADR-16830).
pub fn user_config_dir() -> Result<PathBuf, UserConfigError> {
    regia_core::user_config::resolve_user_config_dir()
}

/// Pure resolution of [`user_config_dir`] over an `env` lookup closure
/// ([`regia_core::user_config::resolve_user_config_dir_from`]). Only the resolver tests call it; the
/// editor itself resolves through [`user_config_dir`].
#[cfg(test)]
pub(crate) fn user_config_dir_from(
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
    windows: bool,
) -> Result<PathBuf, UserConfigError> {
    regia_core::user_config::resolve_user_config_dir_from(env, windows)
}

/// Where the per-user editor files live. Insert it to make the editor read and write them
/// (`None` keeps everything for the session).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct EditorConfigPaths {
    /// The directory holding `editor_prefs.ron`, `editor_keymap.ron` and `editor_layout.ron`.
    pub dir: Option<PathBuf>,
    /// Why there is no directory, when the user should have one. The preferences and the keymap then
    /// report themselves as read-only with this reason.
    pub refused: Option<UserConfigError>,
}

impl EditorConfigPaths {
    /// The real user directory ([`user_config_dir`]), or the reason there is none.
    #[must_use]
    pub fn user() -> Self {
        Self::from_resolved(user_config_dir())
    }

    fn from_resolved(resolved: Result<PathBuf, UserConfigError>) -> Self {
        match resolved {
            Ok(dir) => Self::at(dir),
            Err(error) => {
                tracing::warn!(
                    target: "regia_editor",
                    code = error.code(),
                    "{error}; settings are kept for this session only"
                );
                Self {
                    dir: None,
                    refused: Some(error),
                }
            }
        }
    }

    /// The `read_only` text of a store whose directory was refused: the code and the reason.
    #[must_use]
    pub fn refused_text(&self) -> Option<String> {
        self.refused
            .as_ref()
            .map(|error| format!("{}: {error}", error.code()))
    }

    /// A given directory (tests, portable installs).
    #[must_use]
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: Some(dir.into()),
            refused: None,
        }
    }

    /// `editor_prefs.ron`.
    #[must_use]
    pub fn prefs_file(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(PREFS_FILE))
    }

    /// `editor_keymap.ron`.
    #[must_use]
    pub fn keymap_file(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(KEYMAP_FILE))
    }

    /// The user's default `editor_layout.ron`.
    #[must_use]
    pub fn user_layout_file(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(USER_LAYOUT_FILE))
    }
}

/// The persistence state of the preferences file.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct PrefsStore {
    /// Whether the file was read this session (or there is no file to read).
    pub loaded: bool,
    /// The generation last written (or read).
    pub saved_generation: u64,
    /// Set when the file must not be written (a newer editor wrote it, or there is no settings
    /// directory); the reason.
    pub read_only: Option<String>,
    /// What the last read reported (dropped values, unknown keys).
    pub diagnostics: Vec<String>,
    /// The last write error, if any.
    pub last_error: Option<String>,
}

/// Reads the preferences file named by [`EditorConfigPaths`] into the world (once per session;
/// later calls do nothing). A missing file is not an error. Settings changed in this session before
/// the read (an agent call before the first frame) win over the file's and are saved.
pub fn load_prefs(world: &mut World) {
    if world.get_resource::<PrefsStore>().is_some_and(|s| s.loaded) {
        return;
    }
    let path = world
        .get_resource::<EditorConfigPaths>()
        .and_then(EditorConfigPaths::prefs_file);
    let mut store = PrefsStore {
        loaded: true,
        read_only: world
            .get_resource::<EditorConfigPaths>()
            .and_then(EditorConfigPaths::refused_text),
        ..Default::default()
    };
    let mut prefs = EditorPreferences::default();
    if let Some(path) = path {
        match read_prefs_file(&path) {
            Ok(Some((read, diagnostics))) => {
                prefs = read;
                store.diagnostics = diagnostics;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(target: "regia_editor", "{}: {err}", path.display());
                if matches!(err, PrefsError::Newer { .. }) {
                    store.read_only = Some(err.to_string());
                } else {
                    // A broken file is replaced by the next save; say so once.
                    store
                        .diagnostics
                        .push(format!("{}: {err}; using the defaults", path.display()));
                }
            }
        }
    }
    store.saved_generation = prefs.generation();
    if let Some(session) = world
        .get_resource::<EditorPreferences>()
        .filter(|p| p.generation() > 0)
        .cloned()
    {
        for def in PREFS {
            if let Some(value) = session.values.get(def.key) {
                let _ = prefs.set(def.key, value);
            }
        }
        if !session.session.is_empty() {
            let unsaved = prefs.generation != store.saved_generation;
            prefs.session = session.session;
            // Applied like a change, but on its own no reason to save.
            prefs.generation += 1;
            if !unsaved {
                store.saved_generation = prefs.generation;
            }
        }
    }
    world.insert_resource(prefs);
    world.insert_resource(store);
}

/// Reads a preferences file; `Ok(None)` when it does not exist.
///
/// # Errors
///
/// The file cannot be read, does not parse, or is from a newer editor.
pub fn read_prefs_file(path: &Path) -> Result<Option<(EditorPreferences, Vec<String>)>, PrefsError> {
    let text = match regia_core::regular_file::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PrefsError::Io(format!("cannot read {}: {e}", path.display()))),
    };
    EditorPreferences::from_text(&text).map(Some)
}

/// Writes the preferences when they changed since the last write (and the file is writable).
/// Returns whether it wrote.
pub fn persist_prefs(world: &mut World) -> bool {
    let Some(path) = world
        .get_resource::<EditorConfigPaths>()
        .and_then(EditorConfigPaths::prefs_file)
    else {
        return false;
    };
    let Some(prefs) = world.get_resource::<EditorPreferences>() else {
        return false;
    };
    let generation = prefs.generation();
    let store = world.get_resource::<PrefsStore>().cloned().unwrap_or_default();
    if store.saved_generation == generation || store.read_only.is_some() {
        return false;
    }
    let text = prefs.to_text();
    let result = crate::level_io::write_atomic(&path, text.as_bytes());
    let mut store = store;
    match result {
        Ok(()) => {
            store.saved_generation = generation;
            store.last_error = None;
        }
        Err(err) => {
            tracing::warn!(target: "regia_editor", "preferences not saved: {err}");
            // Do not retry every frame: the next change tries again.
            store.saved_generation = generation;
            store.last_error = Some(err);
        }
    }
    let wrote = store.last_error.is_none();
    world.insert_resource(store);
    wrote
}

/// Puts `values` in force over the user's own preferences, or with an empty list ends that. The
/// user's file, and what [`EditorPreferences::set`] stores meanwhile, stay as they are: a process
/// that is killed has nothing to put back. Unknown keys and values of the wrong kind are ignored.
pub fn set_session_prefs(world: &mut World, values: &[(&str, PrefValue)]) {
    let session: BTreeMap<&'static str, PrefValue> = values
        .iter()
        .filter_map(|(key, value)| {
            let def = find_pref(key)?;
            Some((def.key, def.check(value).ok()?))
        })
        .collect();
    let mut prefs = world.get_resource_or_insert_with(EditorPreferences::default);
    if prefs.session == session {
        return;
    }
    let before = prefs.generation;
    prefs.session = session;
    prefs.generation += 1;
    let now = prefs.generation;
    // Nothing of the user's changed, so there is nothing to save.
    if let Some(mut store) = world.get_resource_mut::<PrefsStore>()
        && store.saved_generation == before
    {
        store.saved_generation = now;
    }
}

/// What the last [`apply_prefs`] applied: the effective value of every setting, and the OS settings
/// it was computed from.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct AppliedPrefs {
    generation: Option<u64>,
    os: regia_platform::OsAccessibilitySettings,
    values: BTreeMap<&'static str, PrefValue>,
}

/// Applies changed preferences, and a change of the OS accessibility settings the unset ones follow
/// ([`crate::os_accessibility`]), to the editor: theme (with the custom theme and diagnostic colors,
/// [`apply_appearance`]), UI scale and text scale (`ctx`), camera speed and field of view, viewport
/// grid and realtime. The first call applies only the settings that are set or
/// not at their default, so an editor without preferences is left exactly as it was; later calls apply
/// the settings whose value changed. Returns the keys it applied.
pub fn apply_prefs(ctx: Option<&egui::Context>, world: &mut World) -> Vec<&'static str> {
    // ADR-7733: egui's keyboard zoom is off (its Ctrl+0 reset clashed with camera bookmark 0);
    // the View zoom commands change `appearance.ui_scale` instead, which is saved.
    if let Some(ctx) = ctx
        && ctx.options(|o| o.zoom_with_keyboard)
    {
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
    }
    let Some(prefs) = world.get_resource::<EditorPreferences>() else {
        return Vec::new();
    };
    let os = crate::os_accessibility::current(world);
    // An idle frame only reads the generation and the OS settings; snapshot ownership is needed on a change
    // because applying a preference mutates the world (ADR-11279).
    if world
        .get_resource::<AppliedPrefs>()
        .is_some_and(|applied| applied.generation == Some(prefs.generation()) && applied.os == os)
    {
        return Vec::new();
    }
    let prefs = prefs.clone();
    let mut applied = world.get_resource::<AppliedPrefs>().cloned().unwrap_or_default();
    let first = applied.generation.is_none();
    let mut changed = Vec::new();
    let mut appearance = false;
    let mut theme_reload = false;
    for def in PREFS {
        let value =
            crate::os_accessibility::effective(&prefs, &os, def.key).unwrap_or_else(|| def.default.value());
        let differs = if first {
            !prefs.is_default(def.key) || value != def.default.value()
        } else {
            applied.values.get(def.key) != Some(&value)
        };
        applied.values.insert(def.key, value.clone());
        if differs {
            if is_appearance_color_key(def.key) {
                appearance = true;
                theme_reload |= !is_theme_override_key(def.key);
            } else {
                apply_one(ctx, world, def.key, &value);
            }
            changed.push(def.key);
        }
    }
    applied.generation = Some(prefs.generation());
    applied.os = os;
    world.insert_resource(applied);
    // A theme choice reloads the theme file; a diagnostic color alone is reapplied over the tokens
    // in the world, so an unsaved Theme page edit survives.
    if appearance {
        if theme_reload || !world.contains_resource::<AppearanceBase>() {
            apply_appearance(world);
        } else {
            reapply_diagnostic_colors(world);
        }
    }
    changed
}

/// The theme tokens [`apply_appearance`] loaded, before the diagnostic color overrides.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct AppearanceBase(pub crate::theme::ThemeTokens);

/// Installs `tokens` as the loaded theme ([`AppearanceBase`]) and as the editor's look, with the
/// diagnostic color and the selection and gizmo look preferences applied over them.
pub fn wear_theme(world: &mut World, mut tokens: crate::theme::ThemeTokens) {
    let prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    world.insert_resource(AppearanceBase(tokens.clone()));
    diagnostic_colors(&prefs).apply_to(&mut tokens);
    overlay_overrides(&prefs).apply_to(&mut tokens);
    world.insert_resource(tokens);
}

/// Reapplies the diagnostic color and the selection and gizmo look preferences over the world's
/// tokens: their slots go back to the loaded theme ([`AppearanceBase`]), then the overrides apply;
/// every other token is left alone.
pub fn reapply_diagnostic_colors(world: &mut World) {
    let Some(base) = world.get_resource::<AppearanceBase>().cloned() else {
        apply_appearance(world);
        return;
    };
    let prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    let mut tokens = world
        .get_resource::<crate::theme::ThemeTokens>()
        .cloned()
        .unwrap_or_else(|| base.0.clone());
    crate::theme::DiagnosticColors::restore_slots(&base.0, &mut tokens);
    crate::theme::OverlayOverrides::restore_slots(&base.0, &mut tokens);
    diagnostic_colors(&prefs).apply_to(&mut tokens);
    overlay_overrides(&prefs).apply_to(&mut tokens);
    world.insert_resource(tokens);
}

/// A step of the interface zoom (View ▸ Zoom in / Zoom out / Reset zoom, ADR-7733).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoomStep {
    /// One [`ZOOM_STEP`] larger.
    In,
    /// One [`ZOOM_STEP`] smaller.
    Out,
    /// Back to 100 %.
    Reset,
}

/// How much one zoom key changes `appearance.ui_scale`.
pub const ZOOM_STEP: f64 = 0.1;

/// Changes `appearance.ui_scale` by `step` (clamped to the preference's range, rounded to the
/// step) and returns the new scale. The change goes through [`EditorPreferences::set`], so
/// [`apply_prefs`] applies it to the interface and [`persist_prefs`] saves it.
pub fn zoom_ui_scale(world: &mut World, step: ZoomStep) -> f64 {
    const KEY: &str = "appearance.ui_scale";
    let mut prefs = world
        .get_resource_or_insert_with(EditorPreferences::default)
        .clone();
    let now = prefs.float(KEY);
    let (min, max) = match find_pref(KEY).map(|def| def.kind) {
        Some(PrefKind::Float { min, max }) => (min, max),
        _ => (0.5, 3.0),
    };
    let to = match step {
        ZoomStep::In => now + ZOOM_STEP,
        ZoomStep::Out => now - ZOOM_STEP,
        ZoomStep::Reset => 1.0,
    };
    // Tenths (ZOOM_STEP), dividing last so 1.1 saves as 1.1, not 1.1000000000000001.
    let to = ((to * 10.0).round() / 10.0).clamp(min, max);
    if let Err(err) = prefs.set(KEY, &PrefValue::Float(to)) {
        tracing::warn!(target: "regia_editor", "ui_scale: {err}");
        return now;
    }
    world.insert_resource(prefs);
    to
}

/// Whether the last [`apply_appearance`] could not load the custom theme, and why.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct AppearanceStatus {
    /// The custom theme problem (missing file, bad file), shown on the Theme page.
    pub custom_theme_error: Option<String>,
}

/// The diagnostic color overrides of `prefs` (empty values keep the theme's).
#[must_use]
pub fn diagnostic_colors(prefs: &EditorPreferences) -> crate::theme::DiagnosticColors {
    let color = |key: &str| {
        let text = prefs.text(key);
        crate::theme::parse_color(&serde_json::Value::String(text)).ok()
    };
    crate::theme::DiagnosticColors {
        error: color(DIAGNOSTIC_COLOR_PREFS[0]),
        warning: color(DIAGNOSTIC_COLOR_PREFS[1]),
        info: color(DIAGNOSTIC_COLOR_PREFS[2]),
        success: color(DIAGNOSTIC_COLOR_PREFS[3]),
    }
}

/// The selection and gizmo look overrides of `prefs` (empty colors and zero numbers keep the
/// theme's).
#[must_use]
pub fn overlay_overrides(prefs: &EditorPreferences) -> crate::theme::OverlayOverrides {
    let color = |key: &str| {
        let text = prefs.text(key);
        crate::theme::parse_color(&serde_json::Value::String(text)).ok()
    };
    let number = |key: &str| {
        let value = prefs.float(key);
        (value > 0.0).then_some(value as f32)
    };
    crate::theme::OverlayOverrides {
        selection: color(OVERLAY_COLOR_PREFS[0]),
        selection_hover: color(OVERLAY_COLOR_PREFS[1]),
        selection_locked: color(OVERLAY_COLOR_PREFS[2]),
        gizmo_hover: color(OVERLAY_COLOR_PREFS[3]),
        gizmo_size: number(GIZMO_SIZE_PREF),
        gizmo_opacity: number(GIZMO_OPACITY_PREF),
    }
}

/// Composes the editor theme from the preferences and installs it (tokens and source): the Theme
/// choice in force ([`crate::os_accessibility::theme_choice`]), replaced by the saved custom theme when `appearance.custom_theme` names one that loads
/// (from [`EditorConfigPaths`]), then the diagnostic color overrides. A custom theme that does not
/// load keeps the Theme choice and is reported in [`AppearanceStatus`].
pub fn apply_appearance(world: &mut World) {
    use crate::ui_roles::ThemeSource;
    let prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    let os = crate::os_accessibility::current(world);
    let choice = crate::os_accessibility::theme_choice(&prefs, &os).to_owned();
    let (mut tokens, mut source) = match crate::theme::builtin_editor_theme(&choice) {
        Ok(found) => found,
        Err(err) => {
            tracing::warn!(target: "regia_editor", "theme preference {choice}: {err}");
            (crate::theme::ThemeTokens::regia_default(), ThemeSource::Default)
        }
    };
    let mut status = AppearanceStatus::default();
    let custom = prefs.text(CUSTOM_THEME_PREF);
    if !custom.is_empty() {
        let dir = world
            .get_resource::<EditorConfigPaths>()
            .and_then(|p| p.dir.clone());
        let loaded = match dir {
            Some(dir) => crate::theme::load_custom_theme(&dir, &custom).map_err(|e| e.to_string()),
            None => Err("no user config directory: saved themes are off for this session".to_owned()),
        };
        match loaded {
            Ok(saved) => {
                tokens = saved;
                source = ThemeSource::Ui(format!("custom:{custom}"));
            }
            Err(err) => {
                tracing::warn!(target: "regia_editor", "custom theme {custom}: {err}");
                status.custom_theme_error = Some(format!("{custom}: {err}"));
            }
        }
    }
    let brand_worn = custom.is_empty() || status.custom_theme_error.is_some();
    if brand_worn
        && let Some(mode) = crate::design_tokens::brand_mode_for_choice(&choice)
        && let Some(seeded) = world
            .get_resource::<crate::design_tokens::DesignTokenRegistry>()
            .and_then(|registry| registry.seeded_brand_tokens(mode))
    {
        tokens = seeded;
    }
    wear_theme(world, tokens);
    world.insert_resource(source);
    world.insert_resource(status);
    if let Some(mode) = crate::design_tokens::brand_mode_for_choice(&choice) {
        let mut reg = world.get_resource_or_insert_with(crate::design_tokens::DesignTokenRegistry::default);
        reg.active_theme = crate::design_tokens::BRAND_THEME_NAME.to_owned();
        reg.active_mode = mode.to_owned();
    }
}

/// Id of the unscaled text styles kept in an egui context by [`apply_text_scale`].
fn text_base_key() -> egui::Id {
    egui::Id::new("regia_editor::editor_prefs::text_base")
}

/// Id of the last scale passed to [`apply_text_scale`], kept in the egui context.
fn text_scale_key() -> egui::Id {
    egui::Id::new("regia_editor::editor_prefs::text_scale")
}

/// Takes the current text style sizes of `ctx` as the new unscaled sizes and applies the last
/// [`apply_text_scale`] scale to them again. A theme that sets its own type scale calls this after
/// writing its sizes, so the text scale preference keeps applying on top of the new sizes instead
/// of the previous theme's.
pub fn rebase_text_scale(ctx: &egui::Context) {
    let scale: Option<f32> = ctx.data(|d| d.get_temp(text_scale_key()));
    ctx.data_mut(|d| d.remove::<std::sync::Arc<BTreeMap<egui::TextStyle, f32>>>(text_base_key()));
    if let Some(scale) = scale {
        apply_text_scale(ctx, scale);
    }
}

/// Scales every egui text style of `ctx` to `scale` times its size before the first call (kept in
/// the context), separately from the zoom factor of `appearance.ui_scale`.
pub fn apply_text_scale(ctx: &egui::Context, scale: f32) {
    type Base = std::sync::Arc<BTreeMap<egui::TextStyle, f32>>;
    // Never read the style inside `data_mut`: both lock the context.
    let stored: Option<Base> = ctx.data(|d| d.get_temp(text_base_key()));
    let base = match stored {
        Some(base) => base,
        None => {
            let sizes: BTreeMap<egui::TextStyle, f32> = ctx
                .global_style()
                .text_styles
                .iter()
                .map(|(style, font)| (style.clone(), font.size))
                .collect();
            let base: Base = std::sync::Arc::new(sizes);
            ctx.data_mut(|d| d.insert_temp(text_base_key(), base.clone()));
            base
        }
    };
    let scale = if scale.is_finite() {
        scale.clamp(0.5, 4.0)
    } else {
        1.0
    };
    ctx.data_mut(|d| d.insert_temp(text_scale_key(), scale));
    ctx.all_styles_mut(|style| {
        for (text_style, font) in &mut style.text_styles {
            if let Some(size) = base.get(text_style) {
                // No text style under the brand's 12-point floor at text scale 1 (ADR-8705).
                font.size = size.max(crate::brand_motion::MIN_TEXT_POINTS) * scale;
            }
        }
    });
}

/// Applies one setting.
fn apply_one(ctx: Option<&egui::Context>, world: &mut World, key: &str, value: &PrefValue) {
    match (key, value) {
        (TEXT_SCALE_PREF, PrefValue::Float(scale)) => {
            if let Some(ctx) = ctx {
                apply_text_scale(ctx, *scale as f32);
            }
        }
        ("appearance.ui_scale", PrefValue::Float(scale)) => {
            if let Some(ctx) = ctx {
                ctx.set_zoom_factor(*scale as f32);
            }
        }
        (crate::chrome_color_vision::PREF_KEY, PrefValue::Text(name)) => {
            crate::chrome_color_vision::apply_pref(world, name);
        }
        (crate::l10n::runtime::LANGUAGE_PREF, PrefValue::Text(language)) => {
            crate::l10n::runtime::apply_pref(world, language);
        }
        ("camera.fly_speed", PrefValue::Float(speed)) => {
            world
                .get_resource_or_insert_with(crate::viewport::EditorCamera::default)
                .speed = *speed as f32;
        }
        ("camera.field_of_view", PrefValue::Float(fov)) => {
            world
                .get_resource_or_insert_with(crate::viewport::EditorCamera::default)
                .fov_deg = *fov as f32;
        }
        // Viewport navigation (ADR-7755).
        (key, value) if key.starts_with("camera.") && crate::camera_nav::apply_pref(world, key, value) => {}
        // Two-finger trackpad scroll (ADR-10152).
        (key, value) if crate::os_input::apply_pref(world, key, value) => {}
        ("viewport.grid", PrefValue::Bool(on)) => {
            world
                .get_resource_or_insert_with(crate::viewport::ViewportSettings::default)
                .grid = *on;
        }
        ("viewport.realtime", PrefValue::Bool(on)) => {
            world
                .get_resource_or_insert_with(crate::viewport::ViewportSettings::default)
                .realtime = *on;
        }
        ("viewport.matcap", PrefValue::Text(name)) => {
            if let Some(preset) = regia_render::MatcapPreset::from_name(name) {
                world
                    .get_resource_or_insert_with(regia_render::MatcapSettings::default)
                    .source = regia_render::MatcapSource::Builtin(preset);
            }
        }
        // The camera preview size (ADR-7768).
        ("viewport.camera_preview", PrefValue::Text(name)) => {
            if let Some(size) = crate::camera_preview::PreviewSize::from_name(name) {
                world
                    .get_resource_or_insert_with(crate::camera_preview::CameraPreview::default)
                    .size = size;
            }
        }
        // Launched-game IDE code watch (spec 20 § 7.1, ADR-14892).
        (crate::launch_code_watch::AUTO_RELOAD_PREF, PrefValue::Bool(enabled)) => {
            crate::launch_code_watch::apply_auto_reload_pref(world, *enabled);
        }
        (crate::launch_code_watch::DEBOUNCE_MS_PREF, PrefValue::Int(ms)) => {
            if let Ok(ms) = u64::try_from(*ms) {
                crate::launch_code_watch::apply_debounce_pref(world, ms);
            }
        }
        // Autosave and layout settings are read where they act (the shell).
        _ => {}
    }
}

/// Sizes the root window's next egui pass: the screen rectangle in points for a surface of
/// `size_in_pixels` on a display of `native_pixels_per_point` (the window's scale factor), and the
/// root viewport's native scale (ADR-8589). The UI-scale preference is egui's zoom factor
/// ([`apply_prefs`] sets it once per change), so the pass draws at native scale x
/// `appearance.ui_scale` pixels per point.
pub fn frame_screen(
    ctx: &egui::Context,
    raw: &mut egui::RawInput,
    native_pixels_per_point: f32,
    size_in_pixels: [u32; 2],
) {
    let native = if native_pixels_per_point.is_finite() && native_pixels_per_point > 0.0 {
        native_pixels_per_point
    } else {
        1.0
    };
    raw.viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .native_pixels_per_point = Some(native);
    // egui's pixels per point is native x zoom. Setting it here (as the runner did every frame)
    // would turn the zoom back to 1 and undo the preference. A zoom set this frame applies at the
    // start of the next pass, and egui rescales that pass's screen rectangle itself.
    let pixels_per_point = native * ctx.zoom_factor();
    raw.screen_rect = Some(egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(
            size_in_pixels[0] as f32 / pixels_per_point,
            size_in_pixels[1] as f32 / pixels_per_point,
        ),
    ));
}

/// The autosave interval the preferences ask for (`None` = autosave off).
#[must_use]
pub fn autosave_interval(prefs: &EditorPreferences) -> Option<std::time::Duration> {
    let minutes = prefs.int("autosave.interval_minutes");
    (minutes > 0).then(|| std::time::Duration::from_secs(minutes.unsigned_abs() * 60))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// An unsaved Theme page edit (in the world's tokens) survives a
    /// diagnostic color change; clearing the color restores the theme's slot; a theme choice
    /// reloads the file.
    #[test]
    fn a_diagnostic_color_change_keeps_unsaved_theme_edits() {
        let mut world = World::new();
        world.insert_resource(EditorPreferences::default());
        apply_appearance(&mut world);
        apply_prefs(None, &mut world);
        let base = world.resource::<crate::theme::ThemeTokens>().clone();
        let edited = egui::Color32::from_rgb(1, 2, 3);
        world.resource_mut::<crate::theme::ThemeTokens>().signal = edited;
        let red = egui::Color32::from_rgb(250, 10, 10);
        world
            .resource_mut::<EditorPreferences>()
            .set("appearance.color_error", &PrefValue::Text("#fa0a0a".into()))
            .unwrap();
        apply_prefs(None, &mut world);
        let tokens = world.resource::<crate::theme::ThemeTokens>().clone();
        assert_eq!(tokens.signal, edited, "the unsaved edit survives");
        assert_eq!(tokens.error, red);
        world
            .resource_mut::<EditorPreferences>()
            .set("appearance.color_error", &PrefValue::Text(String::new()))
            .unwrap();
        apply_prefs(None, &mut world);
        let tokens = world.resource::<crate::theme::ThemeTokens>().clone();
        assert_eq!(tokens.error, base.error, "cleared: the theme's color again");
        assert_eq!(tokens.signal, edited);
    }

    /// An accent seed stays when the preferences load the theme again, and the diagnostic color
    /// preferences keep applying over the seeded look.
    #[test]
    fn an_accent_seed_survives_a_theme_reload_and_keeps_the_color_preferences() {
        let mut world = World::new();
        world.insert_resource(EditorPreferences::default());
        world
            .resource_mut::<EditorPreferences>()
            .set("appearance.color_error", &PrefValue::Text("#fa0a0a".into()))
            .unwrap();
        apply_appearance(&mut world);
        let shipped = world.resource::<crate::theme::ThemeTokens>().signal;
        let seed = regia_ui::theme_tokens::parse_hex_color("#e0487a");
        let brand = crate::design_tokens::BRAND_THEME_NAME;
        let applied = crate::design_tokens::set_accent_seed(&mut world, brand, None, seed).unwrap();
        assert!(applied);
        let seeded = world.resource::<crate::theme::ThemeTokens>().clone();
        assert_ne!(seeded.signal, shipped);
        assert_eq!(seeded.error, egui::Color32::from_rgb(250, 10, 10));
        apply_appearance(&mut world);
        assert_eq!(*world.resource::<crate::theme::ThemeTokens>(), seeded);
        crate::design_tokens::set_accent_seed(&mut world, brand, None, None).unwrap();
        apply_appearance(&mut world);
        assert_eq!(world.resource::<crate::theme::ThemeTokens>().signal, shipped);
    }

    /// VPD-07: the selection and gizmo look preferences override the theme's overlay tokens
    /// without reloading it, are checked as colors and ranges, and clearing them restores the
    /// theme's values.
    #[test]
    fn vpd07_gizmo_look_prefs_override_the_theme_and_clear_back() {
        let mut world = World::new();
        world.insert_resource(EditorPreferences::default());
        apply_appearance(&mut world);
        apply_prefs(None, &mut world);
        let base = world.resource::<crate::theme::ThemeTokens>().clone();
        let edited = egui::Color32::from_rgb(1, 2, 3);
        world.resource_mut::<crate::theme::ThemeTokens>().signal = edited;
        {
            let mut prefs = world.resource_mut::<EditorPreferences>();
            prefs
                .set(
                    "appearance.color_selection_locked",
                    &PrefValue::Text("#102030".into()),
                )
                .unwrap();
            prefs
                .set("appearance.color_gizmo_hover", &PrefValue::Text("#ffffff".into()))
                .unwrap();
            prefs.set(GIZMO_SIZE_PREF, &PrefValue::Float(150.0)).unwrap();
            prefs.set(GIZMO_OPACITY_PREF, &PrefValue::Float(0.25)).unwrap();
            assert!(
                prefs
                    .set("appearance.color_selection", &PrefValue::Text("orange".into()))
                    .is_err()
            );
            assert!(prefs.set(GIZMO_OPACITY_PREF, &PrefValue::Float(2.0)).is_err());
        }
        apply_prefs(None, &mut world);
        let tokens = world.resource::<crate::theme::ThemeTokens>().clone();
        assert_eq!(tokens.signal, edited, "no theme reload");
        assert_eq!(
            tokens.overlay.selection_locked,
            egui::Color32::from_rgb(16, 32, 48)
        );
        assert_eq!(tokens.overlay.gizmo_hover, egui::Color32::WHITE);
        assert_eq!(tokens.overlay.gizmo_size, 150.0);
        assert_eq!(tokens.overlay.gizmo_opacity, 0.25);
        assert_eq!(tokens.overlay.selection_outline, base.overlay.selection_outline);
        {
            let mut prefs = world.resource_mut::<EditorPreferences>();
            for key in OVERLAY_COLOR_PREFS
                .into_iter()
                .chain([GIZMO_SIZE_PREF, GIZMO_OPACITY_PREF])
            {
                prefs.reset(key).unwrap();
            }
        }
        apply_prefs(None, &mut world);
        let tokens = world.resource::<crate::theme::ThemeTokens>().clone();
        assert_eq!(tokens.overlay, base.overlay, "cleared: the theme's look again");
    }

    /// FU-4 (ADR-7733): Ctrl+Plus / Ctrl+= / Ctrl+Minus step `appearance.ui_scale`, the zoom
    /// reset has its own rebindable binding (Ctrl+Alt+0 built in), egui's own keyboard zoom is
    /// off, and the scale the keys set survives a save and load of the preferences.
    #[test]
    fn session_values_win_until_they_end_and_never_reach_the_file() {
        let dir = regia_test_utils::TempDir::new("session-prefs");
        let mut own = EditorPreferences::default();
        own.set("appearance.ui_scale", &PrefValue::Float(1.25))
            .expect("scale");
        let file = own.to_text();
        std::fs::write(dir.path().join("editor_prefs.ron"), &file).expect("write");
        let on_disk = || std::fs::read_to_string(dir.path().join("editor_prefs.ron")).expect("read");
        let scale = |world: &World| world.resource::<EditorPreferences>().float("appearance.ui_scale");

        // Asked for before the file is read, as a call before the first frame does.
        let mut world = World::new();
        world.insert_resource(EditorConfigPaths::at(dir.path()));
        set_session_prefs(&mut world, &[("appearance.ui_scale", PrefValue::Float(1.5))]);
        load_prefs(&mut world);
        assert_eq!(scale(&world), 1.5);
        assert!(!persist_prefs(&mut world), "nothing of the user's changed");
        assert_eq!(on_disk(), file);

        // What the user changes meanwhile is stored, and shows when the session values end.
        world
            .resource_mut::<EditorPreferences>()
            .set("appearance.ui_scale", &PrefValue::Float(2.0))
            .expect("scale");
        assert_eq!(scale(&world), 1.5);
        assert!(persist_prefs(&mut world));
        let (read, _) = EditorPreferences::from_text(&on_disk()).expect("reads back");
        assert_eq!(read.float("appearance.ui_scale"), 2.0);
        set_session_prefs(&mut world, &[]);
        assert_eq!(scale(&world), 2.0);
        assert!(!persist_prefs(&mut world));
    }

    #[test]
    fn unknown_or_wrong_session_values_are_ignored() {
        let mut world = World::new();
        set_session_prefs(
            &mut world,
            &[
                ("no.such.key", PrefValue::Bool(true)),
                ("appearance.ui_scale", PrefValue::Text("big".into())),
            ],
        );
        let prefs = world.resource::<EditorPreferences>();
        assert!(prefs.is_default("appearance.ui_scale"));
        assert_eq!(prefs.generation(), 0);
    }

    #[test]
    fn zoom_keys_change_the_saved_ui_scale_and_reset_has_its_own_binding() {
        use egui::{Key, Modifiers};
        let ctx = egui::Context::default();
        let mut world = World::new();
        world.insert_resource(EditorPreferences::default());
        let key = |key: Key, modifiers: Modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let frame = |world: &mut World, events: Vec<egui::Event>| {
            apply_prefs(Some(&ctx), world);
            let raw = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 300.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                let _ = crate::command_palette::show(ui.ctx(), world, false);
            });
            out.textures_delta.clear();
            apply_prefs(Some(&ctx), world);
        };
        let scale = |world: &World| world.resource::<EditorPreferences>().float("appearance.ui_scale");
        frame(&mut world, vec![]);
        assert!(
            !ctx.options(|o| o.zoom_with_keyboard),
            "egui's keyboard zoom is off"
        );
        frame(&mut world, vec![key(Key::Plus, Modifiers::COMMAND)]);
        frame(&mut world, vec![key(Key::Equals, Modifiers::COMMAND)]);
        assert_eq!(scale(&world), 1.2, "two zoom-in presses");
        frame(&mut world, vec![key(Key::Minus, Modifiers::COMMAND)]);
        assert_eq!(scale(&world), 1.1);
        frame(&mut world, vec![key(Key::Num0, Modifiers::COMMAND)]);
        assert_eq!(scale(&world), 1.1, "Ctrl+0 is not the zoom reset");
        frame(&mut world, vec![]);
        assert!(
            (ctx.zoom_factor() - 1.1).abs() < 1e-6,
            "applied: {}",
            ctx.zoom_factor()
        );
        // Saved and read back.
        let text = world.resource::<EditorPreferences>().to_text();
        let (read, unknown) = EditorPreferences::from_text(&text).expect("read back");
        assert!(unknown.is_empty());
        assert_eq!(read.float("appearance.ui_scale"), 1.1, "{text}");
        assert!(text.contains("1.1"), "{text}");
        // The reset's built-in binding, then a user binding that replaces it.
        frame(
            &mut world,
            vec![key(Key::Num0, Modifiers::COMMAND | Modifiers::ALT)],
        );
        assert_eq!(scale(&world), 1.0, "Ctrl+Alt+0 resets");
        frame(&mut world, vec![key(Key::Plus, Modifiers::COMMAND)]);
        let chord = crate::command_palette::KeyChord::parse("Ctrl+Shift+0").expect("chord");
        world
            .get_resource_or_insert_with(crate::command_palette::CommandKeymap::default)
            .bind("view.reset_zoom", chord)
            .expect("bind");
        frame(
            &mut world,
            vec![key(Key::Num0, Modifiers::COMMAND | Modifiers::ALT)],
        );
        assert_eq!(
            scale(&world),
            1.1,
            "the rebound reset no longer answers Ctrl+Alt+0"
        );
        frame(
            &mut world,
            vec![key(Key::Num0, Modifiers::COMMAND | Modifiers::SHIFT)],
        );
        assert_eq!(scale(&world), 1.0, "the user's binding resets");
        // Clamped to the preference's range.
        for _ in 0..40 {
            zoom_ui_scale(&mut world, ZoomStep::In);
        }
        assert_eq!(scale(&world), 3.0);
    }

    /// ADR-8589: the windowed editor must not reset egui's zoom to the window's scale factor every
    /// frame (that makes `appearance.ui_scale` change nothing on screen). Driving passes the way
    /// the runner does ([`frame_screen`] then `run_ui`), a fixed label at 200 % covers twice the
    /// physical pixels it covers at 100 %, on a 1x and a 1.5x display, and the egui screen still
    /// covers the whole surface.
    #[test]
    fn ui_scale_200_doubles_a_label_on_screen_at_every_native_scale() {
        const SURFACE: [u32; 2] = [1600, 1000];
        let measure = |native: f32, scale: f64| -> (egui::Vec2, f32, egui::Vec2) {
            let ctx = egui::Context::default();
            let mut world = World::new();
            world.insert_resource(EditorPreferences::default());
            world
                .resource_mut::<EditorPreferences>()
                .set("appearance.ui_scale", &PrefValue::Float(scale))
                .unwrap();
            let mut label = egui::Rect::NOTHING;
            let mut ppp = 0.0;
            let mut screen = egui::Vec2::ZERO;
            // A few passes: a zoom set by the preference takes effect at the next pass.
            for _ in 0..4 {
                apply_prefs(Some(&ctx), &mut world);
                let mut raw = egui::RawInput::default();
                frame_screen(&ctx, &mut raw, native, SURFACE);
                let mut out = ctx.run_ui(raw, |ui| {
                    label = ui.label("UI scale probe: Fixed label").rect;
                });
                out.textures_delta.clear();
                ppp = out.pixels_per_point;
                screen = ctx.content_rect().size() * ppp;
            }
            (label.size() * ppp, ppp, screen)
        };
        for native in [1.0_f32, 1.5] {
            let (at_100, ppp_100, screen_100) = measure(native, 1.0);
            let (at_200, ppp_200, screen_200) = measure(native, 2.0);
            let ratio = at_200 / at_100;
            assert!(
                (ratio.x - 2.0).abs() < 0.05 && (ratio.y - 2.0).abs() < 0.05,
                "native {native}: the label covers {at_100:?} px at 100 % and {at_200:?} px at 200 % \
                 (pixels per point {ppp_100} and {ppp_200})"
            );
            assert!(
                (ppp_200 - 2.0 * native).abs() < 1e-4,
                "native {native}: {ppp_200}"
            );
            for screen in [screen_100, screen_200] {
                assert!(
                    (screen.x - SURFACE[0] as f32).abs() < 1.0 && (screen.y - SURFACE[1] as f32).abs() < 1.0,
                    "native {native}: egui's screen covers {screen:?} px of the {SURFACE:?} surface"
                );
            }
        }
    }

    #[test]
    fn registry_keys_are_unique_and_defaults_fit_their_kind() {
        let mut seen = std::collections::HashSet::new();
        for def in PREFS {
            assert!(seen.insert(def.key), "duplicate {}", def.key);
            assert_eq!(
                def.check(&def.default.value()),
                Ok(def.default.value()),
                "{}",
                def.key
            );
            assert!(def.key.contains('.'), "{} is not dotted", def.key);
        }
    }

    #[test]
    fn defaults_match_the_editor_before_preferences() {
        let camera = crate::viewport::EditorCamera::default();
        let viewport = crate::viewport::ViewportSettings::default();
        let prefs = EditorPreferences::default();
        assert_eq!(prefs.float("camera.fly_speed") as f32, camera.speed);
        assert_eq!(prefs.float("camera.field_of_view") as f32, camera.fov_deg);
        assert_eq!(prefs.bool("viewport.grid"), viewport.grid);
        assert_eq!(prefs.bool("viewport.realtime"), viewport.realtime);
        assert_eq!(
            autosave_interval(&prefs),
            Some(crate::autosave::AUTOSAVE_INTERVAL)
        );
        assert_eq!(prefs.text("appearance.theme"), "default");
        assert_eq!(prefs.float("appearance.ui_scale"), 1.0);
    }

    fn env_map<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| std::ffi::OsString::from(v))
        }
    }

    /// Spec 125 § 6.3 (ADR-10187): the editor and `regia setup` resolve one folder; the editor's
    /// functions are the shared resolver, so `editor_prefs.ron` stays where it was.
    #[test]
    fn user_config_dir_is_the_shared_resolver() {
        assert_eq!(
            user_config_dir(),
            regia_core::user_config::resolve_user_config_dir()
        );
        let env = env_map(&[("XDG_CONFIG_HOME", "/home/dev/.xdg"), ("HOME", "/home/dev")]);
        let shared = regia_core::user_config::resolve_user_config_dir_from(
            env_map(&[("XDG_CONFIG_HOME", "/home/dev/.xdg"), ("HOME", "/home/dev")]),
            false,
        );
        assert_eq!(user_config_dir_from(env, false), shared);
        assert_eq!(shared, Ok(PathBuf::from("/home/dev/.xdg/regia")));
    }

    /// With no settings directory the preferences and the keymap stay in the session: the stores say
    /// why, and a change writes no file (ADR-16830).
    #[test]
    fn without_a_settings_folder_nothing_is_saved_and_the_stores_say_why() {
        let refused = user_config_dir_from(|_| None, cfg!(windows));
        assert_eq!(refused, Err(UserConfigError::Unresolved));
        let paths = EditorConfigPaths::from_resolved(refused);
        assert_eq!(
            (paths.prefs_file(), paths.keymap_file(), paths.user_layout_file()),
            (None, None, None)
        );
        let mut world = World::new();
        world.insert_resource(paths);
        load_prefs(&mut world);
        crate::editor_keymap::load_keymap(&mut world);
        world
            .resource_mut::<EditorPreferences>()
            .set("appearance.ui_scale", &PrefValue::Float(1.5))
            .expect("scale");
        assert!(!persist_prefs(&mut world), "nothing to write to");
        for reason in [
            world.resource::<PrefsStore>().read_only.clone(),
            world
                .resource::<crate::editor_keymap::KeymapStore>()
                .read_only
                .clone(),
        ] {
            let reason = reason.expect("a reason");
            assert!(reason.starts_with("config_dir_unresolved: "), "{reason}");
        }
    }

    #[test]
    fn user_config_dir_keeps_the_stripped_env_fallbacks_elsewhere() {
        // A stripped-environment launch that sets only APPDATA (some CI/headless harnesses do)
        // keeps the pre-ADR-4825 location instead of silently falling through to the temp
        // directory, where prefs would be ephemeral.
        let env = env_map(&[("APPDATA", "/odd/appdata")]);
        assert_eq!(
            user_config_dir_from(env, false),
            Ok(PathBuf::from("/odd/appdata/regia"))
        );
        let env = env_map(&[("USERPROFILE", "/odd/userprofile")]);
        assert_eq!(
            user_config_dir_from(env, false),
            Ok(PathBuf::from("/odd/userprofile/regia"))
        );
        // HOME still beats both fallbacks.
        let env = env_map(&[("HOME", "/home/dev"), ("APPDATA", "/odd/appdata")]);
        assert_eq!(
            user_config_dir_from(env, false),
            Ok(PathBuf::from("/home/dev/.config/regia"))
        );
    }

    #[test]
    fn user_config_dir_prefers_appdata_over_home_on_windows() {
        // Git Bash / MSYS set HOME (and sometimes XDG_CONFIG_HOME) for child processes; the
        // Windows editor must still use APPDATA so a Explorer/cmd-launched instance reads the
        // same files.
        let env = env_map(&[
            ("APPDATA", r"C:\Users\dev\AppData\Roaming"),
            ("HOME", r"C:\Users\dev"),
            ("XDG_CONFIG_HOME", r"C:\Users\dev\.config"),
        ]);
        assert_eq!(
            user_config_dir_from(env, true),
            Ok(PathBuf::from(r"C:\Users\dev\AppData\Roaming").join("regia"))
        );
        // No APPDATA: fall back to USERPROFILE, never to HOME.
        let env = env_map(&[("HOME", r"C:\Users\dev"), ("USERPROFILE", r"C:\Users\dev")]);
        assert_eq!(
            user_config_dir_from(env, true),
            Ok(PathBuf::from(r"C:\Users\dev").join("regia"))
        );
    }

    #[test]
    fn user_config_dir_keeps_the_xdg_order_elsewhere() {
        let env = env_map(&[
            ("XDG_CONFIG_HOME", "/home/dev/.xdg"),
            ("HOME", "/home/dev"),
            ("APPDATA", "/odd/appdata"),
        ]);
        assert_eq!(
            user_config_dir_from(env, false),
            Ok(PathBuf::from("/home/dev/.xdg/regia"))
        );
        let env = env_map(&[("HOME", "/home/dev"), ("APPDATA", "/odd/appdata")]);
        assert_eq!(
            user_config_dir_from(env, false),
            Ok(PathBuf::from("/home/dev/.config/regia"))
        );
        // The explicit override wins everywhere.
        let env = env_map(&[
            ("REGIA_EDITOR_CONFIG_DIR", "/override"),
            ("XDG_CONFIG_HOME", "/home/dev/.xdg"),
        ]);
        assert_eq!(user_config_dir_from(env, false), Ok(PathBuf::from("/override")));
    }

    /// An empty variable counts as unset: `XDG_CONFIG_HOME=` must not resolve to the relative
    /// `regia`, which would move the prefs with the working directory.
    #[test]
    fn user_config_dir_skips_empty_variables() {
        let env = env_map(&[
            ("REGIA_EDITOR_CONFIG_DIR", ""),
            ("XDG_CONFIG_HOME", ""),
            ("HOME", "/home/dev"),
        ]);
        assert_eq!(
            user_config_dir_from(env, false),
            Ok(PathBuf::from("/home/dev/.config/regia"))
        );
        let env = env_map(&[("APPDATA", ""), ("USERPROFILE", "C:/Users/dev")]);
        assert_eq!(
            user_config_dir_from(env, true),
            Ok(PathBuf::from("C:/Users/dev").join("regia"))
        );
    }

    #[test]
    fn category_reset_returns_only_that_category() {
        let mut prefs = EditorPreferences::default();
        prefs
            .set("appearance.ui_scale", &PrefValue::Float(1.5))
            .expect("scale");
        prefs
            .set("camera.fly_speed", &PrefValue::Float(20.0))
            .expect("fly");
        let g = prefs.generation();
        assert_eq!(
            prefs.reset_category("appearance").expect("known"),
            ["appearance.ui_scale"]
        );
        assert!(prefs.generation() > g);
        assert!(prefs.is_default("appearance.ui_scale"));
        assert!(
            !prefs.is_default("camera.fly_speed"),
            "other categories keep their values"
        );
        assert_eq!(
            prefs.reset_category("Appearance").expect("again"),
            Vec::<&str>::new()
        );
        assert_eq!(
            prefs.reset_category("nope").expect_err("unknown").code(),
            "unknown_category"
        );
        assert!(categories().contains(&"Camera"));
    }

    #[test]
    fn import_merges_or_replaces_and_keeps_owner_only_keys() {
        use crate::editor_keymap::ImportMode;
        let mut current = EditorPreferences::default();
        current
            .set("camera.fly_speed", &PrefValue::Float(20.0))
            .expect("fly");
        let mut other = EditorPreferences::default();
        other
            .set("appearance.ui_scale", &PrefValue::Float(1.25))
            .expect("scale");
        other
            .set("code.editor_command", &PrefValue::Text("evil {file}".into()))
            .expect("owner");
        let text = other.to_text();
        let merged = current.import(&text, ImportMode::Merge, false).expect("merge");
        assert_eq!(merged.prefs.float("appearance.ui_scale"), 1.25);
        assert_eq!(
            merged.prefs.float("camera.fly_speed"),
            20.0,
            "merge keeps current values"
        );
        assert_eq!(merged.skipped, ["code.editor_command"]);
        assert!(merged.prefs.is_default("code.editor_command"));
        assert!(merged.prefs.generation() > current.generation());
        let replaced = current.import(&text, ImportMode::Replace, true).expect("replace");
        assert!(
            replaced.prefs.is_default("camera.fly_speed"),
            "replace drops current values"
        );
        assert_eq!(replaced.prefs.text("code.editor_command"), "evil {file}");
        assert!(replaced.skipped.is_empty());
        // Export then import round-trips.
        let back = EditorPreferences::default()
            .import(&replaced.prefs.to_text(), ImportMode::Replace, true)
            .expect("round trip");
        assert_eq!(back.prefs.to_text(), replaced.prefs.to_text());
        assert_eq!(
            current
                .import("not ron", ImportMode::Merge, false)
                .expect_err("parse")
                .code(),
            "prefs_parse"
        );
    }

    /// CMD-07 (ADR-13317): every setting is basic or advanced, both tiers hold settings, the
    /// window's default list hides the advanced ones and shows them with the toggle, and search
    /// finds both tiers with the toggle off.
    #[test]
    fn prefs_are_tiered_and_search_finds_both_tiers() {
        let basic: Vec<_> = PREFS.iter().filter(|d| d.tier == PrefTier::Basic).collect();
        let advanced: Vec<_> = PREFS.iter().filter(|d| d.tier == PrefTier::Advanced).collect();
        assert_eq!(basic.len() + advanced.len(), PREFS.len(), "every pref has a tier");
        assert!(
            !basic.is_empty() && !advanced.is_empty(),
            "both tiers hold settings"
        );
        let default_list = EditorPreferences::listed("", false);
        assert_eq!(
            default_list.len(),
            basic.len(),
            "the default list is the basic set"
        );
        assert!(default_list.iter().all(|d| d.tier == PrefTier::Basic));
        assert_eq!(
            EditorPreferences::listed("", true).len(),
            PREFS.len(),
            "the toggle shows all"
        );
        for def in PREFS {
            let found = EditorPreferences::listed(def.key, false);
            assert!(
                found.iter().any(|d| d.key == def.key),
                "search finds the {} setting {}",
                def.tier.name(),
                def.key
            );
        }
        let by_word = EditorPreferences::listed("advanced", false);
        assert!(
            by_word.iter().any(|d| d.tier == PrefTier::Advanced),
            "the tier name is searchable"
        );
    }
}
