// SPDX-License-Identifier: MPL-2.0
//! Project launch profiles (P-342, ADR-7843, ADR-16404). Desktop tool data, never a runtime dependency.
//!
//! Version 2 adds an external program: a path, argument tokens, a working directory and
//! environment pairs. A version 1 file has none of those fields; `LaunchProfiles::from_ron`
//! fills the defaults and rewrites `format_version` to 2.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Project-relative path of the launch profile collection.
pub const FILE: &str = "config/launch_profiles.ron";
/// Current launch-profile format version. Version 1 migrates by filling the external-program fields.
pub const FORMAT_VERSION: u32 = 2;

/// One environment variable handed to an external program. The launcher sets `REGIA_AGENT_DIR`
/// itself and refuses that key here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchEnv {
    /// `[A-Za-z_][A-Za-z0-9_]*`, at most 128 bytes. Not `REGIA_AGENT_DIR`.
    pub key: String,
    /// The value. At most 4096 bytes, no NUL and no control characters.
    pub value: String,
}

/// The targets a profile can name.
pub const TARGETS: [&str; 5] = ["standalone", "android", "external", "ios-simulator", "ios-device"];

/// One named recipe for the editor launcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchProfile {
    /// Human-readable unique name (1–128 bytes, no control characters).
    pub name: String,
    /// One of [`TARGETS`].
    pub target: String,
    /// `dev`, `shipping`, or a named project build profile. Unused when `target` is `external`.
    pub build_profile: String,
    /// `incremental`, `full`, or `skip` (packaging may still cook required content).
    /// Ignored when `target` is `external`: that launch does not cook.
    pub cook: String,
    /// Whether to package before deployment/start. Ignored when `target` is `external`.
    pub package: bool,
    /// Android device serial, or the UDID of an iOS Simulator or device; `None` chooses the only
    /// usable one (Simulator: the booted or newest iPhone).
    pub device: Option<String>,
    /// Optional level path under the project's assets directory.
    pub start_level: Option<String>,
    /// Application arguments, already separated into tokens. Never shell text.
    pub extra_arguments: Vec<String>,
    /// Program to run when `target` is `external`. Absolute paths are allowed.
    #[serde(default)]
    pub program: Option<String>,
    /// Working directory of an external program. `None` uses the open project.
    #[serde(default)]
    pub working_directory: Option<String>,
    /// Environment of an external program, applied before the launcher sets `REGIA_AGENT_DIR`.
    #[serde(default)]
    pub environment: Vec<LaunchEnv>,
}

impl Default for LaunchProfile {
    fn default() -> Self {
        Self {
            name: "New profile".into(),
            target: "standalone".into(),
            build_profile: "dev".into(),
            cook: "incremental".into(),
            package: false,
            device: None,
            start_level: None,
            extra_arguments: Vec::new(),
            program: None,
            working_directory: None,
            environment: Vec::new(),
        }
    }
}

