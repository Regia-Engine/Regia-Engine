// SPDX-License-Identifier: MPL-2.0
//! `regia_asset::PakStreamWriter` writes a pak several times larger than its memory cap
//! (ADR-13215). A counting global allocator measures the live heap while the writer packs
//! cooked files from disk into a pak of about 100 MiB: the high-water mark above the starting heap
//! must stay under [`HEAP_CAP`] (16 MiB), and the finished pak must be over four times that cap.
//! The sources cover each write path: blocks lz4 keeps, a payload stored raw after a full lz4
//! pass (a flat run past the reader's bomb ratio, copied a second time), noise lz4 gives up on
//! after one block, and a duplicate payload that is cut back.
//!
//! The same inputs then go through the in-memory `write_pak`, whose output must match byte for
//! byte; its peak heap is printed for comparison (it holds the whole pak and every payload). The
//! counter sees the Rust heap, not the page cache or the file mapping the final check opens.
//! Counts, not time; this file holds one test so no other test shares the counter. CPU only.

// A global allocator needs `unsafe impl GlobalAlloc` (as `terrain_tile_memory.rs`); its own binary.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_asset::{
    AssetId, AssetManifest, ManifestEntry, PakStreamOptions, PakStreamWriter, cooked_file_name,
};
use regia_asset_pipeline::{PakWriteOptions, write_pak};
use regia_core::id::{Guid, TypePathHash};

/// Live heap bytes and their high-water mark since the last [`reset_peak`].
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

fn grow(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::SeqCst) + bytes;
    PEAK.fetch_max(live, Ordering::SeqCst);
}

fn reset_peak() -> usize {
    let live = LIVE.load(Ordering::SeqCst);
    PEAK.store(live, Ordering::SeqCst);
    live
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// The streaming writer's heap budget above the starting heap.
const HEAP_CAP: usize = 16 << 20;

const MIB: usize = 1 << 20;

/// How a source file's bytes are generated.
#[derive(Clone, Copy)]
enum Fill {
    /// Alternating 64 KiB runs of noise and text: lz4 keeps it at about half size.
    Mixed,
    /// One repeated byte: lz4 shrinks it past the reader's bomb ratio, so it is stored raw.
    Flat,
    /// Noise: lz4 cannot shrink it.
    Noise,
}

/// Writes `len` bytes of `fill` to `path` 1 MiB at a time (the test never holds a source whole).
fn write_source(path: &Path, len: usize, fill: Fill, seed: u64) {
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).expect("create source"));
    let mut x = seed | 1;
    let mut chunk = vec![0u8; MIB];
    let mut written = 0;
    while written < len {
        let n = (len - written).min(MIB);
        for (i, b) in chunk[..n].iter_mut().enumerate() {
            let at = written + i;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = match fill {
                Fill::Flat => 0x5a,
                Fill::Noise => (x >> 32) as u8,
                Fill::Mixed if (at / (64 << 10)) % 2 == 0 => (x >> 32) as u8,
                Fill::Mixed => b"regia streaming pak "[at % 20],
            };
        }
        file.write_all(&chunk[..n]).expect("write source");
        written += n;
    }
    file.flush().expect("flush source");
}

/// Compares two files 1 MiB at a time.
fn same_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(fa), Ok(fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let (mut fa, mut fb) = (std::io::BufReader::new(fa), std::io::BufReader::new(fb));
    let (mut ba, mut bb) = (vec![0u8; MIB], vec![0u8; MIB]);
    loop {
        let na = fa.read(&mut ba).unwrap_or(0);
        let mut nb = 0;
        while nb < na {
            match fb.read(&mut bb[nb..na]) {
                Ok(0) | Err(_) => return false,
                Ok(n) => nb += n,
            }
        }
        if na == 0 {
            return fb.read(&mut bb[..1]).unwrap_or(1) == 0;
        }
        if ba[..na] != bb[..na] {
            return false;
        }
    }
}

