// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask release-bump <version>`: bump `[workspace.package] version` in `Cargo.toml`, the
//! matching workspace entries in `Cargo.lock`, and (when crossing into a new release line)
//! `RELEASE_LINES` in `crates/regia_core/src/engine_version.rs` (ADR-15887).
//!
//! Run right after tagging a release so the development branch moves to the next version at once
//! and the next release candidate never edits `Cargo.toml` or `Cargo.lock` (preserving binary
//! identity and merge-gate carry across pre-gate and RC gate runs).

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Args as ClapArgs;
use regia_core::engine_version::{EngineVersion, ReleaseLine};
use serde::Serialize;

/// Path to the engine version module whose `RELEASE_LINES` table tracks shipped lines.
pub const ENGINE_VERSION_PATH: &str = "crates/regia_core/src/engine_version.rs";

/// Command-line arguments of `cargo xtask release-bump`.
#[derive(ClapArgs, Debug, Clone, Default)]
pub struct Args {
    /// Target workspace version (`MAJOR.MINOR.PATCH` or `MAJOR.MINOR.PATCH-<pre>`, e.g. `0.9.2`
    /// or `0.9.2-dev`). Must not start with `v`.
    pub version: String,
    /// Validate and print the planned edits without writing any file.
    #[arg(long)]
    pub dry_run: bool,
    /// Allow bumping to the same or an older version (useful for testing or reverting).
    #[arg(long)]
    pub allow_same_or_older: bool,
    /// Skip appending a new release line to `crates/regia_core/src/engine_version.rs`.
    #[arg(long)]
    pub no_release_lines: bool,
    /// Print the plan or result as JSON.
    #[arg(long)]
    pub json: bool,
}

/// A validated Cargo workspace version: `MAJOR.MINOR.PATCH` with an optional SemVer pre-release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseVersion {
    /// Major version component.
    pub major: u32,
    /// Minor version component.
    pub minor: u32,
    /// Patch version component.
    pub patch: u32,
    /// Optional pre-release suffix without the leading `-` (e.g. `dev` or `rc.1`).
    pub pre: Option<String>,
}

impl ReleaseVersion {
    /// Parses `MAJOR.MINOR.PATCH` or `MAJOR.MINOR.PATCH-<pre>`.
    ///
    /// Rejects a leading `v`, build metadata (`+...`), non-numeric core parts, or invalid
    /// pre-release identifiers.
    ///
    /// # Errors
    ///
    /// Returns an error if `text` is not a valid Cargo workspace version.
    pub fn parse(text: &str) -> Result<Self> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            bail!("version cannot be empty");
        }
        if trimmed.starts_with('v') || trimmed.starts_with('V') {
            bail!("version `{trimmed}` must not start with `v` (use `0.9.2` or `0.9.2-dev`)");
        }
        if trimmed.contains('+') {
            bail!("version `{trimmed}` must not carry `+build` metadata in Cargo.toml");
        }
        let (core, pre) = match trimmed.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (trimmed, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3
            || parts
                .iter()
                .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
        {
            bail!("version `{trimmed}` is not MAJOR.MINOR.PATCH[-pre]");
        }
        let major: u32 = parts[0]
            .parse()
            .with_context(|| format!("invalid major number in `{trimmed}`"))?;
        let minor: u32 = parts[1]
            .parse()
            .with_context(|| format!("invalid minor number in `{trimmed}`"))?;
        let patch: u32 = parts[2]
            .parse()
            .with_context(|| format!("invalid patch number in `{trimmed}`"))?;
        let pre = match pre {
            Some(pre) => {
                if pre.is_empty()
                    || !pre.split('.').all(|ident| {
                        !ident.is_empty() && ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
                {
                    bail!("invalid pre-release suffix `-{pre}` in `{trimmed}`");
                }
                Some(pre.to_string())
            }
            None => None,
        };
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// The `MAJOR.MINOR.PATCH` core as an [`EngineVersion`].
    #[must_use]
    pub const fn engine_version(&self) -> EngineVersion {
        EngineVersion::new(self.major, self.minor, self.patch)
    }

    /// The [`ReleaseLine`] this version belongs to.
    #[must_use]
    pub const fn line(&self) -> ReleaseLine {
        self.engine_version().line()
    }

    /// True when this version carries a pre-release suffix (such as `-dev`).
    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some()
    }
}

impl fmt::Display for ReleaseVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.pre {
            Some(pre) => write!(f, "{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl Ord for ReleaseVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => compare_prerelease(a, b),
            })
    }
}

