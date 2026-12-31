// SPDX-License-Identifier: MPL-2.0
//! Truth pass on documentation status rows.
//!
//! A status row is true when the code it describes is in the tree. Four groups of rows were not:
//!
//! * **macOS** (catalog rows FI-19, FI-20, SP-01). macOS is a shipping platform since ADR-8821
//!   (Apple Silicon, macOS 13 or later; the runtime, the editor and the `regia` CLI; the Mac pass
//!   blocks the gate, `docs/06` § 22a). Spec, book and top-level rows that still called it
//!   testing-only described the ADR-264 bring-up, which ADR-8821 supersedes. Every reworded row
//!   cites a built file that carries macOS, and no scanned row may call macOS testing-only again.
//! * **Spec statuses** (catalog rows FI-11, FI-15, SP-27, SP-34; ADR-12427). Specs 41 and 67 said
//!   "proposed" in their `Status:` line while their own as-built text and the crates say built,
//!   and spec 25's interface rows 10 and 11 said proposed while `regia_detsim` and
//!   `regia_world_geom` are crates in the workspace. Each status now starts with "built" and cites
//!   the files that carry the code.
//! * **Format plan rows that said proposed but are built.** Spec 12 § 4a keeps the plan row of
//!   each format change and, further down, its landing row. Eight plan rows still read
//!   "proposed" while `docs/formats/format-hashes.ron` holds the built family and a crate defines
//!   its version. Each now reads built and cites the file that defines the version; the test ties
//!   the row, the hash table and the code together. The rows are listed, not found by scanning
//!   for the word: a built family can still have an unbuilt plan row (`lobby-keys` 2 → 3 and
//!   `rules-ron`'s `allow_save` are proposed and not in the code), and `rig-graph` and
//!   `modeling-document` keep the word for their design ADR beside an as-built status.
//! * **Voxel** (catalog rows FI-30, SP-05). Spec 122's status is the park-or-signature note
//!   (O-VOXEL, ADR-10625 point 4), now resolved by the signature that § 18 records. The note
//!   names the voxel-named code that is not the core (the cooked far proxy, the HLOD volumes) and
//!   says that only V-01 and V-02, `crates/regia_voxel_core`, are built. The crate may exist only
//!   while § 18 records a signature, `voxel-field` is a frozen format and no longer a proposed one,
//!   and the volume-mesh page documents the dual-contouring mesher and says the rest of spec 122
//!   is not built.
//!
//! The tests read the tree as it is. Nothing here changes code, a format or an agent surface.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read(root: &Path, file: &str) -> String {
    std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("reading {file}: {e}"))
}

/// The one line of `text` that contains `needle`, or what is wrong with the file for that needle.
fn one_line<'a>(text: &'a str, file: &str, needle: &str) -> Result<&'a str, String> {
    let mut hits = text.lines().filter(|line| line.contains(needle));
    match (hits.next(), hits.next()) {
        (Some(only), None) => Ok(only),
        (None, _) => Err(format!("{file}: no line contains {needle:?}")),
        (Some(_), Some(_)) => Err(format!("{file}: more than one line contains {needle:?}")),
    }
}

/// The last cell of a markdown table row (the status cell of the spec 12 tables).
fn last_cell(line: &str) -> &str {
    let trimmed = line.trim_end().trim_end_matches('|').trim_end();
    trimmed.rsplit(" | ").next().unwrap_or(trimmed)
}

/// How a row may spell a built file in backticks: from the repository root, or (the unsafe
/// inventory of `docs/06` § 14) from its crate. The two spellings of `path`, or only the first
/// when it is not under `crates/<crate>/`.
fn spellings(path: &str) -> Vec<String> {
    let mut spelled = vec![format!("`{path}`")];
    if let Some(rest) = path.strip_prefix("crates/")
        && let Some(slash) = rest.find('/')
    {
        spelled.push(format!("`{}`", &rest[slash + 1..]));
    }
    spelled
}

/// Whether `line` still describes macOS as the ADR-264 bring-up: it names a Mac and says the
/// platform is for testing or that its release is deferred.
fn calls_macos_testing_only(line: &str) -> bool {
    const STALE: [&str; 4] = [
        "testing only",
        "testing-only",
        "release deferred",
        "deferred for release",
    ];
    let lower = line.to_lowercase();
    let mentions_mac = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word == "macos" || word == "mac");
    mentions_mac && STALE.iter().any(|phrase| lower.contains(phrase))
}

