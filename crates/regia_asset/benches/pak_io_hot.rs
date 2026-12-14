// SPDX-License-Identifier: MPL-2.0
//! Warm-cache timings of the pak read path the loader uses.
//!
//! Prints one line per measurement. Checks that the bytes read back match the
//! bytes written. Does not assert a duration: a loaded host moves these numbers,
//! and a wall-clock budget does not belong in a bench that other lanes will run.
//!
//! ```text
//! cargo bench -p regia_asset --bench pak_io_hot
//! ```
//!
//! The fixture is a v2 `.fpak` written the same way the unit tests write one:
//! a zeroed 60-byte header, 4096-aligned blobs, a postcard table of contents
//! whose entries record [`pak_entry_hash`], then a blake3 of the bytes before
//! the table of contents (the header is still zeros at that moment, which is
//! what [`verify_pak_file`] hashes). Nothing here changes the reader.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use regia_asset::{
    AssetId, FPAK_BLOB_ALIGNMENT, FPAK_COMPRESS_BLOCK_SIZE, FPAK_VERSION, PakEntry, PakIntegrity, PakReader,
    PakToc, encode_pak_header, flags, pak_entry_hash, verify_pak_file,
};
use regia_test_utils::{TempDir, write_atomic};

/// Timed passes per row. The printed number is the minimum, after the file is
/// already in the page cache.
const ITERS: u32 = 5;

/// One uncompressed blob large enough that a blake3 of it shows up beside the
/// per-call overhead.
const ONE_BYTES: usize = 32 * 1024 * 1024;

/// Many small blobs: the per-entry `fstat` and hash, not one big scan.
const MANY_ENTRIES: usize = 1024;
const MANY_BYTES: usize = 4096;

/// Eight lz4 blocks, the smallest entry the reader decompresses on the compute pool.
const LZ4_BYTES: usize = FPAK_COMPRESS_BLOCK_SIZE * 8;

