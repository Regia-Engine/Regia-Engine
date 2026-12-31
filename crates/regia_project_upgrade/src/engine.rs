// SPDX-License-Identifier: MPL-2.0
//! Compatibility report helpers shared by project upgrade and engine info.
use regia_core::engine_version::{
    self, Compatibility, EngineRequirement, EngineVersion, OLDEST_UPGRADABLE_LINE, SNAPSHOT_TAG,
};
use regia_core::release_tag::{snapshot_date, weekly_date};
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

/// Where the engine's release notes are, relative to its root.
const RELEASES: &str = "docs/releases";

/// The engine a project moves from: the weekly it pins, or the lowest engine version it is known to need.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MovesFrom {
    /// The date of the pinned snapshot tag, as [`weekly_date`] gives it.
    Weekly([u32; 3]),
    /// An engine version.
    Version(EngineVersion),
}

impl MovesFrom {
    /// The lower bound a project gives: the tag it pins when all its engine crates come from one git tag, else its
    /// requirement, else the oldest line. A path is not a bound, because the folder it names is replaced in place.
    #[must_use]
    pub fn of(project: &Path, pin: Option<&EnginePin>, requirement: Option<&EngineRequirement>) -> Self {
        let sources = pin.map(|pin| pin.sources(project)).unwrap_or_default();
        let tag = match sources.as_slice() {
            [only] => git_tag(only),
            _ => None,
        };
        let pinned = tag.and_then(|tag| {
            weekly_date(tag)
                .map(Self::Weekly)
                .or_else(|| engine_version::version_of_tag(tag).map(Self::Version))
        });
        pinned.unwrap_or_else(|| {
            Self::Version(requirement.map_or_else(
                || match OLDEST_UPGRADABLE_LINE.minor {
                    Some(minor) => EngineVersion::new(OLDEST_UPGRADABLE_LINE.major, minor, 0),
                    None => EngineVersion::new(OLDEST_UPGRADABLE_LINE.major, 0, 0),
                },
                |r| r.minimum,
            ))
        })
    }

    /// Whether the weekly of `date`, which reports `version`, came after this engine. A weekly whose version is not
    /// known is not compared with a version.
    fn is_before(self, date: [u32; 3], version: Option<EngineVersion>) -> bool {
        match self {
            Self::Weekly(from) => date > from,
            Self::Version(from) => version.is_some_and(|v| v > from),
        }
    }
}

/// The notes of the weeklies after `from`, up to the engine `to` that was released as `own_tag`, oldest first.
///
/// A weekly's note is `docs/releases/YYYY.MM.DD.md`, so the pattern of a release line does not match it. The notes are
/// read from `engine_dir`; a weekly's version is the one its note states ([`engine_version::note_version`]). Without
/// an engine folder only the note of the running weekly is known.
#[must_use]
pub fn weekly_notes(
    engine_dir: Option<&Path>,
    from: MovesFrom,
    to: EngineVersion,
    own_tag: Option<&str>,
) -> Vec<String> {
    let own_date = own_tag.and_then(weekly_date);
    let mut dated: Vec<([u32; 3], Option<EngineVersion>)> = match engine_dir {
        Some(dir) => std::fs::read_dir(dir.join(RELEASES))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let date = snapshot_date(entry.file_name().to_str()?.strip_suffix(".md")?)?;
                let note = std::fs::read_to_string(entry.path()).ok()?;
                Some((date, engine_version::note_version(&note)))
            })
            .collect(),
        None => own_date.map(|date| (date, Some(to))).into_iter().collect(),
    };
    dated.retain(|(date, version)| {
        from.is_before(*date, *version)
            && version.is_none_or(|v| v <= to)
            && own_date.is_none_or(|own| *date <= own)
    });
    dated.sort_unstable();
    dated
        .iter()
        .map(|([year, month, day], _)| format!("{RELEASES}/{year:04}.{month:02}.{day:02}.md"))
        .collect()
}

