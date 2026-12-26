// SPDX-License-Identifier: MPL-2.0
//! An 8192 texel bake to files needs memory for a band of rows and not for the maps (ADR-16813).
//!
//! A counting global allocator measures the live heap during the bake. The two maps hold
//! 8192 * 8192 * 4 samples, 1 GiB as floats and 256 MiB as bytes; the high-water mark above the
//! starting heap must stay under `HEAP_CAP`. The UV island is small so that few rays are cast:
//! the row buffers do not depend on the coverage. This file holds one test so no other test
//! shares the counter. CPU only.

// A global allocator needs `unsafe impl GlobalAlloc`; its own binary.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_asset_pipeline::mesh_map_bake::{
    BakeMesh, BakeSettings, BakeTarget, MapFormat, MapKind, bake_to_dir,
};

const HEAP_CAP: usize = 48 << 20;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: every call forwards to `System` with the caller's layout; the counters only observe.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grow(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            grow(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
            grow(new_size);
        }
        new
    }
}

#[global_allocator]
static HEAP: Counting = Counting;

fn grow(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::SeqCst) + bytes;
    PEAK.fetch_max(live, Ordering::SeqCst);
}

fn quad(z: f32) -> BakeMesh {
    BakeMesh {
        positions: vec![[-1.0, -1.0, z], [1.0, -1.0, z], [1.0, 1.0, z], [-1.0, 1.0, z]],
        normals: vec![[0.0, 0.0, 1.0]; 4],
        uvs: vec![[0.49, 0.49], [0.51, 0.49], [0.51, 0.51], [0.49, 0.51]],
        indices: vec![0, 1, 2, 0, 2, 3],
        ..BakeMesh::default()
    }
}

#[test]
fn an_8k_bake_to_files_holds_a_band_of_rows() {
    let dir = regia_test_utils::TempDir::new("mesh-map-bake-8k");
    let settings = BakeSettings {
        maps: vec![MapKind::Normal, MapKind::Height],
        resolution: 8192,
        format: MapFormat::Unorm8,
        front: 0.2,
        rear: 0.2,
        padding: 16,
        ..BakeSettings::default()
    };
    let target = BakeTarget {
        dir: dir.path(),
        mesh_path: "low.obj",
        high_path: "high.obj",
    };
    let (low, high) = (quad(0.0), quad(0.1));
    let start = LIVE.load(Ordering::SeqCst);
    PEAK.store(start, Ordering::SeqCst);
    let (output, written) =
        bake_to_dir(&low, &high, &settings, None, None, &target).unwrap_or_else(|e| panic!("{e}"));
    let peak = PEAK.load(Ordering::SeqCst) - start;
    println!(
        "peak {} KiB, {} texels covered",
        peak >> 10,
        output.covered_texels
    );
    assert!(peak < HEAP_CAP, "peak {peak} bytes");
    assert!(output.covered_texels > 20_000);
    assert_eq!(output.missed_texels, 0);
    for (_, path) in &written.textures {
        let (width, height) = image::image_dimensions(path).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((width, height), (8192, 8192));
    }
}
