// SPDX-License-Identifier: MPL-2.0
//! The release folder a tutorial run tests: its binaries, version and commit stamp.
//!
//! Everything here is read from the folder. The workspace's own version and commit are never used,
//! because a report that named them would vouch for a build nobody tested.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::distribution::{RELEASE_MANIFEST, read_release};
use serde::Serialize;

use super::Misuse;

/// File name of the manifest at the root of every engine bundle.
pub const MANIFEST_FILE: &str = "dist-manifest.json";

/// Longest wait for a binary that prints its version. A bound on a hang, not on speed.
const VERSION_BOUND: Duration = Duration::from_secs(300);
/// Shortest commit prefix that counts as a stamp.
const MIN_COMMIT_CHARS: usize = 7;

/// The release under test, as the report names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseId {
    /// The folder given with `--release`.
    pub folder: String,
    /// The release's version.
    pub version: String,
    /// The commit it was built from, as long as its source gives it; `null` when nothing names one.
    pub commit: Option<String>,
    /// Where `commit` comes from: a stamp file's name, `editor --version`, `given` (`--commit`) or
    /// `none`.
    pub stamp_source: String,
    /// The packaged editor, relative to the folder.
    pub editor: String,
    /// The packaged command-line tool, relative to the folder.
    pub regia: String,
}

/// A release folder that holds both binaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// What the report says about it.
    pub id: ReleaseId,
    /// Absolute path of the packaged editor.
    pub editor: PathBuf,
    /// Absolute path of the packaged command-line tool.
    pub regia: PathBuf,
}

/// The version and commit a stamp file or a version line names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// The version.
    pub version: String,
    /// The commit, full or short.
    pub commit: Option<String>,
}

/// The commit at the start of `text`: at least seven lowercase hex digits, up to the first other
/// character. `None` for `unknown` and the like.
fn commit_prefix(text: &str) -> Option<String> {
    let text = text.trim();
    let end = text
        .find(|c: char| !matches!(c, '0'..='9' | 'a'..='f'))
        .unwrap_or(text.len());
    let rest = &text[end..];
    let whole = rest.is_empty() || rest.starts_with(['-', '+', ')', ' ']);
    (whole && (MIN_COMMIT_CHARS..=64).contains(&end)).then(|| text[..end].to_owned())
}

/// Reads `<name> <version>` or `<name> <version> (<commit>)`, as `regia --version` and
/// `regia-editor --version` print it, from the first line that starts with `name`.
#[must_use]
pub fn version_line(name: &str, stdout: &str) -> Option<Stamp> {
    stdout.lines().find_map(|line| {
        let rest = line.trim().strip_prefix(name)?.strip_prefix(' ')?;
        let (version, commit) = match rest.split_once(" (") {
            Some((version, commit)) => (version, commit_prefix(commit)),
            None => (rest, None),
        };
        let version = version.trim();
        version.starts_with(|c: char| c.is_ascii_digit()).then(|| Stamp {
            version: version.to_owned(),
            commit,
        })
    })
}

/// The stamp file of `folder`, with its name.
fn stamp_file(folder: &Path) -> Result<Option<(Stamp, &'static str)>, Misuse> {
    if folder.join(RELEASE_MANIFEST).is_file() {
        let release = read_release(folder)
            .map_err(|e| Misuse(format!("{}: {e}", folder.join(RELEASE_MANIFEST).display())))?;
        let commit = release.commit.as_deref().and_then(commit_prefix);
        return Ok(Some((
            Stamp {
                version: release.version,
                commit,
            },
            RELEASE_MANIFEST,
        )));
    }
    let path = folder.join(MANIFEST_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let bad = |why: String| Misuse(format!("{}: {why}", path.display()));
    let text = std::fs::read_to_string(&path).map_err(|e| bad(e.to_string()))?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    let version = value["engine_version"]
        .as_str()
        .ok_or_else(|| bad("no `engine_version`".to_owned()))?;
    Ok(Some((
        Stamp {
            version: version.to_owned(),
            commit: value["git"].as_str().and_then(commit_prefix),
        },
        MANIFEST_FILE,
    )))
}

/// The first of the release layouts that holds `name`: the folder itself (an archive's top folder),
/// `bin`, `target/release` (a source release after its build) and a macOS app bundle.
fn find_binary(folder: &Path, name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let mut dirs = vec![
        folder.to_path_buf(),
        folder.join("bin"),
        folder.join("target/release"),
    ];
    let mut bundles: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "app"))
        .collect();
    bundles.sort();
    dirs.extend(bundles.into_iter().map(|b| b.join("Contents/MacOS")));
    dirs.into_iter().map(|d| d.join(&file)).find(|p| p.is_file())
}

