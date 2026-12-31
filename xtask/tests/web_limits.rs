// SPDX-License-Identifier: MPL-2.0
//! `book/user-guide/web-budgets.md` quotes the browser limits of the engine; this test keeps the
//! quotes equal to the code (ADR-16652).
//!
//! Every number on the page is followed by a claim comment:
//!
//! ```text
//! 256 MiB<!-- limit: residency_low crates/regia_render/src/web_game/plan.rs:76 residency_budget_bytes -->
//! ```
//!
//! The fields are the claim name, the source as `path:line`, and a symbol of that source. The test
//! holds one row per claim name whose value is read from the code (a constant or a function call),
//! renders it, and requires the text directly before the comment to be that value. A constant that
//! changes without the page, a claim without a row, a row without a claim, a citation of a file or
//! symbol that is gone, and a number without a claim all fail.
//!
//! The line is a pointer for the reader: an unrelated edit above a constant moves it, so only the
//! file, the symbol and the length of the file are checked.
//!
//! The web virtual geometry limits have no code behind them. Their rows hold the proposed value and
//! are compared with the specification (`docs/specs/*-web-virtual-geometry.md`) when it is present.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_asset::web::{
    WEB_CHUNK_SIZE_DEFAULT, WEB_CHUNK_SIZE_MAX, WEB_CHUNK_SIZE_MIN, WEB_MAX_IN_FLIGHT_DEFAULT,
};
use regia_cli::web_package::BudgetItem;
use regia_render::visbuffer::{MAX_MESHLET_TRIANGLES, MAX_MESHLET_VERTICES};
use regia_render::web_game::{
    LOW_INSTANCE_STRIDE, LOW_SHADOW_CASCADES, LOW_SKIN_STRIDE, LOW_VERTEX_STRIDE, MAX_LOW_JOINTS,
    WebCapabilities, WebPass, WebTier,
};

const PAGE: &str = "book/user-guide/web-budgets.md";
/// The page's section about the unbuilt virtual geometry path.
const VIRTUAL_GEOMETRY_HEADING: &str = "## Web virtual geometry (proposed, not built)";
const SPEC_SUFFIX: &str = "-web-virtual-geometry.md";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn read(root: &Path, file: &str) -> String {
    std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("reading {file}: {e}"))
}

// ---- rendering --------------------------------------------------------------------------------

/// `1234567` as `1,234,567`.
fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A byte size in the largest binary unit that divides it, else in bytes.
fn size(bytes: u64) -> String {
    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    match bytes {
        b if b > 0 && b.is_multiple_of(MIB) => format!("{} MiB", count(b / MIB)),
        b if b > 0 && b.is_multiple_of(KIB) => format!("{} KiB", count(b / KIB)),
        b => format!("{} bytes", count(b)),
    }
}

// ---- the values -------------------------------------------------------------------------------

/// Where a claim's value comes from.
enum Source {
    /// Read from the code.
    Code,
    /// Proposed in the web virtual geometry spec: some line of it holds every one of these words.
    Spec(&'static [&'static str]),
}

struct Limit {
    name: &'static str,
    /// The text the page must show.
    text: String,
    source: Source,
}

/// The value of `pub const <name>: <integer type> = <integer>;` in `text`, for a crate that builds
/// only for the browser and so is not a dependency here.
fn integer_const(text: &str, name: &str) -> Option<u64> {
    let start = format!("pub const {name}: ");
    let line = text.lines().find(|l| l.starts_with(&start))?;
    let (_, value) = line.split_once(" = ")?;
    value.trim_end_matches(';').replace('_', "").parse().ok()
}

