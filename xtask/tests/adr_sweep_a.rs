// SPDX-License-Identifier: MPL-2.0
//! The lower half of the proposed-ADR sweep (ADR-12410).
//!
//! The sweep reads every ADR numbered at or below [`SPLIT`] whose status was `proposed` and records an outcome on
//! it: the status word becomes `accepted`, `superseded` or `withdrawn`, or stays `proposed`, and a
//! `Status note (ADR-12410 …)` line under the status line says why. These tests hold that record:
//!
//! 1. no ADR number is used twice (the index reports a duplicate but does not fail on it);
//! 2. ADR-12410 exists and states the split;
//! 3. every ADR at or below the split that is still `proposed` carries an ADR-12410 note, so nothing in the lower
//!    half is left untriaged;
//! 4. every ADR-12410 note is on an ADR at or below the split and states the outcome the status word shows, unless a
//!    later decision has since moved the status on (see [`decided_after_the_sweep`]);
//! 5. every `superseded` ADR at or below the split names an existing `superseded by ADR-N`, and that ADR names it back.
//!
//! The parser mirrors `xtask/src/adr_index.rs`: an entry is a `## ADR-N: title` line, and its status is the rest of
//! the first `Date: … Status: …` line after it.

use std::collections::BTreeMap;
use std::path::Path;

/// The highest ADR number the lower-half sweep covers (the median of the proposed numbers on its base).
const SPLIT: u32 = 7382;

/// The ADR that records the sweep.
const SWEEP: u32 = 12410;

/// The prefix of the note line the sweep writes under a status line.
const NOTE: &str = "Status note (ADR-12410";

struct Entry {
    number: u32,
    title: String,
    status: String,
    /// The ADR-12410 note line, if the entry has one.
    note: Option<String>,
}

fn read_log() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    std::fs::read_to_string(root.join("docs/decisions.md")).expect("docs/decisions.md")
}

fn parse(text: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut open = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("## ADR-") {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let title = rest[digits.len()..].strip_prefix(':').map(str::trim);
            if let (Ok(number), Some(title)) = (digits.parse::<u32>(), title) {
                out.push(Entry {
                    number,
                    title: title.to_string(),
                    status: String::new(),
                    note: None,
                });
                open = true;
                continue;
            }
        }
        let Some(entry) = out.last_mut() else {
            continue;
        };
        if open
            && let Some(rest) = line.strip_prefix("Date:")
            && let Some((_, status)) = rest.split_once("Status:")
        {
            entry.status = status.trim().to_string();
            open = false;
        } else if line.starts_with(NOTE) && entry.note.is_none() {
            entry.note = Some(line.to_string());
        }
    }
    out
}

