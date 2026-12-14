// SPDX-License-Identifier: MPL-2.0
//! Compatibility report helpers shared by project upgrade and engine info.
use regia_core::engine_version::{
    self, Compatibility, EngineRequirement, EngineVersion, OLDEST_UPGRADABLE_LINE,
};
use regia_project_upgrade::distribution::{self, EnginePin, Problem, engine_dir_version};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
/// Version of the engine and upgrade JSON reports.
pub const JSON_SCHEMA: u32 = 1;
/// The pin section shared by `info` and `upgrade-project`, plus its findings.
pub fn pin_json(project: &Path, pin: &EnginePin, engine: EngineVersion) -> (Value, Vec<Problem>) {
    let sources = pin.sources(project);
    let mut problems = Vec::new();
    if sources.len() > 1 {
        problems.push(Problem::warning(
            "engine_sources_mixed",
            format!(
                "engine crates come from {} sources: {}",
                sources.len(),
                sources.join(", ")
            ),
        ));
    }
    for source in &sources {
        if let Some(found) = source_version(project, source)
            && found != engine
        {
            problems.push(Problem::warning(
                "engine_pin_stale",
                format!(
                    "the project pins {source} (engine {found}); this regia is {engine}: pass \
                     `--engine <source>` to `regia upgrade-project` to move the pin"
                ),
            ));
        }
    }
    let doc = json!({
        "sources": sources,
        "sites": pin.sites.iter().map(|site| json!({
            "file": site.file,
            "line": site.line,
            "crate": site.krate,
            "source": site.engine_source_text(project),
        })).collect::<Vec<_>>(),
    });
    (doc, problems)
}

/// The engine version a pinned source names, when it can be known without the network: a path's
/// release manifest or workspace version, a registry version, a git tag that parses as a version.
pub fn source_version(project: &Path, source: &str) -> Option<EngineVersion> {
    if let Some(path) = source.strip_prefix("path:") {
        let dir = if distribution::is_absolute_text(path) {
            PathBuf::from(path)
        } else {
            project.join(path)
        };
        return engine_dir_version(&dir);
    }
    if let Some(rest) = source.strip_prefix("registry:") {
        return EngineVersion::parse(rest.rsplit_once('@')?.1).ok();
    }
    if let Some(rest) = source.strip_prefix("git:") {
        return EngineVersion::parse(rest.rsplit_once('#')?.1).ok();
    }
    None
}

/// The project section shared by `info` and `upgrade-project`: requirement, status, crossed lines.
pub fn requirement_json(requirement: Option<&EngineRequirement>, status: &Compatibility) -> Value {
    let crossed = match status {
        Compatibility::UpgradeNeeded { from, to } => engine_version::lines_crossed(*from, *to),
        Compatibility::Unpinned { to } => {
            let mut lines = engine_version::lines_crossed(OLDEST_UPGRADABLE_LINE, *to);
            lines.insert(0, OLDEST_UPGRADABLE_LINE);
            lines.dedup();
            lines
        }
        _ => Vec::new(),
    };
    json!({
        "requirement": requirement.map(|r| r.minimum.to_string()),
        "line": requirement.map(|r| r.line().to_string()),
        "status": status.code(),
        "lines_crossed": crossed.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "release_notes": crossed.iter().map(|l| format!("docs/releases/v{l}.*.md")).collect::<Vec<_>>(),
    })
}

/// The finding for a status `upgrade-project` refuses, if any.
pub fn status_problem(status: &Compatibility) -> Option<Problem> {
    match status {
        Compatibility::EngineTooOld { required } => Some(Problem::error(
            "engine_too_old",
            format!(
                "the project requires engine {required}; this regia is {}: use a newer engine (never downgrade)",
                engine_version::CURRENT
            ),
        )),
        Compatibility::UpgradeUnsupported { from, oldest } => Some(Problem::error(
            "upgrade_unsupported",
            format!(
                "the project targets {from}; this engine upgrades from {oldest} on: upgrade with an older engine first"
            ),
        )),
        _ => None,
    }
}
