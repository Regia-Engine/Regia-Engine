// SPDX-License-Identifier: MPL-2.0
//! O-SPECOUT's format rows (ADR-10868).
//!
//! O-SPECOUT keeps two N-28 features (own-stream recording, cross-level demos) and the SP-39 navmesh tools and
//! parks the rest of the spec-out table. Format batch 3 is the last batch that may change an existing format and
//! batch 4 adds new families only for kept features (ADR-10625 point 1). These tests hold that line:
//!
//! 1. no parked feature gains a row in `docs/formats/format-hashes.ron` or `docs/formats/proposed-formats.ron`;
//! 2. the SP-39 tools add no navigation family, and every navigation family moves at most the one v0.8 step from
//!    v0.7.0 (per-polygon flags ride the level nav settings' step, not a new family or a second step);
//! 3. ADR-10868 records the O-SPECOUT decision text.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// `(name, version)` of every row of a `format-hashes` table: the keys of its `formats` map, each followed by its
/// `version:`.
fn hash_rows(text: &str) -> Vec<(String, u32)> {
    let mut rows = Vec::new();
    let mut name: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix('"')
            && let Some(end) = rest.find("\": (")
        {
            name = Some(rest[..end].to_string());
        } else if let Some(v) = t.strip_prefix("version:")
            && let Some(n) = name.take()
        {
            let v = v.trim().trim_end_matches(',').parse().expect("a version number");
            rows.push((n, v));
        }
    }
    rows
}

/// The `name:` of every row of `proposed-formats.ron`.
fn proposed_names(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .filter_map(|l| l.trim().strip_prefix("name: \""))
        .filter_map(|rest| rest.split('"').next())
        .map(str::to_string)
        .collect()
}

