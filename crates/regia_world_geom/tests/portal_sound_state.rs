// SPDX-License-Identifier: MPL-2.0
//! KI-AU-025 (ADR-10256): portal sound reads the run-time geometry state, and air between two rock
//! shells is not rock.
//!
//! - A blocker plug set at run time ([`GeomState::set_blocker`]) closes its portals for sound in the
//!   same generation as for the queries and the nav: no portal path crosses a closed portal. Before the
//!   fix the portal graph kept each plug's cooked `initially_active` flag.
//! - On a straight segment through rock, a stretch between two inner rock faces whose middle is not in
//!   rock (another passage, or the open air of a cut) does not count toward the occlusion. Before the fix
//!   the span ran from the first rock face seen from each end, air included.
//!
//! The geometry is the Switchbacks fixture on the canyon floor, cooked with two collapsible runs (the
//! blockers test's `BETWEEN` layout).
#![cfg(all(feature = "stage_b", feature = "fixtures"))]
#![allow(clippy::unwrap_used)]

use regia_world_geom::checks::{only_ramp_facet_failures, waive_ramp_facets};
use regia_world_geom::compat::fixtures::for_map;
use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
use regia_world_geom::cook::{CookError, CookInputs, GroundInput, cook};
use regia_world_geom::cooked::CookedZoneShape;
use regia_world_geom::passages::PassagesDocument;
use regia_world_geom::portal_sound::{PortalSoundMap, PortalSoundSettings, SoundCell, SoundPathKind};
use regia_world_geom::{BlockerId, FaceMask, GeomState, PortalId, WorldGeom};

/// The gallery run and a tube run between the two junctions (as in `tests/blockers.rs`).
const BETWEEN: &str = "blockers: [(passage: \"gallery\", from_s_m: 40.0, to_s_m: 70.0), (passage: \"tube\", from_s_m: 780.0, to_s_m: 810.0)]";

fn cook_geom(layer_extra: &str) -> WorldGeom {
    let passages = PassagesDocument::from_layout(for_map("switchbacks").unwrap())
        .to_ron()
        .unwrap();
    let doc = format!(
        "(version: 1, ground_tile_cells: 16, layers: [(id: \"tubes\", source: Passages(path: \"map.passages.ron\"), {layer_extra})])"
    );
    let read = |p: &str| {
        if p == "map.passages.ron" {
            Ok(passages.as_bytes().to_vec())
        } else {
            Err(format!("{p}: not found"))
        }
    };
    let terrain =
        TerrainSampler::new(HeightGrid::square(4, vec![8192; 16]).unwrap(), 1280.0).with_zero_counts(16384);
    let ground = GroundInput {
        lattice_n: 4,
        width_m: 1280.0,
        offset_m: -512.0,
        step_m: 1.0 / 32.0,
        counts: vec![8192; 16],
    };
    let run = |document: &str| {
        cook(&CookInputs {
            document: document.as_bytes(),
            ground: &ground,
            terrain: Some(&terrain),
            read_file: &read,
        })
    };
    // ADR-8359: a test cook waives the two known Switchbacks ramp facets by hash and recooks.
    let out = match run(&doc) {
        Err(CookError::Checks(report)) if only_ramp_facet_failures(&report) => {
            run(&waive_ramp_facets(&doc, &report).unwrap())
        }
        other => other,
    }
    .unwrap();
    WorldGeom::from_cooked(&out.file.encode().unwrap()).unwrap()
}

/// Section zone centres and points 6 m around each mouth (3 m up), as the pinned digest test uses.
fn probe_points(geom: &WorldGeom, map: &PortalSoundMap) -> Vec<[f32; 3]> {
    let mut points: Vec<[f32; 3]> = geom
        .zones()
        .iter()
        .filter_map(|z| match z.shape {
            CookedZoneShape::OrientedBox { center_mm, .. } => Some(center_mm.map(|c| c as f32 / 1000.0)),
            CookedZoneShape::Capsule { .. } => None,
        })
        .collect();
    for p in geom.portals() {
        if map.portal_is_mouth(p.id) {
            let c = map.portal_centre(p.id).unwrap();
            for d in [
                [6.0, 3.0, 0.0],
                [-6.0, 3.0, 0.0],
                [0.0, 3.0, 6.0],
                [0.0, 3.0, -6.0],
            ] {
                points.push([c[0] + d[0], c[1] + d[1], c[2] + d[2]]);
            }
        }
    }
    points
}

