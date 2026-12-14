// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask public-export --commit`: turn a checked export directory into a git repository
//! that holds exactly one commit with no parent (ADR-12412).
//!
//! The commit is written with `git fast-import` from the exported bytes: no clean/smudge or
//! end-of-line filter, no `.gitignore`, no hook and no signing step can change or drop a file,
//! so the commit's tree is the export byte for byte. The commit carries the author and message
//! the caller names and the source revision's committer time (UTC), so the same revision, manifest,
//! author and message give the same commit id on any host. The repository is local only: it has
//! no remote, no reflog (a reflog line records the identity of whoever ran the tool) and no copied
//! template. Publishing it is a separate, manual step.
//!
//! Before anything is committed, `credential_hits` scans the export for credentials with rules
//! that no manifest can switch off: credential file names (`.env`, SSH private keys,
//! `.git-credentials`, `.netrc`, keystores, provisioning profiles, ...), PEM private keys that
//! carry a key body, and nested `.git` directories (their config can hold a remote URL with a
//! token). The manifest's own `--check` rules (including its `secret` patterns) must also be clean.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use regex::bytes::Regex;

use crate::public_export::{Hit, walk};

/// Default commit message of a snapshot.
pub const DEFAULT_MESSAGE: &str = "Regia Engine source snapshot";

/// Default branch of a snapshot repository.
pub const DEFAULT_BRANCH: &str = "main";

/// What the single snapshot commit records.
#[derive(Debug, Clone)]
pub struct SnapshotCommit {
    /// Author and committer name.
    pub name: String,
    /// Author and committer email.
    pub email: String,
    /// Commit time, seconds since the Unix epoch (UTC).
    pub time: i64,
    /// Commit message.
    pub message: String,
    /// Branch the commit lands on.
    pub branch: String,
}

/// What `commit_snapshot` made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSummary {
    /// The commit id.
    pub commit: String,
    /// The commit's tree id.
    pub tree: String,
    /// Files in the commit.
    pub files: usize,
}

/// Parse `Name <email>` into its two parts. Neither part may be empty or hold `<`, `>` or a
/// line break (git's identity syntax).
pub fn parse_author(text: &str) -> Result<(String, String)> {
    let text = text.trim();
    let bad = |s: &str| s.is_empty() || s.contains(['<', '>', '\n', '\r']);
    let Some((name, rest)) = text.split_once('<') else {
        bail!("--author `{text}`: expected `Name <email>`");
    };
    let Some(email) = rest.strip_suffix('>') else {
        bail!("--author `{text}`: expected `Name <email>`");
    };
    let name = name.trim();
    if bad(name) || bad(email) || email.contains(char::is_whitespace) {
        bail!("--author `{text}`: expected `Name <email>`");
    }
    Ok((name.to_string(), email.to_string()))
}

/// File names (lowercase, final path component) that hold credentials by convention.
const CREDENTIAL_NAMES: &[&str] = &[
    ".env",
    ".git-credentials",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".htpasswd",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "id_ecdsa_sk",
    "id_ed25519_sk",
    "credentials.json",
    "client_secret.json",
    "service-account.json",
    "keystore.properties",
];

/// File extensions (lowercase, without the dot) of key stores and signing material.
const CREDENTIAL_EXTENSIONS: &[&str] = &[
    "p12",
    "pfx",
    "jks",
    "keystore",
    "mobileprovision",
    "provisionprofile",
    "p8",
    "ppk",
    "kdbx",
];

/// `.env.<suffix>` files that are templates, not secrets.
const ENV_TEMPLATES: &[&str] = &["example", "sample", "template", "dist"];

/// The rule id and reason when a relative path names a credential file or a nested repository.
fn credential_name(rel: &str) -> Option<(&'static str, &'static str)> {
    if rel.split('/').any(|c| c == ".git") {
        return Some(("nested_git", "nested .git directory"));
    }
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    if CREDENTIAL_NAMES.contains(&name.as_str()) {
        return Some(("credential_file", "credential file name"));
    }
    if let Some(suffix) = name.strip_prefix(".env.")
        && !ENV_TEMPLATES.contains(&suffix)
    {
        return Some(("credential_file", "credential file name"));
    }
    if let Some((_, ext)) = name.rsplit_once('.')
        && CREDENTIAL_EXTENSIONS.contains(&ext)
    {
        return Some(("credential_file", "key store or signing file"));
    }
    None
}