impl PartialOrd for ReleaseVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(xn), Ok(yn)) => xn.cmp(&yn),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

/// Summary of a planned or completed version bump.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BumpReport {
    /// Previous workspace version from `Cargo.toml`.
    pub old_version: String,
    /// Target workspace version.
    pub new_version: String,
    /// True when `new_version` carries a pre-release suffix (`-dev`, etc.).
    pub has_prerelease: bool,
    /// Number of workspace member entries updated in `Cargo.lock`.
    pub lock_members_updated: usize,
    /// Relative paths of files modified (or that would be modified under `--dry-run`).
    pub files: Vec<String>,
    /// Release line appended to `RELEASE_LINES`, if crossing into a new line.
    pub release_line_added: Option<String>,
    /// True when no files were written.
    pub dry_run: bool,
}

/// Reads `[workspace.package] version` from the root `Cargo.toml` text.
///
/// # Errors
///
/// Returns an error if the manifest cannot be parsed or lacks `[workspace.package] version`.
pub fn read_workspace_version(cargo_toml: &str) -> Result<ReleaseVersion> {
    let table: toml::Table = toml::from_str(cargo_toml).context("parsing root Cargo.toml")?;
    let version = table
        .get("workspace")
        .and_then(|v| v.get("package"))
        .and_then(|v| v.get("version"))
        .and_then(toml::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("root Cargo.toml has no [workspace.package] version"))?;
    ReleaseVersion::parse(version)
}

