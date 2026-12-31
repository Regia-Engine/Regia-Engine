// SPDX-License-Identifier: MPL-2.0
//! Where an upgrade without `--engine` moves a project's git pin (ADR-17811).
//!
//! `upgrade-project` migrates content to the formats of the engine it is part of. A project that
//! pins another engine by git would then no longer build or load, so the engine lines move to the
//! release of the running program in the same run, or the run is refused.

use std::cmp::Ordering;
use std::path::Path;

use regia_core::engine_version::{self, EngineVersion};

use super::pin::source_lines;
use super::{DepSource, DistError, EngineSource, SnapshotTag, engine_checkout, slash_path};

/// The public engine repository. Its tags are the engine's releases, so the tag of the running
/// release is known to exist there; of any other repository that is not known.
pub const ENGINE_REPOSITORY: &str = "https://github.com/Regia-Engine/Regia-Engine";

/// What an upgrade without `--engine` does with the engine lines of a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinMove {
    /// The lines stay. The source is the git tag they all name, when that is this engine: the root
    /// patch lines then come from it too. `None` for a path or registry engine, for lines from
    /// more than one source, and without an engine line.
    Stays(Option<EngineSource>),
    /// Every line moves to this release.
    Moves(EngineSource),
    /// The lines name another engine by git, and it is not known which reference holds this one.
    /// The text says why, and what to run.
    Blocked(String),
}

/// Decides [`PinMove`] for the engine lines of `project`. `running` is the tag this program was
/// released with ([`engine_version::SNAPSHOT_TAG`]).
///
/// # Errors
///
/// As [`super::read_pin`].
pub fn pin_move(project: &Path, running: Option<&str>) -> Result<PinMove, DistError> {
    let lines = source_lines(project)?;
    let mut other = false;
    let mut current: Option<EngineSource> = None;
    let mut several = false;
    let mut current_fork = false;
    let mut first_old: Option<EngineSource> = None;
    let mut blocked: Option<String> = None;
    for (site, key) in &lines {
        let DepSource::Git { url, reference } = &site.source else {
            other = true;
            continue;
        };
        let order = if *key == "tag" {
            tag_order(reference, running)
        } else {
            None
        };
        let source = |tag: &str| EngineSource::Git {
            url: url.clone(),
            tag: tag.to_owned(),
        };
        if order == Some(Ordering::Equal) {
            current_fork |= !is_engine_repository(url);
            let named = source(reference);
            several |= current.as_ref().is_some_and(|seen| *seen != named);
            current.get_or_insert(named);
            continue;
        }
        let why = match (running, order) {
            _ if *key != "tag" => Some(if key.is_empty() {
                "it names no tag".to_owned()
            } else {
                format!("a {key} is not a release")
            }),
            (_, Some(Ordering::Greater)) => Some("that is a newer engine than this one".to_owned()),
            (None, _) => Some("this program was built from source and has no release tag".to_owned()),
            (Some(_), None) => Some("the tag names no release this program can compare with".to_owned()),
            (Some(tag), Some(_)) if !is_engine_repository(url) => Some(format!(
                "it is not the public engine repository, so it may have no tag `{tag}`"
            )),
            (Some(tag), Some(_)) => {
                first_old.get_or_insert(source(tag));
                None
            }
        };
        if let Some(why) = why {
            let pinned = if key.is_empty() {
                url.clone()
            } else {
                format!("{url} at {key} `{reference}`")
            };
            blocked.get_or_insert_with(|| {
                format!(
                    "{}:{} pins {pinned}: {why}. {}",
                    site.file,
                    site.line,
                    advice(project, url, running, order == Some(Ordering::Greater))
                )
            });
        }
    }
    if let Some(why) = blocked {
        return Ok(PinMove::Blocked(why));
    }
    Ok(match first_old {
        // A fork, path or registry line beside an old git line: moving all of them would replace a
        // source the project chose on purpose.
        Some(source) if other || current_fork => PinMove::Blocked(format!(
            "the engine lines name more than one source, and one is an older release. To move all of them, run \
             `{}`",
            command(project, &source.to_string())
        )),
        Some(source) => PinMove::Moves(source),
        None => PinMove::Stays(current.filter(|_| !other && !several)),
    })
}

