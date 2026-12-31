// SPDX-License-Identifier: MPL-2.0
//! O-SPECOUT's park (ADR-12195): the burn-down plan's spec-out rows that stay out of v1.0-alpha.
//!
//! ADR-12195 parks the spec-out rows (ADR-10625 point 4). ADR-10868 froze the shapes of the kept features, and
//! `xtask/tests/specout_format_rows.rs` holds the format line (no parked feature gains a format row). These tests
//! hold the park itself:
//!
//! 1. ADR-12195 is in the log once, `Status: proposed`, and records the kept rows, the parked rows and the rule
//!    that the 380-hour cell is cut into no build change;
//! 2. `docs/versions.md` ends with the Parked appendix, and the text before it (the version table's Parked row in
//!    particular) is unchanged: the appendix is appended and nothing above it is reflowed;
//! 3. every kept row with the lane that builds it and every parked item is in both the ADR and the appendix, and
//!    every parked row names the spec an un-park would cut; a built feature (the visual dialogue editor, spec 56
//!    § 13) is a kept row, not a parked one;
//! 4. the line of each spec that lists a parked item as out of scope is still there: a parked item leaves its spec
//!    only together with a written un-park ruling, an ADR and a changed appendix row (ADR-12195 point 4);
//! 5. no in-repo brief under `queue/` is named for a parked family, and no word of that guard names a feature
//!    that ships.

use std::path::{Path, PathBuf};

use xtask::adr_index;

/// The park ADR's number.
const ADR: u32 = 12_195;
/// The decision log, relative to the workspace root.
const DECISIONS: &str = "docs/decisions.md";
/// The version ladder, relative to the workspace root.
const VERSIONS: &str = "docs/versions.md";
/// The heading of the Parked appendix, as it starts a line of `docs/versions.md`.
const APPENDIX: &str = "## Parked appendix";

/// The version table's Parked row, as the base has it. The Parked appendix is appended below it; this row is not
/// reflowed and not rewritten.
const VERSION_TABLE_PARKED_ROW: &str = "| Parked | (not part of \"complete\") Consoles, a general web game, \
     Google Play services, digital humans, visual-graph codegen (except logic-graph eject to Rust, placed in \
     v0.9.4 by ADR-15278, proposed), the WASM mod SDK, destruction level 3 (v1.2), VR hardware tests, and App \
     Store/TestFlight submission (owner-gated): parked, owner to place. iOS is a supported game platform for \
     iPhone and iPad (ADR-10926). Embedded Lua left this list on 2026-10-22 (v0.3.x candidate). |";

/// The last section of `docs/versions.md` before the appendix.
const LAST_SECTION_BEFORE: &str = "## Truth pass 2026-11-05 (ADR-2828)";

/// A kept row: `(the feature as the ADR and the appendix name it, the lane that builds it)`. These are not parked,
/// so a later pass must not re-park them (ADR-12195 point 1).
const KEPT: &[(&str, &str)] = &[
    ("own-stream recording", "v09-net-replay-rest-a"),
    ("cross-level demos", "v09-net-replay-rest-a"),
    ("old-protocol playback", "v09-net-replay-rest-a"),
    ("scrub bar", "v09-net-replay-rest-b"),
    ("chunk compression", "v08-ki-tools-pak-replay"),
    ("SP-39", "v09-navmesh-editor-tools"),
    ("per-polygon flags", "v08-level-nav-settings"),
    ("outline lakes", "v09-water-outline-lakes"),
    ("SP-21", "v09-agent-gen-csg"),
    ("ABI and signing", "v09-plugin-dynamic-ext-a"),
    ("ABI and signing", "v09-plugin-dynamic-ext-b"),
    ("ability replication", "v08-ability-replication"),
    ("visual dialogue editor", "conversation-graph-editor"),
];

