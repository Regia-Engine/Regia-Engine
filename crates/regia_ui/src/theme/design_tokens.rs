// SPDX-License-Identifier: MPL-2.0
//! Shared three-tier design token model and WCAG 2.x contrast gate (ADR-15346).
//!
//! One `.tokens.ron` file represents a complete theme with:
//!
//! 1. **Primitives** (`primitives`): raw palette colors, radii, spacing steps, type sizes, widths,
//!    motion durations and font names.
//! 2. **Semantic aliases** (`semantic`): named roles (`surface.panel`, `text.primary`,
//!    `accent.signal`, `status.danger`, `radius.control`, `type.body`, ...) that reference
//!    primitives or other semantic tokens with `@key` or color expressions (`lighten`, `darken`,
//!    `alpha`, `mix`).
//! 3. **Per-mode overrides** (`modes`): mode tables such as `"dark"`, `"light"`, `"high-contrast"`
//!    and `"amoled"` that override primitives or semantic roles without duplicating the whole tree.
//! 4. **Contrast pairs** (`contrast_pairs`): text/background and icon/background semantic pairs
//!    gated in every mode against WCAG 2.x AA (`4.5:1` for normal text, `3.0:1` for large text and
//!    icons) or AAA (`7.0:1` / `4.5:1` / `3.0:1`).
//!
//! Both the editor brand themes and the UI designer's game-UI themes use this token model:
//! [`DesignTokenFile::builtin_ui`] loads the bundled game-UI token set,
//! [`DesignTokenFile::from_ui_theme_set`] projects any [`ThemeSet`] into the same model, and
//! [`DesignTokenFile::to_ui_theme_file`] materializes any mode back into a [`ThemeFile`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::color::{UiColor, linear_to_srgb8};
use crate::theme_color_ops::to_hex;
use crate::theme_file::{Density, Scheme, ThemeFile, ThemeSet, TokenValue};
use crate::theme_lint::{contrast_pairs as ui_contrast_pairs, pair_ratio};
use crate::theme_tokens::{Easing, Expr, ResolveError, TokenTable, Value};

/// Current format version of a `.tokens.ron` design token file (ADR-15346).
pub const DESIGN_TOKENS_FORMAT_VERSION: u32 = 1;

/// File name suffix for standalone design token files.
pub const DESIGN_TOKENS_SUFFIX: &str = ".tokens.ron";

/// Maximum bytes read from a single `.tokens.ron` file on disk (2 MiB).
pub const MAX_DESIGN_TOKEN_BYTES: u64 = 2 << 20;

/// WCAG 2.x AA minimum contrast ratio for normal body text (SC 1.4.3).
pub const WCAG_AA_NORMAL_TEXT: f32 = 4.5;

/// WCAG 2.x AA minimum contrast ratio for large text (18 pt / 14 pt bold, SC 1.4.3).
pub const WCAG_AA_LARGE_TEXT: f32 = 3.0;

/// WCAG 2.x AA minimum contrast ratio for icons, control boundaries and graphical marks (SC 1.4.11).
pub const WCAG_AA_ICON: f32 = 3.0;

/// WCAG 2.x AAA minimum contrast ratio for normal body text (SC 1.4.6).
pub const WCAG_AAA_NORMAL_TEXT: f32 = 7.0;

/// WCAG 2.x AAA minimum contrast ratio for large text (SC 1.4.6).
pub const WCAG_AAA_LARGE_TEXT: f32 = 4.5;

/// Bundled game-UI design token source (`crates/regia_ui/assets/themes/regia-ui.tokens.ron`).
pub const BUILTIN_UI_TOKENS_RON: &str = include_str!("../../assets/themes/regia-ui.tokens.ron");

/// Which tier of a [`DesignTokenFile`] supplied the active expression for a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenTier {
    /// Tier 1: raw primitive value in `primitives`.
    Primitive,
    /// Tier 2: semantic alias or role in `semantic`.
    Semantic,
    /// Tier 3: per-mode override in `modes[mode]`.
    ModeOverride,
}

impl TokenTier {
    /// Stable wire name (`primitive`, `semantic`, `mode_override`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Primitive => "primitive",
            Self::Semantic => "semantic",
            Self::ModeOverride => "mode_override",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "primitive" => Some(Self::Primitive),
            "semantic" => Some(Self::Semantic),
            "mode_override" => Some(Self::ModeOverride),
            _ => None,
        }
    }
}

/// The WCAG 2.x contrast target level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContrastLevel {
    /// WCAG 2.x AA: 4.5:1 normal text, 3:1 large text and icons.
    #[default]
    Aa,
    /// WCAG 2.x AAA: 7:1 normal text, 4.5:1 large text, 3:1 icons.
    Aaa,
}

impl ContrastLevel {
    /// Stable wire name (`aa` or `aaa`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Aa => "aa",
            Self::Aaa => "aaa",
        }
    }

    /// Parses `"aa"` or `"aaa"`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "aa" => Some(Self::Aa),
            "aaa" => Some(Self::Aaa),
            _ => None,
        }
    }
}

