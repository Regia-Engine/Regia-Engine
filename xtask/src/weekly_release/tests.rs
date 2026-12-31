// SPDX-License-Identifier: MPL-2.0
//! Tests of the weekly release contract: the rules on plain values, then the command on a small git repository.

use std::path::{Path, PathBuf};

use regia_test_utils::unique_temp_dir;

use super::*;
use crate::release_notes::{self, NoteInfo, Weekly, build_note, parse_fragment};

fn tag(tag: &str, commit: &str, version: &str) -> Released {
    Released {
        tag: tag.into(),
        commit: commit.into(),
        version: version.into(),
    }
}

/// Asserts that exactly one error is reported and that it contains `needle`.
#[track_caller]
fn one_error(errors: &[String], needle: &str) {
    assert!(
        errors.len() == 1 && errors[0].contains(needle),
        "{needle}: {errors:#?}"
    );
}

#[test]
fn a_snapshot_tag_is_a_padded_real_date() {
    for good in ["2026.12.24", "2028.02.29", "2027.01.07"] {
        assert!(SnapshotDate::parse(good).is_some(), "{good}");
    }
    for bad in [
        "2026.12.4",
        "2026-12-24",
        "v2026.12.24",
        "2026.13.01",
        "2026.00.10",
        "2026.04.31",
        "2027.02.29",
        "2100.02.29",
        "2026.12.24-rc1",
        "0000.01.01",
        "",
    ] {
        assert!(SnapshotDate::parse(bad).is_none(), "{bad}");
    }
}

#[test]
fn snapshot_tags_order_by_date_and_know_thursday() {
    let date = |t| SnapshotDate::parse(t).expect("date");
    assert!(date("2026.12.31") < date("2027.01.07"));
    for thursday in [
        "2026.12.24",
        "2026.12.31",
        "2027.01.07",
        "2027.02.04",
        "2028.03.02",
    ] {
        assert!(date(thursday).is_thursday(), "{thursday}");
    }
    for other in ["2026.12.23", "2027.01.10", "2028.02.29"] {
        assert!(!date(other).is_thursday(), "{other}");
    }
}

#[test]
fn a_new_version_after_the_last_release_passes() {
    let released = [tag("v0.9.1", "a", "0.9.1"), tag("v0.10.0-rc1", "b", "0.9.0")];
    assert_eq!(
        order_errors("2026.12.24", "0.9.2", "c", &released),
        Vec::<String>::new()
    );
}

#[test]
fn the_same_or_an_older_version_is_refused() {
    let released = [tag("v0.9.2", "a", "0.9.2"), tag("2026.12.24", "a", "0.9.2")];
    // The version tag of the same number names another commit, and the last snapshot has the version.
    let errors = order_errors("2026.12.31", "0.9.2", "b", &released);
    assert_eq!(errors.len(), 2, "{errors:#?}");
    assert!(errors[0].contains("names another commit") && errors[1].contains("does not sort after 0.9.2"));
    // Precedence is numeric: 0.9.2 is older than 0.9.10.
    one_error(
        &order_errors("2027.02.18", "0.9.2", "b", &[tag("v0.9.10", "a", "0.9.10")]),
        "does not sort after 0.9.10",
    );
}

/// Re-dating the released commit would give an app two snapshot tags that report one version.
#[test]
fn a_released_commit_under_a_second_date_is_refused() {
    let released = [tag("v0.9.2", "a", "0.9.2"), tag("2026.12.24", "a", "0.9.2")];
    one_error(
        &order_errors("2026.12.31", "0.9.2", "a", &released),
        "released as `2026.12.24`",
    );
}

#[test]
fn the_releases_own_tags_may_exist_on_its_commit_only() {
    let own = [tag("v0.9.2", "a", "0.9.2"), tag("2026.12.24", "a", "0.9.2")];
    assert_eq!(
        order_errors("2026.12.24", "0.9.2", "a", &own),
        Vec::<String>::new()
    );
    assert_eq!(order_errors("2026.12.24", "0.9.2", "b", &own).len(), 2);
}

#[test]
fn an_older_snapshot_date_is_refused() {
    one_error(
        &order_errors("2026.12.24", "0.9.4", "b", &[tag("2026.12.31", "a", "0.9.3")]),
        "older than the released `2026.12.31`",
    );
}