/// A parked item of the plan's § 2.2 spec-excluded table.
struct Parked {
    /// The plan row (`N-28`, `L-08`, `W-25`, `S-23`, `S-24`, `S-25`).
    row: &'static str,
    /// The item as the ADR and the appendix name it.
    item: &'static str,
    /// The spec file that lists the item out of scope, and so the spec an un-park would cut.
    spec: &'static str,
    /// The words of the line that lists the item out of scope there, whitespace joined: the parked words only, so
    /// that an edit to another word of the same line does not trip the guard. Empty for the one row that
    /// no spec lists today (the cloud pair): its un-park cuts a new section, and the appendix says so.
    line: &'static str,
}

const PARKED: &[Parked] = &[
    Parked {
        row: "N-28",
        item: "predicted rigid bodies",
        spec: "docs/specs/73-client-prediction-reconciliation.md",
        line: "prediction of physics-simulated rigid bodies other than characters",
    },
    Parked {
        row: "N-28",
        item: "entropy coding",
        spec: "docs/specs/103-net-replay.md",
        line: "predicted rigid bodies, entropy coding, relay cluster, peer-to-peer mesh)",
    },
    Parked {
        row: "N-28",
        item: "relay cluster",
        spec: "docs/specs/103-net-replay.md",
        line: "predicted rigid bodies, entropy coding, relay cluster, peer-to-peer mesh)",
    },
    Parked {
        row: "N-28",
        item: "peer-to-peer mesh",
        spec: "docs/specs/103-net-replay.md",
        line: "predicted rigid bodies, entropy coding, relay cluster, peer-to-peer mesh)",
    },
    Parked {
        row: "L-08",
        item: "full-body IK retarget",
        spec: "docs/specs/85-retarget-crowds.md",
        line: "Full-body IK retargeting (chain IK on the target after transfer), finger curl mapping",
    },
    Parked {
        row: "L-08",
        item: "finger curl",
        spec: "docs/specs/85-retarget-crowds.md",
        line: "Full-body IK retargeting (chain IK on the target after transfer), finger curl mapping",
    },
    Parked {
        row: "L-08",
        item: "vertex-animation textures",
        spec: "docs/specs/85-retarget-crowds.md",
        line: "GPU animation (vertex-animation textures)",
    },
    Parked {
        row: "L-08",
        item: "motion-matching graph node",
        spec: "docs/specs/52-motion-matching.md",
        line: "motion-matching graph node",
    },
    Parked {
        row: "L-08",
        item: "GPU cloth",
        spec: "docs/specs/55-cloth-and-soft-body.md",
        line: "GPU solving",
    },
    // L-08 Hair (strands and groom) left the parked list under ADR-15803; checked positively below.
    // L-08 tearing left it under ADR-17299; checked positively below too.
    Parked {
        row: "W-25",
        item: "road bridges and tunnels",
        spec: "docs/specs/64-splines-polygons-roads.md",
        line: "bridges and tunnels generated from roads",
    },
    Parked {
        row: "W-25",
        item: "traffic",
        spec: "docs/specs/64-splines-polygons-roads.md",
        line: "Traffic lanes, lane graphs and traffic simulation",
    },
    Parked {
        row: "W-25",
        item: "rivers with flow",
        spec: "docs/specs/64-splines-polygons-roads.md",
        line: "rivers with flow simulation",
    },
    Parked {
        row: "W-25",
        item: "vertical 3D streaming cells",
        spec: "docs/specs/78-world-streaming.md",
        line: "Vertical (3D) cell addressing",
    },
    Parked {
        row: "W-25",
        item: "hole brush",
        spec: "docs/specs/82-terrain-editing.md",
        line: "Hole painting as a raster brush",
    },
    Parked {
        row: "W-25",
        item: "wind volumes",
        spec: "docs/specs/88-foliage-wind.md",
        line: "per-object wind field or wind volumes",
    },
    Parked {
        row: "W-25",
        item: "underwater ribbons",
        spec: "docs/specs/100-water-extras.md",
        line: "Ribbons under water",
    },
    Parked {
        row: "W-25",
        item: "wave run-up",
        spec: "docs/specs/87-water-finish.md",
        line: "a run-up/swash simulation",
    },
    Parked {
        row: "S-23",
        item: "lightning",
        spec: "docs/specs/99-weather-precipitation.md",
        line: "Lightning (bolts, flashes and the sky light they cast)",
    },
    Parked {
        row: "S-23",
        item: "lens rain",
        spec: "docs/specs/99-weather-precipitation.md",
        line: "Rain on the camera lens and screen droplets",
    },
    Parked {
        row: "S-23",
        item: "wall streaks",
        spec: "docs/specs/99-weather-precipitation.md",
        line: "Rain streaks running down walls and windows",
    },
    Parked {
        row: "S-23",
        item: "snow deformation",
        spec: "docs/specs/99-weather-precipitation.md",
        line: "Snow deformation (footprints, tire tracks)",
    },
    Parked {
        row: "S-23",
        item: "128³ cloud noise",
        spec: "docs/specs/99-weather-precipitation.md",
        line: "",
    },
    Parked {
        row: "S-23",
        item: "hero clouds",
        spec: "docs/specs/99-weather-precipitation.md",
        line: "",
    },
    Parked {
        row: "S-25",
        item: "cue router",
        spec: "docs/specs/53-abilities-attributes-effects.md",
        line: "A cue router (tag -> VFX/sound/shake table)",
    },
    Parked {
        row: "S-25",
        item: "split-screen camera composition",
        spec: "docs/specs/35-camera-framework.md",
        line: "split screen composition",
    },
    Parked {
        row: "S-25",
        item: "smart-object network claims",
        spec: "docs/specs/39-smart-objects-v2.md",
        line: "Network authority for claims",
    },
    Parked {
        row: "S-25",
        item: "per-instance overrides",
        spec: "docs/specs/37-per-entity-levels-layers-instances.md",
        line: "Per-instance property overrides are out of scope in v1",
    },
    Parked {
        row: "S-25",
        item: "fault injection",
        spec: "docs/specs/41-functional-tests-and-session-harness.md",
        line: "network fault injection",
    },
    Parked {
        row: "S-25",
        item: "vendor post-mortem SDKs",
        spec: "docs/specs/54-gpu-breadcrumbs-and-trace-markers.md",
        line: "Vendor post-mortem SDKs and GPU dump files",
    },
    Parked {
        row: "S-25",
        item: "VP9/AV1 alpha and HDR video",
        spec: "docs/specs/50-video-playback.md",
        line: "AV1 alpha channel",
    },
    Parked {
        row: "S-24",
        item: "marketplace",
        spec: "docs/specs/57-plugin-extension-api.md",
        // The kept S-24 row builds the signing half of this line, so the needle is the marketplace alone.
        line: "registry/marketplace",
    },
    Parked {
        row: "S-24",
        item: "Luau",
        spec: "docs/specs/84-lua-mods.md",
        line: "Luau as a second backend",
    },
];