fn limits(root: &Path) -> Vec<Limit> {
    let mut out = Vec::new();
    let mut code = |name, text| {
        out.push(Limit {
            name,
            text,
            source: Source::Code,
        });
    };

    // Device limits: what WebGL2 guarantees and what a WebGPU device guarantees.
    let gl = WebCapabilities::webgl2_floor().limits;
    let gpu = WebCapabilities::webgpu_baseline().limits;
    code("texture_2d_webgl2", count(gl.max_texture_dimension_2d.into()));
    code("texture_2d_webgpu", count(gpu.max_texture_dimension_2d.into()));
    code("texture_3d_webgl2", count(gl.max_texture_dimension_3d.into()));
    code("texture_3d_webgpu", count(gpu.max_texture_dimension_3d.into()));
    code("texture_layers", count(gl.max_texture_array_layers.into()));
    code("uniform_binding_webgl2", size(gl.max_uniform_buffer_binding_size));
    code("buffer_size", size(gl.max_buffer_size));
    assert_eq!(
        gl.max_texture_array_layers, gpu.max_texture_array_layers,
        "the page quotes one array layer limit for both browser APIs"
    );
    assert_eq!(
        gl.max_buffer_size, gpu.max_buffer_size,
        "the page quotes one buffer limit for both browser APIs"
    );

    // Meshes of the Low tier.
    code("vertex_stride", size(LOW_VERTEX_STRIDE));
    code("skin_stride", size(LOW_SKIN_STRIDE));
    code("instance_stride", size(LOW_INSTANCE_STRIDE));
    code(
        "vertices_per_buffer",
        count(gl.max_buffer_size / LOW_VERTEX_STRIDE),
    );
    code("triangles_per_buffer", count(gl.max_buffer_size / 12));
    code("joints", count(MAX_LOW_JOINTS.into()));
    code("shadow_cascades_low", count(LOW_SHADOW_CASCADES.into()));

    // Tiers.
    for (tier, residency, lights) in [
        (WebTier::Low, "residency_low", "lights_low"),
        (WebTier::Standard, "residency_standard", "lights_standard"),
        (WebTier::High, "residency_high", "lights_high"),
    ] {
        code(residency, size(tier.residency_budget_bytes()));
        code(lights, count(tier.max_lights().into()));
    }

    // Package budgets: (target, hard limit).
    for (item, target, hard) in [
        (BudgetItem::StartupWasm, "wasm_target", "wasm_hard"),
        (BudgetItem::Bootstrap, "bootstrap_target", "bootstrap_hard"),
        (BudgetItem::FirstPlayable, "first_target", "first_hard"),
        (BudgetItem::CompleteContent, "content_target", "content_hard"),
        (BudgetItem::InitialMemory, "initial_target", "initial_hard"),
        (BudgetItem::MaximumMemory, "maximum_target", "maximum_hard"),
    ] {
        let (t, h) = item.defaults();
        code(target, size(t));
        code(hard, size(h));
    }

    // Downloads.
    code("chunk_default", size(WEB_CHUNK_SIZE_DEFAULT.into()));
    code("chunk_min", size(WEB_CHUNK_SIZE_MIN.into()));
    code("chunk_max", size(WEB_CHUNK_SIZE_MAX.into()));
    code("in_flight", count(WEB_MAX_IN_FLIGHT_DEFAULT.into()));

    // Product viewer.
    let options = read(root, "crates/regia_web/src/options.rs");
    let side = integer_const(&options, "MAX_DRAWING_SIDE")
        .expect("MAX_DRAWING_SIDE is a plain integer constant in regia_web's options.rs");
    code("viewer_canvas", count(side));
    let cook = regia_viewer_pack::cook::CookOptions::default();
    code("viewer_texture", count(cook.max_texture_px.into()));
    code("viewer_meshes", count(regia_viewer_pack::mesh::MAX_MESHES as u64));
    code(
        "viewer_vertices",
        count(regia_viewer_pack::mesh::MAX_VERTICES as u64),
    );
    code(
        "viewer_triangles",
        count(regia_viewer_pack::mesh::MAX_INDICES as u64 / 3),
    );
    code(
        "viewer_morphs",
        count(regia_viewer_pack::mesh::MAX_MORPH_TARGETS as u64),
    );
    code("viewer_files", count(regia_viewer_pack::MAX_FILES as u64));
    code("viewer_file_bytes", size(regia_viewer_pack::MAX_FILE_BYTES));
    code("viewer_package_bytes", size(regia_viewer_pack::MAX_PACKAGE_BYTES));
    code("viewer_budget", size(regia_viewer_pack::BUDGET_BYTES));
    code("viewer_mesh_budget", size(regia_viewer_pack::MESH_BUDGET_BYTES));
    code("viewer_json_budget", size(regia_viewer_pack::JSON_BUDGET_BYTES));

    // Clusters.
    code("cluster_vertices", count(MAX_MESHLET_VERTICES as u64));
    code("cluster_triangles", count(MAX_MESHLET_TRIANGLES as u64));

    // Proposed web virtual geometry values.
    for (name, text, words) in [
        (
            "webvg_page",
            size(65_536),
            &["`decoded_bytes` stays at most 65536"][..],
        ),
        ("webvg_slot", size(4_096), &["`slot_count * 4096` bytes"][..]),
        (
            "webvg_arena_laptop",
            size(32 << 20),
            &["Demo defaults", "32 MiB (8192 slots)"][..],
        ),
        ("webvg_arena_phone", size(16 << 20), &["16 MiB (4096 slots)"][..]),
        ("webvg_span", size(1 << 20), &["1 MiB (1048576 bytes)"][..]),
        (
            "webvg_first_laptop",
            size(8 << 20),
            &["First-view geometry", "8 MiB (8388608 bytes)"][..],
        ),
        (
            "webvg_first_phone",
            size(6 << 20),
            &["First-view geometry", "6 MiB (6291456 bytes)"][..],
        ),
        (
            "webvg_first_hard",
            size(24 << 20),
            &["First-view geometry", "24 MiB (25165824)"][..],
        ),
        (
            "webvg_storage_buffers",
            count(8),
            &["Storage buffers per shader stage | 8 |"][..],
        ),
    ] {
        out.push(Limit {
            name,
            text,
            source: Source::Spec(words),
        });
    }
    out
}