/// Visual role of a semantic contrast pair, which determines its WCAG 2.x threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContrastRole {
    /// Regular body or UI label text: 4.5:1 (AA) / 7.0:1 (AAA).
    NormalText,
    /// Large text (18 pt or 14 pt bold): 3.0:1 (AA) / 4.5:1 (AAA).
    LargeText,
    /// Icons, control borders, focus rings and graphical marks: 3.0:1 (AA and AAA).
    Icon,
}

impl ContrastRole {
    /// Stable wire name (`normal_text`, `large_text`, `icon`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NormalText => "normal_text",
            Self::LargeText => "large_text",
            Self::Icon => "icon",
        }
    }

    /// Minimum WCAG 2.x contrast ratio for this role at `level`.
    #[must_use]
    pub const fn required_ratio(self, level: ContrastLevel) -> f32 {
        match (self, level) {
            (Self::NormalText, ContrastLevel::Aa) => WCAG_AA_NORMAL_TEXT,
            (Self::NormalText, ContrastLevel::Aaa) => WCAG_AAA_NORMAL_TEXT,
            (Self::LargeText, ContrastLevel::Aa) => WCAG_AA_LARGE_TEXT,
            (Self::LargeText, ContrastLevel::Aaa) => WCAG_AAA_LARGE_TEXT,
            (Self::Icon, ContrastLevel::Aa | ContrastLevel::Aaa) => WCAG_AA_ICON,
        }
    }
}

/// One semantic foreground/background pair checked by the WCAG 2.x contrast gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticContrastPair {
    /// Semantic token key of the foreground color (text, icon, border or focus ring).
    pub foreground: String,
    /// Semantic token key of the background surface color.
    pub background: String,
    /// Contrast role determining the required ratio (4.5:1 vs 3:1).
    pub role: ContrastRole,
    /// Human-readable pair description (e.g. `"text on panel"`).
    pub label: String,
    /// Mode restriction; empty means the pair is checked in every mode of the theme.
    #[serde(default)]
    pub modes: Vec<String>,
}

impl SemanticContrastPair {
    /// Whether this pair applies to `mode`.
    #[must_use]
    pub fn applies_to_mode(&self, mode: &str) -> bool {
        self.modes.is_empty() || self.modes.iter().any(|m| m == mode)
    }
}

fn default_mode_name() -> String {
    "dark".to_owned()
}

fn default_format_version() -> u32 {
    DESIGN_TOKENS_FORMAT_VERSION
}

/// A single RON design token file: primitive tokens, semantic aliases, per-mode overrides and
/// contrast pairs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesignTokenFile {
    /// File format version (`1`).
    #[serde(default = "default_format_version")]
    pub format_version: u32,
    /// Stable theme name (e.g. `"regia-brand"`, `"regia-ui"`).
    pub name: String,
    /// Mode used when no mode is explicitly requested.
    #[serde(default = "default_mode_name")]
    pub default_mode: String,
    /// Tier 1: raw primitive values (colors, radii, spacing, type sizes, widths, fonts).
    #[serde(default)]
    pub primitives: BTreeMap<String, TokenValue>,
    /// Tier 2: semantic aliases referencing primitives or other semantic tokens.
    #[serde(default)]
    pub semantic: BTreeMap<String, TokenValue>,
    /// Tier 3: per-mode token overrides keyed by mode name (`dark`, `light`, `high-contrast`, ...).
    #[serde(default)]
    pub modes: BTreeMap<String, BTreeMap<String, TokenValue>>,
    /// Semantic foreground/background pairs gated by the WCAG 2.x contrast check.
    #[serde(default)]
    pub contrast_pairs: Vec<SemanticContrastPair>,
}

/// Errors returned when parsing, loading or resolving a [`DesignTokenFile`].
#[derive(Debug, Clone, PartialEq)]
pub enum DesignTokenError {
    /// RON syntax or token expression error.
    Parse(String),
    /// The file carries a newer `format_version` than this build reads.
    UnsupportedVersion {
        /// Version found in the file.
        found: u32,
        /// Highest version this build reads.
        supported: u32,
    },
    /// The requested mode is not declared by the theme.
    UnknownMode {
        /// Theme name.
        theme: String,
        /// Requested mode name.
        mode: String,
        /// Available modes declared in the file.
        available: Vec<String>,
    },
    /// The requested token key does not exist in the resolved mode.
    UnknownToken {
        /// Theme name.
        theme: String,
        /// Mode name.
        mode: String,
        /// Missing token key.
        key: String,
    },
    /// Alias or expression resolution failed (missing reference, cycle or wrong argument type).
    Resolve {
        /// Theme name.
        theme: String,
        /// Mode name.
        mode: String,
        /// Underlying resolver error.
        error: ResolveError,
    },
    /// File system read error.
    Io(String),
}