/// Discovers all workspace member crate names whose `Cargo.toml` sets `version.workspace = true`.
///
/// Expands simple `*` path segments in `[workspace] members` and excludes `[workspace] exclude`
/// entries without invoking `cargo`.
///
/// # Errors
///
/// Returns an error if root `Cargo.toml` or any member manifest cannot be read or parsed.
pub fn discover_workspace_members(root: &Path) -> Result<BTreeSet<String>> {
    let root_manifest = root.join("Cargo.toml");
    let text =
        fs::read_to_string(&root_manifest).with_context(|| format!("reading {}", root_manifest.display()))?;
    let table: toml::Table = toml::from_str(&text).context("parsing root Cargo.toml")?;
    let ws = table
        .get("workspace")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| anyhow::anyhow!("root Cargo.toml has no [workspace] table"))?;
    let members = ws
        .get("members")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("root Cargo.toml has no [workspace] members array"))?;
    let excludes: Vec<String> = ws
        .get("exclude")
        .and_then(toml::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(toml::Value::as_str)
                .map(|s| s.trim_end_matches('/').to_string())
                .collect()
        })
        .unwrap_or_default();

    let mut member_dirs = BTreeSet::new();
    for entry in members {
        let Some(pattern) = entry.as_str() else {
            continue;
        };
        for dir in expand_member_pattern(root, pattern)? {
            let rel = dir
                .strip_prefix(root)
                .unwrap_or(&dir)
                .to_string_lossy()
                .replace('\\', "/");
            if excludes
                .iter()
                .any(|ex| rel == *ex || rel.starts_with(&format!("{ex}/")))
            {
                continue;
            }
            if dir.join("Cargo.toml").is_file() {
                member_dirs.insert(dir);
            }
        }
    }

    let mut names = BTreeSet::new();
    for dir in member_dirs {
        let manifest_path = dir.join("Cargo.toml");
        let manifest_text = fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?;
        let manifest: toml::Table =
            toml::from_str(&manifest_text).with_context(|| format!("parsing {}", manifest_path.display()))?;
        let Some(pkg) = manifest.get("package").and_then(toml::Value::as_table) else {
            continue;
        };
        let inherits_version = pkg
            .get("version")
            .and_then(toml::Value::as_table)
            .and_then(|v| v.get("workspace"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        if inherits_version && let Some(name) = pkg.get("name").and_then(toml::Value::as_str) {
            names.insert(name.to_string());
        }
    }
    Ok(names)
}

fn expand_member_pattern(root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
    let mut current = vec![root.to_path_buf()];
    for segment in pattern.split('/').filter(|s| !s.is_empty()) {
        let mut next = Vec::new();
        for base in &current {
            if segment == "*" {
                if !base.is_dir() {
                    continue;
                }
                let mut children: Vec<PathBuf> = fs::read_dir(base)
                    .with_context(|| format!("reading {}", base.display()))?
                    .filter_map(|entry| entry.ok().map(|e| e.path()))
                    .filter(|p| p.is_dir())
                    .collect();
                children.sort();
                next.extend(children);
            } else {
                let candidate = base.join(segment);
                if candidate.is_dir() {
                    next.push(candidate);
                }
            }
        }
        current = next;
    }
    Ok(current)
}

/// Rewrites `[workspace.package] version = "<old>"` to `version = "<new>"` while preserving all
/// comments, formatting and other sections verbatim.
///
/// # Errors
///
/// Returns an error if `[workspace.package]` does not contain exactly one matching `version` line.
pub fn rewrite_workspace_toml(text: &str, old: &str, new: &str) -> Result<String> {
    let mut out = String::with_capacity(text.len() + 16);
    let mut in_ws_pkg = false;
    let mut replaced = 0usize;
    let needle = format!("\"{old}\"");
    let replacement = format!("\"{new}\"");

    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && !trimmed.starts_with("[[") {
            let header = trimmed.split('#').next().unwrap_or("").trim();
            in_ws_pkg = header == "[workspace.package]";
        }
        if in_ws_pkg && let Some(rest) = trimmed.strip_prefix("version") {
            let after_key = rest.trim_start();
            if after_key.starts_with('=') && line.contains(&needle) {
                out.push_str(&line.replacen(&needle, &replacement, 1));
                replaced += 1;
                continue;
            }
        }
        out.push_str(line);
    }

    if replaced != 1 {
        bail!("expected exactly 1 `version = \"{old}\"` entry in [workspace.package], found {replaced}");
    }
    Ok(out)
}

