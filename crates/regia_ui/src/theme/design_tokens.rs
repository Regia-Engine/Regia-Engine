// SPDX-License-Identifier: MPL-2.0
//! Game-UI side of the shared design token model (ADR-15346, ADR-16640).
//!
//! The file model, resolution and contrast gate live in [`regia_style::design_tokens`] and are
//! re-exported here. [`UiThemeTokens`] adds what needs the `.theme.ron` types:
//! [`UiThemeTokens::builtin_ui`] loads the bundled game-UI token set,
//! [`UiThemeTokens::from_ui_theme_set`] projects any [`ThemeSet`] into the token model, and
//! [`UiThemeTokens::to_ui_theme_file`] materializes any mode back into a [`ThemeFile`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

pub use regia_style::design_tokens::*;

use crate::color::UiColor;
use crate::theme_accent::ACCENT_FAMILIES;
use crate::theme_file::{Density, Scheme, ThemeFile, ThemeSet, TokenValue};
use crate::theme_lint::contrast_pairs as ui_contrast_pairs;
use crate::theme_tokens::Value;

/// Bundled game-UI design token source (`crates/regia_ui/assets/themes/regia-ui.tokens.ron`).
pub const BUILTIN_UI_TOKENS_RON: &str = include_str!("../../assets/themes/regia-ui.tokens.ron");

/// The game-UI theme conversions of a [`DesignTokenFile`]. Import the trait to call them.
pub trait UiThemeTokens: Sized {
    /// Bundled game-UI design token file (`crates/regia_ui/assets/themes/regia-ui.tokens.ron`).
    #[must_use]
    fn builtin_ui() -> &'static Self;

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
    fn from_ui_theme_set(name: impl Into<String>, set: &ThemeSet) -> Result<Self, DesignTokenError>;

    /// Materializes `mode` of this design token file as a game-UI [`ThemeFile`] so the UI designer
    /// and runtime UI can preview and apply `.tokens.ron` themes through the same model.
    ///
    /// Semantic tokens (and any primitives whose keys match game-UI token keys) are written into
    /// `ThemeFile::tokens`. When `extends` is supplied (for example `"regia-dark"`), widget `types`
    /// and `variations` inherit from that parent.
    ///
    /// # Errors
    /// Any mode or token resolution error.
    fn to_ui_theme_file(
        &self,
        mode: Option<&str>,
        theme_name: impl Into<String>,
        extends: Option<String>,
    ) -> Result<ThemeFile, DesignTokenError>;
}

impl UiThemeTokens for DesignTokenFile {
    fn builtin_ui() -> &'static Self {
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

    fn from_ui_theme_set(name: impl Into<String>, set: &ThemeSet) -> Result<Self, DesignTokenError> {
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
                // The chain runs from the theme to its root: the nearest theme writes last.
                for ancestor in resolved.chain.iter().rev() {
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

    fn to_ui_theme_file(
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
            // The derived accent values are written out below, so the seed must not derive them again
            // from the theme file.
            if ACCENT_FAMILIES.iter().any(|family| family.seed == key) {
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

    #[test]
    fn a_projected_mode_keeps_the_nearest_themes_value() {
        let set = builtin_theme_set();
        let projected = DesignTokenFile::from_ui_theme_set("builtin-ui", &set).expect("project");
        let own = &set.get("regia-light-high-contrast").expect("built in").tokens;
        assert_eq!(own["color.text"], TokenValue::Text("#000000".to_owned()));
        let file = projected
            .to_ui_theme_file(Some("light-high-contrast"), "copy", None)
            .expect("materialize");
        assert_eq!(file.tokens["color.text"], own["color.text"]);
        assert_eq!(file.tokens["color.border"], own["color.border"]);
    }
}
