// SPDX-License-Identifier: MPL-2.0
//! Spec 54 tests 19 and 21 as counts: a disabled writer allocates nothing and writes nothing on
//! the marker path; an enabled one allocates nothing per marker after warm-up (names interned).
//!
//! Its own test binary: it installs a counting global allocator.

use regia_render::breadcrumbs::{BreadcrumbConfig, Breadcrumbs, CrumbList};

use regia_test_utils::alloc_counter::{self, CountingAlloc};

// The shared counting allocator (ADR-3291): this thread's requests.
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// This thread's allocation requests so far.
fn allocs() -> u64 {
    alloc_counter::thread_allocs()
}

#[test]
fn disabled_writer_marker_path_allocates_and_writes_nothing() {
    let b = Breadcrumbs::new(BreadcrumbConfig {
        enabled: false,
        ..BreadcrumbConfig::default()
    });
    let mut list = CrumbList::new();
    let before = allocs();
    for _ in 0..1000 {
        drop(b.pass(&mut list, "gbuffer"));
    }
    assert_eq!(allocs(), before, "no allocation");
    assert!(list.is_empty(), "no list write");
}

#[test]
fn enabled_writer_allocates_nothing_per_marker_after_warm_up() {
    let b = Breadcrumbs::default();
    let mut list = CrumbList::new();
    drop(b.pass(&mut list, "gbuffer")); // interns the name
    list.clear();
    let before = allocs();
    for _ in 0..200 {
        drop(b.pass(&mut list, "gbuffer"));
    }
    assert_eq!(allocs(), before, "no heap allocation per marker");
    assert_eq!(list.len(), 400, "two 8-byte list writes per pass");
}

/// Spec 54 tests 19 and 21 for atomic stores (ADR-11077): the store counter
/// (`breadcrumbs::thread_atomic_stores`, `test-hooks` builds) sees every atomic write the
/// breadcrumb code issues on this thread, including the two of a mutex acquisition.
///
/// - Test 19: with the writer off, a marker is one relaxed load: no store, no allocation and no
///   list write, on the instance path ([`Breadcrumbs::pass`]) and on the frame path
///   (`frame_pass`, `frame_pass_tag`).
/// - Test 21: with the writer on, after warm-up, a marker costs at most 2 atomic stores and no heap
///   allocation; the frame path, whose tags are cached per thread, stores nothing at all.
/// - The counter is not the allocation counter: `Breadcrumbs::configure` is three relaxed stores
///   and no allocation, and the counter moves by exactly three.
#[test]
fn breadcrumb_tests_19_and_21_count_atomic_stores() {
    use regia_render::breadcrumbs::{self, thread_atomic_stores};

    const MARKERS_PER_SCOPE: u64 = 2;
    // One `&'static str` for every frame-path call: the per-thread tag cache keys a name by its
    // address, and two equal literals need not share one.
    static FRAME_PATH_PASS: &str = "frame_path_pass";

    // A store that is not an allocation still counts.
    let b = Breadcrumbs::default();
    let (stores, before) = (thread_atomic_stores(), allocs());
    b.configure(BreadcrumbConfig::default());
    assert_eq!(allocs(), before, "configure allocates nothing");
    assert_eq!(
        thread_atomic_stores() - stores,
        3,
        "configure is three relaxed stores (ring frames, timestamps, enabled)"
    );

    // Test 19, instance path: the writer off.
    let off = Breadcrumbs::new(BreadcrumbConfig {
        enabled: false,
        ..BreadcrumbConfig::default()
    });
    let mut list = CrumbList::new();
    let (stores, before) = (thread_atomic_stores(), allocs());
    for _ in 0..1000 {
        drop(off.pass(&mut list, "gbuffer"));
    }
    assert_eq!(
        thread_atomic_stores(),
        stores,
        "test 19: no atomic store when off"
    );
    assert_eq!(allocs(), before, "test 19: no allocation when off");
    assert!(list.is_empty(), "test 19: no list write when off");

    // Test 21, instance path: the writer on, after warm-up.
    drop(b.pass(&mut list, "gbuffer")); // interns the name
    list.clear();
    let (stores, before) = (thread_atomic_stores(), allocs());
    for _ in 0..200 {
        drop(b.pass(&mut list, "gbuffer"));
    }
    let markers = list.len() as u64;
    let spent = thread_atomic_stores() - stores;
    assert_eq!(
        markers,
        200 * MARKERS_PER_SCOPE,
        "one 8-byte list write per marker"
    );
    assert_eq!(allocs(), before, "test 21: no heap allocation per marker");
    assert!(
        spent <= 2 * markers,
        "test 21: at most 2 atomic stores per marker, got {spent} for {markers} markers"
    );
    assert!(
        spent > 0,
        "the instance path takes the name-table lock: the counter sees stores that allocate nothing"
    );

    // The frame path on the process writer (only this test in the binary touches it).
    let tag = breadcrumbs::intern(FRAME_PATH_PASS);
    breadcrumbs::configure(BreadcrumbConfig {
        enabled: false,
        ..BreadcrumbConfig::default()
    });
    breadcrumbs::begin_frame(1);
    let (stores, before) = (thread_atomic_stores(), allocs());
    for _ in 0..1000 {
        drop(breadcrumbs::frame_pass(FRAME_PATH_PASS));
        drop(breadcrumbs::frame_pass_tag(tag));
    }
    assert_eq!(
        thread_atomic_stores(),
        stores,
        "test 19: the frame path stores nothing when off"
    );
    assert_eq!(
        allocs(),
        before,
        "test 19: the frame path allocates nothing when off"
    );

    breadcrumbs::configure(BreadcrumbConfig::default());
    drop(breadcrumbs::frame_pass(FRAME_PATH_PASS)); // fills this thread's tag cache
    breadcrumbs::begin_frame(2);
    let (stores, before) = (thread_atomic_stores(), allocs());
    for _ in 0..100 {
        drop(breadcrumbs::frame_pass(FRAME_PATH_PASS));
        drop(breadcrumbs::frame_pass_tag(tag));
    }
    let spent = thread_atomic_stores() - stores;
    assert_eq!(
        allocs(),
        before,
        "test 21: the frame path allocates nothing per marker"
    );
    assert!(
        spent <= 2 * 400,
        "test 21: at most 2 atomic stores per frame-path marker, got {spent} for 400 markers"
    );
    assert_eq!(
        spent, 0,
        "a cached frame-path tag takes no lock and stores nothing"
    );
}
