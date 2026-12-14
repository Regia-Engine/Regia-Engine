// SPDX-License-Identifier: MPL-2.0
//! Structural key check for a `.theme.ron` document (ADR-14073).
//!
//! [`check_theme_schema`] refuses a key that is not part of the theme, font, type or style-rule
//! shape. Token maps and property maps stay open. [`crate::theme_file::parse_theme_ron`] does not
//! call this: unknown top-level fields are still ignored on load, and unknown token and property
//! keys still round-trip.
//!
//! The published key list is `docs/formats/theme.schema.json`.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::theme_file::{Density, PropMap, Scheme, StyleRule, ThemeError, TokenValue, ron_options};

/// Checks `source` against the structural theme schema.
///
/// An unknown structural key returns [`ThemeError::UnknownKey`] (`theme_unknown_key`). Any other
/// parse failure returns [`ThemeError::Parse`]. A document the loader accepts can still fail here.
pub fn check_theme_schema(source: &str, path: &str) -> Result<(), ThemeError> {
    match ron_options().from_str::<ThemeSchema>(source) {
        Ok(schema) => {
            // The fields exist so serde can name them. Reading them keeps the struct live.
            schema.acknowledge();
            Ok(())
        }
        Err(err) => {
            let message = err.to_string();
            if let Some(key) = unknown_field_name(&message) {
                Err(ThemeError::UnknownKey {
                    path: path.to_owned(),
                    key,
                })
            } else {
                Err(ThemeError::Parse {
                    path: path.to_owned(),
                    message,
                })
            }
        }
    }
}

/// ron: `Unexpected field named \`foo\`, expected ...` (a span prefix may come first).
fn unknown_field_name(message: &str) -> Option<String> {
    let rest = message.split("Unexpected field named `").nth(1)?;
    let key = rest.split('`').next()?.trim();
    (!key.is_empty()).then(|| key.to_owned())
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ThemeSchema {
    format_version: u32,
    name: String,
    extends: Option<String>,
    scheme: Option<Scheme>,
    density: Option<Density>,
    tokens: BTreeMap<String, TokenValue>,
    densities: BTreeMap<String, BTreeMap<String, TokenValue>>,
    fonts: BTreeMap<String, FontSchema>,
    types: BTreeMap<String, TypeSchema>,
    variations: BTreeMap<String, TypeSchema>,
    sounds: BTreeMap<String, String>,
    rules: Vec<StyleRule>,
}

impl ThemeSchema {
    fn acknowledge(&self) {
        let _ = (
            self.format_version,
            &self.name,
            &self.extends,
            self.scheme,
            self.density,
            self.tokens.len(),
            self.densities.len(),
            self.sounds.len(),
            self.rules.len(),
        );
        for font in self.fonts.values() {
            font.acknowledge();
        }
        for def in self.types.values().chain(self.variations.values()) {
            def.acknowledge();
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct FontSchema {
    files: Vec<String>,
}

impl FontSchema {
    fn acknowledge(&self) {
        let _ = self.files.len();
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct TypeSchema {
    extends: Option<String>,
    props: PropMap,
    hover: PropMap,
    pressed: PropMap,
    focused: PropMap,
    focus_visible: PropMap,
    disabled: PropMap,
    selected: PropMap,
    error: PropMap,
    sizes: BTreeMap<String, PropMap>,
}

impl TypeSchema {
    fn acknowledge(&self) {
        let _ = (
            &self.extends,
            self.props.len(),
            self.hover.len(),
            self.pressed.len(),
            self.focused.len(),
            self.focus_visible.len(),
            self.disabled.len(),
            self.selected.len(),
            self.error.len(),
            self.sizes.len(),
        );
    }
}