#[test]
fn suffixes_that_break_the_order_are_refused() {
    one_error(
        &order_errors("2026.12.24", "0.9.2+weekly", "b", &[]),
        "build metadata",
    );
    one_error(
        &order_errors("2026.12.24", "0.9.2-weekly", "b", &[]),
        "pre-release suffix",
    );
    one_error(
        &order_errors("2026.12.24", "0.9", "b", &[]),
        "not a semver version",
    );
    one_error(&order_errors("12-24", "0.9.2", "b", &[]), "not a snapshot tag");
    // The alpha line orders as semver does: after every 0.x release, before 1.0.0.
    let released = [
        tag("v0.9.8", "a", "0.9.8"),
        tag("v1.0.0-alpha.1", "b", "1.0.0-alpha.1"),
    ];
    assert_eq!(
        order_errors("2027.02.18", "1.0.0-alpha.2", "c", &released),
        Vec::<String>::new()
    );
    one_error(
        &order_errors("2027.02.18", "1.0.0-alpha", "c", &released),
        "does not sort after 1.0.0-alpha.1",
    );
}

#[test]
fn the_last_release_is_the_highest_version() {
    let released = [
        tag("v0.9.10", "a", "0.9.10"),
        tag("v0.9.9", "b", "0.9.9"),
        tag("v0.9.11", "c", "0.9.11"),
    ];
    let last = last_release("2027.02.18", "0.9.11", &released).expect("a release");
    assert_eq!(last.tag, "v0.9.10");
    // A weekly has only its date tag, and is a release like any other.
    let weeklies = [
        tag("2026.12.31", "c", "0.9.3"),
        tag("2026.12.24", "b", "0.9.2"),
        tag("v0.9.1", "a", "0.9.1"),
    ];
    let last = |of, version| last_release(of, version, &weeklies).map(|r| r.tag.as_str());
    assert_eq!(last("2027.01.07", "0.9.4"), Some("2026.12.31"));
    assert_eq!(last("2026.12.31", "0.9.3"), Some("2026.12.24"));
    assert!(last_release("2026.12.24", "0.9.2", &[]).is_none());
}

#[test]
fn format_changes_say_what_happened() {
    let table = |rows: &str| format_table(&format!("(formats: {{ {rows} }})")).expect("table");
    let old = table(
        r#""a": (version: 1, hash: "1"), "b": (version: 3, hash: "1"), "c": (version: 1, hash: "1"), "d": (version: 1, hash: "1")"#,
    );
    let new = table(
        r#""a": (version: 1, hash: "1"), "b": (version: 4, hash: "2"), "c": (version: 1, hash: "2"), "e": (version: 1, hash: "1")"#,
    );
    let texts: Vec<String> = format_changes(&old, &new).into_iter().map(|c| c.text).collect();
    assert_eq!(
        texts,
        [
            "- `b`: version 3 → 4.",
            "- `c`: shape changed, still version 1.",
            "- `d`: removed (was version 1).",
            "- `e`: new, version 1."
        ]
    );
}

#[test]
fn method_changes_name_the_rows_that_moved() {
    let old = method_rows(
        "# header\nuniversal: F1\n\nmethod: a.x\n  param: p number required\n  result: { a }\n\nmethod: a.gone\n  errors: none\n",
        "# header\ned.same()\ned.one(path: string)\n",
    );
    let new = method_rows(
        "# header\nuniversal: F1 F2\n\nmethod: a.x\n  param: p number required\n  param: q number optional\n  result: { a, b }\n\nmethod: a.new\n  errors: none\n",
        "# header\ned.same()\ned.one(path: string, strict?: boolean)\n",
    );
    let texts: Vec<String> = method_changes(&old, &new).into_iter().map(|c| c.text).collect();
    assert_eq!(
        texts,
        [
            "- New methods: `a.new`.",
            "- Removed methods: `a.gone`.",
            "- `a.x` changed: param q, result.",
            "- `ed.one` changed: param strict.",
            "- `universal error codes` changed: errors.",
        ]
    );
}

