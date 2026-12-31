// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask check-mpl`: third-party MPL-2.0 code is a dependency from the registry, never source in this
//! repository (ADR-16920, `docs/03-workspace-and-dependencies.md` § 4f).
//!
//! `deny.toml` allows MPL-2.0, because the engine's own crates carry it and because a game may link an
//! unmodified MPL library. That list says nothing about files: `cargo deny` reads crate manifests, and
//! `cargo xtask spdx` gives every first-party file the same MPL-2.0 line a copied file would have. This check
//! covers the gap:
//!
//! - `mpl-notice`: a file carries the MPL's Exhibit A notice, the header upstream MPL projects put on their
//!   files. First-party files use the SPDX line alone, so the notice marks a copied file.
//! - `mpl-copyright`: a file whose SPDX line says MPL-2.0 names a copyright holder in its header. First-party
//!   files name none, and a ported file carries its upstream license's id.
//! - `vendored-mpl`: a package under `vendor/` with an MPL license. A vendored package is there to be patched.
//! - `patched-mpl`: a `[patch]` or `[replace]` row of the root `Cargo.toml` that names a reviewed MPL crate.
//! - `unreviewed-mpl`: an MPL crate in `THIRD_PARTY_NOTICES.md` (generated from the resolved graph) without a
//!   row in the review table of [`REVIEW`].
//! - `stale-review`: a review row for a crate that is no longer in the graph.
//!
//! There is no allowlist: a copied MPL file has no form in which it may stay.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;

use crate::partner_names::tree_files;

/// The document with the review table of third-party MPL crates.
pub const REVIEW: &str = "docs/03-workspace-and-dependencies.md";

/// The heading of the review table's section.
const REVIEW_HEADING: &str = "### 4f. MPL-2.0 dependencies";

/// The generated crate list.
const NOTICES: &str = "THIRD_PARTY_NOTICES.md";

/// Copies of the license text itself, whose last part quotes the notice.
const LICENSE_TEXTS: &[&str] = &["LICENSE", "crates/regia_cli/assets/LICENSE-MPL-2.0.txt"];

/// Lines from the top of a file that count as its header.
const HEADER_LINES: usize = 30;

/// The words of the Exhibit A notice, last half first: the search ignores punctuation and line breaks, so
/// the halves in reading order would match this file.
const NOTICE_END_THEN_START: [&str; 2] = [
    "of the mozilla public license",
    "source code form is subject to the terms",
];

/// A comment line that names a copyright holder.
static COPYRIGHT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?://|/\*|\*|#|;|--).*(?:\bcopyright\s*(?:\(c\)|©|\d{4})|©\s*\d{4}|spdx-filecopyrighttext:)")
        .expect("constant pattern")
});

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hit {
    /// Workspace-relative path.
    pub path: String,
    /// 1-based line.
    pub line: usize,
    /// The rule's name.
    pub rule: &'static str,
    /// The line, or the crate the finding is about.
    pub text: String,
}

impl std::fmt::Display for Hit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: [{}] {}", self.path, self.line, self.rule, self.text)
    }
}

/// The result of a scan.
#[derive(Debug, Default)]
pub struct Report {
    /// Text files read.
    pub files: usize,
    /// Third-party MPL crates in the notices.
    pub crates: usize,
    /// The findings, sorted.
    pub hits: Vec<Hit>,
}

/// The 1-based line where the Exhibit A notice starts. The words are compared without comment markers,
/// punctuation, case and line breaks, because every project wraps and decorates the header its own way.
fn notice_line(text: &str) -> Option<usize> {
    let words: Vec<(usize, String)> = text
        .lines()
        .enumerate()
        .flat_map(|(i, line)| {
            line.split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
                .map(move |w| (i + 1, w.to_ascii_lowercase()))
        })
        .collect();
    let notice: Vec<&str> = NOTICE_END_THEN_START
        .iter()
        .rev()
        .flat_map(|part| part.split(' '))
        .collect();
    words
        .windows(notice.len())
        .find(|window| window.iter().zip(&notice).all(|((_, word), want)| word == want))
        .map(|window| window[0].0)
}