// ---- the page ---------------------------------------------------------------------------------

const OPEN: &str = "<!-- limit: ";
const CLOSE: &str = " -->";

#[derive(Debug, PartialEq)]
struct Claim<'a> {
    page_line: usize,
    /// The visible text of the line up to the comment, with earlier claims removed.
    before: String,
    name: &'a str,
    path: &'a str,
    line: usize,
    symbol: &'a str,
}

/// The claims of `page`, and what is wrong with the comments that do not read as one.
fn claims(page: &str) -> (Vec<Claim<'_>>, Vec<String>) {
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for (i, line) in page.lines().enumerate() {
        let page_line = i + 1;
        let mut before = String::new();
        let mut rest = line;
        while let Some((text, tail)) = rest.split_once(OPEN) {
            before.push_str(text);
            let Some((body, after)) = tail.split_once(CLOSE) else {
                problems.push(format!(
                    "{PAGE}:{page_line}: a limit comment does not end on its line"
                ));
                break;
            };
            rest = after;
            let parsed = (|| {
                let mut words = body.split(' ');
                let (name, at, symbol) = (words.next()?, words.next()?, words.next()?);
                let (path, line) = at.rsplit_once(':')?;
                let line = line.parse().ok()?;
                words.next().is_none().then_some((name, path, line, symbol))
            })();
            match parsed {
                Some((name, path, line, symbol)) => found.push(Claim {
                    page_line,
                    before: before.clone(),
                    name,
                    path,
                    line,
                    symbol,
                }),
                None => problems.push(format!(
                    "{PAGE}:{page_line}: `{body}` is not `<name> <path>:<line> <symbol>`"
                )),
            }
        }
    }
    (found, problems)
}

/// Whether `before` ends with `value` as a whole number: `16 MiB` does not match `116 MiB`.
fn shows(before: &str, value: &str) -> bool {
    before.strip_suffix(value).is_some_and(|head| {
        !head.ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, ',' | '.' | '-' | '_'))
    })
}

/// Everything on `page` that disagrees with `limits`.
fn page_problems(page: &str, limits: &[Limit]) -> Vec<String> {
    let by_name: BTreeMap<&str, &Limit> = limits.iter().map(|l| (l.name, l)).collect();
    assert_eq!(by_name.len(), limits.len(), "two rows share a claim name");
    let (claims, mut problems) = claims(page);
    for claim in &claims {
        let at = format!("{PAGE}:{}", claim.page_line);
        let Some(limit) = by_name.get(claim.name) else {
            problems.push(format!(
                "{at}: no row for `{}` in xtask/tests/web_limits.rs",
                claim.name
            ));
            continue;
        };
        if !shows(&claim.before, &limit.text) {
            problems.push(format!(
                "{at}: `{}` is {} in {} ({}), but the page says `{}`",
                claim.name,
                limit.text,
                claim.path,
                claim.symbol,
                tail(&claim.before)
            ));
        }
        let cites_spec = claim.path.starts_with("docs/specs/") && claim.path.ends_with(SPEC_SUFFIX);
        if cites_spec != matches!(limit.source, Source::Spec(_)) {
            problems.push(format!(
                "{at}: `{}` cites {}, the wrong kind of source",
                claim.name, claim.path
            ));
        }
    }
    for limit in limits {
        if !claims.iter().any(|c| c.name == limit.name) {
            problems.push(format!("{PAGE}: `{}` ({}) is not quoted", limit.name, limit.text));
        }
    }
    problems
}