#[test]
fn a_tool_wire_source_counts_only_when_its_code_changes() {
    let was = Some("//! Old words.\npub const A: u32 = 1;\n");
    assert_eq!(
        tool_wire_change("t.rs", was, Some("//! New.\n\npub const A: u32 = 1;\n")),
        None
    );
    let change = tool_wire_change("t.rs", was, Some("pub const A: u32 = 2;\n")).expect("a change");
    assert!(change.text.contains(REVIEW_MARK), "{}", change.text);
}

/// Every source the evidence reads is in the tree; a moved file or a renamed constant fails here first.
#[test]
fn the_evidence_tables_match_the_tree() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let read =
        |path: &str| std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    for (label, path, name) in FORMAT_CONSTANTS.iter().chain(&WIRE_CONSTANTS) {
        assert!(
            constant_value(&read(path), name).is_some_and(|v| !v.is_empty()),
            "{label}"
        );
    }
    for path in TOOL_WIRE {
        assert!(!read(path).is_empty(), "{path}");
    }
    for path in THEME_SOURCES {
        assert!(root.join(path).exists(), "{path}");
    }
    assert!(
        !format_table(&read(FORMAT_TABLE))
            .expect("format table")
            .is_empty()
    );
    let rows = method_rows(&read(PROTOCOL_SNAPSHOT), &read(EDITOR_METHODS));
    assert!(rows.contains_key("agent.hello") && rows.contains_key("editor.tool_poll"));
    for name in REPORTING_CRATES {
        let manifest = read(&format!("crates/{name}/Cargo.toml"));
        assert!(inherits_version(&manifest).expect("manifest"), "{name}");
    }
}

fn change(text: &str, names: &[&str]) -> Change {
    Change {
        text: text.into(),
        names: names.iter().map(|n| (*n).to_owned()).collect(),
    }
}

fn evidence() -> Evidence {
    Evidence {
        theme: vec![change(
            "- `t.rs`:\n  - changed: `Tokens` (new `gap`)",
            &["t.rs", "Tokens"],
        )],
        formats: vec![change("- `shots`: version 4 → 5.", &["shots"])],
        wire: Vec::new(),
    }
}

/// The note the release notes tool builds, with its draft markers answered.
fn weekly_note(evidence: &Evidence, fragment: &str) -> String {
    let info = NoteInfo {
        from: "v0.9.1".into(),
        to: "HEAD".into(),
        tag: None,
        weekly: Some(Weekly {
            snapshot: "2026.12.24".into(),
            version: "0.9.2".into(),
            evidence: evidence.clone(),
        }),
    };
    let note = build_note(&[parse_fragment("lane", fragment)], &info);
    assert_eq!(note.errors, Vec::<String>::new());
    finish(&note.text)
}

/// What the lead does to a draft: removes the banner and answers each marker.
fn finish(draft: &str) -> String {
    draft
        .lines()
        .filter(|l| !l.starts_with('>') && !l.starts_with("<!-- SUMMARY:"))
        .map(|l| match l.find(REVIEW_MARK) {
            Some(at) => format!("{}nothing a tool sees.\n", &l[..at]),
            None => format!("{l}\n"),
        })
        .collect()
}

const FRAGMENT: &str =
    "# Lane\n\n## New\n\n- One.\n\n## Upgrade\n\n- No API change.\n\n## Known issues\n\n- None.\n";

#[test]
fn a_weekly_note_always_has_the_three_sections() {
    let note = weekly_note(&evidence(), FRAGMENT);
    // The note goes by its date.
    assert!(note.starts_with("# Regia Engine 2026.12.24 (draft)\n"), "{note}");
    for (kind, _) in &SECTIONS {
        assert!(note.contains(&format!("\n## {}\n", kind.title())), "{note}");
    }
    assert!(note.contains("- `shots`: version 4 → 5."));
    assert!(note.contains("No agent protocol or tool wire changes since `v0.9.1`."));
    assert!(note.contains("\n## Slipped\n"));
    assert_eq!(
        note_errors(&note, "2026.12.24", "v0.9.1", &evidence()),
        Vec::<String>::new()
    );
}