#[test]
fn streaming_writer_packs_a_pak_far_larger_than_its_heap_cap() {
    let root = regia_test_utils::unique_temp_dir("pak-stream-memory");
    let cooked = root.join("cooked");
    std::fs::create_dir_all(&cooked).expect("cooked dir");
    let sources: [(u128, &str, usize, Fill, u64); 5] = [
        (1, "t::Mixed", 72 * MIB, Fill::Mixed, 11),
        (2, "t::Flat", 24 * MIB, Fill::Flat, 12),
        (3, "t::Noise", 40 * MIB, Fill::Noise, 13),
        (4, "t::MixedAgain", 72 * MIB, Fill::Mixed, 11),
        (5, "t::Small", 3 * MIB + 17, Fill::Mixed, 15),
    ];
    let mut entries = Vec::new();
    let mut rows = Vec::new();
    for (n, type_path, len, fill, seed) in sources {
        let id = AssetId(Guid::from_u128(n));
        write_source(&cooked.join(cooked_file_name(id)), len, fill, seed);
        entries.push((id, type_path));
        rows.push(ManifestEntry {
            path: format!("big/{n}.bin"),
            id,
            type_path: type_path.to_string(),
        });
    }

    let streamed = root.join("streamed.fpak");
    let before = reset_peak();
    let mut writer = PakStreamWriter::create(&streamed, PakStreamOptions::default()).expect("create");
    for &(id, type_path) in &entries {
        writer
            .add_file(id, type_path, None, &cooked.join(cooked_file_name(id)))
            .expect("add_file");
    }
    for row in &rows {
        writer.add_manifest_entry(row.clone());
    }
    let toc = writer.finish().expect("finish");
    let stream_peak = PEAK.load(Ordering::SeqCst) - before;
    drop(toc);

    let pak_len = std::fs::metadata(&streamed).expect("pak metadata").len() as usize;
    eprintln!(
        "streaming writer: pak {} MiB, peak heap above start {:.2} MiB (cap {} MiB)",
        pak_len / MIB,
        stream_peak as f64 / MIB as f64,
        HEAP_CAP / MIB
    );
    assert!(
        pak_len > 4 * HEAP_CAP,
        "the pak ({pak_len} bytes) is over four times the cap"
    );
    assert!(
        stream_peak < HEAP_CAP,
        "streaming writer peak heap {stream_peak} bytes, cap {HEAP_CAP}"
    );

    // Same inputs through the in-memory writer: identical bytes, and its peak for comparison.
    let expected = root.join("expected.fpak");
    let manifest = AssetManifest { entries: rows };
    let typed: Vec<(AssetId, TypePathHash)> = entries
        .iter()
        .map(|&(id, type_path)| (id, TypePathHash::of(type_path)))
        .collect();
    let before = reset_peak();
    write_pak(&expected, &cooked, &typed, &manifest, &PakWriteOptions::default()).expect("write_pak");
    let in_memory_peak = PEAK.load(Ordering::SeqCst) - before;
    eprintln!(
        "write_pak: peak heap above start {:.2} MiB",
        in_memory_peak as f64 / MIB as f64
    );
    assert!(
        same_bytes(&streamed, &expected),
        "streamed pak equals write_pak's"
    );

    let reader = regia_asset::PakReader::open(&streamed).expect("open");
    let entry = |n: u128| {
        reader
            .toc
            .entries
            .iter()
            .find(|e| e.id == AssetId(Guid::from_u128(n)))
            .expect("entry")
            .clone()
    };
    assert!(entry(1).compressed_size < entry(1).size, "mixed data stays lz4");
    assert_eq!(entry(2).compressed_size, entry(2).size, "flat run stored raw");
    assert_eq!(entry(3).compressed_size, entry(3).size, "noise stored raw");
    assert_eq!(
        entry(1).offset,
        entry(4).offset,
        "duplicate payload shares a blob"
    );
    drop(reader);
    let _ = std::fs::remove_dir_all(root);
}