/// The last few characters of `text`, for a message.
fn tail(text: &str) -> String {
    let from = text.char_indices().rev().nth(23).map_or(0, |(i, _)| i);
    text[from..].trim_start().to_owned()
}

/// `line` without the `1. ` of an ordered list item, which counts items and quotes nothing.
fn without_list_marker(line: &str) -> &str {
    match line.trim_start().split_once(". ") {
        Some((marker, item)) if !marker.is_empty() && marker.bytes().all(|b| b.is_ascii_digit()) => item,
        _ => line,
    }
}

/// Numbers in the page's prose and tables that carry no claim. Code (fenced and in backticks),
/// link targets and names that contain a digit (`WebGL2`, `BC7`, `ADR-1`) are not numbers.
fn uncited_numbers(page: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fenced = false;
    for (i, line) in page.lines().enumerate() {
        if line.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let mut text = String::new();
        let mut rest = without_list_marker(line);
        while let Some((head, after)) = rest.split_once("<!--") {
            // Drop the number the comment belongs to: a digit group and an optional unit.
            let head = if after.starts_with(&OPEN[4..]) {
                let unit = head
                    .trim_end_matches(|c: char| c.is_ascii_alphabetic())
                    .trim_end();
                let number = if unit.ends_with(|c: char| c.is_ascii_digit()) {
                    unit
                } else {
                    head
                };
                number.trim_end_matches(|c: char| c.is_ascii_digit() || c == ',')
            } else {
                head
            };
            text.push_str(head);
            rest = after.split_once("-->").map_or("", |(_, tail)| tail);
        }
        text.push_str(rest);
        let visible: String = text.split('`').step_by(2).collect::<Vec<_>>().join(" ");
        let mut visible = visible.as_str();
        let mut plain = String::new();
        while let Some((head, after)) = visible.split_once("](") {
            plain.push_str(head);
            plain.push(' ');
            visible = after.split_once(')').map_or("", |(_, tail)| tail);
        }
        plain.push_str(visible);
        for word in plain.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ',' | '.')))
        {
            let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            if !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | '-'))
            {
                out.push(format!("{PAGE}:{}: `{word}` has no source", i + 1));
            }
        }
    }
    out
}

/// The web virtual geometry spec, when this tree has it.
fn virtual_geometry_spec(root: &Path) -> Option<(String, String)> {
    let mut names: Vec<String> = std::fs::read_dir(root.join("docs/specs"))
        .expect("docs/specs")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(SPEC_SUFFIX))
        .collect();
    names.sort();
    assert!(
        names.len() < 2,
        "more than one web virtual geometry spec: {names:?}"
    );
    let file = format!("docs/specs/{}", names.pop()?);
    let text = read(root, &file);
    Some((file, text))
}

// ---- the checks -------------------------------------------------------------------------------

#[test]
fn every_quoted_limit_is_the_value_in_the_code() {
    let root = repo_root();
    let problems = page_problems(&read(&root, PAGE), &limits(&root));
    assert!(
        problems.is_empty(),
        "the browser limits page and the code disagree; correct the page:\n{}",
        problems.join("\n")
    );
}

