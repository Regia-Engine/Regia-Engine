// SPDX-License-Identifier: MPL-2.0
//! The `.riggraph.ron` file format, v1 (spec 104 § 4, format batch 3).
//!
//! [`RigGraphDocument::from_ron_str`] is the `&str` loader (the `AnimEditDocument::from_ron_str`
//! shape): it peeks `format_version` before the typed parse (a newer file reports its version even
//! when its body no longer parses), refuses every version but v1 (no migrator exists yet), refuses
//! unknown fields at any depth, and runs the skeleton-free checks of
//! [`RigGraphDocument::validate`]. It takes no skeleton: the checks that need one
//! (`unknown_joint`, `chain_not_a_chain`, `chain_not_two_bone`, the mirror partner map) run in
//! [`RigGraphDocument::compile`]. [`RigGraphDocument::to_ron_string`] is the canonical writer: an
//! unchanged document re-saves byte for byte.
//!
//! Frozen like every content format (`docs/specs/12-assets.md` § 4a): the registry name is
//! [`RIGGRAPH_FORMAT`], `cargo xtask check-formats` hashes [`riggraph_schema_fingerprint`], and
//! `regia upgrade-project` checks a v1 file through [`check_riggraph_ron`]. Reference:
//! `docs/formats/riggraph-ron.md`. The editor-only `<name>.riggraph.layout.ron` sidecar is not
//! part of this format and has no registry row.

use ron::Value;

use super::{
    ChainLimits, ConstraintKind, ControlBinding, ControlMode, ControlShape, ControlSpace, MirrorAxis,
    MirrorSetup, NamedJointLimit, PosePreset, PresetJoint, PresetSource, RigChain, RigConstraint, RigControl,
    RigGraphDocument, RigGraphError, RigSolverKind,
};
use crate::chain_ik::JointLimit;
use crate::skeleton::LocalBind;

/// The `.riggraph.ron` format version. Version 1 is the first freeze (format batch 3).
pub const RIGGRAPH_FORMAT_VERSION: u32 = 1;

/// Registry name of the format (`check-formats`, `regia upgrade-project`, the fuzz registry).
pub const RIGGRAPH_FORMAT: &str = "rig-graph";

/// File-name suffix of a Rig Graph document (`rigs/hero.riggraph.ron`).
pub const RIGGRAPH_SUFFIX: &str = ".riggraph.ron";

/// File-name suffix of the editor-only layout sidecar beside a document. It is not a registry
/// format: safe to delete, unversioned beyond `format_version: 1` (spec 104 § 4).
pub const RIGGRAPH_LAYOUT_SUFFIX: &str = ".riggraph.layout.ron";

/// Why a `.riggraph.ron` text was refused, or could not be written.
#[derive(Debug, thiserror::Error)]
pub enum RigGraphLoadError {
    /// The top-level `format_version` could not be read.
    #[error("riggraph.ron: cannot read format_version: {0}")]
    MissingVersion(String),
    /// The file is at a version this engine has no migrator from (any version but v1).
    #[error(
        "no migrator from riggraph.ron v{0} (format version {0}; this engine reads riggraph.ron v{RIGGRAPH_FORMAT_VERSION})"
    )]
    UnknownVersion(u32),
    /// RON syntax error, a missing field or a wrong type.
    #[error("riggraph.ron parse error: {0}")]
    RonParse(#[from] ron::error::SpannedError),
    /// A field the format does not define (a misspelling is a load error, never a silent default).
    #[error("riggraph.ron: unknown field `{field}` at {path}")]
    UnknownField {
        /// The unknown field's name.
        field: String,
        /// Where it sits (`controls[0].space.offset`).
        path: String,
    },
    /// The document parsed but fails a skeleton-free check of spec 104 § 4.
    #[error("invalid rig graph: {0}")]
    Invalid(#[from] RigGraphError),
    /// RON serialization failed.
    #[error("riggraph.ron write error: {0}")]
    RonWrite(#[from] ron::Error),
}

impl RigGraphLoadError {
    /// The lowercase agent error code (spec 104 § 9): the check's own code for a refused
    /// document, `invalid_document` for anything that did not parse as a v1 document.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            RigGraphLoadError::Invalid(error) => error.code(),
            _ => "invalid_document",
        }
    }
}

/// `from` versions of the registered migrations (for `cargo xtask check-formats`): none, v1 is
/// the first version. A v2 adds its step and lists `1` here.
#[must_use]
pub fn riggraph_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The serde shape fingerprint of the format: the field list of every struct and the variant
/// names and payload shapes of every enum reachable from [`RigGraphDocument`].
#[must_use]
pub fn riggraph_schema_fingerprint() -> String {
    use regia_core::schema::{
        join_field_lists, serde_field_names, serde_variant_names, serde_variant_shapes,
    };
    join_field_lists(&[
        serde_field_names::<RigGraphDocument>(),
        serde_field_names::<MirrorSetup>(),
        serde_variant_names::<MirrorAxis>(),
        serde_variant_shapes::<MirrorAxis>(),
        serde_field_names::<RigChain>(),
        serde_variant_names::<RigSolverKind>(),
        serde_variant_shapes::<RigSolverKind>(),
        serde_variant_names::<ChainLimits>(),
        serde_variant_shapes::<ChainLimits>(),
        serde_field_names::<NamedJointLimit>(),
        serde_variant_names::<JointLimit>(),
        serde_variant_shapes::<JointLimit>(),
        serde_field_names::<RigControl>(),
        serde_variant_names::<ControlShape>(),
        serde_variant_shapes::<ControlShape>(),
        serde_variant_names::<ControlSpace>(),
        serde_variant_shapes::<ControlSpace>(),
        serde_field_names::<LocalBind>(),
        serde_variant_names::<ControlBinding>(),
        serde_variant_shapes::<ControlBinding>(),
        serde_variant_names::<ControlMode>(),
        serde_variant_shapes::<ControlMode>(),
        serde_field_names::<RigConstraint>(),
        serde_variant_names::<ConstraintKind>(),
        serde_variant_shapes::<ConstraintKind>(),
        serde_field_names::<PosePreset>(),
        serde_variant_names::<PresetSource>(),
        serde_variant_shapes::<PresetSource>(),
        serde_field_names::<PresetJoint>(),
    ])
}

