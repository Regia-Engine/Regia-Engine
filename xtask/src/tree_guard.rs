// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask tree-guard`: catch tests that write into the source tree.
//!
//! A test that writes beside its sources (an export written into the crate folder, a cache file
//! dropped next to a sample) passes on its own and leaves a file behind. The next run, or the next
//! test, then reads that stray file as if it belonged to the checkout. Tests write under
//! `regia_test_utils::unique_temp_dir` or the target directory instead. This command proves it for
//! a whole test pass:
//!
//! 1. `cargo xtask tree-guard snapshot --out FILE` records every path under the root (files,
//!    symlinks and directories, relative, `/`-separated, sorted) before the tests run.
//! 2. `cargo xtask tree-guard check --snapshot FILE` walks the tree again after the tests and exits
//!    non-zero when a path was added or removed, naming each one.
//!
//! The walk skips `.git`, the root's `target` directory, `CARGO_TARGET_DIR` when it lies inside the
//! root, the snapshot file itself and every `--exclude` prefix. It compares the list of paths, not
//! their contents, so it reads no file and costs one directory walk. Gate and work trees are often
//! `git archive` exports without a `.git` folder, so the walk never asks git.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args as ClapArgs, Subcommand};

/// The first line of a snapshot file; `check` refuses a file that does not start with it.
pub const SNAPSHOT_HEADER: &str = "# regia tree-guard snapshot v1";

/// Arguments of `cargo xtask tree-guard`.
#[derive(ClapArgs, Debug, Clone)]
pub struct Args {
    /// Snapshot the tree or check it against a snapshot.
    #[command(subcommand)]
    pub command: Command,
}

/// The two steps of a guarded test pass.
#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Record every path under the root (before the tests run).
    Snapshot {
        /// Where to write the snapshot. Keep it outside the tree; inside, the walk skips it.
        #[arg(long)]
        out: PathBuf,
        /// Which paths the walk skips.
        #[command(flatten)]
        walk: WalkArgs,
    },
    /// Walk the tree again and fail when a path was added or removed since the snapshot.
    Check {
        /// The snapshot `tree-guard snapshot` wrote.
        #[arg(long)]
        snapshot: PathBuf,
        /// Which paths the walk skips.
        #[command(flatten)]
        walk: WalkArgs,
    },
}

/// Which tree to walk and what to leave out. Pass the same values to `snapshot` and `check`.
#[derive(ClapArgs, Debug, Clone, Default)]
pub struct WalkArgs {
    /// The tree to walk (default: the workspace root).
    #[arg(long)]
    pub root: Option<PathBuf>,
    /// A root-relative path prefix to leave out (repeatable), e.g. a fetched-assets folder.
    #[arg(long)]
    pub exclude: Vec<String>,
}

/// What changed between a snapshot and the tree now.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TreeDiff {
    /// Paths in the tree now that the snapshot does not list.
    pub added: Vec<String>,
    /// Paths the snapshot lists that the tree no longer has.
    pub removed: Vec<String>,
}

impl TreeDiff {
    /// True when the file list is unchanged.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// What the walk leaves out.
#[derive(Debug, Default, Clone)]
pub struct Skip {
    /// Root-relative, `/`-separated prefixes; a path equal to one or under it is skipped.
    pub prefixes: Vec<String>,
}

impl Skip {
    /// The fixed skips (`.git`, `target`), `CARGO_TARGET_DIR` and `extra` when they lie inside
    /// `root`, and the `--exclude` prefixes.
    #[must_use]
    pub fn for_root(root: &Path, extra: &[&Path], excludes: &[String]) -> Self {
        let mut prefixes = vec![".git".to_string(), "target".to_string()];
        let target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
        for path in target_dir
            .iter()
            .map(PathBuf::as_path)
            .chain(extra.iter().copied())
        {
            if let Some(rel) = relative_inside(root, path) {
                prefixes.push(rel);
            }
        }
        for exclude in excludes {
            let trimmed = exclude.trim_matches('/').replace('\\', "/");
            if !trimmed.is_empty() {
                prefixes.push(trimmed);
            }
        }
        Self { prefixes }
    }

    fn skips(&self, rel: &str) -> bool {
        self.prefixes.iter().any(|prefix| {
            rel == prefix
                || (rel.len() > prefix.len()
                    && rel.starts_with(prefix.as_str())
                    && rel.as_bytes()[prefix.len()] == b'/')
        })
    }
}

/// `path` relative to `root` with `/` separators, when it lies inside `root`. Both sides are
/// made absolute against the current directory first; neither has to exist.
fn relative_inside(root: &Path, path: &Path) -> Option<String> {
    let absolute = |p: &Path| -> Option<PathBuf> {
        if p.is_absolute() {
            Some(p.to_path_buf())
        } else {
            std::env::current_dir().ok().map(|cwd| cwd.join(p))
        }
    };
    let root = absolute(root)?;
    let path = absolute(path)?;
    let root = root.canonicalize().unwrap_or(root);
    let path = path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .and_then(|parent| path.file_name().map(|name| parent.join(name)))
        .unwrap_or(path);
    let rel = path.strip_prefix(&root).ok()?;
    let text = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    (!text.is_empty()).then_some(text)
}

/// Every path under `root` the walk keeps, root-relative and `/`-separated, sorted. Symlinks are
/// listed and never followed.
pub fn walk(root: &Path, skip: &Skip) -> Result<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries = std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("read an entry of {}", dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if skip.skips(&rel) {
                continue;
            }
            let kind = entry
                .file_type()
                .with_context(|| format!("stat {}", entry.path().display()))?;
            if kind.is_dir() {
                stack.push((entry.path(), rel.clone()));
                out.insert(format!("{rel}/"));
            } else {
                out.insert(rel);
            }
        }
    }
    Ok(out)
}

