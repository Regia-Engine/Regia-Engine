// SPDX-License-Identifier: MPL-2.0
//! ADR-10517 cites only text that exists.
//!
//! An ADR-10517 draft said that spec 12 § 4a contains the line
//! "batch 3 is the last batch that may add formats", and that this line gains
//! a batch-4 exception only if point 4 is accepted. That sentence is
//! not in `docs/specs/12-assets.md`. It is exit bar 5 of the version plan.
//! The burn-down drops RF-032 on the strength of this citation.
//!
//! The honest fix is to reword ADR-10517 so no sentence attributes the claim
//! to spec 12. Adding the sentence to spec 12 does not make this test pass.
//!
//! The other tests: ADR-10517 cites the rulings of ADR-10625 instead of
//! waiting on them, and the old draft name of the Rig Graph feature appears
//! in no doc, book page or in-repo brief except the rename ADR and the http(s)
//! address a `docs/provenance.md` row cites in its Source column (ADR-14059).

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

/// The body of `## ADR-<n>:` in `docs/decisions.md`, up to the next ADR heading.
fn adr_body(decisions: &str, n: u32) -> Option<&str> {
    let heading = format!("## ADR-{n}:");
    let start = decisions.find(&heading)?;
    let rest = &decisions[start..];
    let end = rest[heading.len()..]
        .find("\n## ADR-")
        .map_or(rest.len(), |i| i + heading.len());
    Some(&rest[..end])
}

#[test]
fn adr_10517_does_not_cite_a_missing_spec_12_line() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("repo root");
    let decisions = std::fs::read_to_string(root.join("docs/decisions.md")).expect("decisions");
    let spec = std::fs::read_to_string(root.join("docs/specs/12-assets.md")).expect("spec 12");
    let adr = decisions.split("## ADR-10517:").nth(1).expect("ADR-10517");
    let adr = adr.split("\n## ADR-").next().expect("adr body");
    let claim = "batch 3 is the last batch that may add formats";
    let attributes_claim_to_spec = adr
        .split(['.', '\n'])
        .any(|sentence| sentence.contains("spec 12") && sentence.contains(claim));
    assert!(
        !attributes_claim_to_spec,
        "ADR-10517 attributes \"{claim}\" to spec 12 in one sentence, and \
         docs/specs/12-assets.md contains that sentence: {}. \
         The words are exit bar 5 of the version plan, not a line of spec 12 § 4a \
         (the v0.7 batch table at that area is a markdown separator). \
         Reword the ADR so no sentence cites spec 12 for that claim. \
         Do not add the sentence to spec 12 to turn this test green. \
         RF-032 is not answered by ADR-10517.",
        spec.contains(claim)
    );
}

#[test]
fn adr_10517_cites_the_owner_rulings_instead_of_waiting_on_them() {
    let decisions = std::fs::read_to_string(repo_root().join("docs/decisions.md")).expect("decisions");
    let adr = adr_body(&decisions, 10517).expect("ADR-10517");
    let flat = adr.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        !flat.contains("Needs the owner's OK") && !flat.contains("only if the owner accepts point 4"),
        "ADR-10517 still waits on the owner for format batch 4; the owner ruled O-FMT4 = yes on 2026-11-23 (ADR-10625)"
    );
    assert!(
        flat.contains("ADR-10625"),
        "ADR-10517 must cite ADR-10625 for the 2026-11-23 rulings"
    );
    assert!(
        flat.contains("shipping iOS") && flat.contains("iOS stays a test target"),
        "ADR-10517 point 2 must park shipping iOS only; iOS stays a test target (owner 2026-11-23)"
    );
    let rulings = adr_body(&decisions, 10625).expect("ADR-10625");
    let rulings = rulings.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "O-FMT4",
        "RF-032",
        "RF-031",
        "Rig Graph",
        "`.riggraph.ron`",
        "`riggraph.*`",
        "`rig_graph`",
    ] {
        assert!(rulings.contains(needle), "ADR-10625 does not record {needle}");
    }
}

/// Old draft name of the Rig Graph feature, in every spelling a doc, a format suffix or a module would use.
/// (`control_rig` as a local variable in crate tests is a different thing and is not scanned.)
const OLD_NAME_SPELLINGS: [&str; 4] = ["control rig", "control-rig", "controlrig", "control_rig"];

fn scan(dir: &Path, hits: &mut Vec<String>, root: &Path, decisions_without_rename_adr: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan(&path, hits, root, decisions_without_rename_adr);
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(
            ext,
            "md" | "ron" | "toml" | "job" | "txt" | "json" | "csv" | "tsv"
        ) {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let text = if rel == "docs/decisions.md" {
            decisions_without_rename_adr.to_owned()
        } else {
            match std::fs::read_to_string(&path) {
                Ok(t) if rel == "docs/provenance.md" => without_cited_urls(&t),
                Ok(t) => t,
                Err(_) => continue,
            }
        };
        let lower = text.to_lowercase();
        // The old name may also appear in a file's own name (a spec or a brief).
        let lower_name = rel.to_lowercase();
        if OLD_NAME_SPELLINGS
            .iter()
            .any(|s| lower.contains(s) || lower_name.contains(s))
        {
            hits.push(rel);
        }
    }
}