// ---- macOS (ADR-8821) -------------------------------------------------------------------------

/// The macOS half of the platform seam (`docs/04-conventions.md` § 8).
const PLATFORM_MACOS: &str = "crates/regia_platform/src/platform/macos.rs";
/// The renderer's macOS platform file (Metal).
const RENDER_MACOS: &str = "crates/regia_render/src/platform/macos.rs";
/// `regia package --platform macos`: the arm64 `.app` and `.dmg` (ADR-8827).
const PACKAGE_MACOS: &str = "crates/regia_cli/src/commands/package_macos.rs";
/// The editor's AppKit half of the native macOS menu bar (ADR-10152).
const EDITOR_MACOS: &str = "crates/regia_editor/src/os_input_macos.rs";
/// `regia doctor`, whose host check has the macOS branch.
const DOCTOR: &str = "crates/regia_cli/src/commands/doctor.rs";

/// A status row reworded for macOS.
struct MacRow {
    file: &'static str,
    /// Matches one line of `file`, before and after the change.
    needle: &'static str,
    /// The built file the row cites.
    cites: &'static str,
}

const MAC_ROWS: &[MacRow] = &[
    // Top-level status rows.
    MacRow {
        file: "README.md",
        needle: "| macOS Apple silicon (Metal) |",
        cites: PACKAGE_MACOS,
    },
    MacRow {
        file: "docs/00-vision.md",
        needle: "| macOS (Apple",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/00-vision.md",
        needle: "builds; macOS on Apple Silicon is a shipping platform",
        cites: PACKAGE_MACOS,
    },
    MacRow {
        file: "docs/00-vision.md",
        needle: "Every milestone builds for the four targets",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/00-vision.md",
        needle: "play → `regia package` for",
        cites: PACKAGE_MACOS,
    },
    MacRow {
        file: "docs/05-milestones.md",
        needle: "**Platforms.**",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/05-milestones.md",
        needle: "and iOS a supported game platform (ADR-10926);",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/05-milestones.md",
        needle: "the Steam Deck, and macOS (a shipping platform",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/versions.md",
        needle: "and the partner game track remains separate.",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/perf-budgets.md",
        needle: "macOS 26.6 | `ssh mac-host`",
        cites: RENDER_MACOS,
    },
    MacRow {
        file: "docs/showcase-plan.md",
        needle: "with a Steam Deck check on Linux",
        cites: PLATFORM_MACOS,
    },
    // The unsafe inventory of docs/06 § 14. Its last cell may hold backticked test names only, so
    // these rows cite the file in their own `File` column (relative to the crate).
    MacRow {
        file: "docs/06-testing-and-ci.md",
        needle: "| regia_platform | `src/platform/macos.rs` | 3 |",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/06-testing-and-ci.md",
        needle: "| regia_platform | `src/platform/desktop.rs` | 1 |",
        cites: "crates/regia_platform/src/platform/desktop.rs",
    },
    MacRow {
        file: "docs/06-testing-and-ci.md",
        needle: "| regia_render | `src/platform/macos.rs` | 2 |",
        cites: RENDER_MACOS,
    },
    MacRow {
        file: "docs/06-testing-and-ci.md",
        needle: "runs its golden",
        cites: RENDER_MACOS,
    },
    MacRow {
        file: "docs/06-testing-and-ci.md",
        needle: "| Apple M1 (8 GB) |",
        cites: RENDER_MACOS,
    },
    MacRow {
        file: "docs/starter-content/README.md",
        needle: "`regia upgrade-project` support. macOS",
        cites: PLATFORM_MACOS,
    },
    // Book.
    MacRow {
        file: "book/introduction.md",
        needle: "| [macOS](user-guide/macos.md) (Apple Silicon",
        cites: PACKAGE_MACOS,
    },
    MacRow {
        file: "book/user-guide/editor-launcher.md",
        needle: "the editor's native menu bar there is",
        cites: EDITOR_MACOS,
    },
    MacRow {
        file: "book/agents/editor-preferences.md",
        needle: "`[platforms.<os>]` table each for",
        cites: PACKAGE_MACOS,
    },
    MacRow {
        file: "book/agents/editor-launch.md",
        needle: "invalidates cached results.",
        cites: DOCTOR,
    },
    // Specs.
    MacRow {
        file: "docs/specs/13-renderer.md",
        needle: "| Metal |",
        cites: RENDER_MACOS,
    },
    MacRow {
        file: "docs/specs/32-asset-validation-and-audit.md",
        needle: "nothing special.",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/40-content-chunks-dlc-asset-packs.md",
        needle: "local and HTTP sources work, no store source.",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/41-functional-tests-and-session-harness.md",
        needle: "- macOS: ",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/50-video-playback.md",
        needle: "| Same software path. |",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/51-curve-tables-and-choosers.md",
        needle: "Pure CPU data code; identical on Linux, Windows, Android aarch64",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/52-motion-matching.md",
        needle: "| Same safe module;",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/53-abilities-attributes-effects.md",
        needle: "Pure CPU, no platform code: Linux, Windows and Android aarch64 build the same source",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/54-gpu-breadcrumbs-and-trace-markers.md",
        needle: "same core path",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/55-cloth-and-soft-body.md",
        needle: "**macOS**",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/56-dialogue-and-subtitles.md",
        needle: "nothing macOS-specific.",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/57-plugin-extension-api.md",
        needle: "dev dynamic extensions work as on Linux",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/58-openxr.md",
        needle: "Simulator backend and pure tests only",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/59-voice-chat.md",
        needle: "CoreAudio through cpal",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/60-dcc-scene-feed.md",
        needle: "| same as Linux | Unix socket |",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/61-starter-content-and-sample-game.md",
        needle: "the template contract runs there",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/70-net-model-authority-messages.md",
        needle: "builds and runs the loopback tests.",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/78-world-streaming.md",
        needle: "and on the Mac where the workspace already builds",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/79-dynamic-gi.md",
        needle: ":** as Linux.",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/80-matgraph-remainder.md",
        needle: "does not include the editor). macOS:",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/81-ui-designer.md",
        needle: "designer is editor-only (desktop: Linux, Windows;",
        cites: EDITOR_MACOS,
    },
    MacRow {
        file: "docs/specs/84-lua-mods.md",
        needle: "macOS: builds like Linux",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/85-retarget-crowds.md",
        needle: "- macOS: ",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/88-foliage-wind.md",
        needle: "macOS builds as before",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/89-lobbies.md",
        needle: ":** as Linux.",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/98-visibility-buffer.md",
        needle: "the same code path",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/99-weather-precipitation.md",
        needle: "- Steam Deck: the Deck row. macOS builds as before",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/120-net-next-generation.md",
        needle: "| Q6 | Platforms for the net bars?",
        cites: PLATFORM_MACOS,
    },
    MacRow {
        file: "docs/specs/127-live-co-editing.md",
        needle: "The editor is desktop-only (Linux, Windows;",
        cites: EDITOR_MACOS,
    },
    MacRow {
        file: "docs/specs/127-polygon-modeling.md",
        needle: "per AGENTS § 1.10",
        cites: PLATFORM_MACOS,
    },
];