/// A PEM private key header followed on the next line by key data: a base64 line of at least 40
/// characters or an encrypted-key `Proc-Type` header. A bare header (test data, docs) is not a key.
fn private_key_pattern() -> Result<Regex> {
    Regex::new(
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----\r?\n(?:[A-Za-z0-9+/=]{40,}\r?\n|Proc-Type:)",
    )
    .context("compile the private key pattern")
}

/// 1-based line of a byte offset.
fn line_of(data: &[u8], offset: usize) -> usize {
    data[..offset].iter().filter(|&&b| b == b'\n').count() + 1
}

/// Scan an export directory (its root `.git` is skipped) for credentials: credential file names,
/// key stores and signing files, PEM private keys with a key body, and nested `.git` directories.
/// The rules are built in so that a manifest cannot switch them off. A hit's detail never holds
/// the matched text.
pub fn credential_hits(root: &Path) -> Result<Vec<Hit>> {
    let key = private_key_pattern()?;
    let mut hits = Vec::new();
    for rel in walk(root)? {
        if let Some((rule, why)) = credential_name(&rel) {
            hits.push(Hit {
                path: rel.clone(),
                line: 0,
                rule: rule.to_string(),
                detail: why.to_string(),
            });
        }
        let path = root.join(&rel);
        if fs::symlink_metadata(&path)
            .with_context(|| format!("stat {}", path.display()))?
            .file_type()
            .is_symlink()
        {
            continue;
        }
        let data = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        if let Some(m) = key.find(&data) {
            hits.push(Hit {
                path: rel,
                line: line_of(&data, m.start()),
                rule: "private_key".to_string(),
                detail: "PEM private key with a key body".to_string(),
            });
        }
    }
    hits.sort();
    Ok(hits)
}

/// Run git in `dir` with the caller's global and system configuration ignored, so no user
/// identity, template, hook path, signing or filter setting reaches the snapshot.
fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .args(["-c", "core.logAllRefUpdates=false"]);
    cmd
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn git_out(dir: &Path, args: &[&str]) -> Result<String> {
    let out = git_cmd(dir)
        .args(args)
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A path in fast-import's C-style quoting (always quoted, so a leading `"` or a space needs no
/// special case).
pub fn quote_path(path: &str) -> String {
    let mut q = String::with_capacity(path.len() + 2);
    q.push('"');
    for c in path.chars() {
        match c {
            '"' => q.push_str("\\\""),
            '\\' => q.push_str("\\\\"),
            '\n' => q.push_str("\\n"),
            '\t' => q.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                q.push_str(&format!("\\{:03o}", c as u32));
            }
            c => q.push(c),
        }
    }
    q.push('"');
    q
}

/// Write the fast-import stream of one parentless commit holding every file of `root`.
fn write_stream(out: &mut impl Write, root: &Path, files: &[String], commit: &SnapshotCommit) -> Result<()> {
    let ident = format!("{} <{}> {} +0000", commit.name, commit.email, commit.time);
    let mut message = commit.message.trim_end().to_string();
    message.push('\n');
    write!(
        out,
        "commit refs/heads/{}\nauthor {ident}\ncommitter {ident}\ndata {}\n{message}\n",
        commit.branch,
        message.len()
    )?;
    for rel in files {
        let (data, mode) = crate::public_export::worktree_file(&root.join(rel))?;
        writeln!(out, "M {mode} inline {}", quote_path(rel))?;
        writeln!(out, "data {}", data.len())?;
        out.write_all(&data)?;
        out.write_all(b"\n")?;
    }
    out.write_all(b"\ndone\n")?;
    out.flush()?;
    Ok(())
}

/// Make `root` (an export directory with no `.git`) a git repository holding one commit with no
/// parent whose tree is every file under `root`, then check that it is so.
pub fn commit_snapshot(root: &Path, commit: &SnapshotCommit) -> Result<SnapshotSummary> {
    if root.join(".git").exists() {
        bail!(
            "{} already holds a .git: a snapshot starts from a fresh export",
            root.display()
        );
    }
    let branch_ok = !commit.branch.is_empty()
        && commit
            .branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
        && !commit.branch.contains("..")
        && !commit.branch.starts_with(['/', '.', '-'])
        && !commit.branch.ends_with(['/', '.']);
    if !branch_ok {
        bail!("--branch `{}` is not a plain branch name", commit.branch);
    }
    let files = walk(root)?;
    if files.is_empty() {
        bail!("{} is empty: nothing to snapshot", root.display());
    }
    let template_dir = empty_template_dir()?;
    let template = format!("--template={}", template_dir.display());
    let branch = format!("--initial-branch={}", commit.branch);
    let init = git_out(root, &["init", "-q", &template, &branch]);
    let _ = fs::remove_dir(&template_dir);
    init?;
    let made = fill_and_verify(root, &files, commit);
    if made.is_err() {
        // A half-made repository is never left behind to be mistaken for a snapshot.
        let _ = fs::remove_dir_all(root.join(".git"));
    }
    made
}

