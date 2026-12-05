// SPDX-License-Identifier: MPL-2.0
//! The format-version steps ADR-10322 prescribes for the mesh-layers chunk (ADR-10596).
//!
//! ADR-10228 decision 3 adds `render_only` and `shell` to `CookedLayer`. That struct is
//! `TerrainMeshLayersCooked`, the cooked `<map>.meshlayers` chunk section (ADR-8576).
//! `xtask` `check_formats` records its version as `chunk_version`
//! (`regia_terrain::mesh_layer::PRESENTATION_VERSION`). The file's presentation section is
//! `PresentationCooked` (`regia_world_geom::render`, ADR-8175), recorded as
//! `presentation_version`.
//!
//! ADR-8872's `CookedLayer::collider` field steps the chunk version from 2 to 3. ADR-10322 also
//! prescribes "1 -> 2 (world-geom render)", but the world-geom render section versions the
//! passages render meshes, `CookedLayer` is not in it, and ADR-8872 leaves that constant at 1:
//! only `chunk_version` steps.
//!
//! This test fails while that "1 -> 2 (world-geom render)" prescription remains in ADR-10322
//! or in `docs/releases/v0.1.28-v08-cliff-shells-design-review-ds.md`.

use std::path::PathBuf;

const BAD_STEP: &str = "1 -> 2 (world-geom render)";

fn repo_file(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// Body of one ADR, from its heading through the line before the next `## ADR-` heading.
fn adr_body(decisions: &str, number: &str) -> String {
    let heading = format!("## ADR-{number}:");
    let start = decisions
        .find(&heading)
        .unwrap_or_else(|| panic!("missing {heading}"));
    let rest = &decisions[start..];
    let after_heading = rest.find('\n').map_or(rest.len(), |i| i + 1);
    let end = rest[after_heading..]
        .find("\n## ADR-")
        .map_or(rest.len(), |i| after_heading + i);
    rest[..end].to_string()
}

#[test]
fn adr10322_does_not_step_the_passages_render_section() {
    // Two sections, two constants. Before ADR-8872 the chunk section reads 2 (ADR-8451)
    // and the passages presentation section reads 1 (ADR-8175). ADR-8872 bumps only the chunk
    // section, to 3, and leaves the passages constant at 1. The asserts below stay green across
    // that bump: they require the constants to stay distinct, and they require ADR-10322 not to
    // prescribe a passages-render step.
    let chunk_version = regia_terrain::mesh_layer::PRESENTATION_VERSION;
    let passages_presentation = regia_world_geom::render::PRESENTATION_VERSION;
    assert_ne!(
        chunk_version, passages_presentation,
        "chunk_version and the passages presentation version drifted together"
    );

    let decisions = repo_file("docs/decisions.md");
    let adr = adr_body(&decisions, "10322");
    assert!(
        !adr.contains(BAD_STEP),
        "ADR-10322 tells 8161 to step the world-geom render presentation together with the terrain \
         chunk version (chunk_version {chunk_version}, passages presentation {passages_presentation}). \
         CookedLayer is the chunk section (check-formats chunk_version). The passages presentation \
         section (check-formats presentation_version, PresentationCooked) has no CookedLayer, and \
         ADR-8872 leaves that constant at 1. Decision 3 steps chunk_version only. ADR-10596."
    );

    // The release fragment is an internal record the public export leaves out (ADR-11157).
    let Some(notes) = regia_test_utils::internal_files::internal_text(
        "docs/releases/v0.1.28-v08-cliff-shells-design-review-ds.md",
    ) else {
        return;
    };
    assert!(
        !notes.contains(BAD_STEP),
        "the v08-cliff-shells-design-review-ds release fragment repeats ADR-10322's world-geom \
         render step. 8161 steps chunk_version ({chunk_version}) only. ADR-10596."
    );
}