/// Words a build brief's file name would carry if it were cut from the parked cell. Each names the parked
/// *addition*; a word that also names a feature that ships today (the wire's entropy stage, the single relay,
/// client prediction, AV1 decode, the per-edge cloth tear, portal tunnel sound (ADR-8416), the sim bridge, memory
/// footprints, the conversation editor) is left out, so a brief for a fix of a shipped feature does not match
/// ([`SHIPPED_BRIEF_NAMES`]).
const PARKED_BRIEF_WORDS: &[&str] = &[
    "predicted-rigid",
    "rigid-predict",
    "demo-entropy",
    "entropy-demo",
    "relay-cluster",
    "p2p-mesh",
    "peer-to-peer",
    "peer-mesh",
    "fullbody",
    "full-body",
    "body-ik-retarget",
    "finger-curl",
    "vertex-anim",
    "vat-texture",
    "matching-node",
    "gpu-cloth",
    "tear-remesh",
    "remesh-tear",
    "road-bridge",
    "road-tunnel",
    "traffic",
    "river-flow",
    "flow-river",
    "vertical-cell",
    "3d-cell",
    "vertical-stream",
    "hole-brush",
    "wind-volume",
    "underwater-ribbon",
    "ribbon-underwater",
    "runup",
    "run-up",
    "swash",
    "lightning",
    "lens-rain",
    "lens-droplet",
    "wall-streak",
    "snow-deform",
    "cloud-noise",
    "hero-cloud",
    "cue-router",
    "split-screen-comp",
    "splitscreen-comp",
    "net-claim",
    "claim-auth",
    "instance-override",
    "fault-inject",
    "postmortem",
    "post-mortem",
    "vp9-alpha",
    "av1-alpha",
    "alpha-video",
    "hdr-video",
    "video-hdr",
    "marketplace",
    "luau",
];

