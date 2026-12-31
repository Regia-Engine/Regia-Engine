// SPDX-License-Identifier: MPL-2.0
//! The plan's answers (spec 125 § 6.3): saved in the state file by `regia setup answers set`,
//! overridden for one call by `--answer key=value`, else the defaults of the host.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::SetupError;
use super::host::Host;
use super::steps::{RELEASE_INDEX, ReleaseFile, host_triple, parse_release_index, tools_archive_name};

/// The answer keys, in the order `answers get` prints them.
pub const ANSWER_KEYS: &[&str] = &[
    "install_from",
    "engine_dir",
    "targets",
    "mode",
    "client",
    "template",
    "projects_dir",
    "project_name",
];

/// The values of `targets`.
pub const TARGETS: &[&str] = &["desktop", "android", "windows_cross", "deck"];
/// The values of `mode`.
pub const MODES: &[&str] = &["local", "copilot", "orchestrate"];
/// The values of `client`.
pub const CLIENTS: &[&str] = &[
    "claude-code",
    "generic-stdio",
    "generic-http",
    "codex",
    "gemini-cli",
    "vscode",
];

/// The answers in force for one plan or run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answers {
    /// `release` or `source`.
    pub install_from: String,
    /// The engine folder.
    pub engine_dir: PathBuf,
    /// Subset of [`TARGETS`]; always holds `desktop`.
    pub targets: Vec<String>,
    /// One of [`MODES`].
    pub mode: String,
    /// One of [`CLIENTS`], when known.
    pub client: Option<String>,
    /// A template id of `regia new`.
    pub template: String,
    /// Where projects live.
    pub projects_dir: PathBuf,
    /// The first project's display name.
    pub project_name: String,
    /// The engine this `regia` runs from, when it runs from one (not an answer).
    pub running_engine: Option<PathBuf>,
    /// The release hash list found beside the engine (not an answer).
    pub release_index: Option<Vec<ReleaseFile>>,
    /// Build jobs (doctor's rule: threads, capped at 2 GiB of RAM each; not an answer).
    pub build_jobs: usize,
    /// How often `verify` tries `agent.hello` before it gives up (not an answer).
    pub verify_attempts: u32,
}

impl Answers {
    /// Whether `target` is among the targets.
    pub fn has_target(&self, target: &str) -> bool {
        self.targets.iter().any(|t| t == target)
    }

    /// The answers as the plan's `answers` object.
    pub fn to_json(&self) -> Value {
        json!({
            "install_from": self.install_from,
            "engine_dir": self.engine_dir,
            "targets": self.targets,
            "mode": self.mode,
            "client": self.client,
            "template": self.template,
            "projects_dir": self.projects_dir,
            "project_name": self.project_name,
        })
    }
}

/// The user's home folder (`HOME`; `USERPROFILE` on Windows).
pub fn home(host: &dyn Host) -> Option<PathBuf> {
    let key = if host.os() == "windows" {
        "USERPROFILE"
    } else {
        "HOME"
    };
    host.env(key).or_else(|| host.env("HOME")).map(PathBuf::from)
}

/// The default engine folder of a fresh install (spec 125 § 6.3): Linux
/// `~/.local/share/regia/engine-<version>` (under `XDG_DATA_HOME` when set), macOS
/// `~/Regia/engine-<version>`, Windows `%LOCALAPPDATA%\Regia\e<version>`.
pub fn default_engine_dir(host: &dyn Host, version: &str) -> Option<PathBuf> {
    match host.os() {
        "windows" => host
            .env("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| home(host).map(|h| h.join("AppData").join("Local")))
            .map(|d| d.join("Regia").join(format!("e{version}"))),
        "macos" => home(host).map(|h| h.join("Regia").join(format!("engine-{version}"))),
        _ => host
            .env("XDG_DATA_HOME")
            .map(PathBuf::from)
            // The base directory specification says to ignore a relative value.
            .filter(|d| d.is_absolute())
            .or_else(|| home(host).map(|h| h.join(".local").join("share")))
            .map(|d| d.join("regia").join(format!("engine-{version}"))),
    }
}

/// Expands a leading `~` against the home folder.
pub fn expand(host: &dyn Host, text: &str) -> PathBuf {
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\"))
        && let Some(h) = home(host)
    {
        return h.join(rest);
    }
    if text == "~"
        && let Some(h) = home(host)
    {
        return h;
    }
    PathBuf::from(text)
}

fn invalid(key: &str, value: &str, allowed: &str) -> SetupError {
    SetupError::new(
        "setup_answer_invalid",
        format!("`{key}={value}` is not a valid answer"),
        format!("`{key}` takes {allowed}"),
    )
}

/// Checks one `key=value` and returns the value as stored in the state file.
///
/// # Errors
///
/// `setup_answer_invalid` for an unknown key or a value outside the key's set.
pub fn parse_answer(host: &dyn Host, pair: &str) -> Result<(String, Value), SetupError> {
    let Some((key, value)) = pair.split_once('=') else {
        return Err(SetupError::new(
            "setup_answer_invalid",
            format!("`{pair}` is not key=value"),
            format!("the keys are {}", ANSWER_KEYS.join(", ")),
        ));
    };
    let (key, value) = (key.trim(), value.trim());
    let stored = match key {
        "install_from" if ["release", "source"].contains(&value) => json!(value),
        "install_from" => return Err(invalid(key, value, "`release` or `source`")),
        "engine_dir" | "projects_dir" if !value.is_empty() => {
            let path = expand(host, value);
            if !path.is_absolute() {
                return Err(invalid(key, value, "an absolute path (or one starting with ~)"));
            }
            json!(path)
        }
        "targets" => {
            let mut list: Vec<&str> = vec!["desktop"];
            for t in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if !TARGETS.contains(&t) {
                    return Err(invalid(
                        key,
                        value,
                        &format!("a comma list of {}", TARGETS.join(", ")),
                    ));
                }
                if !list.contains(&t) {
                    list.push(t);
                }
            }
            json!(list)
        }
        "mode" if MODES.contains(&value) => json!(value),
        "mode" => return Err(invalid(key, value, &MODES.join(", "))),
        "client" if CLIENTS.contains(&value) => json!(value),
        "client" => return Err(invalid(key, value, &CLIENTS.join(", "))),
        "template" if regia_templates::template_files(value).is_some() => json!(value),
        "template" => return Err(invalid(key, value, &regia_templates::TEMPLATE_IDS.join(", "))),
        "project_name" if regia_cli::new_project::crate_name_for(value).is_ok() => json!(value),
        "project_name" => {
            return Err(invalid(
                key,
                value,
                "a name that starts with a letter (it becomes the crate name)",
            ));
        }
        _ if !ANSWER_KEYS.contains(&key) => {
            return Err(SetupError::new(
                "setup_answer_invalid",
                format!("`{key}` is not an answer key"),
                format!("the keys are {}", ANSWER_KEYS.join(", ")),
            ));
        }
        _ => return Err(invalid(key, value, "a value")),
    };
    Ok((key.to_string(), stored))
}