/// Write the commit into the fresh repository at `root`, fill the index and check the result.
fn fill_and_verify(root: &Path, files: &[String], commit: &SnapshotCommit) -> Result<SnapshotSummary> {
    let mut child = git_cmd(root)
        .args(["fast-import", "--quiet", "--done"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("start git fast-import")?;
    let stdin = child.stdin.take().context("fast-import stdin")?;
    let stream_root = root.to_path_buf();
    let stream_files = files.to_vec();
    let stream_commit = commit.clone();
    // The stream is written from another thread while this one drains fast-import's stderr, so
    // neither pipe can fill up and stall the other side.
    let writer = std::thread::spawn(move || -> Result<()> {
        let mut out = BufWriter::new(stdin);
        write_stream(&mut out, &stream_root, &stream_files, &stream_commit)
    });
    let out = child.wait_with_output().context("wait for git fast-import")?;
    let written = writer
        .join()
        .map_err(|_| anyhow::anyhow!("the fast-import writer thread panicked"))?;
    if !out.status.success() {
        let stream = written
            .err()
            .map(|e| format!(" (stream: {e:#})"))
            .unwrap_or_default();
        bail!(
            "git fast-import failed: {}{stream}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    written?;
    // The index matches the commit, so `git status` in the snapshot is clean.
    git_out(root, &["read-tree", "HEAD"])?;
    let summary = SnapshotSummary {
        commit: git_out(root, &["rev-parse", "HEAD"])?.trim().to_string(),
        tree: git_out(root, &["rev-parse", "HEAD^{tree}"])?.trim().to_string(),
        files: git_out(root, &["ls-tree", "-r", "-z", "--name-only", "HEAD"])?
            .split('\0')
            .filter(|s| !s.is_empty())
            .count(),
    };
    verify_snapshot(root, summary.files, files.len())?;
    Ok(summary)
}

/// An empty directory for `git init --template`, so no hook or exclude file is copied in.
fn empty_template_dir() -> Result<PathBuf> {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "regia-public-snapshot-template-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

/// Check a snapshot repository: one commit, no parent, every exported file in its tree, no remote.
fn verify_snapshot(root: &Path, in_tree: usize, exported: usize) -> Result<()> {
    let count = git_out(root, &["rev-list", "--all", "--count"])?;
    if count.trim() != "1" {
        bail!("the snapshot holds {} commits, not one", count.trim());
    }
    let parents = git_out(root, &["rev-list", "--parents", "-n", "1", "HEAD"])?;
    if parents.split_whitespace().count() != 1 {
        bail!("the snapshot commit has a parent: {}", parents.trim());
    }
    if in_tree != exported {
        bail!("the snapshot commit holds {in_tree} files but the export has {exported}");
    }
    let remotes = git_out(root, &["remote"])?;
    if !remotes.trim().is_empty() {
        bail!("the snapshot repository has a remote: {}", remotes.trim());
    }
    Ok(())
}

/// The committer time of `rev` in `repo`, seconds since the Unix epoch.
pub fn source_time(repo: &Path, rev: &str) -> Result<i64> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["log", "-1", "--format=%ct", rev])
        .output()
        .context("run git log")?;
    if !out.status.success() {
        bail!(
            "git log -1 {rev} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .with_context(|| format!("committer time of {rev}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::public_export::{export, parse_manifest};

    /// A committed git repository holding `files` (path, bytes), with two commits so a snapshot
    /// that kept history would show it.
    fn source_repo(name: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let repo = regia_test_utils::unique_temp_dir(name);
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("test fixture");
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        };
        git(&["init", "-q"]);
        fs::write(repo.join("HISTORY.md"), "an earlier revision\n").expect("test fixture");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "first"]);
        fs::remove_file(repo.join("HISTORY.md")).expect("test fixture");
        for (rel, data) in files {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            fs::write(p, data).expect("test fixture");
        }
        // `-f`: a file the source's `.gitignore` matches is still tracked (the export ships it).
        git(&["add", "-A", "-f"]);
        git(&["commit", "-q", "-m", "second"]);
        repo
    }

    fn commit_info(time: i64) -> SnapshotCommit {
        SnapshotCommit {
            name: "Snapshot Bot".to_string(),
            email: "snapshot@example.invalid".to_string(),
            time,
            message: DEFAULT_MESSAGE.to_string(),
            branch: DEFAULT_BRANCH.to_string(),
        }
    }

    /// Git with the host's global and system configuration ignored (an `autocrlf` or `user`
    /// setting would change what `status` and `config` show).
    fn plain_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null_device())
            .args(args)
            .output()
            .expect("test fixture");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The acceptance row: the snapshot repository has exactly one commit and it has no parent;
    /// its tree is the export byte for byte (a gitignored file, a CRLF file and an executable
    /// stay as exported); the source's history, remote and the runner's identity are not in it.
    #[test]
    fn snapshot_is_one_commit() {
        let repo = source_repo(
            "public-snapshot-src",
            &[
                ("README.md", b"# Regia\n"),
                ("crates/a/src/lib.rs", b"// SPDX-License-Identifier: MPL-2.0\n"),
                (".gitignore", b"*.log\n"),
                ("docs/run.log", b"kept: the export decides, not .gitignore\n"),
                ("docs/crlf.txt", b"one\r\ntwo\r\n"),
                ("dir with space/\"quoted\".md", b"odd name\n"),
                ("secret/notes.md", b"internal\n"),
            ],
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tool = repo.join("tools/run.sh");
            fs::create_dir_all(tool.parent().expect("test fixture")).expect("test fixture");
            fs::write(&tool, "#!/bin/sh\n").expect("test fixture");
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("test fixture");
            plain_git(&repo, &["add", "-A", "-f"]);
            plain_git(
                &repo,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "third",
                ],
            );
        }
        plain_git(
            &repo,
            &["remote", "add", "origin", "https://example.invalid/private.git"],
        );
        let m = parse_manifest("exclude = [\"secret/\"]\n").expect("test fixture");
        let out = regia_test_utils::unique_temp_dir("public-snapshot-out");
        let _ = fs::remove_dir_all(&out);
        export(&repo, "HEAD", &out, &m).expect("test fixture");
        assert!(credential_hits(&out).expect("test fixture").is_empty());
        let time = source_time(&repo, "HEAD").expect("test fixture");
        let s = commit_snapshot(&out, &commit_info(time)).expect("test fixture");

        assert_eq!(plain_git(&out, &["rev-list", "--all", "--count"]).trim(), "1");
        let parents = plain_git(&out, &["rev-list", "--parents", "-n", "1", "HEAD"]);
        assert_eq!(
            parents.split_whitespace().collect::<Vec<_>>(),
            vec![s.commit.as_str()]
        );
        assert_eq!(
            plain_git(&out, &["cat-file", "-p", "HEAD"])
                .matches("\nparent ")
                .count(),
            0
        );
        assert_eq!(
            plain_git(&out, &["symbolic-ref", "HEAD"]).trim(),
            "refs/heads/main"
        );
        assert!(plain_git(&out, &["remote"]).trim().is_empty(), "no remote");
        assert!(
            plain_git(&out, &["status", "--porcelain", "--ignored"])
                .trim()
                .is_empty()
        );

        let mut tree: Vec<String> = plain_git(&out, &["ls-tree", "-r", "--name-only", "-z", "HEAD"])
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        tree.sort();
        assert_eq!(tree, walk(&out).expect("test fixture"));
        assert_eq!(s.files, tree.len());
        assert!(tree.iter().any(|p| p == "docs/run.log"), "{tree:?}");
        assert!(!tree.iter().any(|p| p.starts_with("secret/") || p == "HISTORY.md"));
        assert_eq!(
            plain_git(&out, &["cat-file", "blob", "HEAD:docs/crlf.txt"]),
            "one\r\ntwo\r\n"
        );
        #[cfg(unix)]
        assert!(
            plain_git(&out, &["ls-tree", "HEAD", "tools/run.sh"]).starts_with("100755 "),
            "the executable bit is kept"
        );

        let head = plain_git(&out, &["cat-file", "-p", "HEAD"]);
        assert!(head.contains(&format!(
            "author Snapshot Bot <snapshot@example.invalid> {time} +0000"
        )));
        assert!(!head.contains("<t@example.invalid>"), "{head}");
        assert!(!out.join(".git/logs").exists(), "no reflog records the runner");
        let config = fs::read_to_string(out.join(".git/config")).expect("test fixture");
        assert!(
            !config.contains("[remote") && !config.contains("[user"),
            "{config}"
        );
        assert!(!out.join(".git/hooks").exists(), "no template was copied");

        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    /// The same export, author, time and message give the same commit id: a snapshot can be
    /// rebuilt and compared.
    #[test]
    fn snapshot_commit_id_is_reproducible() {
        let repo = source_repo(
            "public-snapshot-repro-src",
            &[("a.md", b"a\n"), ("b/c.md", b"c\n")],
        );
        let m = parse_manifest("").expect("test fixture");
        let time = source_time(&repo, "HEAD").expect("test fixture");
        let mut ids = Vec::new();
        for n in 0..2 {
            let out = regia_test_utils::unique_temp_dir(&format!("public-snapshot-repro-{n}"));
            let _ = fs::remove_dir_all(&out);
            export(&repo, "HEAD", &out, &m).expect("test fixture");
            ids.push(commit_snapshot(&out, &commit_info(time)).expect("test fixture"));
            let _ = fs::remove_dir_all(&out);
        }
        assert_eq!(ids[0], ids[1]);
        let _ = fs::remove_dir_all(&repo);
    }

    /// Credential files and PEM private keys with a body are found by built-in rules; a bare PEM
    /// header, a public key, an `.env.example` and an ordinary file are not.
    #[test]
    fn credential_scan_finds_keys_and_credential_files() {
        let dir = regia_test_utils::unique_temp_dir("public-snapshot-creds");
        let body = "MIIEowIBAAKCAQEA0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOP";
        let files: &[(&str, String)] = &[
            (".env", "API_KEY=x\n".to_string()),
            ("deploy/.env.production", "X=1\n".to_string()),
            (".env.example", "API_KEY=\n".to_string()),
            ("ssh/id_ed25519", "k\n".to_string()),
            ("ssh/id_ed25519.pub", "ssh-ed25519 AAAA\n".to_string()),
            ("android/release.keystore", "bin".to_string()),
            ("ios/Dev.mobileprovision", "bin".to_string()),
            (".git-credentials", "https://u:p@example.invalid\n".to_string()),
            (
                "certs/server.pem",
                format!("x\n-----BEGIN RSA PRIVATE KEY-----\n{body}\n-----END RSA PRIVATE KEY-----\n"),
            ),
            (
                "certs/enc.pem",
                "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n".to_string(),
            ),
            (
                "docs/keys.md",
                "A header alone: -----BEGIN PRIVATE KEY-----\nis not a key.\n".to_string(),
            ),
            (
                "certs/ca.pem",
                format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n"),
            ),
            ("vendor/lib/.git/config", "[remote \"o\"]\n".to_string()),
            ("src/lib.rs", "fn main() {}\n".to_string()),
        ];
        for (rel, text) in files {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            fs::write(p, text).expect("test fixture");
        }
        let hits: Vec<(String, usize, String)> = credential_hits(&dir)
            .expect("test fixture")
            .into_iter()
            .map(|h| (h.path, h.line, h.rule))
            .collect();
        let want: Vec<(String, usize, String)> = [
            (".env", 0, "credential_file"),
            (".git-credentials", 0, "credential_file"),
            ("android/release.keystore", 0, "credential_file"),
            ("certs/enc.pem", 1, "private_key"),
            ("certs/server.pem", 2, "private_key"),
            ("deploy/.env.production", 0, "credential_file"),
            ("ios/Dev.mobileprovision", 0, "credential_file"),
            ("ssh/id_ed25519", 0, "credential_file"),
            ("vendor/lib/.git/config", 0, "nested_git"),
        ]
        .iter()
        .map(|(p, l, r)| (p.to_string(), *l, r.to_string()))
        .collect();
        assert_eq!(hits, want);
        for h in credential_hits(&dir).expect("test fixture") {
            assert!(!h.detail.contains(body), "a hit never prints the key");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn author_and_paths_parse_and_quote() {
        assert_eq!(
            parse_author(" Regia Engine <dev@example.invalid> ").expect("test fixture"),
            ("Regia Engine".to_string(), "dev@example.invalid".to_string())
        );
        for bad in [
            "",
            "Name",
            "<a@b>",
            "Name <>",
            "Na<me <a@b>",
            "Name <a b@c>",
            "Name <a@b",
        ] {
            assert!(parse_author(bad).is_err(), "{bad}");
        }
        assert_eq!(
            quote_path("a b/\"c\"\\d\n\u{1}é"),
            "\"a b/\\\"c\\\"\\\\d\\n\\001é\""
        );
    }

    /// `public-export --rev HEAD --out OUT --commit --author ...` under `manifest`.
    fn run_commit(repo: &Path, out: &Path, manifest: &str, author: &str) -> Result<std::process::ExitCode> {
        let m = repo.with_extension("manifest.toml");
        fs::write(&m, manifest).expect("test fixture");
        let args = crate::public_export::Args {
            rev: Some("HEAD".to_string()),
            out: Some(out.to_path_buf()),
            manifest: Some(m.clone()),
            repo: Some(repo.to_path_buf()),
            commit: true,
            author: Some(author.to_string()),
            ..Default::default()
        };
        let r = crate::public_export::run(repo, &args);
        let _ = fs::remove_file(&m);
        r
    }

    /// The command end to end: a clean export becomes a one-commit repository on the named branch
    /// with the given message; an export holding a credential file, a PEM private key or a hit of
    /// the manifest's own rules is refused and left without a `.git`; a bad `--author` writes nothing.
    #[test]
    fn commit_flag_snapshots_clean_exports_and_refuses_credentials() {
        let pem = format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
            "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW"
        );
        let rule = "[[rule]]\nid = \"secret\"\nredact = true\npattern = '\\bAKIA[0-9A-Z]{16}\\b'\n";
        let cases: &[(&str, &str, String, bool)] = &[
            ("clean", "", String::new(), true),
            (".env", "", "TOKEN=x\n".to_string(), false),
            ("keys/deploy_key", "", pem, false),
            (
                "docs/aws.md",
                rule,
                "key AKIAABCDEFGHIJKLMNOP\n".to_string(),
                false,
            ),
            // A credential file the manifest excludes never reaches the export.
            (
                "deploy/.env",
                "exclude = [\"deploy/\"]\n",
                "TOKEN=x\n".to_string(),
                true,
            ),
        ];
        for (n, (rel, manifest, text, ok)) in cases.iter().enumerate() {
            let mut files: Vec<(&str, &[u8])> = vec![("README.md", b"# Regia\n")];
            if !text.is_empty() {
                files.push((rel, text.as_bytes()));
            }
            let repo = source_repo(&format!("public-snapshot-run-src-{n}"), &files);
            let out = regia_test_utils::unique_temp_dir(&format!("public-snapshot-run-out-{n}"));
            let _ = fs::remove_dir_all(&out);
            let code = run_commit(&repo, &out, manifest, "Regia Engine <dev@example.invalid>")
                .expect("test fixture");
            if *ok {
                assert_eq!(code, std::process::ExitCode::SUCCESS, "{rel}");
                assert_eq!(plain_git(&out, &["rev-list", "--all", "--count"]).trim(), "1");
                assert_eq!(
                    plain_git(&out, &["log", "--format=%an <%ae>|%s"]).trim(),
                    format!("Regia Engine <dev@example.invalid>|{DEFAULT_MESSAGE}")
                );
            } else {
                assert_eq!(code, std::process::ExitCode::FAILURE, "{rel}");
                assert!(out.join(rel).exists(), "the refused export stays for inspection");
                assert!(!out.join(".git").exists(), "{rel}: no repository is made");
            }
            let _ = fs::remove_dir_all(&repo);
            let _ = fs::remove_dir_all(&out);
        }

        let repo = source_repo("public-snapshot-run-author", &[("README.md", b"# Regia\n")]);
        let out = regia_test_utils::unique_temp_dir("public-snapshot-run-author-out");
        let _ = fs::remove_dir_all(&out);
        assert!(run_commit(&repo, &out, "", "no address").is_err());
        assert!(
            !out.exists(),
            "a bad --author is refused before the export is written"
        );
        let _ = fs::remove_dir_all(&repo);
    }

    /// A directory that already holds a `.git` and a bad branch name are refused before git runs.
    #[test]
    fn snapshot_refuses_an_existing_repository_and_a_bad_branch() {
        let dir = regia_test_utils::unique_temp_dir("public-snapshot-refuse");
        fs::write(dir.join("a.md"), "a\n").expect("test fixture");
        let mut c = commit_info(0);
        c.branch = "../x".to_string();
        assert!(commit_snapshot(&dir, &c).is_err());
        assert!(!dir.join(".git").exists());
        fs::create_dir_all(dir.join(".git")).expect("test fixture");
        assert!(commit_snapshot(&dir, &commit_info(0)).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