/// [`requirement_json`] plus the notes of the weeklies between the project's engine and this one. A status that
/// refuses the upgrade crosses nothing and lists none.
pub fn project_json(
    project: &Path,
    pin: Option<&EnginePin>,
    requirement: Option<&EngineRequirement>,
    status: &Compatibility,
) -> Value {
    let mut doc = requirement_json(requirement, status);
    if status.upgradable()
        && let Some(notes) = doc["release_notes"].as_array_mut()
    {
        let checkout = distribution::engine_checkout();
        let from = MovesFrom::of(project, pin, requirement);
        notes.extend(
            weekly_notes(checkout.as_deref(), from, engine_version::CURRENT, SNAPSHOT_TAG)
                .into_iter()
                .map(Value::from),
        );
    }
    doc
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

    /// An engine folder with a note for three weeklies, one without a version line, and files that are no weekly.
    fn engine_with_notes(name: &str) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(name);
        let releases = dir.join(RELEASES);
        std::fs::create_dir_all(releases.join("2027.01.21.md")).expect("folder");
        for (file, version) in [
            ("2027.01.07.md", Some("0.9.4")),
            ("2026.12.24.md", Some("0.9.2")),
            ("2026.12.31.md", Some("0.9.3")),
            ("2027.01.14.md", None),
            ("v0.9.1.md", Some("0.9.1")),
            ("2026.13.01.md", Some("0.9.3")),
            ("README.md", None),
        ] {
            let line = version.map(engine_version::note_version_line).unwrap_or_default();
            std::fs::write(releases.join(file), format!("# Note\n\n{line}\n")).expect("note");
        }
        dir
    }

    #[test]
    fn the_notes_between_two_engines_include_the_dated_ones() {
        let folder = engine_with_notes("weekly-notes");
        let dir = Some(folder.as_path());
        let version = |text: &str| EngineVersion::parse(text).expect("version");
        let from_version = |text: &str| MovesFrom::Version(version(text));
        let from_date = |tag: &str| MovesFrom::Weekly(snapshot_date(tag).expect("date"));
        let notes = |from, to: &str, own| weekly_notes(dir, from, version(to), own);
        let files = |dates: &[&str]| {
            dates
                .iter()
                .map(|date| format!("docs/releases/{date}.md"))
                .collect::<Vec<_>>()
        };
        // By version, from the line in each note: the one without a line is not guessed.
        assert_eq!(
            notes(from_version("0.9.1"), "0.9.3", None),
            files(&["2026.12.24", "2026.12.31"])
        );
        assert_eq!(
            notes(from_version("0.9.2"), "0.9.3", None),
            files(&["2026.12.31"])
        );
        assert_eq!(notes(from_version("0.9.3"), "0.9.3", None), files(&[]));
        // By date: the version line is not needed for the lower bound.
        assert_eq!(
            notes(from_date("2026.12.24"), "0.9.4", None),
            files(&["2026.12.31", "2027.01.07", "2027.01.14"])
        );
        assert_eq!(
            notes(from_date("2026.12.24"), "0.9.4", Some("2027.01.07")),
            files(&["2026.12.31", "2027.01.07"])
        );
        // Without an engine folder the running weekly still knows its own note.
        let alone = |from, own| weekly_notes(None, from, version("0.9.4"), own);
        assert_eq!(
            alone(from_date("2026.12.24"), Some("2027.01.07")),
            files(&["2027.01.07"])
        );
        assert_eq!(
            alone(from_version("0.9.1"), Some("2027.01.07")),
            files(&["2027.01.07"])
        );
        assert_eq!(alone(from_date("2027.01.07"), Some("2027.01.07")), files(&[]));
        assert_eq!(alone(from_version("0.9.1"), None), files(&[]));
        std::fs::remove_dir_all(&folder).expect("clean up");
    }

    #[test]
    fn a_project_moves_from_the_tag_it_pins_else_from_its_requirement() {
        let project = regia_test_utils::unique_temp_dir("moves-from");
        std::fs::create_dir_all(&project).expect("project");
        let requirement = EngineRequirement::parse("0.9").expect("requirement");
        let from = |source: &str, requirement: Option<&EngineRequirement>| {
            std::fs::write(
                project.join("Cargo.toml"),
                format!("[package]\nname = \"game\"\n\n[dependencies]\nregia = {{ {source} }}\n"),
            )
            .expect("manifest");
            let pin = distribution::read_pin(&project).expect("pin");
            assert_eq!(pin.sites.len(), 1, "{source}");
            MovesFrom::of(&project, Some(&pin), requirement)
        };
        let git = |tag: &str| format!("git = \"https://x/r.git\", tag = \"{tag}\"");
        let version = |major, minor, patch| MovesFrom::Version(EngineVersion::new(major, minor, patch));
        assert_eq!(
            from(&git("2026.12.24"), Some(&requirement)),
            MovesFrom::Weekly([2026, 12, 24])
        );
        assert_eq!(
            from(&git("2026.12.24.2"), Some(&requirement)),
            MovesFrom::Weekly([2026, 12, 24]),
            "a rebuild has the note of its day"
        );
        assert_eq!(from(&git("v0.9.1"), Some(&requirement)), version(0, 9, 1));
        assert_eq!(from(&git("stable"), Some(&requirement)), version(0, 9, 0));
        assert_eq!(
            from("path = \"/engine/crates/regia\"", Some(&requirement)),
            version(0, 9, 0)
        );
        assert_eq!(MovesFrom::of(&project, None, None), version(0, 1, 0));
        std::fs::remove_dir_all(&project).expect("clean up");
    }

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