#[test]
fn fragment_items_join_the_fixed_sections() {
    let fragment = "# Lane\n\n## New\n\n- One.\n\n## Formats\n\n- `shots` gains a `lens` field.\n\n## Agent protocol and tool wire\n\n- No tool wire changes.\n\n## Upgrade\n\n- No API change.\n\n## Known issues\n\n- None.\n";
    let note = weekly_note(&evidence(), fragment);
    let formats = section_bodies(&note, "Formats");
    assert_eq!(formats.len(), 1, "{note}");
    assert!(formats[0].contains("version 4 → 5") && formats[0].contains("gains a `lens` field"));
    // The lane's "nothing" is folded into the section's own sentence.
    let wire = section_bodies(&note, "Agent protocol and tool wire");
    assert!(wire[0].contains("changes since `v0.9.1`") && !wire[0].contains("No tool wire changes"));
}

/// A note that is not a weekly's has none of the additions.
#[test]
fn an_ordinary_note_has_no_weekly_sections() {
    let note = build_note(&[parse_fragment("lane", FRAGMENT)], &NoteInfo::default()).text;
    assert!(!note.contains("## Formats") && !note.contains("Slipped") && !note.contains("Snapshot tag"));
}

#[test]
fn a_missing_repeated_or_empty_section_is_an_error() {
    let note = weekly_note(&Evidence::default(), FRAGMENT);
    let check = |note: &str| note_errors(note, "2026.12.24", "v0.9.1", &Evidence::default());
    assert_eq!(check(&note), Vec::<String>::new());
    for (kind, _) in &SECTIONS {
        let title = kind.title();
        let heading = format!("## {title}\n");
        one_error(
            &check(&note.replace(&heading, "## Something else\n")),
            &format!("no `## {title}` section"),
        );
        // A heading in a code fence is not a section.
        one_error(
            &check(&note.replace(&heading, &format!("```text\n{heading}```\n"))),
            &format!("no `## {title}` section"),
        );
        one_error(
            &check(&note.replace(&no_change(kind, "v0.9.1"), "<!-- none: lane -->")),
            &format!("`## {title}` is empty"),
        );
        one_error(
            &check(&format!("{note}\n{heading}\nAgain.\n")),
            &format!("2 `## {title}` sections"),
        );
    }
}

#[test]
fn a_change_the_note_does_not_name_is_an_error() {
    let note = weekly_note(&evidence(), FRAGMENT);
    let check = |note: &str| note_errors(note, "2026.12.24", "v0.9.1", &evidence());
    one_error(
        &check(&note.replace("- `shots`: version 4 → 5.", "- Shots changed.")),
        "does not name `shots`",
    );
    // A name in a comment is not in the note a reader sees.
    one_error(
        &check(&note.replace("- `shots`: version 4 → 5.", "- One. <!-- `shots` -->")),
        "does not name `shots`",
    );
    one_error(
        &check(&note.replace(
            "- `shots`: version 4 → 5.",
            "No format changes since `v0.9.1`.\n\n`shots`",
        )),
        "says nothing changed",
    );
}

#[test]
fn a_draft_is_not_a_final_note() {
    let note = weekly_note(&evidence(), FRAGMENT);
    let check = |note: &str| note_errors(note, "2026.12.24", "v0.9.1", &evidence());
    one_error(&check(&format!("{note}\n{REVIEW_MARK} x -->\n")), "draft marker");
    one_error(&check(&format!("{note}\n<!-- SUMMARY: x -->\n")), "draft marker");
    one_error(&check(&note.replace("`2026.12.24`", "soon")), "snapshot tag");
}

