// SPDX-License-Identifier: MPL-2.0
//! The introduction's platform table and the manual's platform matrix agree on each platform's runtime and
//! editor cells (ADR-11913, ADR-12077).
//!
//! `book/manual/known-issues.md` opens with a platform matrix whose legend says "'Yes' means the introduction's
//! platform table says the runtime or the editor is supported". A matrix that answers `yes` / `yes` for macOS
//! while `book/introduction.md` calls macOS testing only and its editor not verified breaks that. For every
//! platform both tables list, the Runtime and Editor cells must be the same `yes` or `no`.

use std::path::{Path, PathBuf};

/// The keyword that names a platform in the first cell of a row of either table. Each appears in exactly one row
/// of each table.
const PLATFORMS: [&str; 4] = ["linux", "windows", "android", "macos"];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

/// The level-2 section titled `heading` of a page: from that heading up to the next `## ` heading. Panics when
/// the heading is missing.
fn section<'a>(page: &'a str, heading: &str) -> &'a str {
    page.split(&format!("\n## {heading}\n"))
        .nth(1)
        .unwrap_or_else(|| panic!("the page has no `## {heading}` heading"))
        .split("\n## ")
        .next()
        .unwrap_or_default()
}

/// The `(runtime, editor)` cells of the first table row whose first cell names `keyword`, lowercased. `None`
/// when no row does. The header row (`Platform`) and the separator row (`---`) are skipped, so neither names a
/// platform.
fn support_cells(table: &str, keyword: &str) -> Option<(String, String)> {
    let keyword = keyword.to_ascii_lowercase();
    table
        .lines()
        .filter(|line| line.starts_with('|'))
        .filter_map(|row| {
            let cells: Vec<&str> = row.trim().trim_matches('|').split('|').map(str::trim).collect();
            let [platform, runtime, editor, ..] = cells.as_slice() else {
                return None;
            };
            let first = platform.to_ascii_lowercase();
            let is_label = first == "platform" || first.chars().all(|c| c == '-');
            (!is_label && first.contains(&keyword))
                .then(|| (runtime.to_ascii_lowercase(), editor.to_ascii_lowercase()))
        })
        .next()
}

/// The rows where the two tables disagree, as `keyword: introduction (runtime, editor), manual (runtime, editor)`.
/// A platform listed by only one table is not a disagreement (the tables carry different extra rows); `compared`
/// receives the number of platforms both tables list.
fn drift(introduction: &str, manual: &str, compared: &mut usize) -> Vec<String> {
    let mut drift = Vec::new();
    for keyword in PLATFORMS {
        let (Some(introduction), Some(manual)) = (
            support_cells(introduction, keyword),
            support_cells(manual, keyword),
        ) else {
            continue;
        };
        *compared += 1;
        if introduction != manual {
            drift.push(format!(
                "{keyword}: introduction {introduction:?}, manual {manual:?}"
            ));
        }
    }
    drift
}

/// Both tables answer the same for the runtime and the editor of every platform they both list.
#[test]
fn the_introduction_and_the_manual_agree_on_runtime_and_editor_support() {
    let root = repo_root();
    let introduction =
        std::fs::read_to_string(root.join("book/introduction.md")).expect("book/introduction.md");
    let manual = std::fs::read_to_string(root.join("book/manual/known-issues.md"))
        .expect("book/manual/known-issues.md");
    let mut compared = 0;
    let rows = drift(
        section(&introduction, "Platforms"),
        section(&manual, "Platform matrix"),
        &mut compared,
    );
    assert!(
        compared == PLATFORMS.len(),
        "both tables should list every platform {:?}; {compared} were compared, so a row moved or was renamed",
        PLATFORMS
    );
    assert!(
        rows.is_empty(),
        "book/manual/known-issues.md's platform matrix says 'Yes' means the introduction's platform table says \
         so, but the two disagree (ADR-11913 finding 2): {rows:?}"
    );
}

const OLD_INTRODUCTION: &str = "\
## Platforms

| Platform | Runtime | Editor | Graphics backend |
|---|---|---|---|
| Linux x86_64 (Wayland and X11), including Steam Deck | yes | yes | Vulkan |
| Windows 10/11 x86_64 | yes | yes | DX12 or Vulkan |
| Android arm64-v8a | yes | no | Vulkan |
| macOS | builds and tests on Metal, testing only: no release build | not verified | Metal |