/// What is wrong with one reworded macOS row: it must call macOS a shipping platform by ADR-8821,
/// cite a built file and no longer describe the ADR-264 bring-up.
fn mac_row_problems(root: &Path, row: &MacRow) -> Vec<String> {
    let text = read(root, row.file);
    let line = match one_line(&text, row.file, row.needle) {
        Ok(line) => line,
        Err(problem) => return vec![problem],
    };
    let mut problems = Vec::new();
    if calls_macos_testing_only(line) {
        problems.push(format!(
            "{}: {:?} still describes the ADR-264 bring-up",
            row.file, row.needle
        ));
    }
    for said in ["ADR-8821", "shipping platform"] {
        if !line.contains(said) {
            problems.push(format!("{}: {:?} does not say {said:?}", row.file, row.needle));
        }
    }
    if !spellings(row.cites).iter().any(|spelled| line.contains(spelled)) {
        problems.push(format!(
            "{}: {:?} does not cite the built file {}",
            row.file, row.needle, row.cites
        ));
    }
    if !root.join(row.cites).is_file() {
        problems.push(format!(
            "{}: cites {}, which is not a file in the tree",
            row.file, row.cites
        ));
    }
    problems
}

/// Top-level documents the macOS scan leaves alone, each with who owns its wording.
const DOCS_NOT_SCANNED: &[(&str, &str)] = &[
    (
        "decisions.md",
        "the decision record: ADR-264's own title is history and is never edited",
    ),
    (
        "decisions-index.md",
        "generated from the decision record by `cargo xtask adr-index`",
    ),
    ("progress.md", "the dated build log"),
    ("plan-v0.2.0.md", "a closed plan"),
    (
        "v05-owner-release-packet.md",
        "the v0.5 release decision packet, a dated record",
    ),
    (
        "master-plan.md",
        "its § 2 snapshot and pinned platform tables are dated; its platform scope note reads them as ADR-8821",
    ),
];