/// Rewrites `version = "<old>"` to `version = "<new>"` in `Cargo.lock` for workspace packages in
/// `members` (entries without a `source =` key) and any version-disambiguated dependency references
/// to those workspace packages.
///
/// Returns the rewritten lockfile text and the number of updated workspace member entries.
///
/// # Errors
///
/// Returns an error if the count of updated workspace entries does not match `members.len()`.
pub fn rewrite_cargo_lock(
    text: &str,
    members: &BTreeSet<String>,
    old: &str,
    new: &str,
) -> Result<(String, usize)> {
    let mut out = String::with_capacity(text.len() + members.len() * 8);
    let mut updated_members: BTreeSet<String> = BTreeSet::new();

    // Split into preamble + `[[package]]` blocks while preserving exact line endings.
    let mut blocks: Vec<String> = Vec::new();
    let mut current = String::new();
    for line in text.split_inclusive('\n') {
        if line.trim() == "[[package]]" && !current.is_empty() {
            blocks.push(current);
            current = String::new();
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        blocks.push(current);
    }

    let old_ver_line = format!("version = \"{old}\"");
    let new_ver_line = format!("version = \"{new}\"");

    for block in blocks {
        let is_pkg = block
            .lines()
            .next()
            .is_some_and(|first| first.trim() == "[[package]]");
        if !is_pkg {
            out.push_str(&block);
            continue;
        }
        let mut pkg_name: Option<String> = None;
        let mut has_source = false;
        for line in block.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("name = \"")
                && let Some(name) = rest.strip_suffix('"')
            {
                pkg_name = Some(name.to_string());
            } else if trimmed.starts_with("source = ") {
                has_source = true;
            }
        }

        let is_workspace_member =
            !has_source && pkg_name.as_deref().is_some_and(|name| members.contains(name));

        let mut in_deps = false;
        for line in block.split_inclusive('\n') {
            let trimmed = line.trim();
            if is_workspace_member && trimmed == old_ver_line {
                out.push_str(&line.replacen(&old_ver_line, &new_ver_line, 1));
                if let Some(name) = &pkg_name {
                    updated_members.insert(name.clone());
                }
                continue;
            }
            if trimmed.starts_with("dependencies = [") {
                in_deps = !trimmed.ends_with(']');
                out.push_str(line);
                continue;
            }
            if in_deps {
                if trimmed == "]" {
                    in_deps = false;
                    out.push_str(line);
                    continue;
                }
                if let Some(rewritten) = rewrite_dep_ref_line(line, members, old, new) {
                    out.push_str(&rewritten);
                    continue;
                }
            }
            out.push_str(line);
        }
    }

    if updated_members.len() != members.len() {
        let missing: Vec<&str> = members.difference(&updated_members).map(String::as_str).collect();
        bail!(
            "Cargo.lock updated {} of {} workspace members with version `{old}` (missing: {})",
            updated_members.len(),
            members.len(),
            missing.join(", ")
        );
    }

    Ok((out, updated_members.len()))
}

fn rewrite_dep_ref_line(line: &str, members: &BTreeSet<String>, old: &str, new: &str) -> Option<String> {
    let trimmed = line.trim();
    let stripped = trimmed.strip_prefix('"')?;
    let end = stripped.find('"')?;
    let spec = &stripped[..end];
    let (name, ver) = spec.split_once(' ')?;
    if ver == old && members.contains(name) {
        let old_tok = format!("\"{name} {old}\"");
        let new_tok = format!("\"{name} {new}\"");
        return Some(line.replacen(&old_tok, &new_tok, 1));
    }
    None
}

