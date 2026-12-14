// SPDX-License-Identifier: MPL-2.0
//! No live page calls macOS testing-only or iOS a test target (ADR-8821, ADR-10926; ADR-12077, ADR-12123).
//!
//! macOS has shipped on Apple Silicon since v0.8.0 (ADR-8821, which supersedes ADR-009's deferral and ADR-264's
//! testing-only status) and iOS is a supported game platform (ADR-10926). ADR-12077 found the superseded wording
//! in eleven book pages beside the three ADR-11913 had fixed, in the README, the vision document and `docs/06`:
//! a page that states the old scope is wrong wherever a reader meets it. A line that names the current ADR
//! (`ADR-8821`, `ADR-10926`) or says `supersed` describes the history ("testing only until ADR-8821") and is
//! not a claim.
//!
//! The check reads the hand-written pages under `book/` (not the pages `cargo xtask manual` generates) and the
//! root-level pages that state the current scope. Dated records keep the wording of their time and are not read:
//! `docs/decisions.md`, `docs/progress.md`, the release notes, the per-spec platform sections (a spec-wide pass
//! is its own lane, ADR-12077 Consequences) and the dated sections of the plan documents.
//! [`STILL_STALE`] lists the pages that carry the wording on purpose today; each must still exist and still
//! carry it, so the list can only shrink.

use std::path::{Path, PathBuf};

/// The pages that still carry the superseded wording on purpose, each with the reason it stays. Remove a row
/// when its page is fixed; the test fails on a row whose page is clean or gone. `book/user-guide/
/// editor-launcher.md` left the list when its `## macOS (testing only)` heading became `## macOS` (the
/// generated index pages link the heading's anchor and are regenerated with `cargo xtask manual`).
const STILL_STALE: [(&str, &str); 0] = [];

/// The root-level pages that state the current scope. The plan documents (`docs/versions.md`,
/// `docs/05-milestones.md`, `docs/master-plan.md`) have dated sections that keep the wording of their time
/// and are not read. `docs/perf-budgets.md` is read for its device table (`xtask/tests/budget_matrix.rs`
/// checks that table's shape, not its words).
const ROOT_PAGES: [&str; 7] = [
    "AGENTS.md",
    "CONTRIBUTING.md",
    "README.md",
    "docs/00-vision.md",
    "docs/06-testing-and-ci.md",
    "docs/perf-budgets.md",
    "docs/showcase-plan.md",
];

/// The words that may stand between `iOS` and what a claim says about it (`iOS is a test target`,
/// `iOS remains a test target`). A noun in between (`runs on an iOS device only (test target, spec 140)`, a
/// `docs/06` § 14 cell) makes it a statement about something else.
const LINK_WORDS: [&str; 13] = [
    "is", "a", "an", "the", "only", "remains", "stays", "still", "today", "also", "now", "yet", "and",
];

/// The most characters between a word and its phrase.
const MAX_GAP: usize = 40;

/// What a stale line claims about a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// macOS is testing-only or deferred for release.
    MacOSTestingOnly,
    /// iOS is a test target, parked, or not a shipping platform.
    IOSTestTarget,
}

impl Claim {
    /// The claim in words, for the failure message.
    fn text(self) -> &'static str {
        match self {
            Self::MacOSTestingOnly => {
                "macOS is called testing-only or deferred for release (it ships since v0.8.0, ADR-8821)"
            }
            Self::IOSTestTarget => {
                "iOS is called a test target, parked or not a shipping platform (it is a supported game \
                 platform, ADR-10926)"
            }
        }
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

/// The byte offsets of `word` in `text` (both lowercase) where it stands as a whole word: not inside
/// `studios` or `macosx`.
fn word_offsets<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(word)
        .filter(move |&(at, _)| {
            let joins = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
            !joins(text[..at].chars().next_back()) && !joins(text[at + word.len()..].chars().next())
        })
        .map(|(at, _)| at)
}

/// Whether `text` (lowercase) has `word` as a whole word.
fn has_word(text: &str, word: &str) -> bool {
    word_offsets(text, word).next().is_some()
}

