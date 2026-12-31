// SPDX-License-Identifier: MPL-2.0
//! Spring-bone setup import, validation and cooking (`.spring.ron`, ADR-15980).
//!
//! External authoring tools write `.spring.ron` documents (format v1 or v2, see
//! `docs/formats/spring-ron.md`). This module validates those files without panicking, migrates
//! older setups to the current version in memory, and cooks them as validated
//! `regia_animation::SpringBoneSetup` payloads through [`crate::cook_project`].

use std::path::{Path, PathBuf};

use regia_animation::{Skeleton, SpringBoneSetup, SpringError};
use regia_asset::AssetId;
use thiserror::Error;

use crate::cook::CookError;
use crate::db::AssetDatabase;

/// The importer name recorded in `.meta` and the asset database for `.spring.ron` sources.
pub const SPRING_IMPORTER: &str = "spring_ron";

/// The cooked type path of a `.spring.ron` asset (canonical validated RON bytes at the current version).
pub const SPRING_TYPE_PATH: &str = "regia_animation::SpringBoneSetup";

/// Errors returned while importing or validating a `.spring.ron` file.
#[derive(Debug, Error)]
pub enum SpringCookError {
    /// Reading the source file failed.
    #[error("{path}: {source}")]
    Io {
        /// Path that failed to read.
        path: PathBuf,
        /// Underlying OS I/O error.
        source: std::io::Error,
    },
    /// The file is not valid UTF-8 text.
    #[error("{path}: not valid UTF-8 text")]
    Utf8 {
        /// Path that failed UTF-8 decoding.
        path: PathBuf,
    },
    /// The RON text failed version, syntax, or range validation.
    #[error("{path}: {source}")]
    Format {
        /// Path that failed parsing or validation.
        path: PathBuf,
        /// Underlying spring format error.
        source: Box<SpringError>,
    },
}

impl SpringCookError {
    /// Stable lowercase error code for cook logs and external tooling.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "spring_io",
            Self::Utf8 { .. } => "spring_parse",
            Self::Format { source, .. } => match source.as_ref() {
                SpringError::Ron(_) => "spring_parse",
                SpringError::RonWrite(_) => "spring_serialize",
                SpringError::UnknownVersion(_) => "spring_unknown_version",
                SpringError::Invalid(_) => "spring_invalid",
            },
        }
    }
}

/// True for a `.spring.ron` source file (case-insensitive suffix check).
#[must_use]
pub fn is_spring_ron(source: &Path) -> bool {
    source
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| crate::cook::name_ends_with(n, ".spring.ron"))
}

/// Import and validate a `.spring.ron` payload from bytes (format v1 or v2).
///
/// Older setups are migrated in memory to the current version; the fields they lack get their
/// defaults. Never panics on malformed UTF-8, invalid RON, unknown versions, or out-of-range
/// parameters.
///
/// # Errors
///
/// Returns [`SpringCookError`] with a clear diagnostic and stable error code.
pub fn import_spring_ron(source: &Path, bytes: &[u8]) -> Result<SpringBoneSetup, SpringCookError> {
    let text = std::str::from_utf8(bytes).map_err(|_| SpringCookError::Utf8 {
        path: source.to_path_buf(),
    })?;
    SpringBoneSetup::from_ron_str(text).map_err(|e| SpringCookError::Format {
        path: source.to_path_buf(),
        source: Box::new(e),
    })
}

/// Read, import and validate a `.spring.ron` file from disk.
///
/// # Errors
///
/// Returns [`SpringCookError`] on I/O, UTF-8, syntax, version, or validation failure.
pub fn import_spring_ron_file(source: &Path) -> Result<SpringBoneSetup, SpringCookError> {
    let bytes = std::fs::read(source).map_err(|e| SpringCookError::Io {
        path: source.to_path_buf(),
        source: e,
    })?;
    import_spring_ron(source, &bytes)
}

/// Check that every chain joint, chain parent-child edge, and collider joint named by `setup`
/// exists in `skeleton`. Returns an empty list when every chain and collider binds cleanly.
#[must_use]
pub fn validate_spring_against_skeleton(setup: &SpringBoneSetup, skeleton: &Skeleton) -> Vec<String> {
    let mut problems = Vec::new();
    for chain in &setup.chains {
        let mut resolved = Vec::with_capacity(chain.joints.len());
        let mut all_present = true;
        for joint_name in &chain.joints {
            match skeleton.joint_index(joint_name) {
                Some(idx) => resolved.push(idx),
                None => {
                    problems.push(format!(
                        "chain {:?}: joint {joint_name:?} is not in the skeleton",
                        chain.name
                    ));
                    all_present = false;
                }
            }
        }
        if all_present {
            for pair in resolved.windows(2) {
                if skeleton.parents.get(pair[1] as usize).copied().flatten() != Some(pair[0]) {
                    problems.push(format!(
                        "chain {:?}: {:?} is not a child of {:?}",
                        chain.name,
                        skeleton.joint_names[pair[1] as usize],
                        skeleton.joint_names[pair[0] as usize]
                    ));
                }
            }
        }
    }
    for collider in &setup.colliders {
        if skeleton.joint_index(&collider.joint).is_none() {
            problems.push(format!(
                "collider {:?}: joint {:?} is not in the skeleton",
                collider.name, collider.joint
            ));
        }
    }
    problems
}