/// `sha256` of `abc`.
const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn the_linux_tarball_must_be_there_listed_and_match() {
    let dir = unique_temp_dir("release-contract-assets");
    let tarball = linux_tarball("2026.12.24");
    assert_eq!(tarball, "regia-2026.12.24-linux-x86_64.tar.gz");
    let sums = |text: &str| {
        std::fs::write(dir.join("SHA256SUMS"), text).expect("sums");
        asset_errors(&dir, "2026.12.24").expect("read assets")
    };
    let errors = asset_errors(&dir, "2026.12.24").expect("read assets");
    assert_eq!(errors.len(), 2, "{errors:#?}");

    std::fs::write(dir.join(&tarball), "abc").expect("tarball");
    assert_eq!(sums(&format!("{ABC}  {tarball}\n")), Vec::<String>::new());
    assert_eq!(sums(&format!("{ABC} *{tarball}\n")), Vec::<String>::new());
    one_error(&sums(""), "does not list regia-2026.12.24-linux");
    one_error(
        &sums(&format!("{}  {tarball}\n", "0".repeat(64))),
        "does not match",
    );
    one_error(
        &sums(&format!("{ABC}  {tarball}\n{ABC}  gone.zip\n")),
        "lists gone.zip",
    );
    one_error(
        &sums(&format!("{ABC}  {tarball}\n{ABC}  ../{tarball}\n")),
        "is not `<sha256>  <file name>`",
    );
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn a_program_must_report_the_version_and_the_tag_of_the_release() {
    let check = |program: &str, text: &str| reported_errors(program, text, "0.9.2", "2026.12.24");
    assert_eq!(check("regia", "regia 0.9.2 (2026.12.24)\n"), Vec::<String>::new());
    assert_eq!(
        check("regia-editor", "regia-editor 0.9.2 (2026.12.24, 0a1b2c3)\n"),
        Vec::<String>::new()
    );
    one_error(
        &check("regia", "regia 0.9.2 (2026.12.17)\n"),
        "`2026.12.17`, not `2026.12.24`",
    );
    one_error(
        &check("regia", "regia 0.9.2 (v0.9.2)\n"),
        "`v0.9.2`, not `2026.12.24`",
    );
    one_error(&check("regia", "regia 0.9.1 (2026.12.24)\n"), "not version 0.9.2");
    // The variable was not set: the message names it.
    one_error(&check("regia", "regia 0.9.2\n"), "REGIA_SNAPSHOT_TAG=2026.12.24");
    one_error(
        &check("regia-editor", "regia-editor 0.9.2 (0a1b2c3)\n"),
        "no release tag",
    );
}

/// Writes a Linux archive whose programs are shell scripts that print `text`, and its `SHA256SUMS`.
#[cfg(unix)]
fn package(dir: &Path, regia: &str, editor: &str) {
    use std::os::unix::fs::PermissionsExt;
    let folder = "regia-2026.12.24-linux-x86_64";
    let root = dir.join("stage").join(folder);
    std::fs::create_dir_all(&root).expect("stage");
    for (program, text) in [("regia", regia), ("regia-editor", editor)] {
        let file = root.join(program);
        std::fs::write(&file, format!("#!/bin/sh\necho '{program} {text}'\n")).expect("program");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("mode");
    }
    let tarball = dir.join(linux_tarball("2026.12.24"));
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&tarball)
        .arg("-C")
        .arg(dir.join("stage"))
        .arg(folder)
        .status()
        .expect("tar");
    assert!(status.success());
    let sum = regia_asset::provenance_import::file_sha256_hex(&tarball).expect("hash");
    std::fs::write(
        dir.join("SHA256SUMS"),
        format!("{sum}  {}\n", linux_tarball("2026.12.24")),
    )
    .expect("sums");
}

#[cfg(unix)]
#[test]
fn an_archive_whose_program_reports_another_tag_is_refused() {
    let dir = unique_temp_dir("release-contract-tag");
    let check = || packaged_tag_errors(&dir, "0.9.2", "2026.12.24").expect("read the archive");
    assert_eq!(
        check(),
        Vec::<String>::new(),
        "a missing archive is reported once"
    );

    let good = "0.9.2 (2026.12.24)";
    package(&dir, good, "0.9.2 (2026.12.24, 0a1b2c3)");
    assert_eq!(check(), Vec::<String>::new());
    assert_eq!(
        asset_errors(&dir, "2026.12.24").expect("assets"),
        Vec::<String>::new()
    );
    package(&dir, "0.9.2 (2026.12.17)", "0.9.2 (2026.12.24, 0a1b2c3)");
    one_error(&check(), "`regia` reports the tag `2026.12.17`");
    package(&dir, good, "0.9.2 (0a1b2c3)");
    one_error(&check(), "`regia-editor` reports no release tag");

    // A second folder with the same programs.
    package(&dir, good, "0.9.2 (2026.12.24, 0a1b2c3)");
    let tarball = dir.join(linux_tarball("2026.12.24"));
    let twice = dir.join("twice");
    std::fs::create_dir_all(twice.join("other")).expect("folder");
    let tar = |args: &[&str]| {
        let status = std::process::Command::new("tar")
            .args(args)
            .current_dir(&twice)
            .status()
            .expect("tar");
        assert!(status.success());
    };
    tar(&["-xzf", &tarball.to_string_lossy()]);
    std::fs::write(twice.join("other/regia"), "second").expect("program");
    tar(&["-czf", &tarball.to_string_lossy(), "."]);
    one_error(&check(), "has more than one `regia`");

    std::fs::write(dir.join(linux_tarball("2026.12.24")), "abc").expect("tarball");
    one_error(&check(), "cannot be read");
    std::fs::remove_dir_all(&dir).expect("clean up");
}

