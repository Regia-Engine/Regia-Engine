// SPDX-License-Identifier: MPL-2.0
//! Compatibility report helpers shared by project upgrade and engine info.
use regia_core::engine_version::{
    self, Compatibility, EngineRequirement, EngineVersion, OLDEST_UPGRADABLE_LINE,
};
use regia_project_upgrade::distribution::{self, EnginePin, Problem, SnapshotTag, engine_dir_version};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
/// Version of the engine and upgrade JSON reports.
pub const JSON_SCHEMA: u32 = 1;
/// The pin section shared by `info` and `upgrade-project`, plus its findings.
pub fn pin_json(project: &Path, pin: &EnginePin, engine: EngineVersion) -> (Value, Vec<Problem>) {
    pin_json_at(project, pin, engine, SnapshotTag::running())
}

/// [`pin_json`] for an engine released under the date tag `running` (`None`: it has no date tag).
fn pin_json_at(
    project: &Path,
    pin: &EnginePin,
    engine: EngineVersion,
    running: Option<SnapshotTag>,
) -> (Value, Vec<Problem>) {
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
        match git_tag(source).and_then(SnapshotTag::parse) {
            Some(Ok(tag)) => {
                if let Some(running) = running.filter(|running| tag < *running) {
                    problems.push(Problem::warning(
                        "engine_pin_stale",
                        format!(
                            "the project pins {source}; this regia is the newer release {running}: pass \
                             `--engine <source>` to `regia upgrade-project` to move the pin"
                        ),
                    ));
                }
                continue;
            }
            Some(Err(err)) => {
                problems.push(Problem::warning(
                    err.code,
                    format!("the project pins {source}: {}", err.message),
                ));
                continue;
            }
            None => {}
        }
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
/// A date tag names a weekly release, not a version ([`SnapshotTag`]).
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
    let tag = git_tag(source)?;
    if SnapshotTag::parse(tag).is_some() {
        return None;
    }
    EngineVersion::parse(tag).ok()
}

/// The tag of a `git:<url>#<tag>` source.
fn git_tag(source: &str) -> Option<&str> {
    Some(source.strip_prefix("git:")?.rsplit_once('#')?.1)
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

#[cfg(test)]
mod tests {
    use super::*;
    use regia_project_upgrade::distribution::{DepSite, DepSource};

    fn snapshot(tag: &str) -> SnapshotTag {
        SnapshotTag::parse(tag).expect(tag).expect(tag)
    }

    /// The codes for a project that pins the engine to the git tag `pin`, read by an engine
    /// released under the date tag `running`.
    fn codes(pin: &str, running: Option<&str>) -> Vec<&'static str> {
        let pin = EnginePin {
            sites: vec![DepSite {
                file: "Cargo.toml".into(),
                line: 1,
                krate: "regia".into(),
                source: DepSource::Git {
                    url: "https://example.com/regia.git".into(),
                    reference: pin.into(),
                },
            }],
        };
        let (_, problems) = pin_json_at(
            Path::new("/nonexistent"),
            &pin,
            engine_version::CURRENT,
            running.map(snapshot),
        );
        assert!(
            problems
                .iter()
                .all(|p| p.severity == distribution::Severity::Warning)
        );
        problems.iter().map(|p| p.code).collect()
    }

    #[test]
    fn a_date_tag_pin_is_stale_only_when_older_than_the_running_date_tag() {
        let running = Some("2026.12.31");
        assert!(codes("2026.12.31", running).is_empty(), "equal");
        assert!(codes("2027.01.07", running).is_empty(), "newer");
        assert!(codes("2026.12.31.1", running).is_empty(), "a later rebuild");
        assert_eq!(codes("2026.12.24", running), ["engine_pin_stale"]);
        assert_eq!(codes("2026.12.31", Some("2026.12.31.1")), ["engine_pin_stale"]);
    }

    #[test]
    fn a_date_tag_pin_is_not_stale_for_an_engine_without_a_date_tag() {
        assert!(codes("2026.12.24", None).is_empty());
    }

    #[test]
    fn a_version_tag_pin_compares_with_the_engine_version() {
        for running in [None, Some("2026.12.31")] {
            assert_eq!(codes("v0.1.0", running), ["engine_pin_stale"]);
            assert!(codes(&format!("v{}", engine_version::CURRENT), running).is_empty());
            assert!(codes("stable", running).is_empty());
        }
    }

    #[test]
    fn a_malformed_date_tag_pin_warns_with_its_own_code() {
        for running in [None, Some("2026.12.31")] {
            assert_eq!(codes("2026.13.40", running), ["engine_tag_invalid"]);
            assert_eq!(codes("2026.1.2", running), ["engine_tag_invalid"]);
        }
    }

    #[test]
    fn a_date_tag_names_no_engine_version() {
        let version = |tag: &str| source_version(Path::new("."), &format!("git:https://x/r.git#{tag}"));
        assert_eq!(version("2026.12.24"), None);
        assert_eq!(version("2026.13.40"), None);
        assert_eq!(version("v0.2.3"), Some(EngineVersion::new(0, 2, 3)));
    }
}