impl fmt::Display for DesignTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(msg) => write!(f, "design tokens parse error: {msg}"),
            Self::UnsupportedVersion { found, supported } => write!(
                f,
                "design tokens format_version {found} is newer than supported {supported}"
            ),
            Self::UnknownMode {
                theme,
                mode,
                available,
            } => write!(
                f,
                "theme `{theme}` has no mode `{mode}` (modes: {})",
                available.join(", ")
            ),
            Self::UnknownToken { theme, mode, key } => {
                write!(f, "theme `{theme}` mode `{mode}` has no token `{key}`")
            }
            Self::Resolve { theme, mode, error } => {
                write!(
                    f,
                    "theme `{theme}` mode `{mode}`: {}",
                    format_resolve_error(error)
                )
            }
            Self::Io(msg) => write!(f, "design tokens I/O error: {msg}"),
        }
    }
}

impl std::error::Error for DesignTokenError {}

fn format_resolve_error(error: &ResolveError) -> String {
    match error {
        ResolveError::Unknown { key, reference } => {
            format!("token `{key}` references unknown token `@{reference}`")
        }
        ResolveError::Cycle { chain } => {
            format!("reference cycle: {}", chain.join(" -> "))
        }
        ResolveError::Type { key, expected, found } => {
            format!("token `{key}` expected {expected}, found {found}")
        }
    }
}

/// One resolved token in a [`ResolvedMode`], retaining its tier, authored expression and alias chain.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedDesignToken {
    /// Token key (e.g. `"surface.panel"`).
    pub key: String,
    /// Tier that supplied the winning authored expression.
    pub tier: TokenTier,
    /// Authored expression text (e.g. `"@palette.graphite.850"` or `"2"`).
    pub raw: String,
    /// Chain of `@ref` aliases followed from this key to its terminal expression.
    pub alias_chain: Vec<String>,
    /// Final resolved value.
    pub value: Value,
    /// Canonical string representation (`#rrggbb[aa]`, number, `80ms`, text).
    pub formatted: String,
}

/// Every token of one [`DesignTokenFile`] resolved for one mode.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedMode {
    /// Theme name.
    pub theme: String,
    /// Resolved mode name.
    pub mode: String,
    /// Resolved tokens by key.
    pub tokens: BTreeMap<String, ResolvedDesignToken>,
}