/// Brief file names for features that ship, which no word of [`PARKED_BRIEF_WORDS`] may match: portal tunnel
/// sound (ADR-8416), the sim bridge (spec 25), a memory-footprint pass, the conversation editor (ADR-3298), the
/// single relay and the per-edge cloth tear.
const SHIPPED_BRIEF_NAMES: &[&str] = &[
    "v09-audio-tunnel-sound-fix.job",
    "v09-portal-tunnel-occlusion.job",
    "v09-sim-bridge-fix.job",
    "v09-memory-footprint.job",
    "v09-mesh-footprint-budget.job",
    "v09-dialogue-editor-fix.job",
    "v09-dialogue-graph-layout.job",
    "v09-relay-fix.job",
    "v09-cloth-tear-fix.job",
];

/// The first word of [`PARKED_BRIEF_WORDS`] that the brief file name `file` carries, case-insensitively.
fn parked_word(file: &str) -> Option<&'static str> {
    let file = file.to_ascii_lowercase();
    PARKED_BRIEF_WORDS.iter().copied().find(|w| file.contains(w))
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// `text` with every run of whitespace made one space: a spec or an ADR wraps its sentences, a needle does not.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `text` names `needle`, case-insensitively, across line wraps.
fn names(text: &str, needle: &str) -> bool {
    flat(text).to_lowercase().contains(needle.to_lowercase().as_str())
}

/// The body of the park ADR, up to the next ADR heading, whitespace joined. Panics when the ADR is missing.
fn park_adr() -> String {
    let decisions = read(DECISIONS);
    let heading = format!("## ADR-{ADR}:");
    let start = decisions
        .find(&heading)
        .unwrap_or_else(|| panic!("{DECISIONS} has no `{heading}` heading: the park is not recorded"));
    let rest = &decisions[start..];
    let end = rest[1..].find("\n## ADR-").map_or(rest.len(), |i| i + 1);
    flat(&rest[..end])
}

/// The Parked appendix: from its heading to the end of `docs/versions.md`. Panics when it is missing.
fn appendix() -> String {
    let versions = read(VERSIONS);
    let start = versions
        .find(APPENDIX)
        .unwrap_or_else(|| panic!("{VERSIONS} has no `{APPENDIX}` heading"));
    versions[start..].to_string()
}

/// The section of `text` that starts at the line `heading` (`## 16. Out of scope`), up to the next `## ` heading.
fn section<'a>(text: &'a str, heading: &str) -> Option<&'a str> {
    let start = text.find(heading)?;
    let end = text[start + 1..]
        .find("\n## ")
        .map_or(text.len(), |i| start + 1 + i);
    Some(&text[start..end])
}

/// The number of a spec file's name (`docs/specs/73-client-prediction-reconciliation.md` is `73`).
fn spec_number(spec: &str) -> &str {
    let file = spec.rsplit('/').next().unwrap_or(spec);
    file.split('-').next().unwrap_or(file)
}

/// The first table row of `text` that starts with `| <row> |` and names `item`.
fn parked_row<'a>(text: &'a str, row: &str, item: &str) -> Option<&'a str> {
    let prefix = format!("| {row} |");
    text.lines()
        .find(|l| l.starts_with(prefix.as_str()) && names(l, item))
}