#[test]
fn every_number_on_the_page_names_its_source() {
    let problems = uncited_numbers(&read(&repo_root(), PAGE));
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn every_citation_opens_on_its_symbol() {
    let root = repo_root();
    let page = read(&root, PAGE);
    let spec = virtual_geometry_spec(&root);
    let mut problems = Vec::new();
    for claim in claims(&page).0 {
        let is_spec = claim.path.ends_with(SPEC_SUFFIX);
        if is_spec && spec.is_none() {
            continue;
        }
        let at = format!("{PAGE}:{}", claim.page_line);
        let Ok(text) = std::fs::read_to_string(root.join(claim.path)) else {
            problems.push(format!("{at}: {} does not exist", claim.path));
            continue;
        };
        if !text.contains(claim.symbol) {
            problems.push(format!("{at}: {} has no `{}`", claim.path, claim.symbol));
        } else if claim.line == 0 || claim.line > text.lines().count() {
            problems.push(format!("{at}: {} has no line {}", claim.path, claim.line));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn proposed_limits_match_the_spec_and_stay_marked_as_unbuilt() {
    let root = repo_root();
    let page = read(&root, PAGE);
    let heading = page
        .lines()
        .position(|l| l == VIRTUAL_GEOMETRY_HEADING)
        .map(|i| i + 1)
        .unwrap_or_else(|| panic!("{PAGE} has no heading `{VIRTUAL_GEOMETRY_HEADING}`"));
    let end = page
        .lines()
        .enumerate()
        .skip(heading)
        .find(|(_, l)| l.starts_with("## "))
        .map_or(usize::MAX, |(i, _)| i + 1);
    assert_eq!(
        WebPass::VisbufferGeometry.min_tier(),
        None,
        "a browser tier runs cluster geometry: the page says that none does"
    );

    let mut problems = Vec::new();
    for claim in claims(&page).0 {
        if claim.path.ends_with(SPEC_SUFFIX) && !(heading..end).contains(&claim.page_line) {
            problems.push(format!(
                "{PAGE}:{}: the proposed `{}` is outside `{VIRTUAL_GEOMETRY_HEADING}`",
                claim.page_line, claim.name
            ));
        }
    }
    if let Some((file, text)) = virtual_geometry_spec(&root) {
        for limit in limits(&root) {
            if let Source::Spec(words) = limit.source
                && !text.lines().any(|line| words.iter().all(|w| line.contains(w)))
            {
                problems.push(format!(
                    "{file}: no line has {words:?} (`{}`, {} on the page)",
                    limit.name, limit.text
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

// ---- the checker itself -----------------------------------------------------------------------

fn row(name: &'static str, text: &str) -> Limit {
    Limit {
        name,
        text: text.to_owned(),
        source: Source::Code,
    }
}

#[test]
fn a_changed_constant_or_a_changed_page_is_reported() {
    let page =
        "| Memory | 256 MiB<!-- limit: low a.rs:3 LOW --> or 512 MiB<!-- limit: high a.rs:4 HIGH --> |";
    let same = [row("low", "256 MiB"), row("high", "512 MiB")];
    assert_eq!(page_problems(page, &same), Vec::<String>::new());

    let moved = page_problems(page, &[row("low", "384 MiB"), row("high", "512 MiB")]);
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert!(
        moved[0].contains("`low` is 384 MiB") && moved[0].contains("256 MiB"),
        "{moved:?}"
    );

    let unquoted = page_problems(page, &[row("low", "256 MiB")]);
    assert!(unquoted[0].contains("no row for `high`"), "{unquoted:?}");
    let missing = page_problems(
        page,
        &[row("low", "256 MiB"), row("high", "512 MiB"), row("new", "1")],
    );
    assert!(missing[0].contains("`new` (1) is not quoted"), "{missing:?}");
}

#[test]
fn a_longer_number_or_a_broken_comment_does_not_pass() {
    assert!(shows("up to 16 MiB", "16 MiB"));
    assert!(!shows("up to 116 MiB", "16 MiB"));
    assert!(!shows("up to 4,096", "096"));
    assert!(!shows("16 MiB or so", "16 MiB"));

    let (found, problems) = claims("4<!-- limit: a b.rs:x C --> 5<!-- limit: a b.rs:1 C");
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(problems.len(), 2, "{problems:?}");
}

#[test]
fn a_number_without_a_claim_is_found() {
    let cited = "WebGL2 and BC7: 2,048<!-- limit: a b.rs:1 C --> pixels, `4 KiB`, [x](y-1.md), ADR-7.";
    assert_eq!(uncited_numbers(cited), Vec::<String>::new());
    let sized = "4 KiB<!-- limit: a b.rs:1 C --> to 8 MiB";
    let found = uncited_numbers(sized);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("`8`"), "{found:?}");

    let listed = uncited_numbers("1. Keep textures small.\n2. Use at most 16 lights.");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(listed[0].contains("`16`"), "{listed:?}");
}

#[test]
fn sizes_use_the_largest_whole_unit() {
    assert_eq!(size(256 << 20), "256 MiB");
    assert_eq!(size(4096), "4 KiB");
    assert_eq!(size(56), "56 bytes");
    assert_eq!(size(3_000_000), "3,000,000 bytes");
    assert_eq!(count(4_194_304), "4,194,304");
    assert_eq!(
        integer_const("pub const SIDE: u32 = 2_048;\n", "SIDE"),
        Some(2048)
    );
    assert_eq!(integer_const("pub const SIDE: u32 = 1 << 3;\n", "SIDE"), None);
}