/// Appends `line` to `RELEASE_LINES` in `crates/regia_core/src/engine_version.rs` if not already
/// present. Returns `Ok(None)` when `line` is already in the table.
///
/// # Errors
///
/// Returns an error if the `RELEASE_LINES` declaration cannot be located.
pub fn rewrite_release_lines(text: &str, line: ReleaseLine) -> Result<Option<String>> {
    let entry = match line.minor {
        Some(minor) => format!("ReleaseLine::pre_1_0({minor})"),
        None => format!("ReleaseLine::major({})", line.major),
    };
    let anchor = "pub const RELEASE_LINES: &[ReleaseLine] = &[";
    let Some(start) = text.find(anchor) else {
        bail!("could not locate `{anchor}` in {ENGINE_VERSION_PATH}");
    };
    let body_start = start + anchor.len();
    let Some(rel_end) = text[body_start..].find("];") else {
        bail!("unterminated `RELEASE_LINES` slice in {ENGINE_VERSION_PATH}");
    };
    let end = body_start + rel_end;
    let slice_body = &text[body_start..end];
    if slice_body.contains(&entry) {
        return Ok(None);
    }
    let mut out = String::with_capacity(text.len() + entry.len() + 8);
    out.push_str(&text[..end]);
    if !slice_body.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("    ");
    out.push_str(&entry);
    out.push_str(",\n");
    out.push_str(&text[end..]);
    Ok(Some(out))
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid target file name {}", path.display()))?;
    let tmp = path.with_file_name(format!(".{name}.release-bump.tmp.{}", std::process::id()));
    fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Plans (and unless `args.dry_run`, applies) the workspace version bump under `root`.
///
/// # Errors
///
/// Returns an error on invalid version syntax, non-monotonic version changes (without
/// `--allow-same-or-older`), missing workspace entries in `Cargo.lock`, or I/O failures.
pub fn execute(root: &Path, args: &Args) -> Result<BumpReport> {
    let target = ReleaseVersion::parse(&args.version)?;
    let cargo_toml_path = root.join("Cargo.toml");
    let cargo_lock_path = root.join("Cargo.lock");
    let cargo_toml = fs::read_to_string(&cargo_toml_path)
        .with_context(|| format!("reading {}", cargo_toml_path.display()))?;
    let current = read_workspace_version(&cargo_toml)?;

    if !args.allow_same_or_older && target <= current {
        bail!(
            "target version `{target}` is not newer than current workspace version `{current}` \
             (pass --allow-same-or-older to override)"
        );
    }

    let members = discover_workspace_members(root)?;
    if members.is_empty() {
        bail!(
            "no workspace members with `version.workspace = true` found under {}",
            root.display()
        );
    }

    let old_str = current.to_string();
    let new_str = target.to_string();
    let new_cargo_toml = rewrite_workspace_toml(&cargo_toml, &old_str, &new_str)?;
    let cargo_lock = fs::read_to_string(&cargo_lock_path)
        .with_context(|| format!("reading {}", cargo_lock_path.display()))?;
    let (new_cargo_lock, lock_members_updated) =
        rewrite_cargo_lock(&cargo_lock, &members, &old_str, &new_str)?;

    let mut files = vec!["Cargo.toml".to_string(), "Cargo.lock".to_string()];
    let mut release_line_added = None;
    let engine_ver_path = root.join(ENGINE_VERSION_PATH);
    let new_engine_ver = if !args.no_release_lines && engine_ver_path.is_file() {
        let engine_ver = fs::read_to_string(&engine_ver_path)
            .with_context(|| format!("reading {}", engine_ver_path.display()))?;
        let line = target.line();
        if let Some(updated) = rewrite_release_lines(&engine_ver, line)? {
            files.push(ENGINE_VERSION_PATH.to_string());
            release_line_added = Some(line.to_string());
            Some(updated)
        } else {
            None
        }
    } else {
        None
    };

    if !args.dry_run {
        write_atomic(&cargo_toml_path, &new_cargo_toml)?;
        write_atomic(&cargo_lock_path, &new_cargo_lock)?;
        if let Some(updated) = new_engine_ver {
            write_atomic(&engine_ver_path, &updated)?;
        }
    }

    Ok(BumpReport {
        old_version: old_str,
        new_version: new_str,
        has_prerelease: target.is_prerelease(),
        lock_members_updated,
        files,
        release_line_added,
        dry_run: args.dry_run,
    })
}

/// Entry point for `cargo xtask release-bump`.
///
/// # Errors
///
/// Returns an error if planning or writing the bump fails.
pub fn run(root: &Path, args: &Args) -> Result<ExitCode> {
    let report = execute(root, args)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let verb = if report.dry_run {
            "release-bump (dry-run): would bump"
        } else {
            "release-bump: bumped"
        };
        println!(
            "{verb} {} -> {} ({} workspace entries in Cargo.lock)",
            report.old_version, report.new_version, report.lock_members_updated
        );
        for file in &report.files {
            println!("  {file}");
        }
        if let Some(line) = &report.release_line_added {
            println!("  added release line `{line}` to {ENGINE_VERSION_PATH}");
        }
        if report.has_prerelease {
            println!(
                "  note: `{}` carries a pre-release suffix; promote to the clean release number \
                 before running the pre-gate that feeds an RC tag (ADR-15887).",
                report.new_version
            );
        }
        if !report.dry_run {
            println!(
                "  next: git add {} && git commit -m \"chore(release): bump workspace version to {} (ADR-15887)\"",
                report.files.join(" "),
                report.new_version
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::unique_temp_dir;

    #[test]
    fn parses_and_orders_versions_with_and_without_prerelease() {
        let v091 = ReleaseVersion::parse("0.9.1").expect("0.9.1");
        let v092_dev = ReleaseVersion::parse("0.9.2-dev").expect("0.9.2-dev");
        let v092_rc1 = ReleaseVersion::parse("0.9.2-rc.1").expect("0.9.2-rc.1");
        let v092_rc2 = ReleaseVersion::parse("0.9.2-rc.2").expect("0.9.2-rc.2");
        let v092 = ReleaseVersion::parse("0.9.2").expect("0.9.2");
        let v0100 = ReleaseVersion::parse("0.10.0-dev").expect("0.10.0-dev");

        assert!(v091 < v092_dev);
        assert!(v092_dev < v092_rc1);
        assert!(v092_rc1 < v092_rc2);
        assert!(v092_rc2 < v092);
        assert!(v092 < v0100);
        assert!(v092_dev.is_prerelease());
        assert!(!v092.is_prerelease());
        assert_eq!(v092_dev.to_string(), "0.9.2-dev");
        assert_eq!(v092.to_string(), "0.9.2");

        for bad in [
            "",
            "v0.9.2",
            "0.9",
            "0.9.2.1",
            "0.9.2-",
            "0.9.2-dev.",
            "0.9.2-.dev",
            "0.9.2+abc",
            "0.9.2-dev+abc",
            "0.9.2 dev",
        ] {
            assert!(ReleaseVersion::parse(bad).is_err(), "expected err for `{bad}`");
        }
    }

    #[test]
    fn rewrites_workspace_toml_surgically() {
        let input = "\
[workspace]
members = [\"crates/*\"]

[workspace.package]
# Keep this comment
version = \"0.9.0\"
edition = \"2024\"

[workspace.dependencies]
serde = { version = \"0.9.0\" }
";
        let out = rewrite_workspace_toml(input, "0.9.0", "0.9.2-dev").expect("rewrite");
        assert!(out.contains("# Keep this comment\nversion = \"0.9.2-dev\"\n"));
        assert!(out.contains("serde = { version = \"0.9.0\" }"));
    }

    #[test]
    fn rewrites_only_workspace_entries_in_cargo_lock() {
        let lock = "\
# Auto-generated
version = 4

[[package]]
name = \"external_crate\"
version = \"0.9.0\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"

[[package]]
name = \"regia_core\"
version = \"0.9.0\"

[[package]]
name = \"regia_cli\"
version = \"0.9.0\"
dependencies = [
 \"external_crate\",
 \"regia_core 0.9.0\",
]
";
        let members: BTreeSet<String> = ["regia_core", "regia_cli"]
            .into_iter()
            .map(String::from)
            .collect();
        let (out, count) = rewrite_cargo_lock(lock, &members, "0.9.0", "0.9.2-dev").expect("lock");
        assert_eq!(count, 2);
        assert!(out.contains("name = \"external_crate\"\nversion = \"0.9.0\"\nsource ="));
        assert!(out.contains("name = \"regia_core\"\nversion = \"0.9.2-dev\"\n"));
        assert!(out.contains("name = \"regia_cli\"\nversion = \"0.9.2-dev\"\n"));
        assert!(out.contains("\"regia_core 0.9.2-dev\""));
    }

    #[test]
    fn appends_new_release_line_only_when_missing() {
        let src = "\
pub const RELEASE_LINES: &[ReleaseLine] = &[
    ReleaseLine::pre_1_0(8),
    ReleaseLine::pre_1_0(9),
];
";
        assert!(
            rewrite_release_lines(src, ReleaseLine::pre_1_0(9))
                .expect("existing")
                .is_none()
        );
        let added = rewrite_release_lines(src, ReleaseLine::pre_1_0(10))
            .expect("minor")
            .expect("should insert");
        assert!(added.contains("ReleaseLine::pre_1_0(9),\n    ReleaseLine::pre_1_0(10),\n];"));
        let major = rewrite_release_lines(&added, ReleaseLine::major(1))
            .expect("major")
            .expect("should insert");
        assert!(major.contains("ReleaseLine::pre_1_0(10),\n    ReleaseLine::major(1),\n];"));
    }

    #[test]
    fn end_to_end_bump_dry_run_apply_and_promote() {
        let dir = unique_temp_dir("release_bump_e2e");
        fs::create_dir_all(dir.join("crates/alpha")).expect("alpha");
        fs::create_dir_all(dir.join("crates/regia_core/src")).expect("core");
        fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.package]\nversion = \"0.9.1\"\nedition = \"2024\"\n",
        )
        .expect("root toml");
        fs::write(
            dir.join("crates/alpha/Cargo.toml"),
            "[package]\nname = \"alpha\"\nversion.workspace = true\n",
        )
        .expect("alpha toml");
        fs::write(
            dir.join("crates/regia_core/Cargo.toml"),
            "[package]\nname = \"regia_core\"\nversion.workspace = true\n",
        )
        .expect("core toml");
        fs::write(
            dir.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"alpha\"\nversion = \"0.9.1\"\n\n[[package]]\nname = \"regia_core\"\nversion = \"0.9.1\"\n",
        )
        .expect("lock");
        fs::write(
            dir.join(ENGINE_VERSION_PATH),
            "pub const RELEASE_LINES: &[ReleaseLine] = &[\n    ReleaseLine::pre_1_0(9),\n];\n",
        )
        .expect("engine_version");

        // Dry run leaves files untouched.
        let dry = execute(
            &dir,
            &Args {
                version: "0.9.2-dev".into(),
                dry_run: true,
                ..Args::default()
            },
        )
        .expect("dry run");
        assert!(dry.dry_run);
        assert!(dry.has_prerelease);
        assert_eq!(dry.lock_members_updated, 2);
        assert_eq!(dry.release_line_added, None);
        assert!(
            fs::read_to_string(dir.join("Cargo.toml"))
                .expect("read")
                .contains("0.9.1")
        );

        // Apply 0.9.1 -> 0.9.2-dev.
        let applied = execute(
            &dir,
            &Args {
                version: "0.9.2-dev".into(),
                ..Args::default()
            },
        )
        .expect("apply dev");
        assert!(!applied.dry_run);
        assert_eq!(applied.files, vec!["Cargo.toml", "Cargo.lock"]);

        // Same version rejected without override.
        assert!(
            execute(
                &dir,
                &Args {
                    version: "0.9.2-dev".into(),
                    ..Args::default()
                }
            )
            .is_err()
        );

        // Promote 0.9.2-dev -> 0.9.2 succeeds monotonically.
        let promoted = execute(
            &dir,
            &Args {
                version: "0.9.2".into(),
                ..Args::default()
            },
        )
        .expect("promote");
        assert!(!promoted.has_prerelease);
        assert_eq!(promoted.old_version, "0.9.2-dev");
        assert_eq!(promoted.new_version, "0.9.2");

        // Crossing into 0.10.0 updates RELEASE_LINES too.
        let next_line = execute(
            &dir,
            &Args {
                version: "0.10.0-dev".into(),
                ..Args::default()
            },
        )
        .expect("next line");
        assert_eq!(next_line.release_line_added.as_deref(), Some("0.10"));
        assert!(
            fs::read_to_string(dir.join(ENGINE_VERSION_PATH))
                .expect("read ev")
                .contains("ReleaseLine::pre_1_0(10),")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dry_run_against_real_workspace_matches_all_members() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let current =
            read_workspace_version(&fs::read_to_string(root.join("Cargo.toml")).expect("root Cargo.toml"))
                .expect("current version");
        let next = format!("{}.{}.{}-dev", current.major, current.minor, current.patch + 1);
        let report = execute(
            root,
            &Args {
                version: next.clone(),
                dry_run: true,
                ..Args::default()
            },
        )
        .expect("dry run against real workspace");
        assert!(report.dry_run);
        assert_eq!(report.new_version, next);
        assert!(
            report.lock_members_updated >= 50,
            "expected workspace members in Cargo.lock, got {}",
            report.lock_members_updated
        );
    }
}