/// Whether `text` (lowercase) says `phrase` about `word`: after a whole-word `word`, within [`MAX_GAP`]
/// characters and before the clause ends (`.`, `|` or `;`), `phrase` follows, and only [`LINK_WORDS`] stand
/// between them.
fn says(text: &str, word: &str, phrase: &str) -> bool {
    word_offsets(text, word).any(|at| {
        let rest = &text[at + word.len()..];
        let end = rest
            .char_indices()
            .find(|(_, c)| matches!(c, '.' | '|' | ';'))
            .map_or(rest.len(), |(i, _)| i);
        let rest = &rest[..end];
        let Some(gap) = rest.find(phrase) else {
            return false;
        };
        gap <= MAX_GAP
            && rest[..gap]
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|t| !t.is_empty())
                .all(|t| LINK_WORDS.contains(&t))
    })
}

/// Whether one clause of `text` (lowercase; clauses end at `.`, `|` or `;`) has both `a` and `b` as whole
/// words.
fn clause_has(text: &str, a: &str, b: &str) -> bool {
    text.split(['.', '|', ';'])
        .any(|clause| has_word(clause, a) && has_word(clause, b))
}

/// The superseded claim a line makes, if any. A line that names the current ADR or says `supersed` is history.
fn claim(line: &str) -> Option<Claim> {
    let low = line.to_lowercase();
    let history = low.contains("supersed");
    if has_word(&low, "macos")
        && !history
        && !low.contains("adr-8821")
        && ["testing only", "testing-only", "release deferred"]
            .into_iter()
            .any(|p| low.contains(p))
    {
        return Some(Claim::MacOSTestingOnly);
    }
    // A clause that names macOS and calls it deferred (`` `app` (macOS) is reserved and deferred ``).
    if !history && !low.contains("adr-8821") && clause_has(&low, "macos", "deferred") {
        return Some(Claim::MacOSTestingOnly);
    }
    if has_word(&low, "ios")
        && !history
        && !low.contains("adr-10926")
        && [
            "test target",
            "stays parked",
            "is parked",
            "remains parked",
            "not a shipping platform",
        ]
        .into_iter()
        .any(|p| says(&low, "ios", p))
    {
        return Some(Claim::IOSTestTarget);
    }
    None
}

/// The stale lines of a page: `(line number, claim, the line)`.
fn stale_lines(page: &str) -> Vec<(usize, Claim, String)> {
    page.lines()
        .enumerate()
        .filter_map(|(n, line)| Some((n + 1, claim(line)?, line.trim().to_owned())))
        .collect()
}