/// Adds the markdown files under `root/dir` to `out`, as `prefix`-relative paths. `top_only`
/// reads no subdirectory; a `reference` directory is never read (generated pages).
fn markdown_files(root: &Path, dir: &str, prefix: &str, top_only: bool, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if !top_only && name != "reference" {
                let sub = format!("{dir}{name}/");
                let sub_prefix = format!("{prefix}{name}/");
                markdown_files(root, &sub, &sub_prefix, false, out);
            }
        } else if name.ends_with(".md") {
            out.push(format!("{prefix}{name}"));
        }
    }
}

/// The living documents the macOS scan reads: the README, the top-level `docs/*.md` except the
/// records above, the top-level specs, the starter-content README and the book.
fn scanned_files(root: &Path) -> Vec<String> {
    let not_scanned: Vec<String> = DOCS_NOT_SCANNED
        .iter()
        .map(|(name, _)| format!("docs/{name}"))
        .collect();
    let mut files = Vec::new();
    markdown_files(root, "", "", true, &mut files);
    markdown_files(root, "docs/", "docs/", true, &mut files);
    markdown_files(root, "docs/specs/", "docs/specs/", true, &mut files);
    markdown_files(
        root,
        "docs/starter-content/",
        "docs/starter-content/",
        true,
        &mut files,
    );
    markdown_files(root, "book/", "book/", false, &mut files);
    // A dated record is a top-level `docs/<name>.md`; specs and other folders are always read.
    let is_record = |file: &String| {
        file.starts_with("docs/") && file.matches('/').count() == 1 && not_scanned.contains(file)
    };
    files.retain(|file| !is_record(file));
    files.sort();
    files.dedup();
    files
}

/// No row of a scanned file is exempt.
#[test]
fn no_scanned_row_calls_macos_testing_only() {
    let root = repo_root();
    let mut stale = Vec::new();
    for file in scanned_files(&root) {
        for (index, line) in read(&root, &file).lines().enumerate() {
            if calls_macos_testing_only(line) {
                stale.push(format!("{file}:{}: {line}", index + 1));
            }
        }
    }
    assert!(
        stale.is_empty(),
        "macOS is a shipping platform (ADR-8821); these rows still describe the ADR-264 bring-up:\n{}",
        stale.join("\n")
    );
}

// ---- Format plan rows that said proposed but are built ------------------------------------------

/// A spec 12 § 4a plan row whose status cell said "proposed" while the format was built.
struct FormatRow {
    /// The registry name: the key of `docs/formats/format-hashes.ron`.
    family: &'static str,
    /// The built file that defines the format's version constant.
    file: &'static str,
    version_const: &'static str,
    /// Matches the row's leading cells, before and after the change.
    needle: &'static str,
}

const FORMAT_ROWS: &[FormatRow] = &[
    FormatRow {
        family: "editor-layout",
        file: "crates/regia_editor/src/editor_layout.rs",
        version_const: "EDITOR_LAYOUT_FORMAT_VERSION",
        needle: "| `editor-layout` | 2 → 3 (panel instances",
    },
    FormatRow {
        family: "matgraph",
        file: "crates/regia_matgraph/src/format.rs",
        version_const: "MATGRAPH_FORMAT_VERSION",
        needle: "| `matgraph` | v5 fold: `ParamDecl`",
    },
    FormatRow {
        family: "sequence",
        file: "crates/regia_framework/src/sequencer/asset.rs",
        version_const: "SEQUENCE_FORMAT_VERSION",
        needle: "| `sequence` | 5 → 6 (`Event` channel keys",
    },
    FormatRow {
        family: "theme",
        file: "crates/regia_ui/src/theme/file.rs",
        version_const: "THEME_FORMAT_VERSION",
        needle: "| `theme` | 1 → 2 (`focus_visible` layer",
    },
    FormatRow {
        family: "audio-buses",
        file: "crates/regia_audio/src/bus.rs",
        version_const: "AUDIO_BUSES_FORMAT_VERSION",
        needle: "| `audio-buses` (`config/audio.ron`) | new v1; the versionless shape is v0",
    },
    FormatRow {
        family: "vfx",
        file: "crates/regia_vfx/src/format.rs",
        version_const: "VFX_FORMAT_VERSION",
        needle: "| `vfx` | v8 fold: `SystemModule::bounds`",
    },
    FormatRow {
        family: "logic-graph-ref",
        file: "crates/regia_ai/src/logic/graph_ref.rs",
        version_const: "LOGIC_GRAPH_REF_FORMAT_VERSION",
        needle: "| `logic-graph-ref` | new v1 (reflected component for prefab logic",
    },
    FormatRow {
        family: "audio-buses",
        file: "crates/regia_audio/src/bus.rs",
        version_const: "AUDIO_BUSES_FORMAT_VERSION",
        needle: "| `audio-buses` v1 fold: send tap",
    },
];

