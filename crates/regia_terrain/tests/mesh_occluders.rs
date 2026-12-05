// SPDX-License-Identifier: MPL-2.0
//! The large-mesh proxy WGSL (`regia_render::mesh_occluders`) is duplicated in the terrain
//! shader, which is plain WGSL without the engine's module composer: both copies must agree.
//! On the forward side the structs and pure helpers are the `mesh occluder geometry` block of
//! the `regia::forward::occluder_geometry` module (ADR-1552) and the functions that read the
//! occluder uniform are the `mesh occluders` block of `lab_forward.wgsl`; terrain.wgsl holds a
//! copy of each.

/// The text from `// BEGIN <name>` up to `// END <name>`; each marker occurs exactly once.
fn block<'a>(source: &'a str, name: &str) -> &'a str {
    let begin = format!("// BEGIN {name}");
    let end = format!("// END {name}");
    assert_eq!(source.matches(begin.as_str()).count(), 1, "one `{begin}` marker");
    assert_eq!(source.matches(end.as_str()).count(), 1, "one `{end}` marker");
    let start = source.find(begin.as_str()).expect("begin marker");
    let stop = source.find(end.as_str()).expect("end marker");
    assert!(start < stop, "`{begin}` comes before `{end}`");
    &source[start..stop]
}

/// The structs and pure form factors (`regia::forward::occluder_geometry`).
const GEOMETRY: &str = "mesh occluder geometry";
/// The functions that read the `mesh_occ` uniform (`lab_forward.wgsl`).
const OCCLUDERS: &str = "mesh occluders";

/// The per-frame forward variant flags (ADR-10767) the forward block may branch on. Terrain draws
/// every far-band blob, so its plain-WGSL copy is the block with none of them defined.
const FORWARD_VARIANT_FLAGS: &[&str] = &["FORWARD_NO_FAR_BAND"];

/// `text` as the composer writes it with none of [`FORWARD_VARIANT_FLAGS`] defined (the `Full`
/// variant every non-Adreno frame and every frame with far-band blobs draws): an `#ifdef` branch is
/// dropped and its `#else` kept, an `#ifndef` body kept. Any other directive, a nested one or an
/// unbalanced one fails, so nothing but those flags can differ between the copies.
fn without_forward_variants(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // `Some(active)` inside a directive: whether its current branch is written.
    let mut open: Option<bool> = None;
    for line in text.split_inclusive('\n') {
        let directive = line.trim();
        if let Some(rest) = directive.strip_prefix('#') {
            let (word, flag) = rest.split_once(' ').unwrap_or((rest, ""));
            let flag = flag.trim();
            match word {
                "ifdef" | "ifndef" => {
                    assert!(open.is_none(), "nested `{directive}` in the forward block");
                    assert!(
                        FORWARD_VARIANT_FLAGS.contains(&flag),
                        "`{directive}`: the forward block may branch only on {FORWARD_VARIANT_FLAGS:?}"
                    );
                    open = Some(word == "ifndef");
                }
                "else" => {
                    let active = open.expect("`#else` without `#ifdef`");
                    open = Some(!active);
                }
                "endif" => {
                    assert!(open.take().is_some(), "`#endif` without `#ifdef`");
                }
                _ => panic!("unexpected directive `{directive}` in the forward block"),
            }
            continue;
        }
        if open != Some(false) {
            out.push_str(line);
        }
    }
    assert!(open.is_none(), "unterminated directive in the forward block");
    out
}

#[test]
fn occluder_wgsl_copies_match() {
    let geometry = include_str!("../../regia_render/shaders/forward_occluder_geometry.wgsl");
    let forward = include_str!("../../regia_render/shaders/lab_forward.wgsl");
    let terrain = include_str!("../src/gpu/terrain.wgsl");
    assert_eq!(block(geometry, GEOMETRY), block(terrain, GEOMETRY));
    // The forward block branches on `FORWARD_NO_FAR_BAND` (ADR-10767); terrain.wgsl has no composer, so it
    // holds the `Full` variant
    // (ADR-11460). The terrain copy itself must carry no directive.
    let terrain_block = block(terrain, OCCLUDERS);
    assert!(
        !terrain_block.lines().any(|l| l.trim_start().starts_with('#')),
        "terrain.wgsl is plain WGSL: no directive in its `{OCCLUDERS}` copy"
    );
    assert_eq!(without_forward_variants(block(forward, OCCLUDERS)), terrain_block);
    // The forward shader reaches the geometry block only through the module import.
    assert!(forward.contains("#import regia::forward::occluder_geometry::"));
}
