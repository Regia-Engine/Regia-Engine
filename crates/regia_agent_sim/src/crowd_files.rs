// SPDX-License-Identifier: MPL-2.0
//! Checks crowd files (`docs/formats/crowds.md`) without loading them into a game: `crowd.validate` on the agent
//! protocol and `regia crowd check` on the command line. The checks are the loaders' own, so a file that passes
//! here loads.

use std::io::Read as _;
use std::path::Path;

use regia_ai::crowd_brain::{self, CrowdBrainDef};
use regia_animation::crowd_archetype::{self, CrowdArchetypeDef};
use regia_animation::crowd_motion::{self, CrowdMotionTreeDef};
use regia_asset::authored::AuthoredError;
use regia_asset::crowd_bake::{self, CrowdBake, CrowdBakeError};
use regia_ecs::prelude::World;
use regia_framework::crowd_placement::{self, CrowdPlacementDef};
use serde::Serialize;
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Largest `text` parameter of `crowd.validate`, in bytes: the largest of the formats' own limits.
pub(crate) const MAX_CROWD_TEXT: usize = 8 << 20;
/// Largest file read from disk, in bytes.
const MAX_CROWD_FILE: u64 = 1 << 30;

/// The error code for a file whose name or `format` names no crowd format.
pub const CROWD_FILE_FORMAT: &str = "crowd_file_format";
/// The error code for a file that cannot be read.
pub const CROWD_FILE_IO: &str = "crowd_file_io";

/// A crowd file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrowdFileFormat {
    /// `.crowdbrain.ron`.
    Brain,
    /// `.motiontree.ron`.
    MotionTree,
    /// `.crowdplace.ron`.
    Placement,
    /// `.crowdarchetype.ron`.
    Archetype,
    /// `.crowdbake.bin`.
    Bake,
}

impl CrowdFileFormat {
    /// Every format.
    pub const ALL: [Self; 5] = [
        Self::Brain,
        Self::MotionTree,
        Self::Placement,
        Self::Archetype,
        Self::Bake,
    ];

    /// The registry name, such as `crowd-brain`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Brain => crowd_brain::CROWD_BRAIN_FORMAT,
            Self::MotionTree => crowd_motion::CROWD_MOTION_FORMAT,
            Self::Placement => crowd_placement::CROWD_PLACE_FORMAT,
            Self::Archetype => crowd_archetype::CROWD_ARCHETYPE_FORMAT,
            Self::Bake => crowd_bake::CROWD_BAKE_FORMAT,
        }
    }

    /// The file suffix, such as `.crowdbrain.ron`.
    #[must_use]
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Brain => crowd_brain::CROWD_BRAIN_SUFFIX,
            Self::MotionTree => crowd_motion::CROWD_MOTION_SUFFIX,
            Self::Placement => crowd_placement::CROWD_PLACE_SUFFIX,
            Self::Archetype => crowd_archetype::CROWD_ARCHETYPE_SUFFIX,
            Self::Bake => crowd_bake::CROWD_BAKE_SUFFIX,
        }
    }

    /// The format called `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.name() == name)
    }

    /// The format of the file at `path`, by its suffix.
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|format| path.ends_with(format.suffix()))
    }

    const fn version(self) -> u32 {
        match self {
            Self::Brain => crowd_brain::CROWD_BRAIN_FORMAT_VERSION,
            Self::MotionTree => crowd_motion::CROWD_MOTION_FORMAT_VERSION,
            Self::Placement => crowd_placement::CROWD_PLACE_FORMAT_VERSION,
            Self::Archetype => crowd_archetype::CROWD_ARCHETYPE_FORMAT_VERSION,
            Self::Bake => crowd_bake::CROWD_BAKE_FORMAT_VERSION,
        }
    }

    const fn parse_code(self) -> &'static str {
        match self {
            Self::Brain => "crowd_brain_parse",
            Self::MotionTree => "crowd_motion_parse",
            Self::Placement => "crowd_place_parse",
            Self::Archetype => "crowd_archetype_parse",
            Self::Bake => "crowd_bake_invalid",
        }
    }
}