const ASSETS_SPEC: &str = "docs/specs/12-assets.md";
const FORMAT_HASHES: &str = "docs/formats/format-hashes.ron";

/// The version `docs/formats/format-hashes.ron` records for a built `family`, or `None` when the
/// family has no row.
fn hashed_version(hashes: &str, family: &str) -> Option<u32> {
    let head = format!("\"{family}\": (");
    let mut lines = hashes.lines().skip_while(|line| line.trim() != head.as_str());
    lines.next()?;
    lines
        .next()?
        .trim()
        .strip_prefix("version: ")?
        .trim_end_matches(',')
        .parse::<u32>()
        .ok()
}

/// What is wrong with one format plan row: its status cell says built and cites the file whose
/// version constant equals the version the hash table records.
fn format_row_problems(root: &Path, row: &FormatRow) -> Vec<String> {
    let spec = read(root, ASSETS_SPEC);
    let line = match one_line(&spec, ASSETS_SPEC, row.needle) {
        Ok(line) => line,
        Err(problem) => return vec![problem],
    };
    let status = last_cell(line);
    let mut problems = Vec::new();
    if !status.starts_with("built") {
        problems.push(format!(
            "{ASSETS_SPEC}: `{}` says {status:?}, not built",
            row.family
        ));
    }
    if status.contains("proposed") {
        problems.push(format!(
            "{ASSETS_SPEC}: `{}` still says proposed: {status:?}",
            row.family
        ));
    }
    if !status.contains(&format!("`{}`", row.file)) {
        problems.push(format!(
            "{ASSETS_SPEC}: `{}` does not cite {}",
            row.family, row.file
        ));
    }
    let Some(version) = hashed_version(&read(root, FORMAT_HASHES), row.family) else {
        problems.push(format!(
            "{ASSETS_SPEC}: `{}` is called built but has no row in {FORMAT_HASHES}",
            row.family
        ));
        return problems;
    };
    let expected = format!("const {}: u32 = {version};", row.version_const);
    if !read(root, row.file).contains(&expected) {
        problems.push(format!(
            "{}: `{}` is at version {version} in {FORMAT_HASHES}, but the file lacks {expected:?}",
            row.file, row.family
        ));
    }
    problems
}

// ---- Spec statuses that said proposed but are built --------------------------------------------

/// A spec status that said "proposed" while its code is in the tree: the `Status:` line of a
/// spec, or the status cell of an interface table row.
struct SpecRow {
    file: &'static str,
    /// Matches the table row before and after the change; `None` reads the spec's `Status:` line.
    needle: Option<&'static str>,
    /// The built files the status cites, each a file in the tree.
    cites: &'static [&'static str],
}

const SPEC_ROWS: &[SpecRow] = &[
    SpecRow {
        file: "docs/specs/41-functional-tests-and-session-harness.md",
        needle: None,
        cites: &[
            "crates/regia_framework/src/functional/mod.rs",
            "crates/regia_test_utils/src/functional.rs",
            "crates/regia_cli/src/commands/test.rs",
        ],
    },
    SpecRow {
        file: "docs/specs/67-procedural-graph-editor.md",
        needle: None,
        cites: &["crates/regia_editor/src/procgen/mod.rs"],
    },
    SpecRow {
        file: "docs/specs/25-sim-bridge.md",
        needle: Some("| 10 | Deterministic sim kit |"),
        cites: &["crates/regia_detsim/src/lib.rs", "xtask/src/det_scan.rs"],
    },
    SpecRow {
        file: "docs/specs/25-sim-bridge.md",
        needle: Some("| 11 | World geometry for the sim |"),
        cites: &["crates/regia_world_geom/src/lib.rs"],
    },
];

