// SPDX-License-Identifier: MPL-2.0
//! The proposed-ADR sweep of the upper half of `docs/decisions.md` (ADR-12411).
//!
//! The sweep splits the proposed ADRs at the median number: ADR-7383 and above
//! belong to this half. ADR-12411 lists, in fenced `text` blocks, every
//! upper-half ADR it accepted, superseded or left proposed. These tests read
//! that record and check that the Status lines agree with it, that the
//! supersede links are stated from both sides, that the lower half carries no
//! status this sweep wrote, and that no ADR number is used twice.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use xtask::adr_index::{self, Adr, Relation};

/// The first ADR number of the upper half.
const SPLIT: u32 = 7383;

/// The sweep's own record.
const SWEEP_ADR: u32 = 12411;

/// The marker the sweep writes into every Status line it changes.
const MARKER: &str = "ADR-12411 sweep";

/// Whole replacements the sweep marks: (older, newer).
const SUPERSEDED: [(u32, u32); 4] = [(7558, 8899), (7949, 7995), (7950, 7995), (8817, 10127)];

/// Platform and format decisions in the upper half that the freeze depends on.
const OWNER_RULINGS: [u32; 4] = [8821, 10517, 10625, 10926];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn decisions() -> String {
    std::fs::read_to_string(repo_root().join("docs/decisions.md")).expect("docs/decisions.md")
}

/// The body of `## ADR-<n>:` in `docs/decisions.md`, up to the next ADR heading.
fn adr_body(decisions: &str, n: u32) -> Option<&str> {
    let heading = format!("\n## ADR-{n}:");
    let start = decisions.find(&heading)? + 1;
    let rest = &decisions[start..];
    let end = rest[heading.len()..]
        .find("\n## ADR-")
        .map_or(rest.len(), |i| i + heading.len());
    Some(&rest[..end])
}

/// The words of the fenced `text` block whose first line is `<name> <count>`,
/// with the count that line states.
fn block<'a>(body: &'a str, name: &str) -> (usize, Vec<&'a str>) {
    let open = format!("```text\n{name} ");
    let start = body
        .find(&open)
        .unwrap_or_else(|| panic!("ADR-{SWEEP_ADR} has no `{name}` block"))
        + open.len();
    let rest = &body[start..];
    let end = rest.find("```").expect("closed block");
    let mut lines = rest[..end].lines();
    let count = lines
        .next()
        .and_then(|l| l.trim().parse::<usize>().ok())
        .unwrap_or_else(|| panic!("`{name}` block states its count"));
    let words = lines.flat_map(str::split_whitespace).collect();
    (count, words)
}

fn number(word: &str) -> u32 {
    word.parse()
        .unwrap_or_else(|_| panic!("{word:?} is not an ADR number"))
}

fn find(adrs: &[Adr], n: u32) -> &Adr {
    let mut hits = adrs.iter().filter(|a| a.number == n);
    let adr = hits.next().unwrap_or_else(|| panic!("ADR-{n} has a heading"));
    assert!(hits.next().is_none(), "ADR-{n} is numbered more than once");
    adr
}

/// The sweep's three lists, as numbers: accepted, superseded (older, newer), left proposed.
type Lists = (BTreeSet<u32>, Vec<(u32, u32)>, BTreeSet<u32>);

fn sweep_lists(text: &str) -> Lists {
    let body = adr_body(text, SWEEP_ADR)
        .unwrap_or_else(|| panic!("ADR-{SWEEP_ADR} (the upper-half sweep) is in docs/decisions.md"));
    let (n_acc, acc) = block(body, "accepted");
    let (n_sup, sup) = block(body, "superseded");
    let (n_left, left) = block(body, "left");
    let accepted: BTreeSet<u32> = acc.iter().copied().map(number).collect();
    let superseded: Vec<(u32, u32)> = sup
        .iter()
        .map(|w| {
            let (old, new) = w.split_once('>').expect("`old>new` pair");
            (number(old), number(new))
        })
        .collect();
    let left: BTreeSet<u32> = left.iter().copied().map(number).collect();
    assert_eq!(accepted.len(), acc.len(), "the accepted list repeats a number");
    assert_eq!(accepted.len(), n_acc, "the accepted block states {n_acc}");
    assert_eq!(superseded.len(), n_sup, "the superseded block states {n_sup}");
    assert_eq!(left.len(), n_left, "the left block states {n_left}");
    (accepted, superseded, left)
}

#[test]
fn the_sweep_record_is_one_proposed_adr() {
    let adrs = adr_index::parse(&decisions());
    let adr = find(&adrs, SWEEP_ADR);
    assert_eq!(adr_index::state(&adr.status), "proposed", "{}", adr.status);
}