#[test]
fn a_blocker_set_at_run_time_closes_its_portals_for_sound() {
    let geom = cook_geom(BETWEEN);
    assert!(!geom.blockers().is_empty(), "the cook wrote plugs");
    let map = PortalSoundMap::new(&geom);
    let settings = PortalSoundSettings::default();
    let clear = geom.new_state();
    let points = probe_points(&geom, &map);

    let mut closed = clear.clone();
    for plug in geom.blockers() {
        closed.set_blocker(&geom, BlockerId(plug.id), true).unwrap();
    }
    let shut: Vec<u16> = geom
        .portals()
        .iter()
        .map(|p| p.id)
        .filter(|&id| !geom.portal_open(&closed, PortalId(id)))
        .collect();
    assert!(!shut.is_empty(), "the active plugs close portals for the nav");

    // Pairs whose clear-state portal path crosses a portal the plugs close.
    let mut crossing = 0usize;
    for s in &points {
        for l in &points {
            let before = map.path(&geom, &clear, &settings, *s, *l);
            if before.kind != SoundPathKind::Portal || !before.portals.iter().any(|id| shut.contains(id)) {
                continue;
            }
            crossing += 1;
            let after = map.path(&geom, &closed, &settings, *s, *l);
            assert!(
                after.portals.iter().all(|id| !shut.contains(id)),
                "with every plug active the path {s:?} -> {l:?} still crosses closed portals: {:?} (closed {shut:?})",
                after.portals
            );
            assert!(
                after.kind != SoundPathKind::Portal || after.length_m >= before.length_m,
                "a detour is never shorter: {} < {}",
                after.length_m,
                before.length_m
            );
        }
    }
    assert!(crossing > 0, "some probe path crosses a plugged portal");

    // Clearing the plugs again gives the clear-state paths back, bit for bit.
    let mut reopened = closed.clone();
    for plug in geom.blockers() {
        reopened.set_blocker(&geom, BlockerId(plug.id), false).unwrap();
    }
    for s in points.iter().take(12) {
        for l in points.iter().take(12) {
            assert_eq!(
                map.path(&geom, &reopened, &settings, *s, *l),
                map.path(&geom, &clear, &settings, *s, *l)
            );
        }
    }
}

/// The first rock face on `a -> b` as the occlusion sees it: a covered shell (`rock_between`) or uncut
/// ground and walls (`segment`), whichever comes first.
fn first_face(geom: &WorldGeom, state: &GeomState, a: [f32; 3], b: [f32; 3]) -> Option<f32> {
    let shell = geom.rock_between(state, a, b);
    let ground = geom
        .segment(state, a, b, FaceMask(FaceMask::GROUND.0 | FaceMask::WALL.0))
        .map(|h| h.t);
    match (shell, ground) {
        (Some(x), Some(y)) => Some(regia_detsim::float::det_min(x, y)),
        (x, y) => x.or(y),
    }
}

fn lerp(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    regia_detsim::math::sqrt(d[0] * d[0] + d[1] * d[1] + d[2] * d[2])
}

#[test]
fn air_between_two_rock_shells_is_not_rock() {
    let geom = cook_geom("");
    let map = PortalSoundMap::new(&geom);
    let settings = PortalSoundSettings::default();
    let state = geom.new_state();
    let points = probe_points(&geom, &map);

    let mut checked = 0usize;
    for (i, s) in points.iter().enumerate() {
        for l in points.iter().skip(i + 1) {
            let (s_cell, l_cell) = (
                map.cell_at(&geom, &state, &settings, *s),
                map.cell_at(&geom, &state, &settings, *l),
            );
            if s_cell == SoundCell::Rock || l_cell == SoundCell::Rock {
                continue;
            }
            let (Some(t_in), Some(t_out)) = (
                first_face(&geom, &state, *s, *l),
                first_face(&geom, &state, *l, *s),
            ) else {
                continue;
            };
            let len = dist(*s, *l);
            let outer = (1.0 - t_in - t_out) * len;
            if outer < 4.0 {
                continue;
            }
            // Air inside the outer faces: samples every 10 cm whose cell is not rock, in runs of at
            // least 2 m (a passage or the cut, not a sample landing on a face).
            let n = (outer / 0.1) as usize;
            let (mut air, mut run) = (0.0f32, 0.0f32);
            for k in 1..n {
                let t = t_in + (1.0 - t_in - t_out) * (k as f32 / n as f32);
                if map.cell_at(&geom, &state, &settings, lerp(*s, *l, t)) != SoundCell::Rock {
                    run += outer / n as f32;
                } else {
                    if run >= 2.0 {
                        air += run;
                    }
                    run = 0.0;
                }
            }
            if run >= 2.0 {
                air += run;
            }
            if air < 2.0 {
                continue;
            }
            checked += 1;
            let occlusion = map.occlusion_m(&geom, &state, &settings, *s, *l);
            assert!(
                occlusion <= outer - 0.5 * air,
                "{s:?} -> {l:?}: occlusion {occlusion} m counts the {air} m of air between the shells \
                 (outer faces {outer} m apart)"
            );
            assert!(
                occlusion >= settings.min_occlusion_m,
                "rock is still reported: {occlusion}"
            );
        }
    }
    assert!(
        checked > 0,
        "some probe segment crosses air between two rock shells"
    );
}