/// An editor without `--version` opens its window and stays: the check stops it and gives it no display.
#[cfg(unix)]
#[test]
fn a_program_that_does_not_exit_is_stopped() {
    use std::os::unix::fs::PermissionsExt;
    let dir = unique_temp_dir("release-contract-hang");
    std::fs::create_dir_all(&dir).expect("folder");
    let program = dir.join("regia-editor");
    let script = |text: &str| {
        let source = dir.join("source");
        std::fs::write(&source, format!("#!/bin/sh\n{text}\n")).expect("source");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).expect("mode");
        // `cp` writes the program: a file this process wrote can be busy while another test starts a process.
        let copied = Command::new("cp").arg("-p").args([&source, &program]).status();
        assert!(copied.expect("cp").success());
    };
    let run = |limit| version_text(&program, &dir, limit).map_err(|e| format!("{e:#}"));

    script("exec sleep 60");
    let error = run(Duration::from_millis(100)).expect_err("it never prints a version");
    assert!(error.contains("did not finish"), "{error}");
    script("echo \"$HOME|$DISPLAY$WAYLAND_DISPLAY$XDG_CONFIG_HOME|$1\"");
    assert_eq!(
        run(VERSION_LIMIT),
        Ok(format!("{}||--version\n", dir.display())),
        "no display and no folder of the user"
    );
    script("exit 3");
    assert!(run(VERSION_LIMIT).is_err_and(|e| e.contains('3')));
    std::fs::remove_dir_all(&dir).expect("clean up");
}

// ---------------------------------------------------------------------------------------------------------------
// The command on a repository
// ---------------------------------------------------------------------------------------------------------------

struct Repo(PathBuf);