/// Scan one source file outside `vendor/`.
fn scan_text(path: &str, text: &str, hits: &mut Vec<Hit>) {
    let line_text = |line: usize| text.lines().nth(line - 1).unwrap_or_default().trim().to_owned();
    // The word comparison is slow over a whole tree, and the notice cannot be there without this name.
    if !LICENSE_TEXTS.contains(&path)
        && text.to_ascii_lowercase().contains("mozilla")
        && let Some(line) = notice_line(text)
    {
        hits.push(Hit {
            path: path.to_owned(),
            line,
            rule: "mpl-notice",
            text: line_text(line),
        });
    }
    let tagged = text
        .lines()
        .take(HEADER_LINES)
        .any(|l| l.contains("SPDX-License-Identifier:") && l.contains("MPL-"));
    if tagged
        && let Some(i) = text
            .lines()
            .take(HEADER_LINES)
            .position(|l| COPYRIGHT.is_match(l))
    {
        hits.push(Hit {
            path: path.to_owned(),
            line: i + 1,
            rule: "mpl-copyright",
            text: line_text(i + 1),
        });
    }
}

/// The `license` of a vendored package's manifest, when it names the MPL.
fn vendored_mpl(manifest: &str) -> Result<Option<String>> {
    let table: toml::Table = toml::from_str(manifest)?;
    Ok(table
        .get("package")
        .and_then(|p| p.get("license"))
        .and_then(toml::Value::as_str)
        .filter(|license| license.contains("MPL"))
        .map(str::to_owned))
}

/// The crate names of a Markdown table's first column, with their 1-based lines. `keep` picks the rows.
fn table_names<'a>(
    lines: impl Iterator<Item = (usize, &'a str)>,
    keep: impl Fn(&[&str]) -> bool,
) -> Vec<(usize, String)> {
    lines
        .filter_map(|(line, text)| {
            let cells: Vec<&str> = text.trim().strip_prefix('|')?.split('|').map(str::trim).collect();
            let name = cells.first()?.trim_matches('`');
            (!name.is_empty() && !name.starts_with("---") && name != "Crate" && keep(&cells))
                .then(|| (line, name.to_owned()))
        })
        .collect()
}

/// The reviewed crates: the first column of the table under [`REVIEW_HEADING`].
fn reviewed(doc: &str) -> Vec<(usize, String)> {
    let section = doc
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l))
        .skip_while(|(_, l)| !l.starts_with(REVIEW_HEADING))
        .skip(1)
        .take_while(|(_, l)| !l.starts_with('#'));
    table_names(section, |_| true)
}

/// The third-party crates of the notices whose license names the MPL. `A OR MPL-2.0` is used under `A`.
fn mpl_crates(notices: &str) -> Vec<(usize, String)> {
    table_names(notices.lines().enumerate().map(|(i, l)| (i + 1, l)), |cells| {
        cells.len() >= 4 && cells[2].split(" OR ").all(|choice| choice.contains("MPL-"))
    })
}

