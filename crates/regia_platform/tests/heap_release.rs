// SPDX-License-Identifier: MPL-2.0
//! `release_free_heap` returns freed, fragmented heap pages to the OS (ADR-12485).
//!
//! Freed blocks with live blocks between them stay resident under glibc until `malloc_trim`:
//! the shape a driver's shader compiler leaves on a first launch (the Steam Deck's cold-cache
//! session held about 1.3 GB above a warm start). One test per binary: the RSS it reads is the
//! whole process's, so no other test may allocate beside it.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
use regia_platform::process_memory;
use regia_platform::release_free_heap;

/// glibc: 256 MiB of 4 KiB blocks, every 64th kept alive so no freed run touches the heap's top;
/// releasing the free heap gives at least half of it back.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn freed_fragmented_heap_goes_back_to_the_os() {
    const BLOCK: usize = 4096;
    const BLOCKS: usize = 64 * 1024;
    const MIB: u64 = 1 << 20;
    let resident = || process_memory().map_or(0, |m| m.resident_bytes);

    let start = resident();
    let blocks: Vec<Box<[u8]>> = (0..BLOCKS)
        .map(|i| vec![(i % 251) as u8 + 1; BLOCK].into_boxed_slice())
        .collect();
    let filled = resident();
    assert!(
        filled >= start + 200 * MIB,
        "the blocks were not resident: {start} -> {filled} bytes"
    );
    let kept: Vec<Box<[u8]>> = blocks.into_iter().step_by(64).collect();
    let freed = resident();
    assert!(
        freed >= start + 200 * MIB,
        "the allocator returned the fragmented pages on free already: {freed} bytes resident (the case \
         under test is pages it keeps)"
    );

    assert!(release_free_heap(), "glibc had free pages to return");
    let released = resident();
    assert!(
        freed.saturating_sub(released) >= 128 * MIB,
        "RSS {} MiB -> {} MiB after release_free_heap (at least 128 MiB of the 252 MiB freed must go back)",
        freed / MIB,
        released / MIB
    );
    assert_eq!(kept.len(), BLOCKS / 64);
    assert!(kept.iter().all(|b| b[0] != 0));
}

/// Other C libraries have no trim call here: nothing is returned and nothing is claimed.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[test]
fn other_allocators_report_nothing_released() {
    assert!(!release_free_heap());
}

/// A host that calls the trim for its effect alone, as the pipeline warm does, must get no
/// `unused_must_use` warning (an error under `-D warnings`). The call is compiled here, not run:
/// the test above measures this process's RSS, and a trim beside it would return the pages it
/// expects to still be resident.
#[test]
#[deny(unused_must_use)]
fn the_trim_compiles_as_a_bare_statement() {
    let host_call: fn() = || {
        regia_platform::release_free_heap();
    };
    std::hint::black_box(host_call);
}