impl RigGraphDocument {
    /// Parses `.riggraph.ron` text. The version is read first, so a newer file is refused by its
    /// version even when its body no longer parses; only v1 is read (no migrator exists). Unknown
    /// fields are refused at any depth, then [`RigGraphDocument::validate`] runs the skeleton-free
    /// checks. Skeleton checks are [`RigGraphDocument::compile`]'s.
    ///
    /// # Errors
    ///
    /// [`RigGraphLoadError`]: an unreadable or unsupported version, a syntax error, an unknown
    /// field, or a failed check (its [`RigGraphError`] code).
    pub fn from_ron_str(text: &str) -> Result<Self, RigGraphLoadError> {
        let _span = tracing::trace_span!("rig_graph::from_ron_str", bytes = text.len()).entered();
        let version =
            regia_core::version::peek_ron_version(text).map_err(RigGraphLoadError::MissingVersion)?;
        if version != RIGGRAPH_FORMAT_VERSION {
            return Err(RigGraphLoadError::UnknownVersion(version));
        }
        let document: RigGraphDocument = ron::from_str(text)?;
        document.refuse_unknown_fields(text)?;
        document.validate()?;
        Ok(document)
    }

    /// The canonical `.riggraph.ron` text at the current version: fixed field order, every field
    /// written, LF line ends. Writing, reading and writing again gives the same bytes. The writer
    /// does not validate; an editor saves what the loader will refuse only if it skips
    /// [`RigGraphDocument::validate`].
    ///
    /// # Errors
    ///
    /// [`RigGraphLoadError::RonWrite`] when serialization fails.
    pub fn to_ron_string(&self) -> Result<String, RigGraphLoadError> {
        let mut document = self.clone();
        document.format_version = RIGGRAPH_FORMAT_VERSION;
        Ok(ron::ser::to_string_pretty(&document, regia_core::ron_pretty())?)
    }

    /// Refuses a key of `text` that the typed document does not write back. The document's own
    /// types refuse unknown fields through serde; the shared types it reuses (`LocalBind`
    /// offsets, `JointLimit` payloads) are read leniently by the formats that own them, so the
    /// loader compares the text's keys against the canonical re-encoding instead.
    fn refuse_unknown_fields(&self, text: &str) -> Result<(), RigGraphLoadError> {
        let input: Value = ron::from_str(text)?;
        let canonical: Value = ron::from_str(&self.to_ron_string()?)?;
        let mut path = String::new();
        match first_unknown_key(&input, &canonical, &mut path) {
            Some(field) => Err(RigGraphLoadError::UnknownField {
                field,
                path: if path.is_empty() {
                    "the top level".to_owned()
                } else {
                    path
                },
            }),
            None => Ok(()),
        }
    }
}

/// The first map key of `input` that `canonical` lacks, walking both trees in step; `path` is
/// left at the map that holds it. Values of different kinds are not compared (the typed parse
/// already accepted them).
fn first_unknown_key(input: &Value, canonical: &Value, path: &mut String) -> Option<String> {
    match (input, canonical) {
        (Value::Map(input), Value::Map(canonical)) => {
            for (key, value) in input.iter() {
                let Some(known) = canonical.get(key) else {
                    return Some(key_name(key));
                };
                let len = path.len();
                if !path.is_empty() {
                    path.push('.');
                }
                path.push_str(&key_name(key));
                if let Some(field) = first_unknown_key(value, known, path) {
                    return Some(field);
                }
                path.truncate(len);
            }
            None
        }
        (Value::Seq(input), Value::Seq(canonical)) => {
            for (index, (value, known)) in input.iter().zip(canonical).enumerate() {
                let len = path.len();
                path.push_str(&format!("[{index}]"));
                if let Some(field) = first_unknown_key(value, known, path) {
                    return Some(field);
                }
                path.truncate(len);
            }
            None
        }
        (Value::Option(Some(input)), Value::Option(Some(canonical))) => {
            first_unknown_key(input, canonical, path)
        }
        (Value::Option(Some(input)), canonical) => first_unknown_key(input, canonical, path),
        (input, Value::Option(Some(canonical))) => first_unknown_key(input, canonical, path),
        _ => None,
    }
}

fn key_name(key: &Value) -> String {
    match key {
        Value::String(name) => name.clone(),
        other => format!("{other:?}"),
    }
}

/// The `regia upgrade-project` check of a `.riggraph.ron` file found at version `from`: v1 must
/// load ([`RigGraphDocument::from_ron_str`]); any other version is refused with
/// `no migrator from riggraph.ron v<from>`. Nothing is rewritten: v1 is the current version.
///
/// # Errors
///
/// The refusal message, prefixed with the check's error code for a v1 file that does not load.
pub fn check_riggraph_ron(text: &str, from: u32) -> Result<(), String> {
    if from != RIGGRAPH_FORMAT_VERSION {
        return Err(RigGraphLoadError::UnknownVersion(from).to_string());
    }
    RigGraphDocument::from_ron_str(text)
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", e.code()))
}
