// SPDX-License-Identifier: MPL-2.0
//! Verifies that ADR-10228's Context cites live repository commits rather than
//! unresolved object IDs, uses the first cliff-shells commit in its merge-base
//! claim, keeps the joins base only in the joins-base clause (ADR-10697,
//! ADR-13925), and keeps comments in this file free of branch or process names.

use std::path::Path;

fn decisions_text() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/decisions.md");
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn adr_section<'a>(decisions: &'a str, heading: &str) -> &'a str {
    let start = decisions
        .find(heading)
        .unwrap_or_else(|| panic!("{heading} missing"));
    let rest = &decisions[start..];
    let end = rest[1..].find("\n## ADR-").map_or(rest.len(), |i| i + 1);
    &rest[..end]
}

#[test]
fn adr10228_cites_commits_that_resolve() {
    let decisions = decisions_text();
    let adr = adr_section(&decisions, "## ADR-10228:");

    let dead = [
        ("ddc048fbf", "cliff-shells tip is 3564babee"),
        ("f83e51415", "joins-land tip is 4716bea20"),
        ("a665bb1a8", "gi-export tip is 298b1cb87"),
        (
            "5313d416e",
            "the first cliff-shells commit is 6411801033 (8d56d89e4 is the joins base)",
        ),
        ("4cf3c2caa", "integ-v07a tip is 07fe7e6e76"),
        (
            "4ca8fba31",
            "joins-land tip is 4716bea20; 8d56d89e4 is the joins base already present there",
        ),
    ];
    for (sha, live) in dead {
        assert!(
            !adr.contains(sha),
            "ADR-10228 cites {sha}, which does not resolve; {live}"
        );
    }
    for live in [
        "3564babee",
        "4716bea20",
        "298b1cb87",
        "07fe7e6e76",
        "6411801033",
        "8d56d89e4",
    ] {
        assert!(adr.contains(live), "ADR-10228 should name {live}");
    }
    assert!(
        adr.contains("git merge-base --is-ancestor 6411801033"),
        "ADR-10228 should cite 6411801033 (first cliff-shells commit) in the merge-base check"
    );
    assert!(
        !adr.contains("git merge-base --is-ancestor 8d56d89e4"),
        "ADR-10228 must not cite 8d56d89e4 (the joins base) as ADR-8597's absent first commit"
    );
}

#[test]
fn adr10697_names_cliff_shells_first_commit_and_live_integ_tip() {
    let decisions = decisions_text();
    let adr = adr_section(&decisions, "## ADR-10697:");

    assert!(
        adr.contains("6411801033"),
        "ADR-10697 should name 6411801033 as the first cliff-shells commit replacing 5313d416e"
    );
    assert!(
        adr.contains("8d56d89e4"),
        "ADR-10697 should still name 8d56d89e4 as the joins base already present in joins-land"
    );
    assert!(
        !adr.contains("parent of c9abd97a55"),
        "ADR-10697 must not call 07fe7e6e76 the parent of c9abd97a55 (c9abd97a55^ is cb64ba457d)"
    );
}

#[test]
fn test_file_comments_have_no_branch_or_process_names() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/review_adr10228_commit_ids.rs");
    let source =
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let forbidden = ["sprint-", "origin/lane/", "integ-v", "parent of c9abd97a55"];
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("//") {
            continue;
        }
        for needle in forbidden {
            assert!(
                !trimmed.contains(needle),
                "{}:{} comment contains forbidden token `{needle}`: {trimmed}",
                path.display(),
                idx + 1
            );
        }
    }
}