/// `provenance` with every http(s) URL in the Source column of a table row removed. A row cites
/// a third-party page by its real address, and an address can carry the old draft name; the name
/// stays banned everywhere else, including the prose of the same cell and the other columns.
fn without_cited_urls(provenance: &str) -> String {
    let mut out = String::with_capacity(provenance.len());
    for line in provenance.split_inclusive('\n') {
        if !line.trim_start().starts_with('|') {
            out.push_str(line);
            continue;
        }
        // Cell boundaries are the pipes that are not escaped as `\|`.
        let bytes = line.as_bytes();
        let pipes: Vec<usize> = (0..bytes.len())
            .filter(|&i| bytes[i] == b'|' && (i == 0 || bytes[i - 1] != b'\\'))
            .collect();
        // Columns: Area | What | Source | Notes; the Source cell lies between the third and
        // fourth pipe.
        let (Some(&start), Some(&end)) = (pipes.get(2), pipes.get(3)) else {
            out.push_str(line);
            continue;
        };
        out.push_str(&line[..start]);
        let mut cell = &line[start..end];
        while let Some(at) = ["https://", "http://"].iter().filter_map(|s| cell.find(s)).min() {
            out.push_str(&cell[..at]);
            let rest = &cell[at..];
            let len = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let url = rest[..len].trim_end_matches([')', ']', '>', ',', '.', ';']);
            cell = &rest[url.len()..];
        }
        out.push_str(cell);
        out.push_str(&line[end..]);
    }
    out
}

#[test]
fn only_a_url_in_a_provenance_citation_may_carry_the_old_name() {
    let row = |what: &str, source: &str, notes: &str| format!("| Area | {what} | {source} | {notes} |\n");
    let has_old_name = |text: &str| {
        let lower = without_cited_urls(text).to_lowercase();
        OLD_NAME_SPELLINGS.iter().any(|s| lower.contains(s))
    };
    let url = "https://docs.example.com/animating-with-control-rig-in-an-engine";
    assert!(!has_old_name(&row(
        "Posing",
        &format!("[class: public-documentation] {url} (workflow only)"),
        "Original"
    )));
    assert!(!has_old_name(&row(
        "Posing",
        &format!("<{url}>, read 2026"),
        "Original"
    )));
    // Prose keeps failing: in the citation cell, in another column, or outside a table.
    assert!(has_old_name(&row(
        "Posing",
        &format!("Control Rig docs at {url}"),
        "Original"
    )));
    assert!(has_old_name(&row(
        "Posing",
        "[class: regia-design]",
        "like control rig posing"
    )));
    assert!(has_old_name(&row(
        &format!("Posing ({url})"),
        "[class: regia-design]",
        "Original"
    )));
    assert!(has_old_name(&format!(
        "Every row follows control-rig rules.\n{}",
        row("a", url, "b")
    )));
    assert!(has_old_name(&format!("See {url} for the workflow.\n")));
    // An escaped pipe inside a cell does not move the Source column.
    assert!(
        !has_old_name(&row("a \\| b", url, "c")),
        "the URL is the citation"
    );
    assert!(
        has_old_name(&row(&format!("a \\| {url}"), "[class: regia-design]", "c")),
        "the URL is in the What cell"
    );
}

#[test]
fn old_feature_name_appears_only_in_the_rename_adr() {
    let root = repo_root();
    let decisions = std::fs::read_to_string(root.join("docs/decisions.md")).expect("decisions");
    let rename = adr_body(&decisions, 10625).expect("ADR-10625, the rename ADR");
    let rename_lower = rename.to_lowercase();
    assert!(
        OLD_NAME_SPELLINGS.iter().any(|s| rename_lower.contains(s)),
        "ADR-10625 explains the rename, so it names the old draft name once"
    );
    let without = decisions.replacen(rename, "", 1);
    let mut hits = Vec::new();
    for top in ["docs", "book", "queue"] {
        scan(&root.join(top), &mut hits, &root, &without);
    }
    hits.sort();
    assert!(
        hits.is_empty(),
        "the owner named the feature Rig Graph on 2026-11-23 (`.riggraph.ron`, `riggraph.*`, `rig_graph`); \
         only ADR-10625 may cite the old draft name, but these files use it: {hits:?}. \
         Rename them (lane v08-rf-wave2-specs owns the wave-2 spec branch)."
    );
}
