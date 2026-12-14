// SPDX-License-Identifier: MPL-2.0
//! The plan pages state the current format-freeze date, platform scope and ladder caveat (ADR-10625, ADR-8821,
//! ADR-10926).
//!
//! Spec 12, `docs/05-milestones.md`, `docs/versions.md` and `docs/master-plan.md` each carry one sentence that
//! went stale: the last day an existing frozen format may change is the v0.8 freeze, Sat 2026-12-19, not the
//! batch-3 row due date Wed 2026-12-16; macOS and iOS ship (ADR-8821, ADR-10926), so the ADR-264 owner-gated
//! testing-only rule is history; and the "candidate, not a promise" caveat covers only rows that have not
//! shipped, since v0.7.0 and v0.8.0 are tagged. [`stale`] names the stale sentence a page says; each pre-fix
//! sentence is a fixture it must report, and each page must report nothing and keep its current sentence.

use std::path::{Path, PathBuf};

/// The pages this file reads.
const PAGES: [&str; 4] = [
    "docs/specs/12-assets.md",
    "docs/05-milestones.md",
    "docs/versions.md",
    "docs/master-plan.md",
];

/// `(stale phrase, what is current)`: a page whose flattened text holds the phrase says the stale sentence.
const STALE: [(&str, &str); 5] = [
    (
        "every item on this ladder is a candidate",
        "only unshipped rows are candidates; tagged rows are completed releases",
    ),
    (
        "every item on the ladder is a candidate",
        "only unshipped rows are candidates; tagged rows are completed releases",
    ),
    (
        "may change after 2026-12-16",
        "existing frozen formats may change until the v0.8 freeze, Sat 2026-12-19",
    ),
    (
        "may change after wed 2026-12-16",
        "existing frozen formats may change until the v0.8 freeze, Sat 2026-12-19",
    ),
    (
        "macos and ios are owner-gated",
        "macOS ships (ADR-8821) and iOS is a supported game platform (ADR-10926); ADR-264 is history",
    ),
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

/// `text` lowercase, without Markdown `*` emphasis, with every run of whitespace (line breaks too) one space.
fn flatten(text: &str) -> String {
    text.replace('*', "")
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The stale phrases `text` says, each with what is current.
fn stale(text: &str) -> Vec<(&'static str, &'static str)> {
    let flat = flatten(text);
    STALE
        .iter()
        .copied()
        .filter(|(phrase, _)| flat.contains(phrase))
        .collect()
}

#[test]
fn each_pre_fix_sentence_is_reported() {
    let fixtures = [
        // Spec 12 § 4a, with its line break.
        "No existing format frozen in batches 1–3 may\n  change after 2026-12-16.",
        // `docs/05-milestones.md` v0.4.0.
        "navigation/AI shipped earlier. macOS and iOS are owner-gated\nbeside the rungs (testing-only builds, ADR-264).",
        // `docs/versions.md` banner.
        "**Every item on this ladder is a candidate, not a promise. It is built only if it actually improves the \
         engine; each one needs a measured or demonstrated gain (or an owner call) before it is scheduled, and the \
         owner may drop or move it.**",
        // `docs/master-plan.md` § 1.
        "Every item on the ladder is a **candidate, not a promise**: it is scheduled only with a measured or \
         demonstrated gain,\nor an owner call (`versions.md`).",
    ];
    for fixture in fixtures {
        assert!(
            !stale(fixture).is_empty(),
            "the stale sentence is not reported:\n{fixture}"
        );
    }
}

#[test]
fn the_current_sentences_are_not_reported() {
    let current = [
        "so no existing format frozen in batches 1–3 may change after Sat 2026-12-19.",
        "Format batch 4 is additive only (new format families for kept features whose specs finish after Wed \
         2026-12-16).",
        "Under the v0.4.0-era rule (superseded), macOS and\niOS were owner-gated testing-only builds beside the rungs \
         (ADR-264).",
        "**Every unshipped item on this ladder is a candidate, not a promise.**",
        "Every unshipped item on the ladder is a **candidate, not a promise**.",
    ];
    for line in current {
        assert!(
            stale(line).is_empty(),
            "a current sentence is reported: {:?}\n{line}",
            stale(line)
        );
    }
}

#[test]
fn no_plan_page_says_a_stale_sentence() {
    for page in PAGES {
        let found = stale(&read(page));
        assert!(
            found.is_empty(),
            "{page} says stale plan text (phrase, what is current): {found:?}"
        );
    }
}

#[test]
fn each_plan_page_keeps_its_current_sentence() {
    let kept = [
        (
            "docs/specs/12-assets.md",
            "no existing format frozen in batches 1–3 may change after sat 2026-12-19",
        ),
        (
            "docs/05-milestones.md",
            "no existing format frozen in batches 1–3 may change after the v0.8 freeze on sat 2026-12-19",
        ),
        ("docs/05-milestones.md", "under the v0.4.0-era rule (superseded"),
        (
            "docs/versions.md",
            "every unshipped item on this ladder is a candidate, not a promise. rows already shipped or tagged \
             (through v0.8.0) record completed releases",
        ),
        (
            "docs/master-plan.md",
            "every unshipped item on the ladder is a candidate, not a promise. rows already shipped or tagged \
             (through v0.8.0) record completed releases",
        ),
    ];
    for (page, sentence) in kept {
        assert!(
            flatten(&read(page)).contains(sentence),
            "{page} no longer says: {sentence}"
        );
    }
}
