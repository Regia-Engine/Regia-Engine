// SPDX-License-Identifier: MPL-2.0
//! The wave-2 specs and briefs agree with ADR-10670.
//!
//! These tests pass when the spec and the briefs say
//! what ADR-10670 decides. Do not delete a check, widen a window in the test,
//! or special-case a path to turn them green.

use std::path::{Path, PathBuf};

#[path = "support/provenance_urls.rs"]
mod provenance_urls;
use provenance_urls::without_cited_urls;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read_repo(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|_| panic!("missing {rel}"))
}

/// Body of `## ADR-<n>:` up to the next ADR heading.
fn adr_body(decisions: &str, n: u32) -> &str {
    let heading = format!("## ADR-{n}:");
    let start = decisions.find(&heading).unwrap_or_else(|| panic!("ADR-{n}"));
    let rest = &decisions[start..];
    let end = rest[heading.len()..]
        .find("\n## ADR-")
        .map_or(rest.len(), |i| i + heading.len());
    &rest[..end]
}

fn collapse_ws_lower(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending = true;
            continue;
        }
        if pending && !out.is_empty() {
            out.push(' ');
        }
        pending = false;
        out.push(ch.to_ascii_lowercase());
    }
    out
}

/// Draft-name spellings. Whitespace is collapsed first, so a line wrap does not hide one.
const OLD_NAME_SPELLINGS: [&str; 4] = ["control rig", "control-rig", "controlrig", "control_rig"];

fn scan_collapsed(dir: &Path, hits: &mut Vec<String>, root: &Path, decisions_without_rename_adr: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_collapsed(&path, hits, root, decisions_without_rename_adr);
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
        let flat = collapse_ws_lower(&text);
        let flat_name = collapse_ws_lower(&rel);
        if OLD_NAME_SPELLINGS
            .iter()
            .any(|s| flat.contains(s) || flat_name.contains(s))
        {
            hits.push(rel);
        }
    }
}

/// RF-031's scanner looks for a contiguous spelling, so a line break hides the draft name.
#[test]
fn old_draft_name_hidden_by_a_line_break() {
    let root = repo_root();
    let decisions = read_repo("docs/decisions.md");
    let rename = adr_body(&decisions, 10625);
    let without = decisions.replacen(rename, "", 1);
    let mut hits = Vec::new();
    for top in ["docs", "book", "queue"] {
        scan_collapsed(&root.join(top), &mut hits, &root, &without);
    }
    hits.sort();
    assert!(
        hits.is_empty(),
        "The draft name is allowed only in ADR-10625 and cited provenance URLs (ADR-14059), \
         including when scanning across a line break. \
         xtask/tests/adr_10517_burndown.rs matches the contiguous spelling, so a wrap hides it. \
         These files still use it once whitespace is collapsed: {hits:?}. \
         Reword them to Rig Graph. Do not weaken the scanner."
    );
}

fn slice_between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let i = text
        .find(start)
        .unwrap_or_else(|| panic!("missing start {start}"));
    let rest = &text[i..];
    let j = rest.find(end).unwrap_or_else(|| panic!("missing end {end}"));
    &rest[..j]
}

fn take_number(text: &str) -> Option<f32> {
    let text = text.trim_start();
    let end = text
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit() && *c != '.')
        .map_or(text.len(), |(i, _)| i);
    if end == 0 {
        return None;
    }
    text[..end].parse().ok()
}

/// First `N..=M` in `window`, as numbers.
fn range_in(window: &str) -> Option<(f32, f32)> {
    let dots = window.find("..=")?;
    let before = &window[..dots];
    let lo_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_ascii_digit() && *c != '.')
        .map_or(0, |(i, c)| i + c.len_utf8());
    let lo = before[lo_start..].parse().ok()?;
    let hi = take_number(&window[dots + 3..])?;
    Some((lo, hi))
}

fn neutral_high_pass_hz(bus_rs: &str) -> f32 {
    let key = "\"high_pass\" =>";
    let i = bus_rs.find(key).expect("BusEffect::of_kind high_pass arm");
    let window = &bus_rs[i..bus_rs.len().min(i + 240)];
    let marker = "cutoff_hz:";
    let j = window.find(marker).expect("high_pass cutoff_hz");
    take_number(&window[j + marker.len()..]).expect("high_pass cutoff number")
}

fn set_filter_cutoffs_body(bus_rs: &str) -> &str {
    let start = bus_rs
        .find("fn set_filter_cutoffs")
        .expect("Buses::set_filter_cutoffs");
    let rest = &bus_rs[start..];
    let end = rest[1..].find("\n    pub fn ").map_or(rest.len(), |i| i + 1);
    &rest[..end]
}

/// URL removal precedes whitespace folding so wrapped prose remains visible to the scan.
#[test]
fn cited_url_filter_keeps_wrapped_prose_visible() {
    let has_old_name = |text: &str| {
        let flat = collapse_ws_lower(&without_cited_urls(text));
        OLD_NAME_SPELLINGS.iter().any(|name| flat.contains(name))
    };
    let url = "https://docs.example.com/control-rig";
    assert!(!has_old_name(&format!("| Area | Posing | {url} | Original |\n")));
    for prose in ["control\nrig", "CONTROL\tRIG", "control \r\n rig"] {
        assert!(has_old_name(&format!(
            "| Area | Posing | {url} | Original |\n{prose}\n"
        )));
    }
    assert!(has_old_name(&format!(
        "| Area | Posing | {url} control rig | Original |\n"
    )));
    assert!(has_old_name(&format!(
        "| Area | {url} | Public documentation | Original |\n"
    )));
    assert!(has_old_name(&format!("See {url}\n")));
    assert!(has_old_name(&format!(
        "| Area | Posing | {url} control\nrig | Original |\n"
    )));
}