/// The first word of a status, lowercased.
fn state(status: &str) -> String {
    status
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The outcome word of an ADR-12410 note: the first word after `): `.
fn note_outcome(note: &str) -> String {
    let after = note.split_once("): ").map_or("", |(_, rest)| rest);
    state(after)
}

fn numbers_after(text: &str, phrase: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(phrase) {
        rest = &rest[at + phrase.len()..];
        let digits: String = rest
            .trim_start()
            .strip_prefix("ADR-")
            .unwrap_or("")
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(n) = digits.parse() {
            out.push(n);
        }
    }
    out
}

/// Every `ADR-N` number named in `text`.
fn adr_numbers(text: &str) -> Vec<u32> {
    text.match_indices("ADR-")
        .filter_map(|(at, _)| {
            text[at + "ADR-".len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .ok()
        })
        .collect()
}

/// Whether the status changed after the sweep by a later decision, so the dated note no longer has to match it:
/// a `superseded` or `withdrawn` status that names an ADR numbered above the sweep, or an ADR the sweep kept
/// `proposed` that has since been decided. A status moved without a later ADR still has to match the note.
fn decided_after_the_sweep(note: &str, status: &str) -> bool {
    match state(status).as_str() {
        "superseded" | "withdrawn" => adr_numbers(status).iter().any(|&n| n > SWEEP),
        "proposed" => false,
        _ => note.contains("): proposed (kept)"),
    }
}

#[test]
fn adr_index_no_duplicates() {
    let entries = parse(&read_log());
    let mut by_number: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
    for entry in &entries {
        by_number.entry(entry.number).or_default().push(&entry.title);
    }
    let duplicates: Vec<String> = by_number
        .iter()
        .filter(|(_, titles)| titles.len() > 1)
        .map(|(n, titles)| format!("ADR-{n:03}: {}", titles.join(" / ")))
        .collect();
    assert!(
        duplicates.is_empty(),
        "numbers used twice:\n{}",
        duplicates.join("\n")
    );
}

#[test]
fn adr_sweep_a_record_exists() {
    let entries = parse(&read_log());
    let sweep: Vec<&Entry> = entries.iter().filter(|e| e.number == SWEEP).collect();
    assert_eq!(sweep.len(), 1, "ADR-{SWEEP} must exist exactly once");
    assert!(
        sweep[0].title.to_ascii_lowercase().contains("proposed-adr sweep"),
        "ADR-{SWEEP} title: {}",
        sweep[0].title
    );
}

#[test]
fn adr_sweep_a_leaves_no_lower_half_adr_untriaged() {
    let entries = parse(&read_log());
    let untriaged: Vec<String> = entries
        .iter()
        .filter(|e| e.number <= SPLIT && state(&e.status) == "proposed" && e.note.is_none())
        .map(|e| format!("ADR-{:03}: {}", e.number, e.title))
        .collect();
    assert!(
        untriaged.is_empty(),
        "{} proposed ADRs at or below ADR-{SPLIT} have no `{NOTE} …)` line, first: {:?}",
        untriaged.len(),
        untriaged.iter().take(10).collect::<Vec<_>>()
    );
}

#[test]
fn adr_sweep_a_notes_match_the_status_word() {
    let entries = parse(&read_log());
    let noted: Vec<&Entry> = entries.iter().filter(|e| e.note.is_some()).collect();
    assert!(!noted.is_empty(), "no ADR carries a `{NOTE} …)` line");
    let above_split: Vec<String> = noted
        .iter()
        .filter(|e| e.number > SPLIT)
        .map(|e| format!("ADR-{:03}", e.number))
        .collect();
    assert!(
        above_split.is_empty(),
        "`{NOTE} …)` lines above ADR-{SPLIT}: {}",
        above_split.join(", ")
    );
    let mismatched: Vec<String> = noted
        .iter()
        .filter_map(|e| {
            let note = e.note.as_deref().unwrap_or("");
            let said = note_outcome(note);
            let is = state(&e.status);
            (said != is && !decided_after_the_sweep(note, &e.status))
                .then(|| format!("ADR-{:03}: status `{is}`, note `{note}`", e.number))
        })
        .collect();
    assert!(mismatched.is_empty(), "{}", mismatched.join("\n"));
}

#[test]
fn adr_sweep_a_superseded_adrs_name_a_two_sided_successor() {
    let entries = parse(&read_log());
    let status_of: BTreeMap<u32, &str> = entries.iter().map(|e| (e.number, e.status.as_str())).collect();
    let mut problems = Vec::new();
    for e in entries.iter().filter(|e| e.number <= SPLIT && e.note.is_some()) {
        if state(&e.status) != "superseded" {
            continue;
        }
        let successors = numbers_after(&e.status, "superseded by");
        if successors.is_empty() {
            problems.push(format!(
                "ADR-{:03} is superseded but names no successor",
                e.number
            ));
        }
        for m in successors {
            match status_of.get(&m) {
                None => problems.push(format!("ADR-{:03} names ADR-{m}, which does not exist", e.number)),
                Some(status) => {
                    let back = numbers_after(status, "supersedes");
                    if !back.contains(&e.number) {
                        problems.push(format!("ADR-{m} does not say it supersedes ADR-{:03}", e.number));
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