fn release_index(dirs: &[&Path]) -> Option<Vec<ReleaseFile>> {
    dirs.iter()
        .find_map(|d| std::fs::read_to_string(d.join(RELEASE_INDEX)).ok())
        .map(|t| parse_release_index(&t))
}

/// Build jobs: threads, capped so each job has 2 GiB of available RAM (doctor's rule).
fn build_jobs() -> usize {
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let info = regia::platform::OsInfo::detect();
    let by_ram = (info.total_ram_bytes / (2 << 30)) as usize;
    if by_ram == 0 {
        threads
    } else {
        threads.min(by_ram).max(1)
    }
}

/// The answers in force: `saved`, overridden by `overrides`, else the host's defaults.
///
/// # Errors
///
/// `setup_answer_invalid` for a bad override.
pub fn resolve(
    host: &dyn Host,
    saved: &BTreeMap<String, Value>,
    overrides: &[String],
    running_engine: Option<PathBuf>,
) -> Result<Answers, SetupError> {
    let mut map = saved.clone();
    for pair in overrides {
        let (k, v) = parse_answer(host, pair)?;
        map.insert(k, v);
    }
    let text = |k: &str| map.get(k).and_then(Value::as_str).map(str::to_string);
    let version = regia_core::engine_version::CURRENT.to_string();
    let engine_dir = text("engine_dir")
        .map(PathBuf::from)
        .or_else(|| running_engine.clone())
        .or_else(|| default_engine_dir(host, &version))
        .unwrap_or_else(|| PathBuf::from(format!("regia-engine-{version}")));
    let exe_dir = host.regia_exe().parent().map(Path::to_path_buf);
    let mut dirs: Vec<&Path> = vec![engine_dir.as_path()];
    if let Some(d) = exe_dir.as_deref() {
        dirs.push(d);
    }
    let index = release_index(&dirs);
    let tools = tools_archive_name(&version, &host_triple(host.os(), host.arch()), host.os());
    let has_tools = index.as_ref().is_some_and(|i| i.iter().any(|f| f.name == tools));
    let install_from = text("install_from").unwrap_or_else(|| {
        if has_tools
            || (engine_dir.join("bin").join("regia").is_file()
                && running_engine.as_deref() == Some(engine_dir.as_path()))
        {
            "release".into()
        } else {
            "source".into()
        }
    });
    let targets = map
        .get("targets")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_else(|| vec!["desktop".to_string()]);
    let projects_dir = text("projects_dir")
        .map(PathBuf::from)
        .or_else(|| home(host).map(|h| h.join("RegiaProjects")))
        .unwrap_or_else(|| PathBuf::from("RegiaProjects"));
    let client = text("client").or_else(|| host.env("CLAUDECODE").map(|_| "claude-code".to_string()));
    Ok(Answers {
        install_from,
        engine_dir,
        targets,
        mode: text("mode").unwrap_or_else(|| "local".into()),
        client,
        template: text("template").unwrap_or_else(|| "first_person".into()),
        projects_dir,
        project_name: text("project_name").unwrap_or_else(|| "My Game".into()),
        running_engine,
        release_index: index,
        build_jobs: build_jobs(),
        verify_attempts: 90,
    })
}