/// Every `.job` brief under `dir`, as paths relative to the workspace root.
fn briefs(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            briefs(&path, out);
        } else if path.extension().is_some_and(|e| e == "job")
            && let Ok(rel) = path.strip_prefix(repo_root())
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[test]
fn adr_12195_is_in_the_log_once_and_proposed() {
    let adrs = adr_index::parse(&read(DECISIONS));
    let mine: Vec<&adr_index::Adr> = adrs.iter().filter(|a| a.number == ADR).collect();
    assert_eq!(
        mine.len(),
        1,
        "ADR-{ADR} is numbered {} times; the park is recorded once",
        mine.len()
    );
    let adr = mine[0];
    assert_eq!(adr.date, "2026-12-01", "the ADR's date");
    assert!(
        adr.status.starts_with("proposed"),
        "Status is {:?}, not `proposed`",
        adr.status
    );
    assert!(
        adr.title.contains("O-SPECOUT"),
        "the title names the ruling: {:?}",
        adr.title
    );
    // ADR-10704 is a reserved number that stays unused: the park ADR does not cite it.
    let body = park_adr();
    assert!(
        !body.contains("ADR-10704"),
        "the park ADR cites ADR-10704, the number that stays unused"
    );
}

#[test]
fn the_park_adr_records_the_kept_rows_the_parked_rows_and_the_un_park_rule() {
    let adr = park_adr();
    for needle in [
        "O-SPECOUT",
        "ADR-10625",
        "ADR-10868",
        "I defer to your defaults",
        "2026-11-23",
        "ADR-8416",
        "ADR-11052",
        "ADR-10429",
        "ADR-10748",
        "ADR-3298",
        "specout_format_rows.rs",
    ] {
        assert!(adr.contains(needle), "ADR-{ADR} does not name {needle:?}");
    }
    for (item, lane) in KEPT {
        assert!(names(&adr, item), "ADR-{ADR} does not list the kept row {item:?}");
        assert!(
            adr.contains(lane),
            "ADR-{ADR} does not name the kept lane {lane:?} of {item:?}"
        );
    }
    for p in PARKED {
        assert!(
            names(&adr, p.item),
            "ADR-{ADR} does not list the parked item {:?} of row {}",
            p.item,
            p.row
        );
        assert!(adr.contains(p.row), "ADR-{ADR} does not name plan row {}", p.row);
    }
    for needle in [
        "project ruling in writing",
        "recorded in an ADR",
        "is not written now",
        "Parked appendix",
    ] {
        assert!(
            adr.contains(needle),
            "ADR-{ADR} point 4 (un-park) lacks {needle:?}"
        );
    }
}

#[test]
fn the_380_hour_cell_is_cut_into_no_build_lane() {
    let adr = park_adr();
    for needle in [
        "380 hours",
        "about 70 lanes",
        "cut into no build lane",
        "5 INDEX hours",
    ] {
        assert!(
            adr.contains(needle),
            "ADR-{ADR} point 2 (the cell) lacks {needle:?}"
        );
    }
    // The rule, held where the repo can see it: no in-repo brief is named for a parked family.
    let mut found = Vec::new();
    briefs(&repo_root().join("queue"), &mut found);
    for brief in &found {
        let file = brief.rsplit('/').next().unwrap_or(brief);
        if let Some(word) = parked_word(file) {
            panic!(
                "{brief} is named for a parked family ({word}); the 380-hour cell is cut into no build lane \
                 (ADR-{ADR} point 2). Un-park the family first: a project ruling in writing and an ADR."
            );
        }
    }
}

#[test]
fn no_parked_brief_word_names_a_shipped_feature() {
    for name in SHIPPED_BRIEF_NAMES {
        assert_eq!(
            parked_word(name),
            None,
            "the brief {name} is for a feature that ships, but the parked-family guard matches it"
        );
    }
    // The guard still catches a brief cut from the parked cell.
    for name in [
        "v09-road-tunnel.job",
        "v09-road-bridge-a.job",
        "v09-snow-deform.job",
        "v09-luau.job",
    ] {
        assert!(
            parked_word(name).is_some(),
            "the parked brief {name} is not caught"
        );
    }
}