/// What is wrong with a crowd file. The loaders stop at the first problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrowdFileError {
    /// The stable code, such as `crowd_brain_invalid`.
    pub code: String,
    /// The field path, such as `rules[2].when`, when the problem belongs to one field.
    pub path: Option<String>,
    /// What is wrong.
    pub message: String,
}

impl CrowdFileError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            path: None,
            message: message.into(),
        }
    }
}

impl From<AuthoredError> for CrowdFileError {
    fn from(error: AuthoredError) -> Self {
        let code = error.code();
        match error {
            AuthoredError::Invalid { path, message, .. } => Self {
                path: Some(path),
                ..Self::new(code, message)
            },
            AuthoredError::Parse { message, .. } => Self::new(code, message),
            AuthoredError::Version { found, supported, .. } => Self {
                path: Some("format_version".to_owned()),
                ..Self::new(
                    code,
                    format!("unsupported version {found} (this build reads version {supported})"),
                )
            },
        }
    }
}

impl From<CrowdBakeError> for CrowdFileError {
    fn from(error: CrowdBakeError) -> Self {
        let code = error.code();
        match error {
            CrowdBakeError::Invalid { path, message } => Self {
                path: Some(path),
                ..Self::new(code, message)
            },
            other => Self::new(code, other.to_string()),
        }
    }
}

/// The result of checking one crowd file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrowdFileReport {
    /// The file as given; none for a text.
    pub path: Option<String>,
    /// Whether the file loads.
    pub ok: bool,
    /// The registry name of the format, when it is known.
    pub format: Option<&'static str>,
    /// The version of a file that loads.
    pub format_version: Option<u32>,
    /// The `name` in a file that loads (the archetype name of a bake).
    pub name: Option<String>,
    /// Whether the bytes are what the engine's writer produces. A file that is not canonical still loads.
    pub canonical: Option<bool>,
    /// The first problem of a file that does not load; otherwise empty.
    pub errors: Vec<CrowdFileError>,
}

impl CrowdFileReport {
    fn failed(path: Option<&str>, format: Option<CrowdFileFormat>, error: CrowdFileError) -> Self {
        Self {
            path: path.map(str::to_owned),
            ok: false,
            format: format.map(CrowdFileFormat::name),
            format_version: None,
            name: None,
            canonical: None,
            errors: vec![error],
        }
    }
}

/// Loads `bytes` as `format`: the name inside and the canonical bytes.
fn load(format: CrowdFileFormat, bytes: &[u8]) -> Result<(String, Vec<u8>), CrowdFileError> {
    let text = || {
        std::str::from_utf8(bytes)
            .map_err(|error| CrowdFileError::new(format.parse_code(), format!("not UTF-8: {error}")))
    };
    Ok(match format {
        CrowdFileFormat::Brain => {
            let def = CrowdBrainDef::from_ron(text()?)?;
            let canonical = def.to_ron_string()?;
            (def.name, canonical.into_bytes())
        }
        CrowdFileFormat::MotionTree => {
            let def = CrowdMotionTreeDef::from_ron(text()?)?;
            let canonical = def.to_ron_string()?;
            (def.name, canonical.into_bytes())
        }
        CrowdFileFormat::Placement => {
            let def = CrowdPlacementDef::from_ron(text()?)?;
            let canonical = def.to_ron_string()?;
            (def.name, canonical.into_bytes())
        }
        CrowdFileFormat::Archetype => {
            let def = CrowdArchetypeDef::from_ron(text()?)?;
            let canonical = def.to_ron_string()?;
            (def.name, canonical.into_bytes())
        }
        CrowdFileFormat::Bake => {
            let bake = CrowdBake::from_bytes(bytes)?;
            let canonical = bake.to_bytes()?;
            (bake.archetype, canonical)
        }
    })
}