struct Fixture {
    label: &'static str,
    path: PathBuf,
    ids: Vec<AssetId>,
    payloads: Vec<Vec<u8>>,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("pak_io_hot: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let dir = TempDir::new("pak-io-hot");
    let one = write_uncompressed(&dir, "one-32mib.fpak", "one_32mib", &[(ONE_BYTES, 0x9E37)])?;
    let many_sizes = vec![(MANY_BYTES, 0xC0FF); MANY_ENTRIES];
    let many = write_uncompressed(&dir, "many-4kib.fpak", "many_4kib", &many_sizes)?;
    let lz4 = write_compressed(&dir)?;
    println!("pak_io_hot note warm_page_cache=1 iters={ITERS} stat=min_us no_duration_assert=1");
    measure_uncompressed(&one)?;
    measure_uncompressed(&many)?;
    measure_compressed(&lz4)?;
    Ok(())
}

fn write_uncompressed(
    dir: &Path,
    file_name: &str,
    label: &'static str,
    sizes: &[(usize, u64)],
) -> Result<Fixture, String> {
    let mut data = vec![0u8; 60];
    let mut entries = Vec::with_capacity(sizes.len());
    let mut ids = Vec::with_capacity(sizes.len());
    let mut payloads = Vec::with_capacity(sizes.len());
    for (index, &(len, seed)) in sizes.iter().enumerate() {
        let id = AssetId::sub_asset(AssetId::NIL, &index.to_string());
        let mut payload = vec![0u8; len];
        fill_randomish(&mut payload, seed.wrapping_add(index as u64));
        push_raw(&mut data, &mut entries, id, &payload)?;
        ids.push(id);
        payloads.push(payload);
    }
    let bytes = finish(data, entries, false)?;
    let path = dir.join(file_name);
    write_atomic(&path, &bytes).map_err(|err| format!("write {label}: {err}"))?;
    Ok(Fixture {
        label,
        path,
        ids,
        payloads,
    })
}

fn write_compressed(dir: &Path) -> Result<Fixture, String> {
    let mut data = vec![0u8; 60];
    let mut entries = Vec::with_capacity(1);
    let id = AssetId::sub_asset(AssetId::NIL, "lz4");
    let mut payload = vec![0u8; LZ4_BYTES];
    fill_randomish(&mut payload, 0x1A4_7B3C);
    push_lz4(&mut data, &mut entries, id, &payload)?;
    let bytes = finish(data, entries, true)?;
    let path = dir.join("lz4-2mib.fpak");
    write_atomic(&path, &bytes).map_err(|err| format!("write lz4_2mib: {err}"))?;
    Ok(Fixture {
        label: "lz4_2mib",
        path,
        ids: vec![id],
        payloads: vec![payload],
    })
}

fn push_raw(
    data: &mut Vec<u8>,
    entries: &mut Vec<PakEntry>,
    id: AssetId,
    payload: &[u8],
) -> Result<(), String> {
    pad_to_blob(data);
    let offset = data.len();
    data.extend_from_slice(payload);
    let hash = recorded_hash(data, offset)?;
    entries.push(entry(id, offset, payload.len(), payload.len(), 0, hash)?);
    Ok(())
}

fn push_lz4(
    data: &mut Vec<u8>,
    entries: &mut Vec<PakEntry>,
    id: AssetId,
    payload: &[u8],
) -> Result<(), String> {
    if payload.is_empty() {
        return Err("compressed fixture is empty".to_string());
    }
    pad_to_blob(data);
    let offset = data.len();
    let mut block_offsets = Vec::new();
    let mut compressed_blocks = Vec::new();
    let mut raw_offset = 0u32;
    for chunk in payload.chunks(FPAK_COMPRESS_BLOCK_SIZE) {
        block_offsets.push(raw_offset);
        let block = lz4_flex::compress_prepend_size(chunk);
        let added = u32::try_from(block.len()).map_err(|_| "lz4 block longer than u32".to_string())?;
        raw_offset = raw_offset
            .checked_add(added)
            .ok_or_else(|| "lz4 block-table offset overflow".to_string())?;
        compressed_blocks.extend_from_slice(&block);
    }
    let table_at = data.len();
    for off in &block_offsets {
        data.extend_from_slice(&off.to_le_bytes());
    }
    data.extend_from_slice(&compressed_blocks);
    let stored = data.len() - offset;
    let hash = recorded_hash(data, offset)?;
    entries.push(entry(id, offset, payload.len(), stored, table_at, hash)?);
    Ok(())
}

/// [`pak_entry_hash`] of the stored bytes just written at `offset`. A prefix of 0
/// means "not recorded", so the reader would skip the check this bench exists to
/// time. That value is one hash in 2^64; the bench fails instead of silently
/// measuring the skip.
fn recorded_hash(data: &[u8], offset: usize) -> Result<u64, String> {
    let stored = data
        .get(offset..)
        .ok_or_else(|| "stored range starts past the file".to_string())?;
    let hash = pak_entry_hash(stored);
    if hash == 0 {
        return Err("entry hash is 0 (not recorded); rerun the bench".to_string());
    }
    Ok(hash)
}

fn entry(
    id: AssetId,
    offset: usize,
    size: usize,
    stored: usize,
    block_table_offset: usize,
    hash: u64,
) -> Result<PakEntry, String> {
    Ok(PakEntry {
        id,
        type_tag: Default::default(),
        offset: u64::try_from(offset).map_err(|_| "offset does not fit u64".to_string())?,
        size: u64::try_from(size).map_err(|_| "size does not fit u64".to_string())?,
        compressed_size: u64::try_from(stored).map_err(|_| "stored length does not fit u64".to_string())?,
        block_table_offset: u64::try_from(block_table_offset)
            .map_err(|_| "block table offset does not fit u64".to_string())?,
        hash,
    })
}

fn finish(mut data: Vec<u8>, entries: Vec<PakEntry>, compressed: bool) -> Result<Vec<u8>, String> {
    let toc_offset = data.len();
    let toc = PakToc {
        entries,
        manifest: Vec::new(),
        dependencies: Vec::new(),
    };
    let toc_bytes = postcard::to_allocvec(&toc).map_err(|err| format!("toc: {err}"))?;
    data.extend_from_slice(&toc_bytes);
    // The header bytes are still zero here. `verify_pak_file` hashes a zero
    // header plus the same span, so this is the hash it will compare.
    let content_hash = *blake3::hash(&data[..toc_offset]).as_bytes();
    let header_flags = if compressed { flags::COMPRESSED } else { 0 };
    let header = encode_pak_header(
        FPAK_VERSION,
        header_flags,
        u64::try_from(toc_offset).map_err(|_| "toc offset".to_string())?,
        u64::try_from(toc_bytes.len()).map_err(|_| "toc length".to_string())?,
        &content_hash,
    );
    data[..60].copy_from_slice(&header);
    Ok(data)
}

fn pad_to_blob(data: &mut Vec<u8>) {
    let align = FPAK_BLOB_ALIGNMENT as usize;
    let rem = data.len() % align;
    if rem != 0 {
        data.resize(data.len() + (align - rem), 0);
    }
}

fn fill_randomish(buf: &mut [u8], seed: u64) {
    let mut state = seed | 1;
    for byte in buf {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *byte = (state >> 33) as u8;
    }
}

fn measure_uncompressed(fixture: &Fixture) -> Result<(), String> {
    let payload_bytes: usize = fixture.payloads.iter().map(Vec::len).sum();
    // One full compare, outside the timer, so a wrong fixture fails the bench.
    {
        let reader = open(&fixture.path, fixture.label)?;
        for (id, expect) in fixture.ids.iter().zip(fixture.payloads.iter()) {
            let got = reader
                .read_shared(*id)
                .map_err(|err| format!("{} read_shared {id}: {err}", fixture.label))?;
            if !got.is_mapped() {
                return Err(format!("{}: an open gate served {id} as a copy", fixture.label));
            }
            same(&got, expect, fixture.label)?;
        }
    }
    // The copy path and the decompress path, once, outside the timer.
    {
        let reader = open(&fixture.path, fixture.label)?;
        reader.set_zero_copy(false);
        for (id, expect) in fixture.ids.iter().zip(fixture.payloads.iter()) {
            let got = reader
                .read_shared(*id)
                .map_err(|err| format!("{} copy read_shared {id}: {err}", fixture.label))?;
            if got.is_mapped() {
                return Err(format!("{}: a closed gate still mapped {id}", fixture.label));
            }
            same(&got, expect, fixture.label)?;
        }
        for (id, expect) in fixture.ids.iter().zip(fixture.payloads.iter()) {
            let got = reader
                .read_decompressed(*id)
                .map_err(|err| format!("{} read_decompressed {id}: {err}", fixture.label))?;
            same(&got, expect, fixture.label)?;
        }
    }
    let (first_us, first_hashes) = min_first_shared(fixture)?;
    let (second_us, second_hashes, second_mapped) = min_second_shared(fixture, true)?;
    let (copy_us, copy_hashes, copy_mapped) = min_second_shared(fixture, false)?;
    let decomp_us = min_second_decompressed(fixture)?;
    let verify_us = min_verify(&fixture.path, fixture.label)?;
    println!(
        "pak_io_hot {} bytes={payload_bytes} entries={} file_bytes={}",
        fixture.label,
        fixture.ids.len(),
        file_len(&fixture.path)?,
    );
    println!(
        "pak_io_hot {} first_read_shared_us={first_us} hashes={first_hashes}",
        fixture.label
    );
    println!(
        "pak_io_hot {} second_read_shared_us={second_us} hashes={second_hashes} mapped={second_mapped}",
        fixture.label
    );
    println!(
        "pak_io_hot {} copy_read_shared_us={copy_us} hashes={copy_hashes} mapped={copy_mapped}",
        fixture.label
    );
    println!("pak_io_hot {} read_decompressed_us={decomp_us}", fixture.label);
    println!(
        "pak_io_hot {} verify_pak_file_us={verify_us} integrity=ok",
        fixture.label
    );
    let expect = fixture.ids.len() as u64;
    if first_hashes != expect {
        return Err(format!(
            "{}: first pass computed {first_hashes} entry hashes, expected {expect}",
            fixture.label
        ));
    }
    if second_hashes != expect || copy_hashes != expect {
        return Err(format!(
            "{}: a later pass hashed again (second={second_hashes} copy={copy_hashes})",
            fixture.label
        ));
    }
    if second_mapped != 1 || copy_mapped != 0 {
        return Err(format!(
            "{}: mapped flags second={second_mapped} copy={copy_mapped}",
            fixture.label
        ));
    }
    Ok(())
}

fn measure_compressed(fixture: &Fixture) -> Result<(), String> {
    let id = *fixture
        .ids
        .first()
        .ok_or_else(|| format!("{}: no entries", fixture.label))?;
    let expect = fixture
        .payloads
        .first()
        .ok_or_else(|| format!("{}: no payload", fixture.label))?;
    let reader = open(&fixture.path, fixture.label)?;
    let stored = reader
        .entry(id)
        .map(|entry| entry.compressed_size)
        .ok_or_else(|| format!("{}: missing entry", fixture.label))?;
    let got = reader
        .read_decompressed(id)
        .map_err(|err| format!("{} read_decompressed: {err}", fixture.label))?;
    same(&got, expect, fixture.label)?;
    let blocks = LZ4_BYTES.div_ceil(FPAK_COMPRESS_BLOCK_SIZE);
    drop(reader);
    let (first_us, first_hashes) = min_first_decompressed(fixture)?;
    let second_us = min_second_decompressed(fixture)?;
    println!(
        "pak_io_hot {} output_bytes={LZ4_BYTES} stored_bytes={stored} blocks={blocks} entries=1 file_bytes={}",
        fixture.label,
        file_len(&fixture.path)?,
    );
    println!(
        "pak_io_hot {} first_read_decompressed_us={first_us} hashes={first_hashes}",
        fixture.label
    );
    println!(
        "pak_io_hot {} second_read_decompressed_us={second_us}",
        fixture.label
    );
    if first_hashes != 1 {
        return Err(format!(
            "{}: first decompress computed {first_hashes} hashes, expected 1",
            fixture.label
        ));
    }
    Ok(())
}

fn min_first_shared(fixture: &Fixture) -> Result<(u128, u64), String> {
    let mut best = u128::MAX;
    let mut hashes = 0;
    for _ in 0..ITERS {
        let reader = open(&fixture.path, fixture.label)?;
        let start = Instant::now();
        read_all_shared(&reader, fixture)?;
        let us = start.elapsed().as_micros();
        hashes = reader.entry_hashes_computed();
        best = best.min(us);
    }
    Ok((best, hashes))
}

fn min_second_shared(fixture: &Fixture, zero_copy: bool) -> Result<(u128, u64, u8), String> {
    let reader = open(&fixture.path, fixture.label)?;
    if !zero_copy {
        reader.set_zero_copy(false);
    }
    // Pays the entry hash and the page faults. The timed passes below should not.
    let warm = read_all_shared(&reader, fixture)?;
    let hashes = reader.entry_hashes_computed();
    let mut best = u128::MAX;
    for _ in 0..ITERS {
        let start = Instant::now();
        read_all_shared(&reader, fixture)?;
        best = best.min(start.elapsed().as_micros());
    }
    if reader.entry_hashes_computed() != hashes {
        return Err(format!("{}: second pass recomputed an entry hash", fixture.label));
    }
    let mapped = u8::from(warm);
    Ok((best, hashes, mapped))
}

fn min_first_decompressed(fixture: &Fixture) -> Result<(u128, u64), String> {
    let mut best = u128::MAX;
    let mut hashes = 0;
    for _ in 0..ITERS {
        let reader = open(&fixture.path, fixture.label)?;
        let start = Instant::now();
        read_all_decompressed(&reader, fixture)?;
        let us = start.elapsed().as_micros();
        hashes = reader.entry_hashes_computed();
        best = best.min(us);
    }
    Ok((best, hashes))
}

fn min_second_decompressed(fixture: &Fixture) -> Result<u128, String> {
    let reader = open(&fixture.path, fixture.label)?;
    read_all_decompressed(&reader, fixture)?;
    let hashes = reader.entry_hashes_computed();
    let mut best = u128::MAX;
    for _ in 0..ITERS {
        let start = Instant::now();
        read_all_decompressed(&reader, fixture)?;
        best = best.min(start.elapsed().as_micros());
    }
    if reader.entry_hashes_computed() != hashes {
        return Err(format!(
            "{}: a later decompress recomputed an entry hash",
            fixture.label
        ));
    }
    Ok(best)
}

fn min_verify(path: &Path, label: &str) -> Result<u128, String> {
    let mut best = u128::MAX;
    for _ in 0..ITERS {
        let start = Instant::now();
        match verify_pak_file(path).map_err(|err| format!("{label} verify: {err}"))? {
            PakIntegrity::Ok => {}
            other => return Err(format!("{label} verify: {other:?}")),
        }
        best = best.min(start.elapsed().as_micros());
    }
    Ok(best)
}

/// Reads every entry. Returns whether the last payload was a view of the mapping.
fn read_all_shared(reader: &Arc<PakReader>, fixture: &Fixture) -> Result<bool, String> {
    let mut mapped = false;
    for id in &fixture.ids {
        let got = reader
            .read_shared(*id)
            .map_err(|err| format!("{} read_shared {id}: {err}", fixture.label))?;
        mapped = got.is_mapped();
        let acc = touch(&got);
        std::hint::black_box(acc);
    }
    Ok(mapped)
}

fn read_all_decompressed(reader: &PakReader, fixture: &Fixture) -> Result<(), String> {
    for id in &fixture.ids {
        let got = reader
            .read_decompressed(*id)
            .map_err(|err| format!("{} read_decompressed {id}: {err}", fixture.label))?;
        // Touch, do not compare: a full compare is another scan and would hide
        // the copy. `measure_*` compares once before these timed passes.
        std::hint::black_box(touch(&got));
    }
    Ok(())
}

fn touch(bytes: &[u8]) -> u8 {
    let mut acc = 0u8;
    for &byte in bytes.iter().step_by(4096) {
        acc ^= byte;
    }
    acc
}

fn same(got: &[u8], expect: &[u8], label: &str) -> Result<(), String> {
    if got.len() != expect.len() || got != expect {
        return Err(format!(
            "{label}: payload mismatch (got {} bytes, expected {})",
            got.len(),
            expect.len()
        ));
    }
    Ok(())
}

fn open(path: &Path, label: &str) -> Result<Arc<PakReader>, String> {
    PakReader::open(path)
        .map(Arc::new)
        .map_err(|err| format!("{label} open: {err}"))
}

fn file_len(path: &Path) -> Result<u64, String> {
    std::fs::metadata(path)
        .map(|meta| meta.len())
        .map_err(|err| format!("stat {}: {err}", path.display()))
}