impl LaunchProfile {
    /// Checks the portable data contract (target-specific launch support is checked separately).
    ///
    /// # Errors
    /// Empty names, invalid choices, unsafe relative paths, control characters or excessive input.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() || self.name.len() > 128 || self.name.chars().any(char::is_control) {
            return Err("Profile name must contain 1–128 bytes without control characters".into());
        }
        if !TARGETS.contains(&self.target.as_str()) {
            return Err(format!("Target is one of {}", TARGETS.join(", ")));
        }
        if self.build_profile.is_empty()
            || self.build_profile.len() > 128
            || !self
                .build_profile
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("Build profile must be a name containing letters, digits, _ or -".into());
        }
        if !matches!(self.cook.as_str(), "incremental" | "full" | "skip") {
            return Err("Cook is incremental, full or skip".into());
        }
        if let Some(level) = &self.start_level
            && (level.is_empty()
                || level.len() > 4096
                || level.starts_with('/')
                || level.contains(['\\', ':'])
                || level.split('/').any(|part| part == ".." || part.is_empty())
                || level.chars().any(char::is_control))
        {
            return Err("Start level must be a relative path under assets/ without ..".into());
        }
        if let Some(device) = &self.device
            && (device.is_empty() || device.len() > 512 || device.chars().any(char::is_control))
        {
            return Err("Device must be a nonempty adb serial or iOS UDID without control characters".into());
        }
        if self.extra_arguments.len() > 128
            || self
                .extra_arguments
                .iter()
                .any(|a| a.len() > 4096 || a.contains('\0'))
        {
            return Err("At most 128 arguments, each at most 4096 bytes without NUL".into());
        }
        if self.target == "external" {
            match self.program.as_deref() {
                Some(program) if program_path_ok(program) => {}
                _ => {
                    return Err(
                        "An external target needs a program path (1–4096 bytes, no control characters)"
                            .into(),
                    );
                }
            }
        } else if self
            .program
            .as_ref()
            .is_some_and(|program| !program_path_ok(program))
        {
            return Err("Program path must be 1–4096 bytes without control characters".into());
        }
        if self
            .working_directory
            .as_ref()
            .is_some_and(|dir| !program_path_ok(dir))
        {
            return Err("Working directory must be 1–4096 bytes without control characters".into());
        }
        if self.environment.len() > 64 {
            return Err("At most 64 environment variables".into());
        }
        let mut keys = BTreeSet::new();
        for pair in &self.environment {
            if !env_key_ok(&pair.key) {
                return Err(
                    "Environment names are [A-Za-z_][A-Za-z0-9_]* of at most 128 bytes, and not REGIA_AGENT_DIR"
                        .into(),
                );
            }
            if pair.value.len() > 4096 || pair.value.chars().any(char::is_control) {
                return Err("Environment values are at most 4096 bytes without control characters".into());
            }
            if !keys.insert(pair.key.as_str()) {
                return Err(format!("Duplicate environment name {:?}", pair.key));
            }
        }
        Ok(())
    }
}

/// A program path or working directory: nonempty, bounded, and free of control characters.
/// Absolute paths are allowed. The launcher passes the string as one argv token, never to a shell.
fn program_path_ok(text: &str) -> bool {
    !text.is_empty() && text.len() <= 4096 && !text.chars().any(char::is_control)
}

/// An environment name the profile may store. `REGIA_AGENT_DIR` is the launcher's.
fn env_key_ok(key: &str) -> bool {
    if key == "REGIA_AGENT_DIR" || key.len() > 128 {
        return false;
    }
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The complete `config/launch_profiles.ron` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchProfiles {
    /// Explicit format version (currently 2).
    pub format_version: u32,
    /// Profiles in user order. Names are unique and case-sensitive.
    pub profiles: Vec<LaunchProfile>,
}

impl Default for LaunchProfiles {
    fn default() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            profiles: Vec::new(),
        }
    }
}

impl LaunchProfiles {
    /// Validates the collection, rejecting older/unsupported versions and duplicate names.
    ///
    /// # Errors
    /// A bad version, duplicate name, more than 256 profiles or an invalid profile.
    pub fn validate(&self) -> Result<(), String> {
        if self.format_version != FORMAT_VERSION {
            return Err(format!(
                "launch_profiles format_version {} is unsupported; expected {FORMAT_VERSION}",
                self.format_version
            ));
        }
        if self.profiles.len() > 256 {
            return Err("At most 256 launch profiles are supported".into());
        }
        let mut names = BTreeSet::new();
        for profile in &self.profiles {
            profile.validate()?;
            if !names.insert(&profile.name) {
                return Err(format!("Duplicate launch profile {:?}", profile.name));
            }
        }
        Ok(())
    }

    /// Parses and validates a document. A version 1 file is accepted: the external-program fields
    /// default and `format_version` becomes 2. A later version is refused without rewriting it.
    ///
    /// # Errors
    /// Malformed RON or failed validation.
    pub fn from_ron(text: &str) -> Result<Self, String> {
        if text.len() > 4 * 1024 * 1024 {
            return Err("Launch profiles exceed 4 MiB".into());
        }
        let mut file: Self = ron::from_str(text).map_err(|e| e.to_string())?;
        // v1 omits program, working_directory and environment. Serde defaults fill them.
        if file.format_version == 1 {
            file.format_version = FORMAT_VERSION;
        }
        file.validate()?;
        Ok(file)
    }