/// Validate and cook a `.spring.ron` source into canonical RON bytes at the current version:
/// `(asset id, settings hash, cooked payload)`.
///
/// # Errors
///
/// Returns [`CookError::Animation`] with the `spring_*` code on validation failure, or
/// [`CookError::Db`] if the `.meta` sidecar cannot be loaded or created.
pub fn cook_spring_ron(source: &Path, bytes: &[u8]) -> Result<(AssetId, [u8; 32], Vec<u8>), CookError> {
    let setup =
        import_spring_ron(source, bytes).map_err(|e| CookError::Animation(format!("{}: {e}", e.code())))?;
    let canonical = setup.to_ron_string().map_err(|e| {
        let err = SpringCookError::Format {
            path: source.to_path_buf(),
            source: Box::new(e),
        };
        CookError::Animation(format!("{}: {err}", err.code()))
    })?;
    let payload = canonical.into_bytes();
    let meta = AssetDatabase::load_or_create_meta(source, SPRING_IMPORTER).map_err(CookError::Db)?;
    let hash = *blake3::hash(&payload).as_bytes();
    Ok((meta.id, hash, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_animation::skeleton::LocalBind;
    use regia_core::math::Vec3;

    #[test]
    fn suffix_detection_matches_case_insensitively() {
        assert!(is_spring_ron(Path::new("assets/rigs/hero.glb.spring.ron")));
        assert!(is_spring_ron(Path::new("assets/rigs/HERO.SPRING.RON")));
        assert!(!is_spring_ron(Path::new("assets/rigs/hero.drivers.ron")));
        assert!(!is_spring_ron(Path::new("assets/rigs/spring.ron")));
    }

    #[test]
    fn import_validates_v2_and_rejects_malformed_with_stable_codes() {
        let ok = br#"(
            format_version: 2,
            chains: [(
                name: "tail",
                joints: ["t0", "t1"],
                joint_limits: [(joint: "t0", cone_half_angle: Some(0.5), twist_min: Some(-0.2), twist_max: Some(0.2))],
            )],
        )"#;
        let setup = import_spring_ron(Path::new("tail.spring.ron"), ok).expect("valid v2");
        assert_eq!(setup.chains[0].joint_limits.len(), 1);

        let utf8_err = import_spring_ron(Path::new("bad.spring.ron"), &[0xff, 0xfe]).expect_err("utf8");
        assert_eq!(utf8_err.code(), "spring_parse");

        let ver_err =
            import_spring_ron(Path::new("v99.spring.ron"), b"(format_version: 99)").expect_err("version");
        assert_eq!(ver_err.code(), "spring_unknown_version");

        let bad_limit = br#"(format_version: 2, chains: [(name: "t", joints: ["a", "b"], joint_limits: [(joint: "a", twist_min: Some(0.5), twist_max: Some(-0.5))])])"#;
        let invalid_err = import_spring_ron(Path::new("inv.spring.ron"), bad_limit).expect_err("invalid");
        assert_eq!(invalid_err.code(), "spring_invalid");
    }

    #[test]
    fn skeleton_validation_reports_missing_and_non_child_joints() {
        let skel = Skeleton::from_local_bind(
            vec!["root".into(), "a".into(), "b".into(), "other".into()],
            vec![None, Some(0), Some(1), Some(0)],
            vec![
                LocalBind::default(),
                LocalBind {
                    translation: Vec3::X,
                    ..LocalBind::default()
                },
                LocalBind {
                    translation: Vec3::X,
                    ..LocalBind::default()
                },
                LocalBind {
                    translation: Vec3::Y,
                    ..LocalBind::default()
                },
            ],
        )
        .expect("skeleton");

        let good = SpringBoneSetup::from_ron_str(
            r#"(
                format_version: 2,
                chains: [(name: "c", joints: ["a", "b"])],
                colliders: [(name: "body", joint: "root", shape: Sphere(radius: 0.1))],
            )"#,
        )
        .expect("good");
        assert!(validate_spring_against_skeleton(&good, &skel).is_empty());

        let bad = SpringBoneSetup::from_ron_str(
            r#"(
                format_version: 2,
                chains: [
                    (name: "broken_order", joints: ["a", "other"]),
                    (name: "missing", joints: ["ghost", "b"]),
                ],
                colliders: [(name: "bad_col", joint: "no_such_joint", shape: Sphere(radius: 0.1))],
            )"#,
        )
        .expect("bad setup parses");
        let issues = validate_spring_against_skeleton(&bad, &skel);
        assert_eq!(issues.len(), 3, "{issues:?}");
    }
}