/// How the engine `tag` compares with this program: `Equal` for the tag it was released with, or
/// for the tag of its version. `None` when the two cannot be compared (a name, or a date against a
/// program without one).
fn tag_order(tag: &str, running: Option<&str>) -> Option<Ordering> {
    if running == Some(tag) {
        return Some(Ordering::Equal);
    }
    match SnapshotTag::parse(tag) {
        Some(date) => {
            let own = SnapshotTag::parse(running?)?.ok()?;
            Some(date.ok()?.cmp(&own))
        }
        None => EngineVersion::parse(tag)
            .ok()
            .map(|version| version.cmp(&engine_version::CURRENT)),
    }
}

/// Whether `url` is [`ENGINE_REPOSITORY`], in any spelling Cargo accepts (`https`, `ssh`, a user
/// name, a `.git` ending; the host does not tell upper from lower case).
fn is_engine_repository(url: &str) -> bool {
    let place = |url: &str| {
        let url = url.trim().to_ascii_lowercase();
        let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
        let (host, path) = rest.split_once('/')?;
        let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
        let path = path.trim_end_matches('/');
        Some(format!("{host}/{}", path.strip_suffix(".git").unwrap_or(path)))
    };
    place(url).is_some_and(|found| Some(found) == place(ENGINE_REPOSITORY))
}

/// The `upgrade-project` command that moves the lines of `project` to `source`.
fn command(project: &Path, source: &str) -> String {
    format!(
        "regia upgrade-project --project \"{}\" --write --engine \"{source}\"",
        slash_path(project)
    )
}

