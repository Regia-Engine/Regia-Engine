// SPDX-License-Identifier: MPL-2.0
//! Project-wide shared material parameters (`.matparams.ron`, format `matparams` v1, ADR-14432).
//!
//! A [`MaterialParamSet`] declares a named set of scalar, vector, and color values that many
//! materials can read through [`crate::format::Node::SharedParam`]. Editing the set in the editor
//! or updating it at runtime affects every material referencing it.
//!
//! Frozen-format contract (`docs/specs/12-assets.md` § 4a): `format_version` is read before the
//! body so a newer file is refused with [`ParamSetError::NewerVersion`], unknown fields are
//! rejected, and [`matparams_schema_fingerprint`] is hashed by `cargo xtask check-formats`.

use std::collections::BTreeSet;

use regia_core::version;
use serde::{Deserialize, Serialize};

use crate::format::{ParamRange, ParamValue};

/// Current `.matparams.ron` format version (v1, format batch 4, ADR-14432).
pub const MATPARAMS_FORMAT_VERSION: u32 = 1;

/// Maximum number of parameters one [`MaterialParamSet`] may declare.
pub const MAX_SHARED_PARAMS: usize = 64;

/// Errors reading, writing, or validating a `.matparams.ron` file.
#[derive(Debug, thiserror::Error)]
pub enum ParamSetError {
    /// The file is newer than this engine.
    #[error(
        "material parameter set format v{found} is newer than this engine (v{expected}); upgrade the engine"
    )]
    NewerVersion {
        /// Version in the file.
        found: u32,
        /// Newest version this build reads.
        expected: u32,
    },
    /// The file declared version 0.
    #[error("material parameter set format version 0 is invalid")]
    ZeroVersion,
    /// The RON did not parse or serialize.
    #[error("material parameter set RON: {0}")]
    Ron(String),
    /// A parameter declaration failed validation.
    #[error("material parameter set invalid: {0}")]
    Invalid(String),
}

/// One named parameter inside a [`MaterialParamSet`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedParamDecl {
    /// Unique, non-empty parameter name within the set.
    pub name: String,
    /// Default value (its variant determines the parameter type).
    pub value: ParamValue,
    /// Optional grouping category in the editor.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    /// Optional editor tooltip.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tooltip: String,
    /// Optional numeric clamping range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<ParamRange>,
}

impl SharedParamDecl {
    /// Creates a shared parameter with default empty metadata and no range.
    #[must_use]
    pub fn new(name: impl Into<String>, value: ParamValue) -> Self {
        Self {
            name: name.into(),
            value,
            category: String::new(),
            tooltip: String::new(),
            range: None,
        }
    }
}

/// A `.matparams.ron` document: a reusable project-wide set of shared material values (MAT-07).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialParamSet {
    /// Format version ([`MATPARAMS_FORMAT_VERSION`]).
    pub format_version: u32,
    /// Display name of the parameter set.
    #[serde(default)]
    pub name: String,
    /// Short description shown in the editor.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Declared parameters, in slot order (at most [`MAX_SHARED_PARAMS`]).
    #[serde(default)]
    pub params: Vec<SharedParamDecl>,
}