impl Repo {
    /// A repository with every file the contract reads, released as `v0.9.1`.
    fn released() -> Self {
        let repo = Self(unique_temp_dir("release-contract-repo"));
        repo.git(&["init", "-q", "-b", "trunk"]);
        repo.version("0.9.1");
        for name in REPORTING_CRATES {
            repo.write(
                &format!("crates/{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion.workspace = true\n"),
            );
        }
        repo.write(FORMAT_TABLE, r#"(formats: { "shots": (version: 4, hash: "1") })"#);
        repo.write(PROTOCOL_SNAPSHOT, "method: agent.hello\n  result: { engine }\n");
        repo.write(EDITOR_METHODS, "agent.panel(action?: string)\n");
        for path in TOOL_WIRE {
            repo.write(path, "pub const LIMIT: u32 = 1;\n");
        }
        for (_, path, name) in FORMAT_CONSTANTS.iter().chain(&WIRE_CONSTANTS) {
            repo.write(path, &format!("pub const {name}: &str = \"1\";\n"));
        }
        repo.write(
            "crates/regia_ui/src/theme.rs",
            "pub struct Tokens { pub gap: f32 }\nstruct Hidden;\n",
        );
        repo.commit("0.9.1");
        repo.git(&["tag", "v0.9.1"]);
        repo.git(&["tag", "green-1"]);
        repo
    }

    fn write(&self, path: &str, text: &str) {
        let file = self.0.join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("folder");
        std::fs::write(file, text).expect("write");
    }

    fn version(&self, version: &str) {
        self.write(
            "Cargo.toml",
            &format!("[workspace.package]\nversion = \"{version}\"\n"),
        );
    }

    fn git(&self, args: &[&str]) {
        git(&self.0, args).expect("git");
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            message,
        ]);
    }

    fn check(&self, tag: &str) -> Report {
        check(&self.0, &args(tag)).expect("check")
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn args(tag: &str) -> Args {
    Args {
        tag: tag.into(),
        rev: "HEAD".into(),
        from: None,
        notes: None,
        assets: None,
        version_only: false,
    }
}

#[test]
fn a_weekly_passes_from_draft_to_checked_note() {
    let repo = Repo::released();
    repo.version("0.9.2");
    repo.write(
        "crates/regia_ui/src/theme.rs",
        "pub struct Tokens { pub gap: f32, pub ring: f32 }\npub enum Tone { A }\nstruct Hidden(u8);\n",
    );
    repo.write(FORMAT_TABLE, r#"(formats: { "shots": (version: 5, hash: "2") })"#);
    repo.write(
        PROTOCOL_SNAPSHOT,
        "method: agent.hello\n  result: { engine, build }\n",
    );
    repo.write(TOOL_WIRE[0], "pub const LIMIT: u32 = 2;\n");
    let fragment = "docs/releases/unreleased/lane.md";
    repo.write(fragment, FRAGMENT);
    repo.commit("0.9.2");

    let evidence = Evidence::collect(&repo.0, "v0.9.1", "HEAD").expect("evidence");
    assert_eq!(
        evidence.theme,
        [change(
            "- `crates/regia_ui/src/theme.rs`:\n  - new: `Tone`\n  - changed: `Tokens` (new `ring`)",
            &["crates/regia_ui/src/theme.rs", "Tone", "Tokens"],
        )]
    );
    assert_eq!(
        evidence.formats,
        [change("- `shots`: version 4 → 5.", &["shots"])]
    );
    assert_eq!(evidence.wire.len(), 2, "{:#?}", evidence.wire);

    one_error(&repo.check("2026.12.24").errors, "no release note at");
    let note = "docs/releases/2026.12.24.md";
    let draft = release_notes::Args {
        from: Some("v0.9.1".into()),
        to: Some("HEAD".into()),
        tag: None,
        snapshot: Some("2026.12.24".into()),
        out: Some(repo.0.join(note)),
        include_modified: false,
        check: false,
        write_baseline: false,
        no_snapshot_rule: false,
        archive: true,
    };
    let _ = release_notes::run(&repo.0, &draft).expect("draft and archive");
    // The date also names the folder that keeps the used fragments.
    assert!(!repo.0.join(fragment).exists());
    assert!(
        repo.0
            .join("docs/releases/fragments/2026.12.24/lane.md")
            .is_file()
    );
    assert!(!repo.check("2026.12.24").errors.is_empty(), "a draft is refused");
    let text = std::fs::read_to_string(repo.0.join(note)).expect("draft");
    repo.write(note, &finish(&text));
    let report = repo.check("2026.12.24");
    assert_eq!(report.errors, Vec::<String>::new());
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("release files not checked"))
    );

    // A note that states no version, or another one, is refused.
    let text = std::fs::read_to_string(repo.0.join(note)).expect("note");
    for other in ["", "Engine version: `0.9.1`."] {
        repo.write(note, &text.replace("Engine version: `0.9.2`.", other));
        one_error(
            &repo.check("2026.12.24").errors,
            "add the line \"Engine version: `0.9.2`.\"",
        );
    }
    repo.write(note, &text);

    // Without the wire section the release is refused.
    let text = std::fs::read_to_string(repo.0.join(note)).expect("note");
    repo.write(note, &text.replace("## Agent protocol and tool wire", "## Other"));
    one_error(
        &repo.check("2026.12.24").errors,
        "no `## Agent protocol and tool wire` section",
    );
}