    /// Serializes a valid collection.
    ///
    /// # Errors
    /// Invalid data or serialization failure.
    pub fn to_ron(&self) -> Result<String, String> {
        self.validate()?;
        let text = ron::ser::to_string_pretty(self, regia_core::ron_pretty()).map_err(|e| e.to_string())?;
        if text.len() > 4 * 1024 * 1024 {
            return Err("Launch profiles exceed 4 MiB".into());
        }
        Ok(text)
    }
}

/// Serde field lists for the frozen-format checker; no enum wire spellings are implicit.
#[must_use]
pub fn schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<LaunchProfiles>(),
        regia_core::schema::serde_field_names::<LaunchProfile>(),
        regia_core::schema::serde_field_names::<LaunchEnv>(),
    ])
}

/// Versions a loader can migrate up to [`FORMAT_VERSION`].
#[must_use]
pub fn migration_sources() -> Vec<u32> {
    vec![1]
}

/// Rewrites a version 1 or 2 document to the current canonical text.
///
/// # Errors
/// `from` is not 1 or 2, the bytes are not UTF-8, or the document does not validate.
pub fn migrate_bytes(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if from == 0 || from > FORMAT_VERSION {
        return Err(format!("no migrator registered from v{from}"));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))?;
    LaunchProfiles::from_ron(text)?.to_ron().map(String::into_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_profiles_refuse_duplicates_paths_and_future_versions() {
        let profile = LaunchProfile::default();
        let mut file = LaunchProfiles {
            profiles: vec![profile.clone()],
            ..Default::default()
        };
        assert_eq!(
            LaunchProfiles::from_ron(&file.to_ron().expect("write")).expect("read"),
            file
        );
        file.profiles.push(profile);
        assert!(file.validate().is_err());
        file.profiles.pop();
        file.profiles[0].start_level = Some("../outside.level.ron".into());
        assert!(file.validate().is_err());
        assert!(
            LaunchProfiles::from_ron("(format_version:3,profiles:[])")
                .expect_err("future")
                .contains('3')
        );
        assert!(LaunchProfiles::from_ron("(format_version:1,profiles:[],unknown:true)").is_err());
        let migrated = LaunchProfiles::from_ron(
            "(format_version:1,profiles:[(name:\"Desk\",target:\"standalone\",build_profile:\"dev\",cook:\"incremental\",package:false,device:None,start_level:None,extra_arguments:[])])",
        )
        .expect("v1 migrates");
        assert_eq!(migrated.format_version, FORMAT_VERSION);
        assert!(migrated.profiles[0].program.is_none());
        assert!(migrated.profiles[0].environment.is_empty());
        let external = LaunchProfile {
            name: "Game".into(),
            target: "external".into(),
            program: Some("/opt/regia/game".into()),
            working_directory: Some("/opt/regia".into()),
            environment: vec![LaunchEnv {
                key: "GAME_MODE".into(),
                value: "dev".into(),
            }],
            ..LaunchProfile::default()
        };
        external.validate().expect("external profile");
        let mut pinned = external.clone();
        pinned.environment[0].key = "REGIA_AGENT_DIR".into();
        assert!(pinned.validate().is_err());
        let mut bare = external.clone();
        bare.program = None;
        assert!(bare.validate().is_err());
        assert_eq!(
            schema_fingerprint(),
            "format_version,profiles;name,target,build_profile,cook,package,device,start_level,extra_arguments,program,working_directory,environment;key,value"
        );
        assert_eq!(
            blake3::hash(schema_fingerprint().as_bytes()).to_hex().as_str(),
            "77f9d5ddcbef766129b6f126d1eeb03c6de69b8321e5d36b7e0a05c614498ff8"
        );
    }
}