/// What to run for lines at `url` that this program does not move by itself.
fn advice(project: &Path, url: &str, running: Option<&str>, newer: bool) -> String {
    if newer {
        return "Use the `regia` and the editor of that engine; an upgrade never goes back".to_owned();
    }
    let run = |source: &str| format!("`{}`", command(project, source));
    match running {
        Some(tag) if is_engine_repository(url) => {
            format!("Run {}", run(&format!("git:{url}#{tag}")))
        }
        Some(tag) => format!(
            "If that repository has the tag, run {}; else run {}",
            run(&format!("git:{url}#{tag}")),
            run(&format!("git:{ENGINE_REPOSITORY}#{tag}"))
        ),
        None => match engine_checkout() {
            Some(dir) => format!(
                "To build on the engine this program comes from, run {}",
                run(&format!("path:{}", slash_path(&dir)))
            ),
            None => format!(
                "Use the `regia` of a release, or name a tag that holds engine {}: {}",
                engine_version::CURRENT,
                run(&format!("git:{url}#<tag>"))
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: Option<&str> = Some("2026.12.31");

    /// The decision for a game crate with these engine dependency lines.
    fn decide(lines: &str, running: Option<&str>) -> PinMove {
        let dir = regia_test_utils::unique_temp_dir("pin-move");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"game\"\n\n[dependencies]\n{lines}\n"),
        )
        .expect("manifest");
        let decided = pin_move(&dir, running).expect("lines");
        std::fs::remove_dir_all(&dir).expect("clean up");
        decided
    }

    fn at(url: &str, reference: &str) -> String {
        format!("regia = {{ git = \"{url}\", {reference} }}")
    }

    fn to(url: &str, tag: &str) -> EngineSource {
        EngineSource::Git {
            url: url.into(),
            tag: tag.into(),
        }
    }

    #[test]
    fn an_older_release_moves_to_the_running_one_and_keeps_its_url() {
        // Built from parts: the export check takes the user part of the URL for a mail address.
        let ssh = format!("ssh://git{}github.com/regia-engine/regia-engine", '@');
        for url in [
            ENGINE_REPOSITORY,
            "https://github.com/Regia-Engine/Regia-Engine.git",
            &ssh,
        ] {
            for tag in ["v0.8.0", "v0.9.1", "2026.12.24"] {
                assert_eq!(
                    decide(&at(url, &format!("tag = \"{tag}\"")), RUNNING),
                    PinMove::Moves(to(url, "2026.12.31")),
                    "{url} {tag}"
                );
            }
        }
        let two = format!(
            "{}\nregia_dylib = {{ git = \"{ENGINE_REPOSITORY}\", tag = \"v0.8.0\" }}",
            at(ENGINE_REPOSITORY, "tag = \"2026.12.31\"")
        );
        assert_eq!(
            decide(&two, RUNNING),
            PinMove::Moves(to(ENGINE_REPOSITORY, "2026.12.31")),
            "one line was left behind"
        );
    }

    #[test]
    fn lines_that_name_this_engine_stay() {
        let own = format!("v{}", engine_version::CURRENT);
        for (tag, running) in [
            ("2026.12.31", RUNNING),
            (own.as_str(), RUNNING),
            (own.as_str(), None),
        ] {
            // Also in a fork: nothing has to be looked up there.
            for url in [ENGINE_REPOSITORY, "https://example.com/fork.git"] {
                assert_eq!(
                    decide(&at(url, &format!("tag = \"{tag}\"")), running),
                    PinMove::Stays(Some(to(url, tag)))
                );
            }
        }
        for line in [
            "regia = { path = \"../engine/crates/regia\" }",
            "regia = \"0.8\"",
            "",
        ] {
            assert_eq!(decide(line, RUNNING), PinMove::Stays(None), "{line}");
        }
    }

    #[test]
    fn a_pin_whose_new_reference_is_not_known_is_blocked_with_a_command() {
        let blocked = |lines: &str, running| match decide(lines, running) {
            PinMove::Blocked(why) => why,
            other => panic!("{lines}: {other:?}"),
        };
        for reference in ["branch = \"main\"", "rev = \"0a1b2c3\"", "tag = \"stable\""] {
            let why = blocked(&at(ENGINE_REPOSITORY, reference), RUNNING);
            assert!(why.starts_with("Cargo.toml:5 pins "), "{why}");
            assert!(
                why.contains(&format!("--engine \"git:{ENGINE_REPOSITORY}#2026.12.31\"")),
                "{why}"
            );
        }
        let fork = blocked(&at("https://example.com/fork.git", "tag = \"v0.9.1\""), RUNNING);
        assert!(
            fork.contains("--engine \"git:https://example.com/fork.git#2026.12.31\"")
                && fork.contains(&format!("--engine \"git:{ENGINE_REPOSITORY}#2026.12.31\"")),
            "{fork}"
        );
        // A program built from source has no tag to move to; its checkout is known here.
        let source = blocked(&at(ENGINE_REPOSITORY, "tag = \"v0.9.1\""), None);
        assert!(
            source.contains("built from source") && source.contains("--engine \"path:"),
            "{source}"
        );
        assert!(blocked(&at(ENGINE_REPOSITORY, "tag = \"2026.12.24\""), None).contains("--engine"));
        // Never back to an older engine.
        for tag in ["2027.01.07", "2026.12.31.1", "v99.0.0"] {
            let why = blocked(&at(ENGINE_REPOSITORY, &format!("tag = \"{tag}\"")), RUNNING);
            assert!(why.contains("newer engine") && !why.contains("--engine"), "{why}");
        }
        let mixed = format!(
            "{}\nregia_dylib = {{ path = \"../engine/crates/regia_dylib\" }}",
            at(ENGINE_REPOSITORY, "tag = \"v0.9.1\"")
        );
        assert!(blocked(&mixed, RUNNING).contains("more than one source"));
    }

    #[test]
    fn only_the_public_repository_is_the_public_repository() {
        for url in [
            "https://github.com/someone/Regia-Engine",
            "https://example.com/Regia-Engine/Regia-Engine",
            "https://github.com.example.com/Regia-Engine/Regia-Engine",
            "https://github.com/Regia-Engine/Regia-Engine-old",
            "file:///srv/Regia-Engine/Regia-Engine",
            "",
        ] {
            assert!(!is_engine_repository(url), "{url}");
        }
    }
}