/// Scan the tree at `root`.
pub fn scan(root: &Path) -> Result<Report> {
    let read = |rel: &str| -> Result<String> {
        std::fs::read_to_string(root.join(rel)).with_context(|| format!("reading {rel}"))
    };
    let mut report = Report::default();
    for rel in tree_files(root)? {
        let Ok(bytes) = std::fs::read(root.join(&rel)) else {
            // A tracked file deleted in the working tree.
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        report.files += 1;
        let parts: Vec<&str> = rel.split('/').collect();
        if let ["vendor", _, "Cargo.toml"] = parts[..]
            && let Some(license) = vendored_mpl(&text).with_context(|| format!("parsing {rel}"))?
        {
            report.hits.push(Hit {
                line: text
                    .lines()
                    .position(|l| l.starts_with("license"))
                    .map_or(1, |i| i + 1),
                path: rel.clone(),
                rule: "vendored-mpl",
                text: license,
            });
        }
        scan_text(&rel, &text, &mut report.hits);
    }

    let doc = read(REVIEW)?;
    let rows = reviewed(&doc);
    let known: BTreeSet<&str> = rows.iter().map(|(_, name)| name.as_str()).collect();
    let crates = mpl_crates(&read(NOTICES)?);
    let used: BTreeSet<&str> = crates.iter().map(|(_, name)| name.as_str()).collect();
    report.crates = used.len();
    for (line, name) in &crates {
        if !known.contains(name.as_str()) {
            report.hits.push(Hit {
                path: NOTICES.to_owned(),
                line: *line,
                rule: "unreviewed-mpl",
                text: name.clone(),
            });
        }
    }
    for (line, name) in &rows {
        if !used.contains(name.as_str()) {
            report.hits.push(Hit {
                path: REVIEW.to_owned(),
                line: *line,
                rule: "stale-review",
                text: name.clone(),
            });
        }
    }
    let manifest = read("Cargo.toml")?;
    for name in patched(&manifest)? {
        if used.contains(name.as_str()) {
            report.hits.push(Hit {
                path: "Cargo.toml".to_owned(),
                line: manifest
                    .lines()
                    .position(|l| l.starts_with(&name))
                    .map_or(1, |i| i + 1),
                rule: "patched-mpl",
                text: name,
            });
        }
    }
    report.hits.sort();
    Ok(report)
}

/// The crates a workspace manifest replaces with other source: the rows of `[patch.*]` and `[replace]`.
fn patched(manifest: &str) -> Result<Vec<String>> {
    let table: toml::Table = toml::from_str(manifest).context("parsing Cargo.toml")?;
    let mut names = Vec::new();
    let rows = |value: &toml::Value| -> Vec<String> {
        value
            .as_table()
            .into_iter()
            .flatten()
            // `[patch]` may rename (`package = "x"`); `[replace]` keys are `name:version`.
            .map(|(key, row)| {
                let name = row.get("package").and_then(toml::Value::as_str).unwrap_or(key);
                name.split(':').next().unwrap_or(name).to_owned()
            })
            .collect()
    };
    for source in table
        .get("patch")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
    {
        names.extend(rows(source.1));
    }
    if let Some(replace) = table.get("replace") {
        names.extend(rows(replace));
    }
    Ok(names)
}

/// Run the check: print every finding; exit 1 when there is one.
pub fn run(root: &Path) -> Result<ExitCode> {
    let report = scan(root)?;
    for hit in &report.hits {
        println!("{hit}");
    }
    let counts = format!("{} files, {} third-party MPL crates", report.files, report.crates);
    if report.hits.is_empty() {
        println!("check-mpl: ok ({counts})");
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "check-mpl: {} finding(s) ({counts}); remove copied MPL source and depend on the unmodified crate from the \
         registry, and give a new MPL crate a row in {REVIEW} § 4f",
        report.hits.len()
    );
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::unique_temp_dir;

    /// The Exhibit A header, joined here so that this file does not carry it.
    fn exhibit_a(comment: &str) -> String {
        format!(
            "{comment} This Source Code Form is subject to the terms of the {} Public\n\
             {comment} License, v. 2.0. If a copy of the MPL was not distributed with this\n\
             {comment} file, You can obtain one at https://example.invalid/MPL/2.0/.\n",
            "Mozilla"
        )
    }

    fn rules(path: &str, text: &str) -> Vec<(&'static str, usize)> {
        let mut hits = Vec::new();
        scan_text(path, text, &mut hits);
        hits.into_iter().map(|h| (h.rule, h.line)).collect()
    }

    /// A tree that passes: one first-party file, one reviewed MPL crate, one vendored MIT package.
    fn tree(name: &str) -> std::path::PathBuf {
        let dir = unique_temp_dir(name);
        for folder in ["docs", "crates/a/src", "vendor/b"] {
            std::fs::create_dir_all(dir.join(folder)).expect("folder");
        }
        let write = |rel: &str, text: &str| std::fs::write(dir.join(rel), text).expect("fixture file");
        write(
            "crates/a/src/lib.rs",
            "// SPDX-License-Identifier: MPL-2.0\n//! First-party code.\n",
        );
        write(
            "vendor/b/Cargo.toml",
            "[package]\nname = \"b\"\nlicense = \"MIT\"\n",
        );
        write("Cargo.toml", "[patch.crates-io]\nb = { path = \"vendor/b\" }\n");
        write(
            NOTICES,
            "| Crate | Version | Licence | Source |\n|---|---|---|---|\n\
             | weak | 1.0.0 | MPL-2.0 | https://example.invalid |\n\
             | either | 1.0.0 | MIT OR MPL-2.0 | https://example.invalid |\n",
        );
        write(
            REVIEW,
            &format!("{REVIEW_HEADING}\n\n| Crate | Use |\n|---|---|\n| weak | decoding |\n\n## 5. Next\n"),
        );
        dir
    }

    fn found(dir: &Path) -> Vec<&'static str> {
        scan(dir)
            .expect("scan")
            .hits
            .into_iter()
            .map(|h| h.rule)
            .collect()
    }

    #[test]
    fn a_copied_mpl_header_fails_the_check() {
        let dir = tree("mpl-notice");
        assert_eq!(run(&dir).expect("run"), ExitCode::SUCCESS, "{:?}", scan(&dir));
        std::fs::write(
            dir.join("crates/a/src/decoder.rs"),
            format!("// A decoder\n//\n{}\nfn decode() {{}}\n", exhibit_a("//")),
        )
        .expect("copied file");
        let report = scan(&dir).expect("scan");
        assert_eq!(report.hits.len(), 1, "{:?}", report.hits);
        assert_eq!(report.hits[0].path, "crates/a/src/decoder.rs");
        assert_eq!((report.hits[0].rule, report.hits[0].line), ("mpl-notice", 3));
        assert_eq!(run(&dir).expect("run"), ExitCode::FAILURE);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_notice_is_found_in_every_comment_style() {
        for comment in ["//", " *", "#", "--", ""] {
            assert_eq!(
                rules("tools/x", &exhibit_a(comment)),
                [("mpl-notice", 1)],
                "{comment:?}"
            );
        }
        // An SPDX line on top does not make the file first-party.
        let tagged = format!("// SPDX-License-Identifier: MPL-2.0\n{}", exhibit_a("//"));
        assert_eq!(rules("crates/a/src/x.rs", &tagged), [("mpl-notice", 2)]);
        // The license text quotes the notice; prose about the license does not.
        assert!(rules("LICENSE", &exhibit_a("")).is_empty());
        assert!(rules("docs/x.md", "The engine is under the Mozilla Public License 2.0.").is_empty());
    }

    #[test]
    fn an_mpl_file_with_a_copyright_holder_is_a_copy() {
        for holder in [
            "// Copyright (c) 2024 The Example Developers",
            "/* Copyright 2024 Example */",
            "// SPDX-FileCopyrightText: 2024 Example",
        ] {
            let text = format!("{holder}\n// SPDX-License-Identifier: MPL-2.0\nfn f() {{}}\n");
            assert_eq!(
                rules("crates/a/src/x.rs", &text),
                [("mpl-copyright", 1)],
                "{holder}"
            );
        }
        // A ported file has its upstream license's id, and code may use the word.
        assert!(
            rules(
                "a.rs",
                "// SPDX-License-Identifier: MIT\n// Copyright (c) 2024 Example\n"
            )
            .is_empty()
        );
        assert!(
            rules(
                "a.rs",
                "// SPDX-License-Identifier: MPL-2.0\nuse x::COPYRIGHT_HOLDER;\n"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_vendored_a_patched_and_an_unreviewed_mpl_crate_fail() {
        let dir = tree("mpl-crates");
        std::fs::write(
            dir.join("vendor/b/Cargo.toml"),
            "[package]\nname = \"b\"\nlicense = \"MPL-2.0\"\n",
        )
        .expect("manifest");
        assert_eq!(found(&dir), ["vendored-mpl"]);

        let dir = tree("mpl-patched");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[patch.crates-io]\nfork = { git = \"https://example.invalid\", package = \"weak\" }\n",
        )
        .expect("manifest");
        assert_eq!(found(&dir), ["patched-mpl"]);

        let dir = tree("mpl-review");
        std::fs::write(
            dir.join(REVIEW),
            format!("{REVIEW_HEADING}\n\n| Crate | Use |\n|---|---|\n| gone | old |\n"),
        )
        .expect("review");
        assert_eq!(found(&dir), ["unreviewed-mpl", "stale-review"]);
    }

    #[test]
    fn the_repository_passes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let report = scan(&root).expect("scan");
        assert!(report.files > 5000, "the scan read {} files", report.files);
        assert!(
            report.crates >= 3,
            "the notices list {} MPL crates",
            report.crates
        );
        assert!(report.hits.is_empty(), "{:#?}", report.hits);
    }
}