/// What is wrong with one spec status: it must start with "built", no longer say proposed as
/// its status, and cite every built file, each of which is in the tree.
fn spec_row_problems(root: &Path, row: &SpecRow) -> Vec<String> {
    let text = read(root, row.file);
    let (what, status) = match row.needle {
        Some(needle) => match one_line(&text, row.file, needle) {
            Ok(line) => (needle, last_cell(line)),
            Err(problem) => return vec![problem],
        },
        None => match text.lines().find(|line| line.starts_with("Status: ")) {
            Some(line) => ("Status:", &line["Status: ".len()..]),
            None => return vec![format!("{}: no `Status:` line", row.file)],
        },
    };
    let mut problems = Vec::new();
    if !status.starts_with("built") {
        problems.push(format!("{}: {what:?} says {status:?}, not built", row.file));
    }
    for path in row.cites {
        if !status.contains(&format!("`{path}`")) {
            problems.push(format!(
                "{}: {what:?} does not cite the built file {path}",
                row.file
            ));
        }
        if !root.join(path).is_file() {
            problems.push(format!(
                "{}: cites {path}, which is not a file in the tree",
                row.file
            ));
        }
    }
    problems
}

// ---- Voxel (O-VOXEL) --------------------------------------------------------------------------

const VOXEL_SPEC: &str = "docs/specs/122-voxel-core.md";

/// The voxel-named code in the tree. None of it is the spec 122 core.
const VOXEL_BUILT: [&str; 3] = [
    "crates/regia_asset_pipeline/src/voxel_far_cook.rs",
    "crates/regia_render/src/visbuffer/voxel_far.rs",
    "crates/regia_world/src/hlod_voxels.rs",
];

/// The user-guide page of the volume mesher, and the mesher it documents.
const VOLUME_MESH_PAGE: &str = "book/user-guide/volume-mesh.md";
const VOLUME_MESHER: &str = "crates/regia_terrain/src/volume_mesh.rs";

/// The paragraph that opens with `Status:` in a spec.
fn status_block(spec: &str) -> &str {
    let rest = &spec[spec.find("Status: ").expect("a Status: paragraph")..];
    &rest[..rest.find("\n\n").unwrap_or(rest.len())]
}

/// The voxel core crate (spec 122 V-01); it may exist only once § 18 records a partner game's signature.
const VOXEL_CORE: &str = "crates/regia_voxel_core";