/// The snapshot file's text for `paths`.
#[must_use]
pub fn render_snapshot(paths: &BTreeSet<String>) -> String {
    let mut text = String::with_capacity(paths.iter().map(|p| p.len() + 1).sum::<usize>() + 64);
    text.push_str(SNAPSHOT_HEADER);
    text.push('\n');
    for path in paths {
        text.push_str(path);
        text.push('\n');
    }
    text
}

/// The paths a snapshot file lists.
pub fn parse_snapshot(text: &str) -> Result<BTreeSet<String>> {
    let mut lines = text.lines();
    if lines.next() != Some(SNAPSHOT_HEADER) {
        bail!("tree_guard_snapshot_invalid: the file does not start with `{SNAPSHOT_HEADER}`");
    }
    Ok(lines
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// What changed from `before` to `after`.
#[must_use]
pub fn diff(before: &BTreeSet<String>, after: &BTreeSet<String>) -> TreeDiff {
    TreeDiff {
        added: after.difference(before).cloned().collect(),
        removed: before.difference(after).cloned().collect(),
    }
}

/// The report `check` prints for a non-empty diff.
#[must_use]
pub fn report(diff: &TreeDiff) -> String {
    let mut text = format!(
        "tree_guard_changed: the test pass added {} and removed {} path(s) in the source tree \
         (tests write under regia_test_utils::unique_temp_dir or the target directory):\n",
        diff.added.len(),
        diff.removed.len()
    );
    for path in &diff.added {
        text.push_str(&format!("  added:   {path}\n"));
    }
    for path in &diff.removed {
        text.push_str(&format!("  removed: {path}\n"));
    }
    text
}

/// Runs `cargo xtask tree-guard`.
pub fn run(workspace_root: &Path, args: &Args) -> Result<ExitCode> {
    match &args.command {
        Command::Snapshot { out, walk: walk_args } => {
            let root = walk_args
                .root
                .clone()
                .unwrap_or_else(|| workspace_root.to_path_buf());
            let skip = Skip::for_root(&root, &[out.as_path()], &walk_args.exclude);
            let paths = walk(&root, &skip)?;
            std::fs::write(out, render_snapshot(&paths))
                .with_context(|| format!("write {}", out.display()))?;
            println!(
                "tree-guard: {} paths under {} -> {}",
                paths.len(),
                root.display(),
                out.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Check {
            snapshot,
            walk: walk_args,
        } => {
            let root = walk_args
                .root
                .clone()
                .unwrap_or_else(|| workspace_root.to_path_buf());
            let text =
                std::fs::read_to_string(snapshot).with_context(|| format!("read {}", snapshot.display()))?;
            let before = parse_snapshot(&text)?;
            let skip = Skip::for_root(&root, &[snapshot.as_path()], &walk_args.exclude);
            let after = walk(&root, &skip)?;
            let changes = diff(&before, &after);
            if changes.is_empty() {
                println!(
                    "tree-guard: OK, {} paths unchanged under {}",
                    after.len(),
                    root.display()
                );
                Ok(ExitCode::SUCCESS)
            } else {
                eprint!("{}", report(&changes));
                Ok(ExitCode::FAILURE)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(label: &str) -> std::io::Result<PathBuf> {
        let root = regia_test_utils::unique_temp_dir(label);
        std::fs::create_dir_all(root.join("crates/regia_agent/src"))?;
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
        std::fs::write(root.join("crates/regia_agent/src/lib.rs"), "")?;
        std::fs::create_dir_all(root.join(".git/objects"))?;
        std::fs::create_dir_all(root.join("target/debug"))?;
        Ok(root)
    }

    fn snapshot_and_check(
        root: &Path,
        between: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> Result<ExitCode> {
        let out = regia_test_utils::unique_temp_dir("tree-guard-out").join("before.txt");
        let walk = WalkArgs {
            root: Some(root.to_path_buf()),
            exclude: Vec::new(),
        };
        run(
            root,
            &Args {
                command: Command::Snapshot {
                    out: out.clone(),
                    walk: walk.clone(),
                },
            },
        )?;
        between(root)?;
        run(
            root,
            &Args {
                command: Command::Check { snapshot: out, walk },
            },
        )
    }

    /// The case the guard exists for: a test exports `asset_ids.assetids.ron` into a crate folder.
    #[test]
    fn an_asset_ids_file_written_into_a_crate_folder_fails_the_check() -> Result<()> {
        let root = tree("tree-guard-asset-ids")?;
        let skip = Skip::for_root(&root, &[], &[]);
        let before = walk(&root, &skip)?;
        std::fs::write(root.join("crates/regia_agent/asset_ids.assetids.ron"), "()")?;
        let changes = diff(&before, &walk(&root, &skip)?);
        assert_eq!(
            changes.added,
            vec!["crates/regia_agent/asset_ids.assetids.ron".to_string()]
        );
        assert!(changes.removed.is_empty());
        assert!(
            report(&changes).contains("added:   crates/regia_agent/asset_ids.assetids.ron"),
            "{}",
            report(&changes)
        );

        let root = tree("tree-guard-asset-ids-cli")?;
        let code = snapshot_and_check(&root, |root| {
            std::fs::write(root.join("crates/regia_agent/asset_ids.assetids.ron"), "()")
        })?;
        assert_eq!(code, ExitCode::FAILURE);
        Ok(())
    }

    #[test]
    fn an_untouched_tree_passes_and_skipped_folders_may_change() -> Result<()> {
        let root = tree("tree-guard-clean")?;
        let code = snapshot_and_check(&root, |root| {
            std::fs::write(root.join("target/debug/test-exe"), "")?;
            std::fs::write(root.join(".git/objects/ab"), "")
        })?;
        assert_eq!(code, ExitCode::SUCCESS);
        Ok(())
    }

    #[test]
    fn a_removed_file_and_a_new_folder_are_reported() -> Result<()> {
        let root = tree("tree-guard-removed")?;
        let skip = Skip::for_root(&root, &[], &[]);
        let before = walk(&root, &skip)?;
        std::fs::remove_file(root.join("crates/regia_agent/src/lib.rs"))?;
        std::fs::create_dir_all(root.join("samples/new"))?;
        let changes = diff(&before, &walk(&root, &skip)?);
        assert_eq!(changes.removed, vec!["crates/regia_agent/src/lib.rs".to_string()]);
        assert_eq!(
            changes.added,
            vec!["samples/".to_string(), "samples/new/".to_string()]
        );
        Ok(())
    }

    #[test]
    fn excludes_and_a_snapshot_inside_the_tree_are_skipped() -> Result<()> {
        let root = tree("tree-guard-excludes")?;
        let inside = root.join("before.txt");
        let skip = Skip::for_root(&root, &[inside.as_path()], &[".regia/test-assets/".to_string()]);
        let before = walk(&root, &skip)?;
        std::fs::write(&inside, SNAPSHOT_HEADER)?;
        std::fs::create_dir_all(root.join(".regia/test-assets/gltf"))?;
        std::fs::create_dir_all(root.join(".regia/other"))?;
        let changes = diff(&before, &walk(&root, &skip)?);
        assert_eq!(
            changes.added,
            vec![".regia/".to_string(), ".regia/other/".to_string()]
        );
        // A prefix matches whole path segments only: `target` does not hide `targets.md`.
        std::fs::write(root.join("targets.md"), "")?;
        assert!(walk(&root, &skip)?.contains("targets.md"));
        Ok(())
    }

    #[test]
    fn a_file_without_the_header_is_refused() {
        let Err(err) = parse_snapshot("Cargo.toml\n") else {
            panic!("a header-less file parsed");
        };
        let err = err.to_string();
        assert!(err.starts_with("tree_guard_snapshot_invalid"), "{err}");
        let paths: BTreeSet<String> = ["a/".to_string(), "a/b.rs".to_string()].into();
        assert_eq!(parse_snapshot(&render_snapshot(&paths)).ok(), Some(paths));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_listed_without_walking_their_targets() -> Result<()> {
        let root = tree("tree-guard-symlinks")?;
        let outside = regia_test_utils::unique_temp_dir("tree-guard-outside");
        std::fs::write(outside.join("outside.txt"), "outside the guarded tree")?;
        std::os::unix::fs::symlink(&outside, root.join("linked-directory"))?;
        std::os::unix::fs::symlink(root.join("missing"), root.join("dangling"))?;
        // A cycle would never finish if the walk followed directory symlinks.
        std::os::unix::fs::symlink(&root, root.join("cycle"))?;

        let paths = walk(&root, &Skip::for_root(&root, &[], &[]))?;
        for name in ["linked-directory", "dangling", "cycle"] {
            assert!(paths.contains(name), "missing symlink {name}");
            assert!(!paths.iter().any(|path| path.starts_with(&format!("{name}/"))));
        }
        std::fs::write(outside.join("new-outside.txt"), "still outside")?;
        assert_eq!(paths, walk(&root, &Skip::for_root(&root, &[], &[]))?);
        Ok(())
    }
}