/// Checks the contents of a crowd file.
#[must_use]
pub fn check_crowd_bytes(path: Option<&str>, format: CrowdFileFormat, bytes: &[u8]) -> CrowdFileReport {
    match load(format, bytes) {
        Ok((name, canonical)) => CrowdFileReport {
            path: path.map(str::to_owned),
            ok: true,
            format: Some(format.name()),
            format_version: Some(format.version()),
            name: Some(name),
            canonical: Some(canonical == bytes),
            errors: Vec::new(),
        },
        Err(error) => CrowdFileReport::failed(path, Some(format), error),
    }
}

/// Checks the crowd file `file`, reported as `shown`. `format` overrides the suffix.
#[must_use]
pub fn check_crowd_file(file: &Path, shown: &str, format: Option<CrowdFileFormat>) -> CrowdFileReport {
    let Some(format) = format.or_else(|| CrowdFileFormat::from_path(shown)) else {
        let suffixes: Vec<_> = CrowdFileFormat::ALL.map(CrowdFileFormat::suffix).to_vec();
        let message = format!("not a crowd file; the name ends in {}", suffixes.join(", "));
        return CrowdFileReport::failed(Some(shown), None, CrowdFileError::new(CROWD_FILE_FORMAT, message));
    };
    let mut bytes = Vec::new();
    let read = std::fs::File::open(file).and_then(|f| f.take(MAX_CROWD_FILE + 1).read_to_end(&mut bytes));
    let problem = match read {
        Err(error) => Some(error.to_string()),
        Ok(_) if bytes.len() as u64 > MAX_CROWD_FILE => Some(format!("larger than {MAX_CROWD_FILE} bytes")),
        Ok(_) => None,
    };
    match problem {
        Some(message) => CrowdFileReport::failed(
            Some(shown),
            Some(format),
            CrowdFileError::new(CROWD_FILE_IO, message),
        ),
        None => check_crowd_bytes(Some(shown), format, &bytes),
    }
}