/// Every `.md` file under `dir`, in path order, except the pages `cargo xtask manual` generates. Their names
/// in `xtask::manual::GENERATED_PAGES` are relative to `book`, the root of the walk, so a generated page in a
/// subdirectory (`reference/index.md`) is matched from there, not from the directory it lies in. Page paths
/// are compared with `/` separators on every platform: the Windows CI job runs this crate's tests.
fn markdown_pages(book: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            markdown_pages(book, &path, out)?;
        } else if path.extension().is_some_and(|e| e == "md") {
            let generated = path
                .strip_prefix(book)
                .is_ok_and(|rel| xtask::manual::GENERATED_PAGES.contains(&relative(rel).as_str()));
            if !generated {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// A relative path with `/` separators (a `\` from a Windows checkout would not match the page names of
/// `xtask::manual::GENERATED_PAGES` or [`STILL_STALE`]).
fn relative(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The pages the check reads, as paths relative to the repository root, in path order: the hand-written book
/// pages, then [`ROOT_PAGES`].
fn live_pages(root: &Path) -> Vec<String> {
    let book = root.join("book");
    let mut pages_in_book = Vec::new();
    markdown_pages(&book, &book, &mut pages_in_book).expect("read book/");
    let mut pages: Vec<String> = pages_in_book
        .iter()
        .filter_map(|p| p.strip_prefix(root).ok())
        .map(relative)
        .collect();
    pages.extend(ROOT_PAGES.iter().map(|s| (*s).to_owned()));
    pages
}

/// `path:line: claim: the line` for every stale line of a page that is not in [`STILL_STALE`].
fn findings(root: &Path, pages: &[String]) -> Vec<String> {
    let listed: Vec<&str> = STILL_STALE.iter().map(|(path, _)| *path).collect();
    pages
        .iter()
        .filter(|page| !listed.contains(&page.as_str()))
        .flat_map(|page| {
            let text = std::fs::read_to_string(root.join(page)).expect("read a live page");
            stale_lines(&text)
                .into_iter()
                .map(|(n, claim, line)| format!("{page}:{n}: {}: {line}", claim.text()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// No live page states the superseded scope. This is the test form of what ADR-12077 fixed: before it,
/// `README.md`, `docs/00-vision.md`, `docs/showcase-plan.md` and eleven book pages failed it.
#[test]
fn no_live_page_states_the_superseded_scope() {
    let root = repo_root();
    let pages = live_pages(&root);
    assert!(
        pages.iter().any(|p| p == "book/introduction.md") && pages.iter().any(|p| p == "README.md"),
        "the check did not find the book and the root pages under {}; it read the wrong directory",
        root.display()
    );
    let found = findings(&root, &pages);
    assert!(
        found.is_empty(),
        "these lines state the scope ADR-8821 and ADR-10926 superseded (name the current ADR, or add the page \
         to STILL_STALE with its reason): {found:?}"
    );
}

/// The lines ADR-12077 replaced are claims; a line that names the current ADR or the supersession is not.
#[test]
fn the_lines_adr_12077_replaced_are_claims_and_history_is_not() {
    let stale = [
        (
            "**Linux, Windows and Android** (Steam on desktop; macOS is built and tested on the owner's Mac \
             only, ADR-264; release deferred, ADR-009).",
            Claim::MacOSTestingOnly,
        ),
        (
            "projects invalidates cached results. macOS checks are for testing only.",
            Claim::MacOSTestingOnly,
        ),
        (
            "[Windows](windows.md), [macOS (testing only)](macos.md), and [Android](android.md) are separate \
             targets.",
            Claim::MacOSTestingOnly,
        ),
        (
            "macOS is testing-only and is not a package target ([macOS](macos.md)).",
            Claim::MacOSTestingOnly,
        ),
        (
            "| macOS (Apple Silicon + x86_64) | later | later | Metal | macOS 12 | **deferred** for release \
             (ADR-009); built and tested on the owner's Mac, testing only (ADR-264); v0.4.0 |",
            Claim::MacOSTestingOnly,
        ),
        (
            "macOS only if the maintainers want it (testing-only today).",
            Claim::MacOSTestingOnly,
        ),
        (
            "| macOS | builds and tests on Metal, testing only: no release build | not verified | Metal |",
            Claim::MacOSTestingOnly,
        ),
        (
            "| `--format apk\\|aab\\|dir\\|tar\\|zip` | `tar` (Linux), `zip` (Windows), `apk` (Android) | Output \
             format; `dir` is a plain directory for inspection. `app` (macOS) is reserved and deferred |",
            Claim::MacOSTestingOnly,
        ),
        (
            "iOS is a test target only; nothing here is in a shipping build.",
            Claim::IOSTestTarget,
        ),
        (
            "iOS is a test target, not a shipping platform (spec 140, ADR-10443, ADR-10753).",
            Claim::IOSTestTarget,
        ),
        (
            "iOS is a test target. Shipping iOS stays parked.",
            Claim::IOSTestTarget,
        ),
        (
            "iOS is still a test target today; iOS remains a test target.",
            Claim::IOSTestTarget,
        ),
    ];
    for (line, expected) in stale {
        assert_eq!(claim(line), Some(expected), "not reported: {line}");
    }
    let history = [
        "macOS ships on Apple Silicon since v0.8.0, ADR-8821; iOS is a supported game platform, ADR-10926.",
        "Metal is a shipping backend (ADR-8821, which supersedes the ADR-009 and ADR-264 testing-only status).",
        "iOS is a supported game platform (spec 140, ADR-10926; the Simulator bring-up is ADR-10443).",
        "macOS is compiled and tested on the Mac (ADR-8821) and is not a dedicated-server package target.",
        "macOS: `dmg` or `app` (the ad-hoc signed `.app` bundle alone, ADR-8827); iOS: `app` or `ipa`.",
        "Windows packaging is deferred to a later release; macOS ships the `.dmg`.",
        "The Deck and the studios ship on iOS and Android.",
        "## Linux",
        "",
    ];
    for line in history {
        assert_eq!(claim(line), None, "reported as a claim: {line}");
    }
}

/// A test target in the Cargo sense, and an iOS device as the target of a test, are not claims about the
/// platform: `docs/06` § 14 says `none: runs on an iOS device only (test target, spec 140)` in the cells
/// `xtask/tests/unsafe_policy.rs` reads, and the agent guide says `Running a test target: agent.run_tests`.
/// An App Store submission that stays parked is a store matter, not the platform's scope.
#[test]
fn a_test_target_in_its_cargo_or_device_sense_is_not_a_claim() {
    let fine = [
        "| regia_platform | `src/platform/ios.rs` | 20 | iOS seam (ADR-10443): `sysctlbyname` | no (FFI: \
         UIKit) | none: runs on an iOS device only (test target, spec 140); `the_range` tests the range beside \
         them |",
        "| regia_render | `src/platform/ios.rs` | 5 | `MTLDevice.currentAllocatedSize` | no | none: runs on an \
         iOS device only (test target, spec 140) |",
        "## Running a test target: `agent.run_tests`",
        "iOS and Android share a path; XR stays parked.",
        "the iOS release stays parked (App Store and TestFlight are owner-gated)",
        "macOS's Metal backend is the Mac pass; unit tests run there too.",
    ];
    for line in fine {
        assert_eq!(claim(line), None, "reported as a claim: {line}");
    }
    assert_eq!(
        stale_lines("a\n## macOS (testing only)\nb\n"),
        vec![(2, Claim::MacOSTestingOnly, "## macOS (testing only)".to_owned())]
    );
    assert!(stale_lines("").is_empty());
}

/// The `mac-m5` device row of `docs/perf-budgets.md`: the cell before this pass's fix is a claim, the cell
/// after it names ADR-8821 and is not (`xtask::budget_matrix` reads only that table's id and Farm cells, so
/// the words of the "Stands for" cell are free to change).
#[test]
fn the_budget_matrix_device_row_is_a_claim_and_its_fix_is_not() {
    let row = |stands_for: &str| {
        format!(
            "| `mac-m5` | MacBook Air M5, 32 GB, macOS 26.6 | `ssh mac-host` (`~/regia-pass`, `caffeinate -s \
             -w <pid>`) | {stands_for} | yes |"
        )
    };
    let before = row("macOS, testing only (ADR-264); informational");
    let after = row("macOS, a shipping platform (ADR-8821); informational");
    assert_eq!(
        claim(&before),
        Some(Claim::MacOSTestingOnly),
        "not reported: {before}"
    );
    assert_eq!(claim(&after), None, "reported as a claim: {after}");
}

/// Every page of [`STILL_STALE`] exists and still carries the wording, so a fixed page leaves the list.
#[test]
fn every_listed_page_still_carries_the_wording() {
    let root = repo_root();
    for (path, reason) in STILL_STALE {
        let text = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|e| panic!("{path} is listed in STILL_STALE ({reason}) but cannot be read: {e}"));
        assert!(
            !stale_lines(&text).is_empty(),
            "{path} no longer states the superseded scope; remove it from STILL_STALE"
        );
    }
}

/// The generated pages are not read (they repeat the book until `cargo xtask manual` runs), and every other
/// `.md` file under `book/` is.
#[test]
fn generated_pages_are_not_read() {
    let root = repo_root();
    let pages = live_pages(&root);
    for page in xtask::manual::GENERATED_PAGES {
        let path = format!("book/{page}");
        assert!(!pages.contains(&path), "{path} is generated and must not be read");
    }
    assert!(pages.contains(&"book/introduction.md".to_owned()));
    assert!(pages.contains(&"book/user-guide/editor-launcher.md".to_owned()));
    assert!(pages.ends_with(&["docs/showcase-plan.md".to_owned()]));
    let mut reference = Vec::new();
    markdown_pages(&root.join("book"), &root.join("book/reference"), &mut reference)
        .expect("read book/reference");
    // A walk started in a subdirectory still names generated pages from the book root.
    assert!(
        reference
            .iter()
            .all(|p| !p.ends_with("formats.md") && !p.ends_with("index.md"))
    );
    assert!(reference.iter().any(|p| p.ends_with("cli.md")));
}