#[test]
fn the_built_dialogue_editor_is_a_kept_row_not_a_parked_one() {
    let appendix = appendix();
    let parked_table = appendix
        .split("### Parked rows")
        .nth(1)
        .unwrap_or_else(|| panic!("the appendix has no `### Parked rows` table"));
    for word in ["dialogue editor", "conversation-graph editor"] {
        assert!(
            !names(parked_table, word),
            "the Parked rows table lists the {word:?}, which spec 56 § 13 builds (ADR-3298)"
        );
    }
    let kept_table = appendix
        .split("### Kept rows")
        .nth(1)
        .and_then(|t| t.split("### Parked rows").next())
        .unwrap_or_else(|| panic!("the appendix has no `### Kept rows` table"));
    let row = parked_row(kept_table, "S-25", "visual dialogue editor")
        .unwrap_or_else(|| panic!("the Kept rows table has no S-25 row for the visual dialogue editor"));
    for needle in ["ADR-3298", "spec 56 § 13", "conversation_panel"] {
        assert!(
            row.contains(needle),
            "the kept dialogue editor row lacks {needle:?}: {row}"
        );
    }
    // What the row names ships: spec 56 § 13 is the panel, and § 11 no longer lists it out of scope.
    let spec = read("docs/specs/56-dialogue-and-subtitles.md");
    let built = section(&spec, "## 13. Conversation graph editor (ADR-3298)")
        .unwrap_or_else(|| panic!("spec 56 has no § 13 conversation graph editor section"));
    assert!(
        built.contains("regia_editor::conversation_panel"),
        "spec 56 § 13 names the panel"
    );
    let scope = section(&spec, "## 11. Out of scope").unwrap_or_else(|| panic!("spec 56 has no § 11"));
    assert!(
        !names(scope, "Visual conversation-graph editor;"),
        "spec 56 § 11 still lists the built conversation-graph editor as out of scope"
    );
    let adr = park_adr();
    assert!(
        !names(&adr, "HDR video, visual dialogue editor)"),
        "ADR-{ADR} point 1 still parks the visual dialogue editor"
    );
}

#[test]
fn versions_md_ends_with_the_parked_appendix_and_keeps_its_rows() {
    let versions = read(VERSIONS);
    let count = versions.matches(APPENDIX).count();
    assert_eq!(
        count, 1,
        "{VERSIONS} has {count} `{APPENDIX}` headings; one Parked appendix"
    );
    let appendix = appendix();
    let after = &appendix[APPENDIX.len()..];
    assert!(
        !after.contains("\n## "),
        "a `## ` section follows the Parked appendix; the appendix is appended last"
    );
    let before = &versions[..versions.len() - appendix.len()];
    assert!(
        before.lines().any(|l| l == VERSION_TABLE_PARKED_ROW),
        "the version table's Parked row changed; the appendix is appended and nothing above it is reflowed"
    );
    assert!(
        before.contains(LAST_SECTION_BEFORE),
        "the last section before the appendix is `{LAST_SECTION_BEFORE}`"
    );
    assert!(
        !before.contains(&format!("ADR-{ADR}")),
        "the text before the appendix names ADR-{ADR}; only the appendix may"
    );
}

#[test]
fn the_appendix_lists_every_kept_lane_and_every_parked_item_with_its_spec() {
    let appendix = appendix();
    for needle in [
        "ADR-12195",
        "ADR-10625",
        "ADR-10868",
        "380 hours",
        "not part of \"complete\"",
    ] {
        assert!(appendix.contains(needle), "the appendix lacks {needle:?}");
    }
    for (item, lane) in KEPT {
        let row = appendix
            .lines()
            .find(|l| l.starts_with('|') && names(l, item))
            .unwrap_or_else(|| panic!("the appendix has no row for the kept item {item:?}"));
        assert!(
            row.contains(lane),
            "the kept row for {item:?} does not name its lane {lane:?}: {row}"
        );
    }
    for p in PARKED {
        let row = parked_row(&appendix, p.row, p.item).unwrap_or_else(|| {
            panic!(
                "the appendix has no {} row for the parked item {:?}",
                p.row, p.item
            )
        });
        let spec = format!("spec {}", spec_number(p.spec));
        assert!(
            row.contains(spec.as_str()),
            "the {} row for {:?} does not name {spec} (the spec an un-park would cut): {row}",
            p.row,
            p.item
        );
    }
}