## How this manual is organized
";

const MATRIX: &str = "\
## Platform matrix

One table for the platform pages, so they do not drift.

| Platform | Runtime | Editor | Graphics | Limit |
|---|---|---|---|---|
| Linux x86_64, including Steam Deck | yes | yes | Vulkan | The Deck uses the `Deck` quality tier. |
| Windows 10/11 x86_64 | yes | yes | DX12 or Vulkan | |
| Android arm64-v8a | yes | no | Vulkan | Surface drop on suspend is specified. |
| macOS (Apple Silicon, macOS 13+) | yes | yes | Metal | Shipping on Apple Silicon (ADR-8821). |
| Product viewer (`regia_web`) | browser | no | WebGPU, WebGL2 fallback | Not a general web game. |
| Parked targets | no | no | | Consoles, a general web game. |

Pages: [Linux packages](../start/install.md), [Windows](../user-guide/windows.md),
[Android](../user-guide/android.md), [macOS](../user-guide/macos.md).

## OpenXR
";

/// A pre-ADR-8821 introduction against the current matrix: the matrix says `yes` / `yes` for macOS while the
/// introduction says testing only and not verified. Exactly that row is reported, and the product viewer row (in one table only) is not.
#[test]
fn a_pre_adr_8821_introduction_drifts_for_macos_only() {
    let mut compared = 0;
    assert_eq!(
        drift(OLD_INTRODUCTION, MATRIX, &mut compared),
        [
            "macos: introduction (\"builds and tests on metal, testing only: no release build\", \"not verified\"), \
          manual (\"yes\", \"yes\")"
        ]
    );
    assert_eq!(compared, 4);
}

/// The fixed introduction (ADR-11913) agrees with the matrix on every row.
#[test]
fn the_fixed_introduction_agrees() {
    let fixed = OLD_INTRODUCTION.replace(
        "| macOS | builds and tests on Metal, testing only: no release build | not verified | Metal |",
        "| [macOS](user-guide/macos.md) (Apple Silicon, macOS 13+) | yes | yes | Metal |",
    );
    assert_ne!(fixed, OLD_INTRODUCTION, "the fixture row was not replaced");
    let mut compared = 0;
    assert_eq!(drift(&fixed, MATRIX, &mut compared), Vec::<String>::new());
    assert_eq!(compared, 4);
}

/// Cells are read from the first three columns only (a limit cell may hold anything), matched without case, and
/// the header, the separator and prose lines are not rows.
#[test]
fn support_cells_reads_the_first_three_cells_of_the_matching_row() {
    assert_eq!(
        support_cells(MATRIX, "macOS"),
        Some(("yes".to_owned(), "yes".to_owned()))
    );
    assert_eq!(
        support_cells(MATRIX, "ANDROID"),
        Some(("yes".to_owned(), "no".to_owned()))
    );
    assert_eq!(
        support_cells(MATRIX, "Parked"),
        Some(("no".to_owned(), "no".to_owned()))
    );
    assert_eq!(support_cells(MATRIX, "platform"), None);
    assert_eq!(support_cells(MATRIX, "---"), None);
    assert_eq!(
        support_cells("| Linux | Yes | NO | Vulkan | `x|y` in the limit cell |", "linux"),
        Some(("yes".to_owned(), "no".to_owned()))
    );
    assert_eq!(
        support_cells("Pages: [Linux packages](../start/install.md)", "linux"),
        None
    );
    assert_eq!(support_cells("", "linux"), None);
}

/// The section stops at the next level-2 heading, so a later section's rows do not leak into the table.
#[test]
fn a_section_ends_at_the_next_heading() {
    let page = "# T\n\n## Platforms\n\n| macOS | yes | yes | Metal |\n\n## Next\n\n| linux | no | no | x |\n";
    // The split consumes one of the two newlines before the next heading, so the text ends with a single newline.
    assert_eq!(section(page, "Platforms"), "\n| macOS | yes | yes | Metal |\n");
    assert_eq!(support_cells(section(page, "Platforms"), "linux"), None);
    assert_eq!(
        support_cells(section(page, "Platforms"), "macos"),
        Some(("yes".into(), "yes".into()))
    );
}