/// The command itself runs the tag check, not only the function.
#[cfg(unix)]
#[test]
fn the_command_refuses_an_archive_with_another_tag() {
    let repo = Repo::released();
    repo.version("0.9.2");
    repo.commit("0.9.2");
    let dir = unique_temp_dir("release-contract-command");
    package(&dir, "0.9.2 (2026.12.17)", "0.9.2 (2026.12.24, 0a1b2c3)");
    let with_assets = Args {
        assets: Some(dir.clone()),
        ..args("2026.12.24")
    };
    let errors = check(&repo.0, &with_assets).expect("check").errors;
    assert!(
        errors
            .iter()
            .any(|e| e.contains("`regia` reports the tag `2026.12.17`, not `2026.12.24`")),
        "{errors:#?}"
    );
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[test]
fn the_next_weekly_must_raise_the_version() {
    let repo = Repo::released();
    repo.version("0.9.2");
    repo.commit("0.9.2");
    repo.git(&["tag", "2026.12.24"]);
    repo.write("later.txt", "x");
    repo.commit("later");
    let only = Args {
        version_only: true,
        ..args("2026.12.31")
    };
    // The snapshot tag's version is read from the manifest at the tag, not from a `v` tag.
    one_error(
        &check(&repo.0, &only).expect("check").errors,
        "does not sort after 0.9.2, released as `2026.12.24`",
    );
    repo.version("0.9.3");
    repo.commit("0.9.3");
    assert_eq!(check(&repo.0, &only).expect("check").errors, Vec::<String>::new());
}

#[test]
fn a_crate_with_its_own_version_is_refused() {
    let repo = Repo::released();
    repo.version("0.9.2");
    repo.write(
        "crates/regia_agent/Cargo.toml",
        "[package]\nname = \"regia_agent\"\nversion = \"0.9.1\"\n",
    );
    repo.commit("0.9.2");
    let only = Args {
        version_only: true,
        ..args("2026.12.24")
    };
    one_error(
        &check(&repo.0, &only).expect("check").errors,
        "crates/regia_agent/Cargo.toml",
    );
}

/// The theme bullet for a source file that went from `old` to `new`, without its first line.
fn theme_change(old: &str, new: &str) -> Option<String> {
    let dir = unique_temp_dir("weekly-theme");
    let file = dir.join("lib.rs");
    let scan = |text: &str| {
        std::fs::write(&file, text).expect("write");
        scan::scan_crate(&file).expect("scan")
    };
    let (old, new) = (scan(old), scan(new));
    let _ = std::fs::remove_dir_all(&dir);
    let change = theme_file_change("t.rs", &old, &new)?;
    let (first, rest) = change.text.split_once('\n').expect("a bullet with details");
    assert_eq!(first, "- `t.rs`:");
    Some(rest.to_owned())
}

#[test]
fn a_changed_theme_type_names_its_fields_and_variants() {
    // Commas inside a type do not split a field, and `->` closes no bracket.
    assert_eq!(
        theme_change(
            "pub struct T { pub map: BTreeMap<u8, (u8, u8)>, pub f: fn(u8, u8) -> u8, pub gone: u8 }",
            "pub struct T { pub map: BTreeMap<u8, (u8, u16)>, pub f: fn(u8, u8) -> u8, pub ring: [u8; 2] }",
        )
        .as_deref(),
        Some("  - changed: `T` (removed `gone`, changed `map`, new `ring`)")
    );
    assert_eq!(
        theme_change(
            "pub enum Tone { Light, Dark { dim: u8, warm: u8 } }",
            "pub enum Tone { Light, Dark { dim: u8 }, Paper(u8, u8) }",
        )
        .as_deref(),
        Some("  - changed: `Tone` (changed `Dark`, new `Paper`)")
    );
}

#[test]
fn a_theme_type_that_becomes_non_exhaustive_keeps_its_fields() {
    assert_eq!(
        theme_change(
            "pub struct T { pub gap: f32, pub ring: f32 }",
            "#[non_exhaustive] pub struct T { pub gap: f32, pub ring: f32, pub edge: f32 }",
        )
        .as_deref(),
        Some("  - changed: `T` (new `edge`)")
    );
}

#[test]
fn a_deprecated_theme_item_is_a_change() {
    assert_eq!(
        theme_change(
            "pub fn a() {} pub struct T { pub gap: f32 }",
            "#[deprecated] pub fn a() {} #[non_exhaustive] pub struct T { #[deprecated] pub gap: f32 }",
        )
        .as_deref(),
        Some("  - changed: `T` (`gap` now deprecated)\n  - changed: `a` (now deprecated)")
    );
}

#[test]
fn an_unchanged_theme_source_gives_no_change() {
    let source = "/// Doc.\npub struct T { pub gap: f32 }\nfn private() {}";
    assert_eq!(theme_change(source, "pub struct T { pub gap: f32 }"), None);
}
