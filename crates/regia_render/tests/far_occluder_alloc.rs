// SPDX-License-Identifier: MPL-2.0
//! The far-band pack of a steady frame reuses the caller's band (ADR-14804): once the proxies
//! and lighting match the previous pack, `MeshOccluderBlock::build_with_far_band_into` copies the
//! cached blobs into the band it is given without allocating, and agrees with the owning
//! `build_with_far_band`.
//!
//! Its own test binary: the counting allocator is the process's global allocator.

use regia_render::{FarOccluderBand, MAX_MESH_OCCLUDERS, MeshOccluder, MeshOccluderBlock, OccluderLighting};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static A: CountingAlloc = CountingAlloc::new();

fn far_hull(x: f32, z: f32) -> MeshOccluder {
    MeshOccluder {
        center: [x, 1.0, z],
        axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        half_extents: [2.0, 1.0, 1.5],
        albedo: [0.35, 0.35, 0.35],
        ground_y: 0.0,
        far_band: true,
    }
}

/// 200 opted-in proxies: 32 fill the near slots and 168 go to the far band, past the 128 the
/// uniform backend holds.
fn proxies() -> Vec<MeshOccluder> {
    (0..200)
        .map(|k| {
            let col = (k % 15) as f32 - 7.0;
            let row = (k / 15) as f32;
            far_hull(col * 6.0, -10.0 - row * 7.0)
        })
        .collect()
}

const LIGHT: OccluderLighting = OccluderLighting {
    toward_sun: [0.0, 0.05, 0.9987],
    sun: [200.0; 3],
    sky_ambient: [[100.0; 3], [20.0; 3]],
    fill: None,
    eye: [0.0, 12.0, 0.0],
};

#[test]
fn steady_far_band_pack_reuses_the_band_without_allocating() {
    let proxies = proxies();
    let mut band = FarOccluderBand::default();
    // First pack: builds and caches; the band takes its capacity here.
    let first = MeshOccluderBlock::build_with_far_band_into(&proxies, &LIGHT, 512, &mut band);
    assert_eq!(
        band.len(),
        200 - MAX_MESH_OCCLUDERS,
        "168 proxies past the near slots"
    );

    let (blocks, stats) = alloc_counter::measure(|| {
        let mut same = true;
        for _ in 0..16 {
            let block = MeshOccluderBlock::build_with_far_band_into(&proxies, &LIGHT, 512, &mut band);
            same &= block == first;
        }
        same
    });
    assert!(blocks, "a steady pack returns the cached block");
    assert_eq!(
        stats.allocs, 0,
        "16 steady far-band packs into a held band allocated {} times ({} bytes)",
        stats.allocs, stats.bytes
    );

    let (owned_block, owned_band) = MeshOccluderBlock::build_with_far_band(&proxies, &LIGHT, 512);
    assert_eq!(
        owned_block, first,
        "the in-place and owning packs agree on the block"
    );
    assert_eq!(
        owned_band, band,
        "the in-place and owning packs agree on the far band"
    );

    // No proxies empties the held band.
    let empty = MeshOccluderBlock::build_with_far_band_into(&[], &LIGHT, 512, &mut band);
    assert_eq!(empty, MeshOccluderBlock::default());
    assert!(band.is_empty(), "an empty proxy list clears the band");
}
