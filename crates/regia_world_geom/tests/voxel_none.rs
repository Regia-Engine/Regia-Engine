// SPDX-License-Identifier: MPL-2.0
//! A map without voxel volumes is the map it was before volumes existed (spec 122 § 11.6): the canonical bytes, the
//! query answers, the state after a thousand edits and its snapshot. The pins are the same with and without the
//! `d2_voxels` feature, so running this file in both builds compares them.
#![cfg(feature = "stage_b")]
#![allow(clippy::unwrap_used)]

pub mod voxel_map;

use regia_world_geom::{Band, FaceMask, GeomState, GroundEdit, SpanBuf, SurfaceHit, WorldGeom};
use voxel_map::{cook_doc, document, files, hex};

const CANONICAL: &str = "3dd1ea572efab0ba4c29686b7abe311b1936aa97f72d2a6299df2b7962fed90c";
const QUERIES: &str = "0506794a606e20ceb830858f98cdb16e4b39472725f40e279884d578457acfe7";
const EDITED_STATE: &str = "06c72e30ef4f7d18 23826a75ad869d9f";
const EDITED_QUERIES: &str = "cc50ced7010164911ae0e6495816675ccf38aaecc140112e0d9d2d7684881a95";
/// The state hashes fresh and after each of three edits.
const STATE_HASHES: &str = "68752350ae1d483f 252c14a7fb97ef60 16b78c2dae2e829c f6ee190965e6108a";
/// The snapshot after them.
const SNAPSHOT: &str = "06091791653d4fde1e3f86a7465cdd078bd7a7eb43788448612d5f9959b47bfd";
const RAYS_AND_PUSHES: &str = "6d0d8e8b0bb2a7e95cfe504d7ee171ec45a432b0bba95157cd40457feaff9fee";

fn hit(h: &mut blake3::Hasher, s: Option<SurfaceHit>) {
    h.update(&[u8::from(s.is_some())]);
    if let Some(s) = s {
        for f in [s.y, s.normal[0], s.normal[1], s.normal[2]] {
            h.update(&f.to_bits().to_le_bytes());
        }
        h.update(&[s.kind as u8]);
        h.update(&s.tri.map_or(u32::MAX, |t| t.triangle).to_le_bytes());
        h.update(&s.material.to_le_bytes());
    }
}

/// The answers of 41 x 41 columns, each asked from above the ground, from inside the tube and from below it.
fn query_table(geom: &WorldGeom, state: &GeomState) -> String {
    let mut h = blake3::Hasher::new();
    let mut spans = SpanBuf::default();
    for k in 0..41 * 41 {
        let (x, z) = ((k % 41) as f32 * 0.75 - 15.0, (k / 41) as f32 * 0.75 - 15.0);
        geom.floors_at(state, x, z, &mut spans);
        h.update(&(spans.spans().len() as u32).to_le_bytes());
        for s in spans.spans() {
            hit(&mut h, Some(s.floor));
            hit(&mut h, s.ceiling);
        }
        hit(&mut h, Some(geom.place_floor(state, x, z)));
        for y in [4.0, -5.5, -16.0] {
            let s = geom.support(state, x, z, y);
            hit(&mut h, Some(s.floor));
            hit(&mut h, s.ceiling);
            let raw = geom.surface_at(state, x, z, y, 0.0);
            hit(&mut h, raw.under);
            hit(&mut h, raw.over);
        }
    }
    hex(&h.finalize())
}