#[test]
fn every_spec_still_lists_its_parked_item_out_of_scope() {
    // The appendix is read first, so this test fails on a tree without the park, like the others.
    let appendix = appendix();
    assert!(
        appendix.contains("is not written"),
        "the appendix says the un-park spec is not written"
    );
    for p in PARKED.iter().filter(|p| !p.line.is_empty()) {
        let spec = flat(&read(p.spec));
        assert!(
            spec.contains(p.line),
            "{} no longer lists {:?} out of scope ({:?}); a parked item leaves its spec only with a project ruling \
             in writing, an ADR that records it and a changed row in the Parked appendix (ADR-{ADR} point 4)",
            p.spec,
            p.item,
            p.line
        );
    }
    // The cloud pair is in no spec's out-of-scope list today, and the appendix says so.
    let weather = read("docs/specs/99-weather-precipitation.md");
    let scope = section(&weather, "## 16. Out of scope")
        .unwrap_or_else(|| panic!("spec 99 has no `## 16. Out of scope` section"));
    for word in ["cloud noise", "hero cloud"] {
        assert!(
            !names(scope, word),
            "spec 99 § 16 now lists {word:?}; the appendix's cloud row must name that line"
        );
    }
}

#[test]
fn l08_hair_was_unparked_by_adr_15803() {
    let decisions = read(DECISIONS);
    assert!(
        decisions.contains("## ADR-15803:"),
        "ADR-15803 must record the un-park of L-08 Hair"
    );
    let appendix = appendix();
    let kept_table = appendix
        .split("### Kept rows")
        .nth(1)
        .and_then(|t| t.split("### Parked rows").next())
        .expect("Kept rows table");
    let parked_table = appendix
        .split("### Parked rows")
        .nth(1)
        .expect("Parked rows table");
    let kept_row = parked_row(kept_table, "L-08", "hair")
        .expect("Kept rows table must list the un-parked L-08 Hair row");
    assert!(
        kept_row.contains("ADR-15803") && kept_row.contains("v098-hair-groom-format-import"),
        "Kept L-08 Hair row must cite ADR-15803 and v098-hair-groom-format-import: {kept_row}"
    );
    assert!(
        parked_row(parked_table, "L-08", "hair").is_none(),
        "Parked rows table must no longer list L-08 Hair after ADR-15803"
    );
    let spec55 = read("docs/specs/55-cloth-and-soft-body.md");
    let scope = section(&spec55, "## 13. Out of scope").expect("spec 55 § 13");
    assert!(
        scope.contains("ADR-15803") && scope.contains("docs/formats/groom.md"),
        "spec 55 § 13 must record the un-parked groom format and ADR-15803"
    );
}

#[test]
fn l08_tearing_was_unparked_by_adr_17299() {
    let decisions = read(DECISIONS);
    assert!(
        decisions.contains("## ADR-17299:"),
        "ADR-17299 must record the un-park of L-08 tearing"
    );
    let appendix = appendix();
    let kept_table = appendix
        .split("### Kept rows")
        .nth(1)
        .and_then(|t| t.split("### Parked rows").next())
        .expect("Kept rows table");
    let parked_table = appendix
        .split("### Parked rows")
        .nth(1)
        .expect("Parked rows table");
    let kept_row = parked_row(kept_table, "L-08", "tearing")
        .expect("Kept rows table must list the un-parked L-08 tearing row");
    assert!(
        kept_row.contains("ADR-17299"),
        "Kept L-08 tearing row must cite ADR-17299: {kept_row}"
    );
    assert!(
        parked_row(parked_table, "L-08", "tearing").is_none(),
        "Parked rows table must no longer list L-08 tearing after ADR-17299"
    );
    let spec55 = read("docs/specs/55-cloth-and-soft-body.md");
    let scope = section(&spec55, "## 13. Out of scope").expect("spec 55 § 13");
    assert!(
        scope.contains("ADR-17299"),
        "spec 55 § 13 must record the un-parked tearing and ADR-17299"
    );
}