#[test]
fn every_accepted_upper_half_adr_reads_accepted_by_the_sweep() {
    let text = decisions();
    let adrs = adr_index::parse(&text);
    let (accepted, _, _) = sweep_lists(&text);
    for n in &accepted {
        assert!(
            *n >= SPLIT && *n != SWEEP_ADR,
            "ADR-{n} is outside the upper half"
        );
        let adr = find(&adrs, *n);
        // A later ADR may supersede an accepted one; the marker stays on its Status line.
        let state = adr_index::state(&adr.status);
        assert!(
            state == "accepted" || state == "superseded",
            "ADR-{n}: {}",
            adr.status
        );
        assert!(adr.status.contains(MARKER), "ADR-{n}: {}", adr.status);
    }
}

#[test]
fn superseded_adrs_name_their_successor_and_the_successor_names_them() {
    let text = decisions();
    let adrs = adr_index::parse(&text);
    let (_, listed, _) = sweep_lists(&text);
    assert_eq!(listed, SUPERSEDED, "ADR-{SWEEP_ADR}'s superseded block");
    for (old, new) in SUPERSEDED {
        let older = find(&adrs, old);
        assert_eq!(
            adr_index::state(&older.status),
            "superseded",
            "ADR-{old}: {}",
            older.status
        );
        assert!(
            adr_index::relations(&older.status).contains(&(Relation::SupersededBy, new)),
            "ADR-{old} says superseded by ADR-{new}: {}",
            older.status
        );
        let newer = find(&adrs, new);
        assert_eq!(
            adr_index::state(&newer.status),
            "accepted",
            "ADR-{new}: {}",
            newer.status
        );
        assert!(
            adr_index::relations(&newer.status).contains(&(Relation::Supersedes, old)),
            "ADR-{new} says supersedes ADR-{old}: {}",
            newer.status
        );
    }
}

#[test]
fn the_owner_rulings_the_freeze_rests_on_are_accepted() {
    let adrs = adr_index::parse(&decisions());
    for n in OWNER_RULINGS {
        let adr = find(&adrs, n);
        assert_eq!(
            adr_index::state(&adr.status),
            "accepted",
            "ADR-{n}: {}",
            adr.status
        );
    }
}

#[test]
fn no_upper_half_adr_from_the_base_is_proposed_outside_the_left_list() {
    let text = decisions();
    let adrs = adr_index::parse(&text);
    let (accepted, superseded, left) = sweep_lists(&text);
    let listed =
        |n: u32| accepted.contains(&n) || left.contains(&n) || superseded.iter().any(|(o, _)| *o == n);
    // An ADR in the left list may later be accepted, so the check runs one way: nothing from the base is
    // proposed unless the left list names it.
    let unlisted: Vec<u32> = adrs
        .iter()
        .filter(|a| a.number >= SPLIT && listed(a.number))
        .filter(|a| adr_index::state(&a.status) == "proposed" && !left.contains(&a.number))
        .map(|a| a.number)
        .collect();
    assert!(
        unlisted.is_empty(),
        "upper-half proposed ADRs missing from ADR-{SWEEP_ADR}'s left list: {unlisted:?}"
    );
    let overlap = accepted.intersection(&left).count()
        + superseded
            .iter()
            .filter(|(o, _)| accepted.contains(o) || left.contains(o))
            .count();
    assert_eq!(overlap, 0, "an ADR sits in two of ADR-{SWEEP_ADR}'s lists");
    let body = adr_body(&text, SWEEP_ADR).expect("sweep ADR");
    let before = format!(
        "Before: {} proposed ADRs numbered {SPLIT} or higher",
        accepted.len() + superseded.len() + left.len()
    );
    assert!(body.contains(&before), "ADR-{SWEEP_ADR} states {before:?}");
}

#[test]
fn the_lower_half_carries_no_status_the_sweep_wrote() {
    let adrs = adr_index::parse(&decisions());
    let touched: Vec<u32> = adrs
        .iter()
        .filter(|a| a.number < SPLIT && a.status.contains(MARKER))
        .map(|a| a.number)
        .collect();
    assert!(
        touched.is_empty(),
        "lower-half ADRs with the sweep marker: {touched:?}"
    );
}

#[test]
fn the_index_reports_no_duplicate_numbers_and_no_one_sided_sweep_link() {
    let text = decisions();
    let adrs = adr_index::parse(&text);
    let (accepted, superseded, _) = sweep_lists(&text);
    let problems = adr_index::diagnostics(&adrs);
    let duplicates: Vec<&String> = problems.iter().filter(|p| p.contains(" is numbered ")).collect();
    assert!(duplicates.is_empty(), "{duplicates:?}");
    let mut swept: BTreeSet<u32> = accepted;
    swept.extend(superseded.iter().flat_map(|(o, n)| [*o, *n]));
    let one_sided: Vec<&String> = problems
        .iter()
        .filter(|p| p.contains(" which does not say "))
        .filter(|p| {
            swept
                .iter()
                .any(|n| p.starts_with(&format!("ADR-{n:03} says supersede")))
        })
        .collect();
    assert!(one_sided.is_empty(), "{one_sided:?}");
}
