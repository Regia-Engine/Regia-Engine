// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask public-export --commit --handout`: the alpha handout snapshot (ADR-12456).
//!
//! The handout is the public snapshot of one revision (ADR-12412) with a start page,
//! `ALPHA-HANDOUT.md`, written to its root from [`HANDOUT_SOURCE`]. The page links the tester and
//! the agent alpha intake pages ([`INTAKE_PAGES`]). Before the commit is made the export must hold
//! the page and both intake pages, and every relative link on the page must name a file inside the
//! export: a link that leaves the root, an absolute path, a URL, a target the manifest dropped or a
//! missing intake link is a hit, and a hit leaves the export without a `.git`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::Result;
use regex::Regex;

use crate::public_export::{Hit, Manifest, Overlay, walk};

/// Tracked directory whose files the handout writes to the export root. The folder itself is
/// exported as well: the tests here read the start page from it with `include_str!`, and the export
/// check fails on an `include_str!` target the export dropped.
pub const HANDOUT_SOURCE: &str = "xtask/public-export/handout";

/// The start page, relative to the export root.
pub const HANDOUT_PAGE: &str = "ALPHA-HANDOUT.md";

/// The tester and the agent alpha intake pages (ADR-12414), relative to the export root.
pub const INTAKE_PAGES: [&str; 2] = [
    "book/user-guide/alpha-issue-intake.md",
    "book/agents/alpha-issue-intake.md",
];

/// `manifest` with the handout added: [`HANDOUT_SOURCE`] as the last overlay (over the root, its
/// source kept), the start page and both intake pages as `required`, and the start page
/// in `link_check`.
pub fn handout_manifest(mut manifest: Manifest) -> Manifest {
    manifest.overlay.push(Overlay {
        from: HANDOUT_SOURCE.to_string(),
        to: String::new(),
        keep_source: true,
    });
    for path in std::iter::once(HANDOUT_PAGE).chain(INTAKE_PAGES) {
        if !manifest.required.iter().any(|r| r == path) {
            manifest.required.push(path.to_string());
        }
    }
    if !manifest.link_check.iter().any(|l| l == HANDOUT_PAGE) {
        manifest.link_check.push(HANDOUT_PAGE.to_string());
    }
    manifest
}

/// The Markdown link targets on `text` with their 1-based line, `#anchor` removed. A link that is
/// only an anchor is skipped.
pub fn page_links(text: &str) -> Vec<(usize, String)> {
    // Same link form as the export check's `link_check`; the pattern is a literal, so it compiles.
    let Ok(re) = Regex::new(r"\]\(([^)\s#]+)(?:#[^)]*)?\)") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        for c in re.captures_iter(line) {
            if let Some(m) = c.get(1) {
                out.push((n + 1, m.as_str().to_string()));
            }
        }
    }
    out
}

/// `target`, a link on a page at the export root, as a `/`-separated path relative to the root;
/// `None` when it leaves the root, is absolute, holds a scheme or drive (`:`) or a `\`, or names
/// the root itself.
pub fn resolve(target: &str) -> Option<String> {
    if target.starts_with('/') || target.contains('\\') || target.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for p in target.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The handout's link hits for a start page `text` in an export holding `files`: a link that
/// leaves the root or names no file of the export (`handout_link`), and an intake page the page
/// does not link (`handout_intake`).
pub fn link_hits(text: &str, files: &BTreeSet<String>) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut linked = BTreeSet::new();
    for (line, target) in page_links(text) {
        let hit = |detail: String| Hit {
            path: HANDOUT_PAGE.to_string(),
            line,
            rule: "handout_link".to_string(),
            detail,
        };
        match resolve(&target) {
            None => hits.push(hit(format!(
                "`{target}` is not a relative path inside the snapshot"
            ))),
            Some(rel) if files.contains(&rel) => {
                linked.insert(rel);
            }
            Some(_) => hits.push(hit(format!("`{target}` names no file of the snapshot"))),
        }
    }
    for intake in INTAKE_PAGES {
        if !linked.contains(intake) {
            hits.push(Hit {
                path: HANDOUT_PAGE.to_string(),
                line: 0,
                rule: "handout_intake".to_string(),
                detail: format!("the start page does not link `{intake}`"),
            });
        }
    }
    hits
}