impl MaterialParamSet {
    /// Creates an empty parameter set at [`MATPARAMS_FORMAT_VERSION`].
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            format_version: MATPARAMS_FORMAT_VERSION,
            name: name.into(),
            description: String::new(),
            params: Vec::new(),
        }
    }

    /// Parses a `.matparams.ron` document, rejecting newer or zero versions and validating entries.
    ///
    /// # Errors
    ///
    /// [`ParamSetError`] for an unsupported version, invalid RON, or invalid parameter metadata.
    pub fn from_ron(text: &str) -> Result<Self, ParamSetError> {
        let found = version::peek_ron_version(text).map_err(ParamSetError::Ron)?;
        if found == 0 {
            return Err(ParamSetError::ZeroVersion);
        }
        if found > MATPARAMS_FORMAT_VERSION {
            return Err(ParamSetError::NewerVersion {
                found,
                expected: MATPARAMS_FORMAT_VERSION,
            });
        }
        let set: Self = ron::from_str(text).map_err(|e| ParamSetError::Ron(e.to_string()))?;
        set.validate()?;
        Ok(set)
    }

    /// Validates parameter count, names, finiteness, and ranges.
    ///
    /// # Errors
    ///
    /// [`ParamSetError::Invalid`] describing the first violation found.
    pub fn validate(&self) -> Result<(), ParamSetError> {
        if self.params.len() > MAX_SHARED_PARAMS {
            return Err(ParamSetError::Invalid(format!(
                "parameter set has {} entries (limit is {MAX_SHARED_PARAMS})",
                self.params.len()
            )));
        }
        let mut names = BTreeSet::new();
        for p in &self.params {
            if p.name.is_empty() {
                return Err(ParamSetError::Invalid(
                    "parameter name must not be empty".to_string(),
                ));
            }
            if !names.insert(p.name.as_str()) {
                return Err(ParamSetError::Invalid(format!(
                    "duplicate parameter `{}`",
                    p.name
                )));
            }
            if !p.value.is_finite() {
                return Err(ParamSetError::Invalid(format!(
                    "parameter `{}` has a non-finite default",
                    p.name
                )));
            }
            if let Some(range) = p.range {
                if let Some(err) = range.error() {
                    return Err(ParamSetError::Invalid(format!("parameter `{}`: {err}", p.name)));
                }
                if !range.contains_value(p.value) {
                    return Err(ParamSetError::Invalid(format!(
                        "parameter `{}` default is outside {}..={}",
                        p.name, range.min, range.max
                    )));
                }
            }
        }
        Ok(())
    }

    /// Serializes to pretty RON.
    ///
    /// # Errors
    ///
    /// [`ParamSetError::Ron`] if serialization fails.
    pub fn to_ron(&self) -> Result<String, ParamSetError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| ParamSetError::Ron(e.to_string()))
    }
}

/// The `from` versions migrated to [`MATPARAMS_FORMAT_VERSION`] (empty at v1).
#[must_use]
pub fn matparams_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The serde schema fingerprint of `.matparams.ron` (hashed by `cargo xtask check-formats`).
#[must_use]
pub fn matparams_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<MaterialParamSet>(),
        serde_field_names::<SharedParamDecl>(),
        serde_field_names::<ParamRange>(),
        serde_variant_names::<ParamValue>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matparams_v1_round_trips_and_rejects_newer_or_invalid() {
        let mut set = MaterialParamSet::new("GlobalWeather");
        set.description = "Shared weather scalars and tints".to_string();
        set.params.push(SharedParamDecl {
            name: "wetness".to_string(),
            value: ParamValue::Float(0.25),
            category: "Surface".to_string(),
            tooltip: "Global rain wetness factor".to_string(),
            range: Some(ParamRange {
                min: 0.0,
                max: 1.0,
                step: 0.01,
            }),
        });
        set.params.push(SharedParamDecl::new(
            "fog_tint",
            ParamValue::Color([0.6, 0.7, 0.8]),
        ));

        let ron = set.to_ron().expect("serialize");
        let parsed = MaterialParamSet::from_ron(&ron).expect("parse");
        assert_eq!(parsed, set);

        let newer = format!("(format_version: {}, name: \"x\")", MATPARAMS_FORMAT_VERSION + 1);
        assert!(matches!(
            MaterialParamSet::from_ron(&newer),
            Err(ParamSetError::NewerVersion { .. })
        ));
        assert!(matches!(
            MaterialParamSet::from_ron("(format_version: 0, name: \"x\")"),
            Err(ParamSetError::ZeroVersion)
        ));

        let dup = r#"(format_version: 1, name: "dup", params: [
            (name: "a", value: Float(1.0)),
            (name: "a", value: Float(2.0)),
        ])"#;
        assert!(matches!(
            MaterialParamSet::from_ron(dup),
            Err(ParamSetError::Invalid(_))
        ));
    }
}