/// RF-033 pinned bus and send clamps to the runtime range, then said every base is already inside
/// its window. The filter row's window is not that range.
#[test]
fn filter_cutoff_window_excludes_neutral_high_pass() {
    let spec = read_repo("docs/specs/130-audio-dsp-graph.md");
    let bus = read_repo("crates/regia_audio/src/bus.rs");
    let neutral = neutral_high_pass_hz(&bus);
    let setter = set_filter_cutoffs_body(&bus);
    assert!(
        !setter.contains("clamp"),
        "Buses::set_filter_cutoffs now clamps; re-read the window against that clamp before keeping this test"
    );
    let row = spec.find("bus_filter_cutoff").expect("spec 130 filter target");
    let window = &spec[row..spec.len().min(row + 400)];
    let Some((lo, hi)) = range_in(window) else {
        assert!(
            !spec.contains("20..=20000"),
            "bus_filter_cutoff lost its range, but 20..=20000 is still the filter window somewhere in spec 130"
        );
        return;
    };
    assert!(
        lo <= neutral && neutral <= hi,
        "spec 130 clamps bus_filter_cutoff to {lo}..={hi} Hz, but BusEffect::of_kind(\"high_pass\") \
         authors {neutral} Hz and Buses::set_filter_cutoffs forwards every finite cutoff. \
         § 2.3 says every base is already inside the target's range and a zero sum equals the base, \
         so an enabled modulation with Σ = 0 must not move {neutral} Hz up to {lo} Hz. \
         State the filter window as every finite cutoff the setter accepts (the neutral high-pass \
         included), or state that a base outside the window is left alone. \
         Do not clamp the runtime setter down to the spec to turn this green."
    );
}

/// `from_ron_str` takes the document text, the same shape as `AnimEditDocument::from_ron_str`.
/// Joint existence and parent-chain checks need the skeleton, which only `compile` has.
#[test]
fn string_loader_is_given_skeleton_checks() {
    let spec = read_repo("docs/specs/104-rig-graph.md");
    let format_brief = read_repo("queue/staged/v08/8171-v08-rig-graph-format.job");
    let solve_brief = read_repo("queue/staged/v08/8170-v08-rig-graph-solve.job");
    let format_bullet = slice_between(&spec, "1. **Format**", "2. **Solve**").to_lowercase();
    let load = slice_between(&format_brief, "ACCEPTANCE", "SCOPED CHECKS").to_lowercase();
    let solve = solve_brief.to_lowercase();
    let mut problems = Vec::new();
    for phrase in ["unknown joint", "bad chain"] {
        if format_bullet.contains(phrase) {
            problems.push(format!("spec 104 § 12.1 (the format lane) lists \"{phrase}\""));
        }
        if load.contains(phrase) {
            problems.push(format!("brief 8171's load acceptance lists \"{phrase}\""));
        }
    }
    assert!(
        spec.contains("compile(&skeleton)"),
        "spec 104 must keep skeleton checks on compile(&skeleton)"
    );
    assert!(
        solve.contains("unknown joint"),
        "brief 8170 must keep the skeleton checks; deleting them is not the fix"
    );
    assert!(
        problems.is_empty(),
        "unknown_joint and chain_not_a_chain need the target skeleton. \
         RigGraphDocument::from_ron_str is the &str loader (the animedit / montage precedent) \
         and has no skeleton argument, which is the name brief 8172 calls. \
         A load test cannot fail those codes without changing that signature. \
         Move them to compile (brief 8170, spec § 12.2). Leave document-only load errors \
         (unknown field, duplicate names, cycle, out-of-range setting) on from_ron_str. \
         Still wrong: {problems:?}"
    );
}

/// The test vector uses `hand_l` / `hand_r` / `pelvis` only, so a substring swap of `_l` passes it.
#[test]
fn mirror_token_match_is_not_pinned_against_a_longer_name() {
    let spec = read_repo("docs/specs/104-rig-graph.md");
    // The simultaneous-swap sentence is wrapped across a line in the spec ("all pairs at / once").
    let flat = collapse_ws_lower(&spec);
    let mut problems = Vec::new();
    if flat.contains("tried in order") {
        problems.push(
            "the .riggraph.ron example says the pairs are \"tried in order\". \
             A second pass over the replaced names is not an involution: `_l` then `_r` sends both sides \
             to the same token, so m(m(j)) != j. § 5.5 requires one simultaneous swap (\"all pairs at once\").",
        );
    }
    let pins_boundary = flat.contains("hand_left")
        && (flat.contains("not a match")
            || flat.contains("does not match")
            || flat.contains("not the partner")
            || flat.contains("no partner"));
    if !pins_boundary {
        problems.push(
            "§ 5.5 says a token matches as a whole segment and never says what a segment is. \
             The example tokens are \"_l\" and \"_r\". Pin that hand_left is not the partner of \
             hand_right under that pair: the token matches only when it is delimited by the start \
             or the end of the name or by '_'. A substring replace rewrites hand_left and still \
             passes the § 5.5 test vector.",
        );
    }
    assert!(
        flat.contains("all pairs at once"),
        "§ 5.5 must keep the simultaneous swap"
    );
    assert!(
        problems.is_empty(),
        "mirror token swap is under-specified:\n{}",
        problems.join("\n")
    );
}