/// `crowd.validate { path | text, format? }`: a [`CrowdFileReport`]. A file that does not load is an answer
/// (`ok: false`), not an RPC error.
#[doc(hidden)]
pub fn validate(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let format = match crate::params::opt_str(params, "format")? {
        None => None,
        Some(name) => Some(CrowdFileFormat::from_name(name).ok_or_else(|| {
            let names = CrowdFileFormat::ALL.map(CrowdFileFormat::name).join(", ");
            RpcError::invalid_params(format!("format `{name}` is not one of {names}"))
        })?),
    };
    let report = match (
        crate::params::opt_str(params, "text")?,
        crate::params::opt_str(params, "path")?,
    ) {
        (Some(_), Some(_)) => {
            return Err(RpcError::invalid_params("pass `path` or `text`, not both"));
        }
        (Some(text), None) => {
            if text.len() > MAX_CROWD_TEXT {
                return Err(RpcError::invalid_params(format!(
                    "text is {} bytes; the limit is {MAX_CROWD_TEXT}",
                    text.len()
                )));
            }
            let format = format
                .ok_or_else(|| RpcError::invalid_params("`text` needs `format`, such as \"crowd-brain\""))?;
            check_crowd_bytes(None, format, text.as_bytes())
        }
        (None, Some(rel)) => {
            let full = crate::req_path::project_file(world, "path", rel)?;
            check_crowd_file(&full, rel, format)
        }
        (None, None) => {
            return Err(RpcError::invalid_params(
                "pass `path` (a project-relative crowd file) or `text` with `format`",
            ));
        }
    };
    Ok(json!(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRAIN: &str = include_str!("../../regia_agent/src/fuzz_targets/fixtures/crowd.crowdbrain.ron");
    const MOTION: &str = include_str!("../../regia_agent/src/fuzz_targets/fixtures/crowd.motiontree.ron");
    const PLACE: &str = include_str!("../../regia_agent/src/fuzz_targets/fixtures/crowd.crowdplace.ron");
    const ARCHETYPE: &str =
        include_str!("../../regia_agent/src/fuzz_targets/fixtures/crowd.crowdarchetype.ron");

    fn call(params: Value) -> Result<Value, RpcError> {
        validate(&mut World::new(), &params)
    }

    #[test]
    fn a_good_text_of_each_format_loads() {
        for (format, text, name) in [
            ("crowd-brain", BRAIN, "troop-rifleman"),
            ("crowd-motion-tree", MOTION, "humanoid-troop-motion"),
            ("crowd-place", PLACE, "plaza-crowd"),
            ("crowd-archetype", ARCHETYPE, "trooper"),
        ] {
            let out = call(json!({ "text": text, "format": format })).expect("answers");
            assert_eq!(out["ok"], true, "{format}: {out}");
            assert_eq!(out["format"], format);
            assert_eq!(out["format_version"], 1);
            assert_eq!(out["name"], name);
            assert_eq!(out["errors"], json!([]));
        }
    }

    #[test]
    fn a_problem_carries_its_code_and_field() {
        let v9 = BRAIN.replacen("format_version: 1", "format_version: 9", 1);
        let out = call(json!({ "text": v9, "format": "crowd-brain" })).expect("answers");
        assert_eq!(out["ok"], false);
        assert_eq!(out["errors"][0]["code"], "crowd_brain_version");
        assert_eq!(out["errors"][0]["path"], "format_version");

        let unknown = PLACE.replacen("name:", "nam:", 1);
        let out = call(json!({ "text": unknown, "format": "crowd-place" })).expect("answers");
        assert_eq!(out["errors"][0]["code"], "crowd_place_parse");

        let unnamed = ARCHETYPE.replacen("name: \"trooper\"", "name: \"\"", 1);
        let out = call(json!({ "text": unnamed, "format": "crowd-archetype" })).expect("answers");
        assert_eq!(out["errors"][0]["code"], "crowd_archetype_invalid");
        assert_eq!(out["errors"][0]["path"], "name");
    }

    #[test]
    fn a_text_that_is_not_canonical_still_loads() {
        let canonical = CrowdBrainDef::from_ron(BRAIN)
            .and_then(|def| def.to_ron_string())
            .expect("writes");
        let report = |text: &str| check_crowd_bytes(None, CrowdFileFormat::Brain, text.as_bytes());
        assert_eq!(report(&canonical).canonical, Some(true));
        let commented = report(&format!("// a comment\n{canonical}"));
        assert_eq!((commented.ok, commented.canonical), (true, Some(false)));
    }

    #[test]
    fn bad_parameters_are_rpc_errors() {
        for params in [
            json!({}),
            json!({ "text": BRAIN }),
            json!({ "text": BRAIN, "format": "crowd-soup" }),
            json!({ "text": BRAIN, "path": "a.crowdbrain.ron", "format": "crowd-brain" }),
        ] {
            assert!(call(params.clone()).is_err(), "{params}");
        }
    }

    #[test]
    fn files_are_told_apart_by_suffix() {
        for format in CrowdFileFormat::ALL {
            let path = format!("assets/crowds/a{}", format.suffix());
            assert_eq!(CrowdFileFormat::from_path(&path), Some(format));
            assert_eq!(CrowdFileFormat::from_name(format.name()), Some(format));
        }
        let other = check_crowd_file(Path::new("a.ron"), "a.ron", None);
        assert_eq!(other.errors[0].code, CROWD_FILE_FORMAT);
        let missing = check_crowd_file(Path::new("no/a.crowdbake.bin"), "a.crowdbake.bin", None);
        assert_eq!(missing.errors[0].code, CROWD_FILE_IO);
        let not_a_bake = check_crowd_bytes(None, CrowdFileFormat::Bake, b"RIFF");
        assert_eq!(not_a_bake.errors[0].code, "crowd_bake_magic");
    }
}