/// What is wrong with the voxel status note: it resolves the park-or-signature item by the
/// signature § 18 records, it names the voxel-named code that is not the core, the core crate
/// exists only with that signature, and `voxel-field` is a frozen format, not a proposed one.
fn voxel_problems(root: &Path) -> Vec<String> {
    let spec = read(root, VOXEL_SPEC);
    let status = status_block(&spec);
    let mut problems = Vec::new();
    for said in ["Status: proposed", "V-01 and V-02 are built", "are not."] {
        if !status.contains(said) {
            problems.push(format!("{VOXEL_SPEC}: the status no longer says {said:?}"));
        }
    }
    for said in [
        "O-VOXEL",
        "ADR-10625",
        "2026-12-12",
        "signed on",
        "not parked in writing",
    ] {
        if !status.contains(said) {
            problems.push(format!(
                "{VOXEL_SPEC}: the status does not resolve the park-or-signature note, it lacks {said:?}"
            ));
        }
    }
    let signed = match one_line(&spec, VOXEL_SPEC, "**Sign-off record**") {
        Ok(line) => line.contains("Signed:"),
        Err(problem) => {
            problems.push(problem);
            false
        }
    };
    for path in VOXEL_BUILT {
        if !status.contains(path) {
            problems.push(format!("{VOXEL_SPEC}: the status does not name {path}"));
        }
        if !root.join(path).is_file() {
            problems.push(format!("{path} is not a file in the tree"));
        }
    }
    let core_built = root.join(VOXEL_CORE).join("Cargo.toml").is_file();
    if core_built && !signed {
        problems.push(format!(
            "{VOXEL_CORE} exists but {VOXEL_SPEC} § 18 records no signature: no voxel core before O-VOXEL is signed"
        ));
    }
    if !core_built {
        problems.push(format!(
            "{VOXEL_SPEC}: the status says V-01 and V-02 are built, but {VOXEL_CORE} is not a crate in the tree"
        ));
    }
    if !status.contains(&format!("`{VOXEL_CORE}`")) {
        problems.push(format!("{VOXEL_SPEC}: the status does not name `{VOXEL_CORE}`"));
    }
    let hashes = read(root, FORMAT_HASHES);
    if !hashes.contains("\"voxel-field\"") {
        problems.push(format!(
            "{FORMAT_HASHES} holds no `voxel-field` row: the built format is not frozen"
        ));
    }
    let register = read(root, "docs/formats/proposed-formats.ron");
    if register.contains("name: \"voxel-field\"") {
        problems.push("docs/formats/proposed-formats.ron still lists the built `voxel-field`".to_owned());
    }
    // The volume-mesh page documents the dual-contouring mesher, which is built, and says only
    // the core crate of spec 122 is; voxel terrain stays partial on that page until the rest exists.
    let page = read(root, VOLUME_MESH_PAGE);
    for said in [
        "`regia_terrain::volume_mesh`",
        "`regia_voxel_core`",
        "The rest of spec 122 is not in",
    ] {
        if !page.contains(said) {
            problems.push(format!("{VOLUME_MESH_PAGE} no longer says {said:?}"));
        }
    }
    if !root.join(VOLUME_MESHER).is_file() {
        problems.push(format!(
            "{VOLUME_MESH_PAGE} documents {VOLUME_MESHER}, which is not a file in the tree"
        ));
    }
    let spec = read(root, ASSETS_SPEC);
    let row = one_line(&spec, ASSETS_SPEC, "`voxel-field`: `<map>.voxfield`")
        .unwrap_or_else(|problem| panic!("{problem}"));
    if !last_cell(row).starts_with("live") {
        problems.push(format!(
            "{ASSETS_SPEC}: the `voxel-field` row does not say live: {:?}",
            last_cell(row)
        ));
    }
    problems
}

// ---- The acceptance ---------------------------------------------------------------------------

/// Every corrected status row cites a built file that is in the tree (ADR-11179, ADR-12427). The
/// groups are also tested one at a time, for a shorter failure message.
#[test]
fn fi_doc_rows_match_the_code() {
    let root = repo_root();
    let mut problems = Vec::new();
    for row in MAC_ROWS {
        problems.extend(mac_row_problems(&root, row));
    }
    for row in FORMAT_ROWS {
        problems.extend(format_row_problems(&root, row));
    }
    for row in SPEC_ROWS {
        problems.extend(spec_row_problems(&root, row));
    }
    problems.extend(voxel_problems(&root));
    assert!(
        problems.is_empty(),
        "status rows that do not match the code:\n{}",
        problems.join("\n")
    );
}

#[test]
fn macos_status_rows_cite_a_built_macos_file() {
    let root = repo_root();
    let mut problems = Vec::new();
    for row in MAC_ROWS {
        problems.extend(mac_row_problems(&root, row));
    }
    assert!(
        problems.is_empty(),
        "macOS rows (ADR-8821):\n{}",
        problems.join("\n")
    );
}

#[test]
fn format_plan_rows_say_built_where_the_format_is_built() {
    let root = repo_root();
    let mut problems = Vec::new();
    for row in FORMAT_ROWS {
        problems.extend(format_row_problems(&root, row));
    }
    assert!(
        problems.is_empty(),
        "spec 12 § 4a plan rows:\n{}",
        problems.join("\n")
    );
}

#[test]
fn spec_statuses_say_built_where_the_code_is_built() {
    let root = repo_root();
    let mut problems = Vec::new();
    for row in SPEC_ROWS {
        problems.extend(spec_row_problems(&root, row));
    }
    assert!(problems.is_empty(), "spec statuses:\n{}", problems.join("\n"));
}

#[test]
fn voxel_row_stays_a_park_or_signature_note() {
    let root = repo_root();
    let problems = voxel_problems(&root);
    assert!(
        problems.is_empty(),
        "voxel (O-VOXEL, ADR-10625 point 4):\n{}",
        problems.join("\n")
    );
}