#[test]
fn no_volumes_is_stage_b_bit_for_bit() {
    let out = cook_doc(&document(), &files(6.0)).unwrap_or_else(|e| panic!("{e} ({})", e.code()));
    let bytes = out.file.encode().unwrap();
    let canonical = hex(&blake3::hash(
        &regia_world_geom::cooked::encode_canonical(&out.file.canonical).unwrap(),
    ));
    let geom = WorldGeom::from_cooked(&bytes).unwrap();
    let mut state = geom.new_state();
    let queries = query_table(&geom, &state);
    for k in 0..1000i32 {
        let edit = GroundEdit::Crater {
            x_mm: (k * 7919).rem_euclid(50_000) - 25_000,
            z_mm: (k * 104_729).rem_euclid(50_000) - 25_000,
            radius_mm: 700 + k % 1300,
            depth_mm: 40 + k % 200,
        };
        state.apply_ground_edit(&geom, &edit).unwrap();
    }
    let mut snapshot = Vec::new();
    state.encode(&mut snapshot);
    let edited = format!(
        "{:016x} {}",
        state.state_hash(),
        hex(&blake3::hash(&snapshot)).split_at(16).0
    );
    let edited_queries = query_table(&geom, &state);
    println!("canonical {canonical}\nqueries {queries}\nstate {edited}\nedited {edited_queries}");
    assert_eq!(canonical, CANONICAL);
    assert_eq!(queries, QUERIES);
    assert_eq!(edited, EDITED_STATE);
    assert_eq!(edited_queries, EDITED_QUERIES);
}

fn plain_map() -> WorldGeom {
    let out = cook_doc(&document(), &files(6.0)).unwrap_or_else(|e| panic!("{e} ({})", e.code()));
    WorldGeom::from_cooked(&out.file.encode().unwrap()).unwrap()
}

/// The three edits of the state pins, in order.
fn edits() -> [GroundEdit; 3] {
    [
        GroundEdit::Crater {
            x_mm: 12_000,
            z_mm: -9000,
            radius_mm: 2500,
            depth_mm: 600,
        },
        GroundEdit::Berm {
            x_mm: -14_000,
            z_mm: 3000,
            radius_mm: 1800,
            height_mm: 450,
        },
        GroundEdit::Crater {
            x_mm: 0,
            z_mm: 0,
            radius_mm: 3000,
            depth_mm: 900,
        },
    ]
}

#[test]
fn state_hash_without_volumes_is_unchanged() {
    let geom = plain_map();
    let mut state = geom.new_state();
    let mut hashes = format!("{:016x}", state.state_hash());
    for edit in edits() {
        state.apply_ground_edit(&geom, &edit).unwrap();
        hashes.push_str(&format!(" {:016x}", state.state_hash()));
    }
    let mut snapshot = Vec::new();
    state.encode(&mut snapshot);
    assert_eq!(GeomState::decode(&geom, &snapshot).unwrap(), state);
    let snapshot = hex(&blake3::hash(&snapshot));
    println!("hashes {hashes}\nsnapshot {snapshot}");
    assert_eq!(hashes, STATE_HASHES);
    assert_eq!(snapshot, SNAPSHOT);
}

/// Rays and disc pushes through the ground and the tube; `query_table` has the columns.
#[test]
fn query_table_is_the_same_without_volumes() {
    let geom = plain_map();
    let mut state = geom.new_state();
    let mut h = blake3::Hasher::new();
    for round in 0..2 {
        for k in 0..2000u32 {
            // Quarter meters from three strides coprime to their ranges.
            let at = |stride: u32, range: u32, lo: f32| lo + ((k * stride) % range) as f32 * 0.25;
            let from = [at(37, 113, -14.0), at(11, 81, -16.0), at(29, 113, -14.0)];
            let to = [at(17, 109, -13.5), at(23, 75, -15.5), at(41, 107, -13.0)];
            match geom.segment(&state, from, to, FaceMask::SOLID) {
                None => {
                    h.update(&[0]);
                }
                Some(s) => {
                    h.update(&[1, s.kind as u8]);
                    for f in [s.t, s.point[0], s.point[1], s.point[2]] {
                        h.update(&f.to_bits().to_le_bytes());
                    }
                }
            }
            let band = Band {
                lo: from[1],
                hi: from[1] + 1.5,
            };
            let push = geom.push_disc(&state, from[0], from[2], 0.5, band);
            for f in push.xz {
                h.update(&f.to_bits().to_le_bytes());
            }
            h.update(&push.contacts.to_le_bytes());
        }
        if round == 0 {
            for edit in edits() {
                state.apply_ground_edit(&geom, &edit).unwrap();
            }
        }
    }
    let rays = hex(&h.finalize());
    println!("rays {rays}");
    assert_eq!(rays, RAYS_AND_PUSHES);
}