/// [`link_hits`] for the export at `root`; a missing start page is one `handout_link` hit.
pub fn handout_hits(root: &Path) -> Result<Vec<Hit>> {
    let Ok(text) = fs::read_to_string(root.join(HANDOUT_PAGE)) else {
        return Ok(vec![Hit {
            path: HANDOUT_PAGE.to_string(),
            line: 0,
            rule: "handout_link".to_string(),
            detail: "the snapshot has no start page".to_string(),
        }]);
    };
    let files: BTreeSet<String> = walk(root)?.into_iter().collect();
    Ok(link_hits(&text, &files))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::{Command, ExitCode};

    use super::*;
    use crate::public_export::{Args, parse_manifest, run};

    const AUTHOR: &str = "Regia Engine <dev@example.invalid>";

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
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
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// A committed repository holding `files` (path, text) and the workspace's own start page
    /// at [`HANDOUT_SOURCE`] unless `page` replaces it.
    fn source_repo(name: &str, files: &[(&str, &str)], page: Option<&str>) -> PathBuf {
        let repo = regia_test_utils::unique_temp_dir(name);
        git(&repo, &["init", "-q"]);
        let real = include_str!("../public-export/handout/ALPHA-HANDOUT.md");
        let page_rel = format!("{HANDOUT_SOURCE}/{HANDOUT_PAGE}");
        let page = page.unwrap_or(real);
        for (rel, text) in files.iter().copied().chain([(page_rel.as_str(), page)]) {
            let p = repo.join(rel);
            fs::create_dir_all(p.parent().expect("test fixture")).expect("test fixture");
            fs::write(p, text).expect("test fixture");
        }
        git(&repo, &["add", "-A", "-f"]);
        git(&repo, &["commit", "-q", "-m", "fixture"]);
        repo
    }

    /// Every file the real start page links, as a stub, plus the root `AGENTS.md` from an
    /// overlay (the private tree's own `AGENTS.md` is excluded, as in the real manifest).
    fn linked_files() -> Vec<(String, String)> {
        let real = include_str!("../public-export/handout/ALPHA-HANDOUT.md");
        let mut files: Vec<(String, String)> = page_links(real)
            .into_iter()
            .filter_map(|(_, t)| resolve(&t))
            .filter(|t| t != "AGENTS.md")
            .map(|t| (t.clone(), format!("# {t}\n")))
            .collect();
        files.push(("AGENTS.md".to_string(), "builder manual\n".to_string()));
        files.push(("overlay/AGENTS.md".to_string(), "user manual\n".to_string()));
        files.sort();
        files.dedup();
        files
    }

    const MANIFEST: &str = "exclude = [\"AGENTS.md\"]\n\n[[overlay]]\nfrom = \"overlay\"\n";

    /// `public-export --rev HEAD --out OUT --commit --author ... --handout` under `manifest`.
    fn run_handout(repo: &Path, out: &Path, manifest: &str) -> Result<ExitCode> {
        let m = repo.with_extension("manifest.toml");
        fs::write(&m, manifest).expect("test fixture");
        let args = Args {
            rev: Some("HEAD".to_string()),
            out: Some(out.to_path_buf()),
            manifest: Some(m.clone()),
            repo: Some(repo.to_path_buf()),
            commit: true,
            author: Some(AUTHOR.to_string()),
            handout: true,
            ..Default::default()
        };
        let r = run(repo, &args);
        let _ = fs::remove_file(&m);
        r
    }

    fn tree(out: &Path) -> BTreeSet<String> {
        git(out, &["ls-tree", "-r", "--name-only", "-z", "HEAD"])
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// The acceptance row: the handout tree is built by the snapshot tool as one parentless commit;
    /// its root holds the start page; both intake links on the page resolve to files of the
    /// committed tree, read back from git rather than from the export directory.
    #[test]
    fn handout_snapshot_links_both_intake_pages() {
        let files = linked_files();
        let refs: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        let repo = source_repo("alpha-handout-src", &refs, None);
        let out = regia_test_utils::unique_temp_dir("alpha-handout-out");
        let _ = fs::remove_dir_all(&out);
        let code = run_handout(&repo, &out, MANIFEST).expect("test fixture");
        assert_eq!(code, ExitCode::SUCCESS);

        assert_eq!(git(&out, &["rev-list", "--all", "--count"]).trim(), "1");
        assert_eq!(
            git(&out, &["cat-file", "-p", "HEAD"])
                .matches("\nparent ")
                .count(),
            0
        );
        let tree = tree(&out);
        assert!(tree.contains(HANDOUT_PAGE), "{tree:?}");
        assert!(
            tree.contains(&format!("{HANDOUT_SOURCE}/{HANDOUT_PAGE}")),
            "the page's source stays for the include_str! that reads it: {tree:?}"
        );
        assert_eq!(
            git(&out, &["cat-file", "blob", "HEAD:AGENTS.md"]).trim(),
            "user manual"
        );
        let page = git(&out, &["cat-file", "blob", &format!("HEAD:{HANDOUT_PAGE}")]);
        let linked: Vec<String> = page_links(&page)
            .into_iter()
            .map(|(line, t)| resolve(&t).unwrap_or_else(|| panic!("line {line}: `{t}` leaves the tree")))
            .collect();
        for intake in INTAKE_PAGES {
            assert!(linked.iter().any(|l| l == intake), "{intake}: {linked:?}");
            assert!(tree.contains(intake), "{intake} resolves inside the tree");
        }
        for l in &linked {
            assert!(tree.contains(l), "`{l}` resolves inside the tree");
        }
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    /// A handout whose intake page the manifest drops, whose page leaves the root, or whose page
    /// does not link an intake page is refused: the export stays without a `.git`.
    #[test]
    fn handout_refuses_broken_intake_links() {
        let files = linked_files();
        let real = include_str!("../public-export/handout/ALPHA-HANDOUT.md");
        let escaping = real.replace(
            "](book/agents/alpha-issue-intake.md)",
            "](../book/agents/alpha-issue-intake.md)",
        );
        let unlinked = real.replace(
            "[Alpha issue intake (agents)](book/agents/alpha-issue-intake.md)",
            "Alpha issue intake (agents)",
        );
        assert_ne!(escaping, real);
        assert_ne!(unlinked, real);
        let dropped = MANIFEST.replace(
            "exclude = [",
            "exclude = [\"book/user-guide/alpha-issue-intake.md\", ",
        );
        let cases: [(&str, Option<&str>, &str, &str); 3] = [
            ("dropped", None, dropped.as_str(), "handout_link"),
            ("escaping", Some(escaping.as_str()), MANIFEST, "handout_link"),
            ("unlinked", Some(unlinked.as_str()), MANIFEST, "handout_intake"),
        ];
        for (name, page, manifest, rule) in cases {
            let refs: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
            let repo = source_repo(&format!("alpha-handout-bad-{name}"), &refs, page);
            let out = regia_test_utils::unique_temp_dir(&format!("alpha-handout-bad-out-{name}"));
            let _ = fs::remove_dir_all(&out);
            let code = run_handout(&repo, &out, manifest).expect("test fixture");
            assert_eq!(code, ExitCode::FAILURE, "{name}");
            assert!(!out.join(".git").exists(), "{name}: no repository is made");
            let page = fs::read_to_string(out.join(HANDOUT_PAGE)).expect("test fixture");
            let files: BTreeSet<String> = walk(&out).expect("test fixture").into_iter().collect();
            let hits = link_hits(&page, &files);
            assert!(hits.iter().any(|h| h.rule == rule), "{name}: {hits:?}");
            let _ = fs::remove_dir_all(&repo);
            let _ = fs::remove_dir_all(&out);
        }
    }

    /// The plain export (no `--handout`) has no start page at its root.
    #[test]
    fn plain_export_leaves_the_handout_out() {
        let files = linked_files();
        let refs: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        let repo = source_repo("alpha-handout-plain-src", &refs, None);
        let out = regia_test_utils::unique_temp_dir("alpha-handout-plain-out");
        let _ = fs::remove_dir_all(&out);
        let m = parse_manifest(MANIFEST).expect("test fixture");
        crate::public_export::export(&repo, "HEAD", &out, &m).expect("test fixture");
        let files = walk(&out).expect("test fixture");
        assert!(!files.iter().any(|f| f == HANDOUT_PAGE), "{files:?}");
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn handout_manifest_adds_overlay_required_and_link_check_once() {
        let m = handout_manifest(handout_manifest(Manifest::default()));
        assert_eq!(m.overlay.len(), 2, "the overlay is pushed per call");
        let o = &m.overlay[0];
        assert_eq!(
            (o.from.as_str(), o.to.as_str(), o.keep_source),
            (HANDOUT_SOURCE, "", true)
        );
        assert_eq!(m.required, vec![HANDOUT_PAGE, INTAKE_PAGES[0], INTAKE_PAGES[1]]);
        assert_eq!(m.link_check, vec![HANDOUT_PAGE]);
    }

    #[test]
    fn links_resolve_inside_the_root_only() {
        assert_eq!(
            page_links("[a](b/c.md#x) [y](#top) [u](https://example.invalid/)\n[z](./d.md)"),
            vec![
                (1, "b/c.md".to_string()),
                (1, "https://example.invalid/".to_string()),
                (2, "./d.md".to_string())
            ]
        );
        assert_eq!(resolve("book/a.md").as_deref(), Some("book/a.md"));
        assert_eq!(resolve("./book/../LICENSE").as_deref(), Some("LICENSE"));
        for bad in [
            "../x.md",
            "book/../../x.md",
            "/etc/passwd",
            "C:/x",
            "a\\b",
            ".",
            "https://example.invalid/",
            "mailto:a",
        ] {
            assert_eq!(resolve(bad), None, "{bad}");
        }
        let files: BTreeSet<String> = INTAKE_PAGES.iter().map(|s| s.to_string()).collect();
        let ok = "[t](book/user-guide/alpha-issue-intake.md) [a](book/agents/alpha-issue-intake.md#s)";
        assert!(link_hits(ok, &files).is_empty());
        let rules: Vec<String> = link_hits(
            "[t](book/user-guide/alpha-issue-intake.md) [m](missing.md)",
            &files,
        )
        .into_iter()
        .map(|h| h.rule)
        .collect();
        assert_eq!(rules, vec!["handout_link", "handout_intake"]);
    }
}