impl ResolvedMode {
    /// Looks up one resolved token by key.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&ResolvedDesignToken> {
        self.tokens.get(key)
    }

    /// Resolved color value for `key`.
    #[must_use]
    pub fn color(&self, key: &str) -> Option<UiColor> {
        self.tokens.get(key).and_then(|t| t.value.as_color())
    }

    /// Resolved color as unmultiplied 8-bit sRGB `[r, g, b, a]`.
    #[must_use]
    pub fn srgb8(&self, key: &str) -> Option<[u8; 4]> {
        let c = self.color(key)?;
        Some([
            linear_to_srgb8(c.0[0]),
            linear_to_srgb8(c.0[1]),
            linear_to_srgb8(c.0[2]),
            (c.0[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8,
        ])
    }

    /// Resolved numeric value for `key`.
    #[must_use]
    pub fn number(&self, key: &str) -> Option<f32> {
        self.tokens.get(key).and_then(|t| t.value.as_number())
    }

    /// Resolved text value for `key`.
    #[must_use]
    pub fn text(&self, key: &str) -> Option<&str> {
        self.tokens.get(key).and_then(|t| t.value.as_text())
    }

    /// Resolved boolean flag (`1` / `"true"` = true, `0` / `"false"` = false).
    #[must_use]
    pub fn bool_flag(&self, key: &str) -> Option<bool> {
        let token = self.tokens.get(key)?;
        match &token.value {
            Value::Number(n) => Some(*n != 0.0),
            Value::Text(s) => match s.trim() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    /// Evaluates every applicable contrast pair in `pairs` against this resolved mode.
    #[must_use]
    pub fn evaluate_contrast(
        &self,
        pairs: &[SemanticContrastPair],
        level: ContrastLevel,
    ) -> Vec<ContrastCheckRow> {
        let backdrop = self.color("surface.ground").or_else(|| self.color("color.bg"));
        let mut rows = Vec::new();
        for pair in pairs {
            if !pair.applies_to_mode(&self.mode) {
                continue;
            }
            let required = pair.role.required_ratio(level);
            let fg_color = self.color(&pair.foreground);
            let bg_color = self.color(&pair.background);
            match (fg_color, bg_color) {
                (Some(fg), Some(bg)) => {
                    let ratio = pair_ratio(fg, bg, backdrop);
                    rows.push(ContrastCheckRow {
                        theme: self.theme.clone(),
                        mode: self.mode.clone(),
                        label: pair.label.clone(),
                        foreground_token: pair.foreground.clone(),
                        background_token: pair.background.clone(),
                        foreground_hex: to_hex(fg),
                        background_hex: to_hex(bg),
                        role: pair.role,
                        ratio,
                        required,
                        passed: ratio >= required,
                        error: None,
                    });
                }
                (fg, bg) => {
                    let missing = match (fg.is_some(), bg.is_some()) {
                        (false, false) => format!(
                            "tokens `{}` and `{}` are missing or not colors",
                            pair.foreground, pair.background
                        ),
                        (false, true) => {
                            format!("foreground token `{}` is missing or not a color", pair.foreground)
                        }
                        (true, false) => {
                            format!("background token `{}` is missing or not a color", pair.background)
                        }
                        (true, true) => String::new(),
                    };
                    rows.push(ContrastCheckRow {
                        theme: self.theme.clone(),
                        mode: self.mode.clone(),
                        label: pair.label.clone(),
                        foreground_token: pair.foreground.clone(),
                        background_token: pair.background.clone(),
                        foreground_hex: fg.map(to_hex).unwrap_or_default(),
                        background_hex: bg.map(to_hex).unwrap_or_default(),
                        role: pair.role,
                        ratio: 0.0,
                        required,
                        passed: false,
                        error: Some(missing),
                    });
                }
            }
        }
        rows
    }
}

/// One measured semantic contrast pair row produced by the WCAG 2.x contrast gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContrastCheckRow {
    /// Theme name.
    pub theme: String,
    /// Mode name.
    pub mode: String,
    /// Human-readable label of the pair.
    pub label: String,
    /// Semantic foreground token key.
    pub foreground_token: String,
    /// Semantic background token key.
    pub background_token: String,
    /// Resolved foreground hex string.
    pub foreground_hex: String,
    /// Resolved background hex string.
    pub background_hex: String,
    /// Visual role determining the required contrast ratio.
    pub role: ContrastRole,
    /// Computed WCAG 2.x contrast ratio (`1.0..=21.0`).
    pub ratio: f32,
    /// Required minimum contrast ratio (`4.5` or `3.0` for AA; `7.0`, `4.5`, or `3.0` for AAA).
    pub required: f32,
    /// Whether `ratio >= required` with no resolution error.
    pub passed: bool,
    /// Present when one of the pair's tokens was missing or not a color.
    pub error: Option<String>,
}

/// Summary report of evaluating the contrast gate over one or more modes of a theme.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContrastReport {
    /// Theme name.
    pub theme: String,
    /// Target level (`aa` or `aaa`).
    pub level: ContrastLevel,
    /// Modes checked, sorted.
    pub modes: Vec<String>,
    /// All measured rows.
    pub rows: Vec<ContrastCheckRow>,
    /// True when every row passed and at least one mode was checked.
    pub passed: bool,
    /// Total rows checked.
    pub total: usize,
    /// Passing row count.
    pub passing: usize,
    /// Failing row count.
    pub failing: usize,
}

impl ContrastReport {
    /// Builds a report from a list of rows.
    #[must_use]
    pub fn from_rows(
        theme: impl Into<String>,
        level: ContrastLevel,
        modes: Vec<String>,
        rows: Vec<ContrastCheckRow>,
    ) -> Self {
        let total = rows.len();
        let passing = rows.iter().filter(|r| r.passed).count();
        let failing = total - passing;
        let passed = failing == 0 && !modes.is_empty();
        Self {
            theme: theme.into(),
            level,
            modes,
            rows,
            passed,
            total,
            passing,
            failing,
        }
    }

    /// Iterator over all failing rows.
    pub fn failures(&self) -> impl Iterator<Item = &ContrastCheckRow> {
        self.rows.iter().filter(|r| !r.passed)
    }
}

/// Formats a [`TokenValue`] into its authored expression string.
#[must_use]
pub fn format_token_value(value: &TokenValue) -> String {
    match value {
        TokenValue::Number(n) => format_number(*n),
        TokenValue::Text(t) => t.clone(),
    }
}

/// Formats a resolved [`Value`] into canonical display text.
#[must_use]
pub fn format_resolved_value(value: &Value) -> String {
    match value {
        Value::Color(c) => to_hex(*c),
        Value::Number(n) => format_number(*n),
        Value::Duration(d) => format!("{}ms", (d * 1000.0).round() as i64),
        Value::Easing(Easing::Linear) => "linear".to_owned(),
        Value::Easing(Easing::CubicBezier([x1, y1, x2, y2])) => {
            format!("cubic-bezier({x1}, {y1}, {x2}, {y2})")
        }
        Value::Text(t) => t.clone(),
    }
}

fn format_number(n: f32) -> String {
    if (n.fract()).abs() < 1e-6 {
        format!("{}", n.round() as i64)
    } else {
        format!("{n}")
    }
}

/// Walks direct `@alias` links starting at `key` to build the resolution chain.
fn trace_alias_chain(key: &str, table: &TokenTable) -> Vec<String> {
    let mut chain = vec![key.to_owned()];
    let mut current = key;
    let mut seen = BTreeSet::new();
    seen.insert(current.to_owned());
    while let Some(Expr::Ref(next)) = table.get(current) {
        if !seen.insert(next.clone()) {
            break;
        }
        chain.push(next.clone());
        current = next.as_str();
    }
    chain
}

impl DesignTokenFile {
    /// Parses a `.tokens.ron` text string.
    ///
    /// # Errors
    /// [`DesignTokenError::Parse`] or [`DesignTokenError::UnsupportedVersion`].
    pub fn from_ron_str(text: &str) -> Result<Self, DesignTokenError> {
        let file: Self = ron::from_str(text).map_err(|e| DesignTokenError::Parse(e.to_string()))?;
        if file.format_version > DESIGN_TOKENS_FORMAT_VERSION {
            return Err(DesignTokenError::UnsupportedVersion {
                found: file.format_version,
                supported: DESIGN_TOKENS_FORMAT_VERSION,
            });
        }
        if file.name.trim().is_empty() {
            return Err(DesignTokenError::Parse(
                "theme `name` must not be empty".to_owned(),
            ));
        }
        Ok(file)
    }

    /// Reads and parses a `.tokens.ron` file from disk (capped at [`MAX_DESIGN_TOKEN_BYTES`]).
    ///
    /// # Errors
    /// [`DesignTokenError::Io`], [`DesignTokenError::Parse`] or
    /// [`DesignTokenError::UnsupportedVersion`].
    pub fn load_file(path: &Path) -> Result<Self, DesignTokenError> {
        let meta = std::fs::metadata(path)
            .map_err(|e| DesignTokenError::Io(format!("cannot stat {}: {e}", path.display())))?;
        if meta.len() > MAX_DESIGN_TOKEN_BYTES {
            return Err(DesignTokenError::Io(format!(
                "{} exceeds {} bytes",
                path.display(),
                MAX_DESIGN_TOKEN_BYTES
            )));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|e| DesignTokenError::Io(format!("cannot read {}: {e}", path.display())))?;
        Self::from_ron_str(&text)
    }

    /// Serializes this file to pretty RON.
    ///
    /// # Errors
    /// [`DesignTokenError::Parse`] if RON serialization fails.
    pub fn to_ron_string(&self) -> Result<String, DesignTokenError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| DesignTokenError::Parse(e.to_string()))
    }

    /// Bundled game-UI design token file (`crates/regia_ui/assets/themes/regia-ui.tokens.ron`).
    #[must_use]
    pub fn builtin_ui() -> &'static Self {
        static BUILTIN: OnceLock<DesignTokenFile> = OnceLock::new();
        BUILTIN.get_or_init(|| {
            Self::from_ron_str(BUILTIN_UI_TOKENS_RON).unwrap_or_else(|e| {
                tracing::error!("built-in regia-ui.tokens.ron failed to parse: {e}");
                Self {
                    format_version: DESIGN_TOKENS_FORMAT_VERSION,
                    name: "regia-ui".to_owned(),
                    default_mode: "dark".to_owned(),
                    primitives: BTreeMap::new(),
                    semantic: BTreeMap::new(),
                    modes: BTreeMap::new(),
                    contrast_pairs: Vec::new(),
                }
            })
        })
    }

    /// Sorted list of mode names declared by this theme.
    #[must_use]
    pub fn mode_names(&self) -> Vec<String> {
        if self.modes.is_empty() {
            vec![self.default_mode.clone()]
        } else {
            self.modes.keys().cloned().collect()
        }
    }

    /// Resolves every token of this theme in `mode` (or `default_mode` when `mode` is `None`).
    ///
    /// # Errors
    /// [`DesignTokenError::UnknownMode`], [`DesignTokenError::Parse`] or
    /// [`DesignTokenError::Resolve`].
    pub fn resolve_mode(&self, mode: Option<&str>) -> Result<ResolvedMode, DesignTokenError> {
        let mode_name = mode.unwrap_or(&self.default_mode);
        let mode_overrides = if self.modes.is_empty() {
            if mode_name != self.default_mode {
                return Err(DesignTokenError::UnknownMode {
                    theme: self.name.clone(),
                    mode: mode_name.to_owned(),
                    available: self.mode_names(),
                });
            }
            None
        } else {
            match self.modes.get(mode_name) {
                Some(overrides) => Some(overrides),
                None => {
                    return Err(DesignTokenError::UnknownMode {
                        theme: self.name.clone(),
                        mode: mode_name.to_owned(),
                        available: self.mode_names(),
                    });
                }
            }
        };

        let mut table = TokenTable::default();
        let mut meta: BTreeMap<String, (TokenTier, String)> = BTreeMap::new();

        let mut insert_layer =
            |layer: &BTreeMap<String, TokenValue>, tier: TokenTier| -> Result<(), DesignTokenError> {
                for (key, value) in layer {
                    let expr = value.parse().map_err(|msg| {
                        DesignTokenError::Parse(format!(
                            "theme `{}` ({}, key `{key}`): {msg}",
                            self.name,
                            tier.name()
                        ))
                    })?;
                    table.insert(key.clone(), expr);
                    meta.insert(key.clone(), (tier, format_token_value(value)));
                }
                Ok(())
            };

        insert_layer(&self.primitives, TokenTier::Primitive)?;
        insert_layer(&self.semantic, TokenTier::Semantic)?;
        if let Some(overrides) = mode_overrides {
            insert_layer(overrides, TokenTier::ModeOverride)?;
        }

        let resolved_values = table.resolve_all().map_err(|error| DesignTokenError::Resolve {
            theme: self.name.clone(),
            mode: mode_name.to_owned(),
            error,
        })?;

        let mut tokens = BTreeMap::new();
        for (key, value) in resolved_values {
            let (tier, raw) = meta
                .get(&key)
                .cloned()
                .unwrap_or((TokenTier::Primitive, String::new()));
            let alias_chain = trace_alias_chain(&key, &table);
            let formatted = format_resolved_value(&value);
            tokens.insert(
                key.clone(),
                ResolvedDesignToken {
                    key,
                    tier,
                    raw,
                    alias_chain,
                    value,
                    formatted,
                },
            );
        }

        Ok(ResolvedMode {
            theme: self.name.clone(),
            mode: mode_name.to_owned(),
            tokens,
        })
    }

    /// Resolves one token `key` in `mode` (or `default_mode` when `None`).
    ///
    /// # Errors
    /// [`DesignTokenError::UnknownMode`], [`DesignTokenError::UnknownToken`],
    /// [`DesignTokenError::Parse`] or [`DesignTokenError::Resolve`].
    pub fn resolve_token(
        &self,
        mode: Option<&str>,
        key: &str,
    ) -> Result<ResolvedDesignToken, DesignTokenError> {
        let resolved = self.resolve_mode(mode)?;
        resolved
            .tokens
            .get(key)
            .cloned()
            .ok_or_else(|| DesignTokenError::UnknownToken {
                theme: self.name.clone(),
                mode: resolved.mode,
                key: key.to_owned(),
            })
    }

    /// Validates that every mode parses and resolves without dangling aliases or cycles.
    ///
    /// # Errors
    /// The first mode's resolution error.
    pub fn validate_all_modes(&self) -> Result<(), DesignTokenError> {
        for mode in self.mode_names() {
            let _ = self.resolve_mode(Some(&mode))?;
        }
        Ok(())
    }

    /// Evaluates WCAG 2.x contrast for `mode` (or every mode when `mode` is `None`).
    ///
    /// # Errors
    /// Any parse/resolution error while resolving the checked modes.
    pub fn contrast_report(
        &self,
        mode: Option<&str>,
        level: ContrastLevel,
    ) -> Result<ContrastReport, DesignTokenError> {
        let modes: Vec<String> = match mode {
            Some(m) => vec![m.to_owned()],
            None => self.mode_names(),
        };
        let mut rows = Vec::new();
        for m in &modes {
            let resolved = self.resolve_mode(Some(m))?;
            rows.extend(resolved.evaluate_contrast(&self.contrast_pairs, level));
        }
        Ok(ContrastReport::from_rows(self.name.clone(), level, modes, rows))
    }

    /// Projects a game-UI [`ThemeSet`] (the UI designer's `.theme.ron` themes) into the shared
    /// [`DesignTokenFile`] model so editor and game-UI themes share one token and contrast model.
    ///
    /// Each theme in `set` becomes a mode (the root dark theme is `"dark"` when named
    /// `"regia-dark"`, `"regia-light"` becomes `"light"`, `"regia-high-contrast"` becomes
    /// `"high-contrast"`, `"regia-light-high-contrast"` becomes `"light-high-contrast"`, and any
    /// other theme keeps its own name as a mode). Literal tokens populate `primitives`, expressions
    /// and `@ref` aliases populate `semantic`, and per-theme overrides populate `modes`.
    ///
    /// # Errors
    /// [`DesignTokenError::Parse`] if `set` has no themes or a theme fails to resolve.
    pub fn from_ui_theme_set(name: impl Into<String>, set: &ThemeSet) -> Result<Self, DesignTokenError> {
        let names: Vec<String> = set.names().map(str::to_owned).collect();
        if names.is_empty() {
            return Err(DesignTokenError::Parse("empty UI theme set".to_owned()));
        }
        let base_name = if set.get("regia-dark").is_some() {
            "regia-dark".to_owned()
        } else {
            names[0].clone()
        };
        let base_file = set
            .get(&base_name)
            .ok_or_else(|| DesignTokenError::Parse(format!("missing base theme `{base_name}`")))?;

        let mut primitives = BTreeMap::new();
        let mut semantic = BTreeMap::new();
        for (k, v) in &base_file.tokens {
            let is_alias = matches!(v, TokenValue::Text(s) if s.trim().starts_with('@') || s.contains('('));
            if is_alias {
                semantic.insert(k.clone(), v.clone());
            } else {
                primitives.insert(k.clone(), v.clone());
            }
        }

        let mode_key_for = |theme_name: &str| -> String {
            match theme_name {
                "regia-dark" => "dark".to_owned(),
                "regia-light" => "light".to_owned(),
                "regia-high-contrast" => "high-contrast".to_owned(),
                "regia-light-high-contrast" => "light-high-contrast".to_owned(),
                other => other.to_owned(),
            }
        };

        let mut modes = BTreeMap::new();
        let mut dark_modes = Vec::new();
        let mut light_modes = Vec::new();

        for theme_name in &names {
            let resolved = set
                .resolve(theme_name, None)
                .map_err(|e| DesignTokenError::Parse(e.to_string()))?;
            let mode_key = mode_key_for(theme_name);
            match resolved.scheme {
                Scheme::Dark => dark_modes.push(mode_key.clone()),
                Scheme::Light => light_modes.push(mode_key.clone()),
            }
            let mut overrides = BTreeMap::new();
            if theme_name != &base_name {
                let mut chain_tokens = BTreeMap::new();
                for ancestor in &resolved.chain {
                    if ancestor != &base_name
                        && let Some(tf) = set.get(ancestor)
                    {
                        for (k, v) in &tf.tokens {
                            chain_tokens.insert(k.clone(), v.clone());
                        }
                    }
                }
                overrides = chain_tokens;
            }
            modes.insert(mode_key, overrides);
        }

        let mut contrast_pairs = Vec::new();
        let mut added_shared = BTreeSet::new();
        for p in ui_contrast_pairs(Scheme::Dark) {
            let role = if p.required >= WCAG_AA_NORMAL_TEXT {
                ContrastRole::NormalText
            } else {
                ContrastRole::Icon
            };
            if p.background == "color.surface-overlay" {
                if !dark_modes.is_empty() {
                    contrast_pairs.push(SemanticContrastPair {
                        foreground: p.foreground.to_owned(),
                        background: p.background.to_owned(),
                        role,
                        label: format!("{} on {}", p.foreground, p.background),
                        modes: dark_modes.clone(),
                    });
                }
            } else if added_shared.insert((p.foreground, p.background)) {
                contrast_pairs.push(SemanticContrastPair {
                    foreground: p.foreground.to_owned(),
                    background: p.background.to_owned(),
                    role,
                    label: format!("{} on {}", p.foreground, p.background),
                    modes: Vec::new(),
                });
            }
        }
        if !light_modes.is_empty() {
            contrast_pairs.push(SemanticContrastPair {
                foreground: "color.text-muted".to_owned(),
                background: "color.surface-sunken".to_owned(),
                role: ContrastRole::NormalText,
                label: "color.text-muted on color.surface-sunken".to_owned(),
                modes: light_modes,
            });
        }

        Ok(Self {
            format_version: DESIGN_TOKENS_FORMAT_VERSION,
            name: name.into(),
            default_mode: mode_key_for(&base_name),
            primitives,
            semantic,
            modes,
            contrast_pairs,
        })
    }

    /// Materializes `mode` of this design token file as a game-UI [`ThemeFile`] so the UI designer
    /// and runtime UI can preview and apply `.tokens.ron` themes through the same model.
    ///
    /// Semantic tokens (and any primitives whose keys match game-UI token keys) are written into
    /// `ThemeFile::tokens`. When `extends` is supplied (for example `"regia-dark"`), widget `types`
    /// and `variations` inherit from that parent.
    ///
    /// # Errors
    /// Any mode or token resolution error.
    pub fn to_ui_theme_file(
        &self,
        mode: Option<&str>,
        theme_name: impl Into<String>,
        extends: Option<String>,
    ) -> Result<ThemeFile, DesignTokenError> {
        let resolved = self.resolve_mode(mode)?;
        let surface_color = resolved
            .color("color.surface")
            .or_else(|| resolved.color("surface.panel"))
            .unwrap_or(UiColor::BLACK);
        let scheme = if crate::theme_color_ops::relative_luminance(surface_color) >= 0.5 {
            Scheme::Light
        } else {
            Scheme::Dark
        };
        let mut tokens = BTreeMap::new();
        for (key, tok) in &resolved.tokens {
            // Skip internal palette/primitive-only keys when exporting into `.theme.ron` token space.
            if key.starts_with("palette.") || key.starts_with("primitive.") {
                continue;
            }
            let tv = match &tok.value {
                Value::Number(n) => TokenValue::Number(*n),
                _ => TokenValue::Text(tok.formatted.clone()),
            };
            tokens.insert(key.clone(), tv);
        }
        let file = ThemeFile {
            name: theme_name.into(),
            extends,
            scheme: Some(scheme),
            density: Some(Density::Comfortable),
            tokens,
            ..ThemeFile::default()
        };
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme_resolve::builtin_theme_set;

    #[test]
    fn builtin_ui_tokens_parse_resolve_and_pass_contrast_gate_in_every_mode() {
        let file = DesignTokenFile::builtin_ui();
        assert_eq!(file.name, "regia-ui");
        assert_eq!(
            file.mode_names(),
            vec!["dark", "high-contrast", "light", "light-high-contrast"]
        );
        file.validate_all_modes().expect("all modes resolve");
        let report = file
            .contrast_report(None, ContrastLevel::Aa)
            .expect("contrast report");
        assert!(
            report.passed,
            "failures: {:?}",
            report.failures().collect::<Vec<_>>()
        );
        assert!(report.total >= 40, "total={}", report.total);
    }

    #[test]
    fn builtin_ui_tokens_match_builtin_theme_ron_values_exactly() {
        let file = DesignTokenFile::builtin_ui();
        let set = builtin_theme_set();
        for (mode, theme_name) in [
            ("dark", "regia-dark"),
            ("light", "regia-light"),
            ("high-contrast", "regia-high-contrast"),
            ("light-high-contrast", "regia-light-high-contrast"),
        ] {
            let resolved_mode = file.resolve_mode(Some(mode)).expect("mode resolves");
            let ui_theme = set.resolve(theme_name, None).expect("ui theme resolves");
            for (key, ui_val) in &ui_theme.values {
                let tok = resolved_mode
                    .get(key)
                    .unwrap_or_else(|| panic!("{mode}: missing key `{key}` from {theme_name}"));
                assert_eq!(
                    format_resolved_value(&tok.value),
                    format_resolved_value(ui_val),
                    "{mode}/{theme_name} key `{key}` mismatch"
                );
            }
        }
    }

    #[test]
    fn semantic_alias_chain_and_cycle_detection() {
        let ron = r##"(
            format_version: 1,
            name: "alias-test",
            default_mode: "dark",
            primitives: {
                "palette.bg": "#101014",
                "palette.fg": "#f0f0f4",
                "palette.light_bg": "#f5f5f5",
                "palette.light_fg": "#121212",
            },
            semantic: {
                "surface.panel": "@palette.bg",
                "text.primary": "@palette.fg",
                "text.heading": "@text.primary",
            },
            modes: {
                "dark": {},
                "light": {
                    "surface.panel": "@palette.light_bg",
                    "text.primary": "@palette.light_fg",
                },
            },
            contrast_pairs: [
                (foreground: "text.primary", background: "surface.panel", role: normal_text, label: "body"),
            ],
        )"##;
        let file = DesignTokenFile::from_ron_str(ron).expect("parse");
        let dark = file.resolve_token(Some("dark"), "text.heading").expect("resolve");
        assert_eq!(dark.formatted, "#f0f0f4");
        assert_eq!(
            dark.alias_chain,
            vec!["text.heading", "text.primary", "palette.fg"]
        );
        let light = file
            .resolve_token(Some("light"), "text.heading")
            .expect("resolve");
        assert_eq!(light.formatted, "#121212");
        assert_eq!(
            light.alias_chain,
            vec!["text.heading", "text.primary", "palette.light_fg"]
        );

        let cycle_ron = r#"(
            format_version: 1,
            name: "cycle-test",
            default_mode: "dark",
            primitives: {},
            semantic: {
                "a": "@b",
                "b": "@a",
            },
            modes: { "dark": {} },
            contrast_pairs: [],
        )"#;
        let cycle_file = DesignTokenFile::from_ron_str(cycle_ron).expect("parse");
        let err = cycle_file.resolve_mode(Some("dark")).expect_err("cycle");
        assert!(matches!(
            err,
            DesignTokenError::Resolve {
                error: ResolveError::Cycle { .. },
                ..
            }
        ));
    }

    #[test]
    fn contrast_gate_enforces_4_5_for_normal_text_and_3_0_for_large_text_and_icons() {
        // #767676 on #ffffff is 4.54:1 (passes 4.5).
        // #8a8a8a on #ffffff is ~3.48:1 (fails 4.5 normal_text, passes 3.0 large_text/icon).
        // #aaaaaa on #ffffff is ~2.32:1 (fails 3.0 icon/large_text).
        let ron = r##"(
            format_version: 1,
            name: "threshold-test",
            default_mode: "light",
            primitives: {
                "bg": "#ffffff",
                "fg_pass_aa": "#767676",
                "fg_mid": "#8a8a8a",
                "fg_low": "#aaaaaa",
            },
            semantic: {
                "surface": "@bg",
                "text.ok": "@fg_pass_aa",
                "text.bad": "@fg_mid",
                "large.ok": "@fg_mid",
                "icon.ok": "@fg_mid",
                "icon.bad": "@fg_low",
            },
            modes: { "light": {} },
            contrast_pairs: [
                (foreground: "text.ok", background: "surface", role: normal_text, label: "text ok"),
                (foreground: "text.bad", background: "surface", role: normal_text, label: "text bad"),
                (foreground: "large.ok", background: "surface", role: large_text, label: "large ok"),
                (foreground: "icon.ok", background: "surface", role: icon, label: "icon ok"),
                (foreground: "icon.bad", background: "surface", role: icon, label: "icon bad"),
            ],
        )"##;
        let file = DesignTokenFile::from_ron_str(ron).expect("parse");
        let report = file
            .contrast_report(Some("light"), ContrastLevel::Aa)
            .expect("report");
        assert!(!report.passed);
        assert_eq!(report.total, 5);
        assert_eq!(report.passing, 3);
        assert_eq!(report.failing, 2);
        let failed_labels: Vec<&str> = report.failures().map(|r| r.label.as_str()).collect();
        assert_eq!(failed_labels, vec!["text bad", "icon bad"]);
    }

    #[test]
    fn from_ui_theme_set_and_to_ui_theme_file_round_trip() {
        let set = builtin_theme_set();
        let projected = DesignTokenFile::from_ui_theme_set("builtin-ui", &set).expect("project");
        let report = projected
            .contrast_report(None, ContrastLevel::Aa)
            .expect("contrast");
        assert!(
            report.passed,
            "projected UI theme set failures: {:?}",
            report.failures().collect::<Vec<_>>()
        );
        let light_file = projected
            .to_ui_theme_file(Some("light"), "custom-light", Some("regia-light".to_owned()))
            .expect("materialize");
        assert_eq!(light_file.scheme, Some(Scheme::Light));
        assert_eq!(
            light_file.tokens.get("color.surface"),
            Some(&TokenValue::Text("#f6f8fa".to_owned()))
        );
    }
}
