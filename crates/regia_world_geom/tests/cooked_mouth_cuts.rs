// SPDX-License-Identifier: MPL-2.0
//! The cooked mouths a load reads back (ADR-14800): the cooked cut bitmaps decode to the cook's
//! cut, its edge-connected components walk to the cook's ring loops, and the mouth portals name
//! each component with the mouth the cook cut it for.
//!
//! Fixtures: the crate's three tunnel layouts (the `fixtures` feature) over a synthetic rolling
//! ground generated here.

// Test fixtures panic on a broken fixture, as meshlayers_formats.rs does.
#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};

use regia_detsim::math::{cos, sin};
use regia_world_geom::checks::{only_ramp_facet_failures, waive_ramp_facets};
use regia_world_geom::compat::fixtures::for_map;
use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
use regia_world_geom::cook::{CookError, CookInputs, CookOutput, GroundInput, cook};
use regia_world_geom::cut::{cooked_mouth_cuts, cut_components, cut_set_of};
use regia_world_geom::ground::GroundLattice;
use regia_world_geom::passages::PassagesDocument;

const MAPS: [&str; 3] = ["switchbacks", "cinder_steps", "atacama_rail"];
/// A 1025-vertex lattice over 1280 m (1.25 m cells): small enough to cook three maps quickly.
const N: u32 = 1025;
const WIDTH_M: f32 = 1280.0;

fn rolling_m(x: f64, z: f64) -> f64 {
    -256.0 + 3.0 * f64::from(sin((x / 53.0) as f32)) * f64::from(cos((z / 41.0) as f32))
}

fn count_of(h: f64) -> u16 {
    ((h + 512.0) * 32.0).round() as u16
}

fn rolling_ground(n: u32) -> GroundInput {
    let mut counts = Vec::with_capacity((n * n) as usize);
    for j in 0..n {
        for i in 0..n {
            let (x, z) = (
                -640.0 + f64::from(i) * 1280.0 / f64::from(n - 1),
                -640.0 + f64::from(j) * 1280.0 / f64::from(n - 1),
            );
            counts.push(count_of(rolling_m(x, z)));
        }
    }
    GroundInput {
        lattice_n: n,
        width_m: WIDTH_M,
        offset_m: -512.0,
        step_m: 1.0 / 32.0,
        counts,
    }
}

fn rolling_terrain() -> TerrainSampler {
    let side = 256usize;
    let heights = (0..side * side)
        .map(|k| {
            let (i, j) = (k % side, k / side);
            count_of(rolling_m(-640.0 + 5.0 * i as f64, -640.0 + 5.0 * j as f64))
        })
        .collect();
    TerrainSampler::new(HeightGrid::square(side, heights).unwrap(), WIDTH_M).with_zero_counts(16384)
}

fn cook_map(map: &str, ground: &GroundInput, terrain: &TerrainSampler) -> CookOutput {
    let layout = for_map(map).unwrap();
    let mouths = regia_world_geom::cut::passage_mouths(&layout, &layout.sample(Some(terrain)));
    let fills: Vec<String> = layout
        .openings
        .iter()
        .filter(|o| mouths.iter().any(|m| m.id == o.id))
        .map(|o| format!("{:?}", o.id))
        .collect();
    let doc = format!(
        "(version: 1, ground_tile_cells: 64, layers: [(id: \"tubes\", source: Passages(path: \"map.passages.ron\"), fills: [{}])])",
        fills.join(", ")
    );
    let passages = PassagesDocument::from_layout(layout).to_ron().unwrap();
    let files: BTreeMap<String, Vec<u8>> = [("map.passages.ron".to_string(), passages.into_bytes())].into();
    let read = |p: &str| files.get(p).cloned().ok_or_else(|| format!("{p}: not found"));
    let run = |document: &str| {
        cook(&CookInputs {
            document: document.as_bytes(),
            ground,
            terrain: Some(terrain),
            read_file: &read,
        })
    };
    // ADR-8359: a test cook waives the known ramp facets by hash and recooks.
    match run(&doc) {
        Err(CookError::Checks(report)) if only_ramp_facet_failures(&report) => {
            run(&waive_ramp_facets(&doc, &report).unwrap())
        }
        other => other,
    }
    .unwrap_or_else(|e| panic!("{map}: {e}"))
}

/// The cooked bitmaps decode to the cut the ground reads (`GroundLattice::is_cut`), the components'
/// rings are the cook's union rings, and every cooked mouth carries the cook's own rings for that
/// id wherever that mouth's cut is a component of its own.
#[test]
fn cooked_cut_splits_into_the_cooks_mouths() {
    let ground = rolling_ground(N);
    let terrain = rolling_terrain();
    for map in MAPS {
        let out = cook_map(map, &ground, &terrain);
        let c = &out.file.canonical;
        let l = c.lattice;
        let cells = l.cells();
        let lg = GroundLattice::new(c);
        let cut = cut_set_of(&l, &c.cut_bitmaps);
        assert!(!cut.is_empty(), "{map}: the cook cut the ground");
        let mut read_back = 0usize;
        for j in 0..cells {
            for i in 0..cells {
                for t in 0..2u8 {
                    if lg.is_cut(i, j, t) {
                        read_back += 1;
                        assert!(cut.contains(&(j, i, t)), "{map}: ({i},{j},{t}) decodes as cut");
                    }
                }
            }
        }
        assert_eq!(read_back, cut.len(), "{map}: the decoded cut is the ground's cut");

        let components = cut_components(cells, &cut).unwrap();
        let rings: BTreeSet<Vec<(u32, u32)>> = components.iter().flat_map(|k| k.rings.clone()).collect();
        let cook_rings: BTreeSet<Vec<(u32, u32)>> = out.report.ground.rings.iter().cloned().collect();
        assert_eq!(
            rings, cook_rings,
            "{map}: component rings are the cook's union rings"
        );
        let triangles: usize = components.iter().map(|k| k.cut.len()).sum();
        assert_eq!(triangles, cut.len(), "{map}: components partition the cut");

        let cooked = cooked_mouth_cuts(c).unwrap();
        let ids: BTreeSet<&str> = out.report.ground.mouths.iter().map(|m| m.id.as_str()).collect();
        let merged: usize = cooked.iter().map(|m| m.cut.len()).sum();
        assert_eq!(merged, cut.len(), "{map}: every component is named");
        for m in &cooked {
            assert!(ids.contains(m.id.as_str()), "{map}: `{}` is a cooked mouth", m.id);
        }
        // A cook mouth whose rings are whole components comes back under its own id with them.
        let mut matched = 0;
        for m in &out.report.ground.mouths {
            let own: BTreeSet<Vec<(u32, u32)>> = m.rings.iter().cloned().collect();
            if !own.is_subset(&cook_rings) {
                continue;
            }
            let back = cooked.iter().find(|k| k.id == m.id);
            let back = back.unwrap_or_else(|| panic!("{map}: `{}` comes back", m.id));
            let back_rings: BTreeSet<Vec<(u32, u32)>> = back.rings.iter().cloned().collect();
            assert_eq!(back_rings, own, "{map}: `{}` rings", m.id);
            assert_eq!(back.cut.len() as u32, m.cut_triangles, "{map}: `{}` cut", m.id);
            matched += 1;
        }
        assert!(matched > 0, "{map}: at least one mouth stands alone");
        println!(
            "{map}: {} cut triangles, {} components, {} cooked mouths ({matched} of {} cook mouths matched exactly)",
            cut.len(),
            components.len(),
            cooked.len(),
            out.report.ground.mouths.len()
        );
    }
}