/// What `program args` prints on standard output, or why there is nothing to read.
fn output_of(
    program: &Path,
    args: &[&str],
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<String, String> {
    use std::io::Read;
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .envs(env)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let Some(mut stdout) = child.stdout.take() else {
        return Err("no standard output".to_owned());
    };
    // The reader ends at the pipe's end, which the bound below forces by killing the child.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    let got = rx.recv_timeout(VERSION_BOUND);
    if got.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    got.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .map_err(|_| format!("no answer within {} s", VERSION_BOUND.as_secs()))
}

/// Whether one commit is a prefix of the other.
fn same_commit(a: &str, b: &str) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Joins what the folder says about itself: the stamp file, the version lines of both binaries and
/// the commit given on the command line. The longest form of the commit is reported.
///
/// # Errors
///
/// Two sources that disagree (binaries of another build in a stamped folder), or no version at all.
pub fn identify(
    stamp: Option<(Stamp, &str)>,
    editor: Option<Stamp>,
    regia: Option<Stamp>,
    given: Option<&str>,
) -> Result<(Stamp, String), Misuse> {
    let given = match given {
        Some(text) => Some(
            commit_prefix(text)
                .filter(|c| c.len() == text.trim().len())
                .ok_or_else(|| {
                    Misuse(format!(
                        "--commit {text}: a commit is {MIN_COMMIT_CHARS} or more lowercase hex digits"
                    ))
                })?,
        ),
        None => None,
    };
    let sources = [
        stamp.map(|(s, name)| (s, name.to_owned())),
        editor.map(|s| (s, "editor --version".to_owned())),
        regia.map(|s| (s, "regia --version".to_owned())),
    ];
    let known: Vec<(Stamp, String)> = sources.into_iter().flatten().collect();
    let Some((first, first_name)) = known.first().cloned() else {
        return Err(Misuse(
            "the release names no version: it has no stamp file and its binaries print none".to_owned(),
        ));
    };
    let mut commits: Vec<(String, String)> = Vec::new();
    for (stamp, name) in &known {
        if stamp.version != first.version {
            return Err(Misuse(format!(
                "the release mixes builds: {first_name} says version {}, {name} says {}",
                first.version, stamp.version
            )));
        }
        if let Some(commit) = &stamp.commit {
            commits.push((commit.clone(), name.clone()));
        }
    }
    commits.extend(given.map(|c| (c, "given".to_owned())));
    if let Some((commit, name)) = commits.first() {
        for (other, other_name) in &commits[1..] {
            if !same_commit(commit, other) {
                return Err(Misuse(format!(
                    "the release's commit is not clear: {name} says {commit}, {other_name} says {other}"
                )));
            }
        }
    }
    // The folder's own stamp is named as the source even when `--commit` spells the same commit out.
    let source = commits
        .first()
        .map_or_else(|| "none".to_owned(), |(_, name)| name.clone());
    let commit = commits.into_iter().map(|(c, _)| c).max_by_key(String::len);
    Ok((
        Stamp {
            version: first.version,
            commit,
        },
        source,
    ))
}

/// Opens a release folder. `env` and `cwd` are the clean environment and folder the version calls run
/// in, `root` is the repository the tool runs from, when it runs from one.
///
/// # Errors
///
/// The folder is missing, holds no editor or no `regia`, is this repository or an unstamped folder in
/// it (a workspace build), or its stamps disagree.
pub fn open(
    folder: &Path,
    given: Option<&str>,
    root: Option<&Path>,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<Release, Misuse> {
    let shown = folder.display().to_string();
    let folder = std::fs::canonicalize(folder).map_err(|e| Misuse(format!("--release {shown}: {e}")))?;
    if !folder.is_dir() {
        return Err(Misuse(format!(
            "--release {shown}: not a folder (unpack the archive first)"
        )));
    }
    let stamp = stamp_file(&folder)?;
    let root = root.map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));
    if root.is_some_and(|root| folder == root || (folder.starts_with(&root) && stamp.is_none())) {
        return Err(Misuse(format!(
            "--release {shown} is a build of this workspace, not a release folder"
        )));
    }
    let binary = |name: &str| {
        find_binary(&folder, name).ok_or_else(|| {
            Misuse(format!(
                "--release {shown}: no `{name}` in it, `bin`, `target/release` or an app bundle"
            ))
        })
    };
    let (editor, regia) = (binary("regia-editor")?, binary("regia")?);
    // An editor from before the version flag ignores it and starts, so the call is also a headless
    // run that ends by itself and opens no window.
    let editor_out = output_of(
        &editor,
        &["--headless", "--no-gpu", "--exit-after-frames", "1", "--version"],
        env,
        cwd,
    )
    .map_err(|e| Misuse(format!("{}: {e}", editor.display())))?;
    let regia_out = output_of(&regia, &["--version"], env, cwd)
        .map_err(|e| Misuse(format!("{}: {e}", regia.display())))?;
    let (stamp, stamp_source) = identify(
        stamp,
        version_line("regia-editor", &editor_out),
        version_line("regia", &regia_out),
        given,
    )
    .map_err(|e| Misuse(format!("--release {shown}: {e}")))?;
    let relative = |path: &Path| {
        path.strip_prefix(&folder)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    };
    Ok(Release {
        id: ReleaseId {
            folder: shown,
            version: stamp.version,
            commit: stamp.commit,
            stamp_source,
            editor: relative(&editor),
            regia: relative(&regia),
        },
        editor,
        regia,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(version: &str, commit: Option<&str>) -> Stamp {
        Stamp {
            version: version.into(),
            commit: commit.map(str::to_owned),
        }
    }

    #[test]
    fn version_lines_give_version_and_commit() {
        assert_eq!(
            version_line("regia-editor", "noise\nregia-editor 1.2.3 (0a1b2c3d4e)\n"),
            Some(stamp("1.2.3", Some("0a1b2c3d4e")))
        );
        assert_eq!(version_line("regia", "regia 1.2.3\n"), Some(stamp("1.2.3", None)));
        assert_eq!(
            version_line("regia-editor", "regia-editor 1.2.3 (unknown)"),
            Some(stamp("1.2.3", None))
        );
        assert_eq!(version_line("regia", "regia-editor 1.2.3"), None);
        assert_eq!(version_line("regia", "{\"event\":\"ready\"}"), None);
    }

    #[test]
    fn sources_that_agree_give_the_longest_commit() {
        let full = "0a1b2c3d4e5f60718293a4b5c6d7e8f901234567";
        let (id, source) = identify(
            Some((stamp("1.2.3", Some("0a1b2c3d4e")), "stamp.ron")),
            Some(stamp("1.2.3", Some("0a1b2c3"))),
            Some(stamp("1.2.3", None)),
            Some(full),
        )
        .expect("they agree");
        assert_eq!((id, source.as_str()), (stamp("1.2.3", Some(full)), "stamp.ron"));
        let (id, source) = identify(None, None, Some(stamp("1.2.3", None)), None).expect("a version");
        assert_eq!((id.commit, source.as_str()), (None, "none"));
        let (id, source) = identify(None, None, Some(stamp("1.2.3", None)), Some("0a1b2c3")).expect("given");
        assert_eq!(
            (id.commit.as_deref(), source.as_str()),
            (Some("0a1b2c3"), "given")
        );
    }

    #[test]
    fn sources_that_disagree_are_refused() {
        let editor = || Some(stamp("1.2.3", Some("0a1b2c3")));
        for (stamped, regia, given, needle) in [
            (stamp("1.2.4", None), None, None, "mixes builds"),
            (stamp("1.2.3", Some("fffffff")), None, None, "not clear"),
            (
                stamp("1.2.3", None),
                Some(stamp("1.2.2", None)),
                None,
                "mixes builds",
            ),
            (stamp("1.2.3", None), None, Some("fffffff"), "not clear"),
            (stamp("1.2.3", None), None, Some("main"), "hex digits"),
        ] {
            let err = identify(Some((stamped, "stamp.ron")), editor(), regia, given).expect_err(needle);
            assert!(err.0.contains(needle), "{needle}: {err}");
        }
        let err = identify(None, None, None, None).expect_err("no version");
        assert!(err.0.contains("names no version"), "{err}");
    }
}
