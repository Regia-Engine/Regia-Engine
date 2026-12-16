// SPDX-License-Identifier: MPL-2.0
//! `memory::release_free_memory` (ADR-14509): after a program frees many small blocks, the trim
//! hands their pages back and reports a nonzero byte count on Linux with glibc, and `None` where
//! the release cannot be measured.

use regia_core::memory;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn freeing_64_mib_of_small_blocks_then_releasing_reports_bytes() {
    const BLOCK: usize = 256;
    const BLOCKS: usize = (64 << 20) / BLOCK;
    let mut blocks: Vec<Box<[u8; BLOCK]>> = Vec::with_capacity(BLOCKS);
    for i in 0..BLOCKS {
        // Nonzero contents, so every page is touched and resident.
        blocks.push(Box::new([(i % 251) as u8 | 1; BLOCK]));
    }
    // A block after the small ones keeps the freed run from merging into the arena top, where
    // free() alone could give it back without a trim.
    let fence = Box::new([1u8; BLOCK]);
    std::hint::black_box(&blocks);
    drop(blocks);
    let released = memory::release_free_memory();
    std::hint::black_box(&fence);
    let released = released.expect("glibc's trim is measurable on Linux");
    assert!(
        released > 0,
        "the freed small blocks' pages were released: {released}"
    );
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[test]
fn the_release_is_unmeasured_off_glibc() {
    assert_eq!(memory::release_free_memory(), None);
}