fn tokens(name: &str) -> Vec<String> {
    name.split(['-', '_', '.'])
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Whether `words` appear as consecutive tokens of `name`.
fn names(name: &str, words: &[&str]) -> bool {
    let t = tokens(name);
    t.windows(words.len())
        .any(|w| w.iter().zip(words).all(|(a, b)| a == b))
}

/// The parked spec-out features (ADR-10868 point 1) and words a format family for one of them would carry. Families
/// that already shipped for other features (`road`, `cloth`, `weather`, `video`, `retarget`, `smartobject`) are not
/// listed: only the parked additions are.
const PARKED: &[(&str, &[&[&str]])] = &[
    (
        "N-28 rest: predicted rigid bodies, entropy coding, relay cluster, peer-to-peer mesh",
        &[
            &["predicted", "body"],
            &["predicted", "bodies"],
            &["rigid", "prediction"],
            &["entropy"],
            &["relay", "cluster"],
            &["p2p"],
            &["peer", "mesh"],
        ],
    ),
    (
        // Hair/groom left the L-08 parked list under ADR-15803 (`.groom.ron` v1, format batch 4);
        // L-08 re-meshed cloth tearing was un-parked on CPU XPBD by ADR-17299 (with no new format
        // family; `.cloth.ron` and `.garment.ron` remain unchanged).
        // The remaining L-08 additions stay guarded.
        "L-08: full-body IK retarget, finger curl, vertex-animation textures, motion-matching node, GPU cloth",
        &[
            &["fullbody"],
            &["full", "body"],
            &["finger"],
            &["vat"],
            &["vertex", "animation"],
            &["motion", "matching", "node"],
            &["gpu", "cloth"],
        ],
    ),
    (
        "W-25: road bridges and tunnels, traffic, rivers, vertical 3D streaming cells, hole brush, wind volumes, underwater ribbons, wave run-up",
        &[
            &["bridge"],
            &["bridges"],
            &["road", "tunnel"],
            &["traffic"],
            &["river"],
            &["rivers"],
            &["vertical", "cells"],
            &["hole", "brush"],
            &["wind", "volume"],
            &["wind", "volumes"],
            &["underwater"],
            &["runup"],
            &["run", "up"],
        ],
    ),
    (
        "S-23: lightning, lens rain, wall streaks, snow deformation, cloud noise and hero clouds",
        &[
            &["lightning"],
            &["lens", "rain"],
            &["streaks"],
            &["snow"],
            &["cloud"],
            &["clouds"],
        ],
    ),
    (
        "S-25 rest: cue router, split-screen composition, smart-object claims, per-instance overrides, fault injection, post-mortem SDKs, VP9/AV1 alpha and HDR video, visual dialogue editor",
        &[
            &["cue", "router"],
            &["split", "screen"],
            &["splitscreen"],
            &["claims"],
            &["instance", "overrides"],
            &["fault"],
            &["postmortem"],
            &["post", "mortem"],
            &["vp9"],
            &["av1"],
            &["hdr", "video"],
            &["dialogue", "graph"],
            &["dialogue", "editor"],
        ],
    ),
    ("marketplace and Luau", &[&["marketplace"], &["luau"]]),
];

/// Words of a family the SP-39 tools would add; ADR-10868 point 4 says they need none.
const SP39_TOOL_WORDS: &[&[&str]] = &[
    &["navmesh", "tools"],
    &["nav", "tools"],
    &["area", "paint"],
    &["nav", "paint"],
    &["air", "control"],
    &["poly", "flags"],
    &["polygon", "flags"],
    &["link", "tool"],
    &["anchor", "tool"],
];

#[test]
fn the_parked_token_list_matches_no_shipped_family() {
    // A token list that matched a family shipped before this change would make the guard below meaningless (or red on
    // day one): every word list is checked against the v0.7.0 table, which no parked feature could have reached.
    let v070 = hash_rows(&read("docs/formats/format-hashes-v0.7.0.ron"));
    assert!(v070.len() > 200, "the v0.7.0 table parsed: {} rows", v070.len());
    for (feature, words) in PARKED {
        for w in *words {
            for (name, _) in &v070 {
                assert!(
                    !names(name, w),
                    "{feature}: {w:?} matches the shipped family {name}"
                );
            }
        }
    }
}

#[test]
fn no_parked_spec_out_feature_has_a_format_row() {
    let live = hash_rows(&read("docs/formats/format-hashes.ron"));
    assert!(live.len() > 200, "format-hashes.ron parsed: {} rows", live.len());
    let proposed = proposed_names(&read("docs/formats/proposed-formats.ron"));
    let mut found = Vec::new();
    for (feature, words) in PARKED {
        for name in live.iter().map(|(n, _)| n).chain(&proposed) {
            if let Some(w) = words.iter().find(|w| names(name, w)) {
                found.push(format!("{name} ({feature}; matched {w:?})"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "O-SPECOUT parked these features (ADR-10868 point 1, owner 2026-11-23); a format row for one needs the owner to \
         reopen it and a new ADR first: {found:?}"
    );
}

#[test]
fn the_sp39_tools_add_no_family_and_nav_formats_take_one_step_at_most() {
    let v070 = hash_rows(&read("docs/formats/format-hashes-v0.7.0.ron"));
    let live = hash_rows(&read("docs/formats/format-hashes.ron"));
    let is_nav = |n: &str| n.starts_with("nav") || tokens(n).iter().any(|t| t == "nav" || t == "navmesh");
    let old_nav: Vec<&(String, u32)> = v070.iter().filter(|(n, _)| is_nav(n)).collect();
    let new_nav: Vec<&(String, u32)> = live.iter().filter(|(n, _)| is_nav(n)).collect();
    assert!(!old_nav.is_empty(), "v0.7.0 has navigation families");
    // The tools write `.navlinks.ron` v1, `NavLinkAnchor` components and the level's reflected `NavAreaZone` /
    // `NavSurface`; air control is a per-agent `CrowdAgentParams` value with no file (ADR-10868 point 4).
    for (name, _) in &new_nav {
        assert!(
            old_nav.iter().any(|(o, _)| o == name),
            "{name}: a navigation family new since v0.7.0; the SP-39 tools need none (ADR-10868 point 4)"
        );
    }
    for name in live.iter().map(|(n, _)| n) {
        if let Some(w) = SP39_TOOL_WORDS.iter().find(|w| names(name, w)) {
            panic!(
                "{name}: an SP-39 tool family ({w:?}); the tools fit the existing files (ADR-10868 point 4)"
            );
        }
    }
    // Per-polygon flags are the one batch-3 step of work item `v08-level-nav-settings` (intended field: a per-polygon
    // filter-flag word beside the polygon's area, the bits `NavQueryFilter::include_flags` / `exclude_flags` already
    // test on links). Until that change merges every navigation family is at its v0.7.0 version; after it, one step at
    // most. A second step, or a step taken by this change, is a failure.
    for (name, version) in &new_nav {
        let base = old_nav
            .iter()
            .find(|(o, _)| o == name)
            .map(|(_, v)| *v)
            .unwrap_or_default();
        assert!(
            *version <= base + 1,
            "{name}: v{version}, more than one step from v0.7.0's v{base} (ADR-7724; per-polygon flags take one step)"
        );
    }
    // Air control is not a link field: `.navlinks.ron` stays at v1.
    assert_eq!(
        live.iter().find(|(n, _)| n == "navlinks").map(|(_, v)| *v),
        Some(1),
        "navlinks moved: crowd air control is a per-agent parameter, not a link field (ADR-10868 point 4)"
    );
}

#[test]
fn adr_10868_records_o_specout_with_the_owner_line() {
    let decisions = read("docs/decisions.md");
    let start = decisions
        .find("## ADR-10868:")
        .expect("ADR-10868 is in docs/decisions.md");
    let rest = &decisions[start..];
    let body = &rest[..rest[1..].find("\n## ADR-").map_or(rest.len(), |i| i + 1)];
    for needle in [
        "I defer to your defaults",
        "2026-11-23",
        "O-SPECOUT",
        "own-stream recording",
        "cross-level",
        "SP-39",
        "L-08",
        "W-25",
        "S-23",
        "S-25 rest",
        "Luau",
        "netdemo-set",
        "Status: proposed",
    ] {
        assert!(body.contains(needle), "ADR-10868 names {needle:?}");
    }
}

#[test]
fn l08_groom_is_unparked_by_adr_15803_while_remaining_l08_tokens_stay_guarded() {
    let decisions = read("docs/decisions.md");
    assert!(
        decisions.contains("## ADR-15803:"),
        "un-parking L-08 hair/groom requires ADR-15803 in docs/decisions.md"
    );
    let live = hash_rows(&read("docs/formats/format-hashes.ron"));
    assert_eq!(
        live.iter().find(|(n, _)| n == "groom").map(|(_, v)| *v),
        Some(1),
        "groom v1 is registered in docs/formats/format-hashes.ron (ADR-15803)"
    );
}
