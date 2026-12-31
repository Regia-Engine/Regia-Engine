// SPDX-License-Identifier: MPL-2.0
//! Baked GI volumes (`.fgiv`) against the old-bytes corpus (ADR-2743, ADR-10494):
//! `crates/regia_agent/tests/fixtures/format-corpus/baked-gi/`. The registry's crate does not load
//! `.fgiv` files (`COVERED_ELSEWHERE`), so the four checks run here.
//!
//! The corpus holds a version 5 file written by a released version 5 writer (real old bytes) and a
//! version 6 file of the same volume with one extra sun and extra-sun light in every probe.

#[path = "../../regia_agent/tests/format_corpus_support/mod.rs"]
mod format_corpus_support;

use regia_asset::baked_gi::{
    BAKED_GI_VERSION, BakeInfo, BakeLights, BakeSun, BakedEmitter, BakedGiVolume, BrickFlags, DetailBrick,
    GiComponent, ProbeData, ProbeFlags, ProbeMeta, TerrainLayer, VolumeLayout,
};

/// Decode through the migrating reader and encode at the current version.
fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    BakedGiVolume::from_bytes(bytes)
        .and_then(|v| v.to_bytes())
        .map_err(|e| e.to_string())
}

/// The corpus volume: a 2 × 2 terrain layer with two levels, one interior brick, 2 × 2 moments, a
/// baked emitter, light in the four components every version holds, and with `extra_suns` one
/// extra sun and its light (version 6 only). The same builder wrote `v5.fgiv` with the released
/// version 5 writer.
fn corpus_volume(extra_suns: bool) -> BakedGiVolume {
    let mut layout = VolumeLayout {
        terrain: Some(TerrainLayer {
            origin: [0.0, 0.0],
            spacing: [4.0, 4.0],
            counts: [2, 2],
            levels: vec![1.0, 4.0],
            ground: vec![0.0, 0.5, 1.0, 1.5],
        }),
        bricks: vec![DetailBrick {
            origin: [1.0, 0.5, 1.0],
            spacing: [1.0; 3],
            counts: [2, 1, 2],
            first_probe: 0,
            flags: BrickFlags::INTERIOR,
        }],
        moment_resolution: 2,
        max_distance: 16.0,
    };
    layout.assign_brick_offsets();
    let probes: Vec<ProbeData> = (0..layout.probe_count())
        .map(|i| {
            let k = i as f32;
            ProbeData {
                sh: std::array::from_fn(|c| {
                    if c < 4 {
                        let l = 0.25 + 0.05 * k + 0.1 * c as f32;
                        [
                            [l, 0.1 * l, -0.05 * l, 0.02 * l],
                            [0.9 * l, 0.0, 0.05 * l, 0.0],
                            [0.8 * l, -0.1 * l, 0.0, 0.03 * l],
                        ]
                    } else if extra_suns {
                        let l = 0.05 + 0.01 * k;
                        [
                            [0.6 * l, 0.0, 0.2 * l, 0.0],
                            [0.7 * l, 0.0, 0.2 * l, 0.0],
                            [l, 0.0, 0.3 * l, 0.0],
                        ]
                    } else {
                        [[0.0; 4]; 3]
                    }
                }),
                moments: (0..4)
                    .map(|t| {
                        let m = 1.0 + 0.5 * k + t as f32;
                        [m, m * m * 1.1]
                    })
                    .collect(),
                meta: ProbeMeta {
                    offset: [0.01 * k, 0.0, -0.02],
                    flags: ProbeFlags::VALID,
                },
            }
        })
        .collect();
    let mut lights = BakeLights {
        sun_illuminance: 80_000.0,
        sun_color: [1.0, 0.95, 0.9],
        sun_direction: [0.0, 1.0, 0.0],
        sky_scale: 1.5,
        fill_lux: 0.2,
        emissive_scale: 1.0,
        ..BakeLights::default()
    };
    if extra_suns {
        assert!(lights.extra_suns.push(BakeSun {
            illuminance: 0.3,
            color: [0.6, 0.7, 1.0],
            direction: [0.0, 0.6, 0.8],
        }));
    }
    let info = BakeInfo {
        seed: 7,
        rays_per_probe: 64,
        samples: 2,
        max_bounces: 3,
        scene_hash: 0x5eed,
        filtered: true,
    };
    let mut v = BakedGiVolume::from_probes(&layout, lights, info, &probes).expect("volume");
    v.emitters = Some(vec![BakedEmitter {
        min: [0.0, 0.0, 0.0],
        max: [1.0, 0.1, 1.0],
    }]);
    v
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format_corpus_support::corpus_dir().join("baked-gi").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn bless_missing_current_fixtures() {
    if format_corpus_support::blessing() {
        let bytes = corpus_volume(true).to_bytes().expect("v6 bytes");
        format_corpus_support::bless_current(
            "baked-gi",
            BAKED_GI_VERSION,
            "fgiv",
            &bytes,
            "the corpus volume of crates/regia_asset/tests/fgiv_format_corpus.rs with one extra sun, written at \
             version 6 (ADR-10494)",
        );
    }
}

#[test]
fn every_baked_gi_fixture_loads_round_trips_and_refuses_the_future() {
    let problems = format_corpus_support::check_format("baked-gi", BAKED_GI_VERSION, &load);
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The released version 5 bytes (the tag fixture) read with a zero extra-sun component, and this build's
/// version 5 writer reproduces them byte for byte (the legacy writer is the tag's).
#[test]
fn the_tag_v5_fixture_reads_with_zero_extra_suns_and_the_v5_writer_reproduces_it() {
    let v5 = fixture("v5.fgiv");
    assert_eq!(&v5[4..8], &5u32.to_le_bytes());
    let read = BakedGiVolume::from_bytes(&v5).expect("v5 reads");
    assert!(read.lights.extra_suns.is_empty());
    for i in 0..read.probe_count() {
        assert_eq!(
            read.probe_sh(i, GiComponent::ExtraSuns),
            [[0.0; 4]; 3],
            "probe {i}"
        );
        assert!(read.probe_sh(i, GiComponent::SunBounce)[0][0] > 0.0);
    }
    assert_eq!(read, corpus_volume(false));
    assert_eq!(corpus_volume(false).to_bytes_v5().expect("v5 writer"), v5);
    // The renderer's buffer holds all five SH records per probe (with a zero extra-sun record for v5).
    assert_eq!(read.runtime_sh_bytes().len(), read.probe_count() * 80);
}

/// The frozen version 6 file holds its extra sun in the lights and in every probe.
#[test]
fn the_v6_fixture_holds_its_extra_sun() {
    let v6 = fixture("v6.fgiv");
    assert_eq!(&v6[4..8], &6u32.to_le_bytes());
    let read = BakedGiVolume::from_bytes(&v6).expect("v6 reads");
    let want = corpus_volume(true);
    assert_eq!(read.lights.extra_suns, want.lights.extra_suns);
    assert_eq!(read.lights.extra_suns.len(), 1);
    for i in 0..read.probe_count() {
        assert!(read.probe_sh(i, GiComponent::ExtraSuns)[2][0] > 0.0, "probe {i}");
    }
    assert_eq!(read, want);
}
