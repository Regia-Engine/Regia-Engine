// SPDX-License-Identifier: MPL-2.0
//! `regia_asset::PakStreamWriter` writes the same file, byte for byte, as the cook's in-memory
//! `write_pak` when it is given the same entries in ascending id order, the same manifest rows in
//! the same order and the same options (ADR-13215). The inputs cover every layout decision the
//! writer makes: lz4 kept, lz4 dropped because it saves nothing (noise), lz4 dropped because it
//! saves less than `min_ratio`, lz4 dropped because the payload inflates past the reader's
//! decompression-bomb ratio (a run of one byte), empty entries, multi-block entries, a last block
//! shorter than the others, entries with identical bytes (one shared blob), manifest rows for
//! assets not in the pak, and pak dependencies. CPU only.

use std::path::Path;

use regia_asset::{
    AssetId, AssetManifest, FPAK_COMPRESS_BLOCK_SIZE, ManifestEntry, PakReader, PakStreamOptions,
    PakStreamWriter, cooked_file_name,
};
use regia_asset_pipeline::pak_writer::SHIP_MIN_RATIO;
use regia_asset_pipeline::{PakWriteOptions, write_pak};
use regia_core::id::{Guid, TypePathHash};

fn id(n: u128) -> AssetId {
    AssetId(Guid::from_u128(n))
}

/// xorshift noise lz4 cannot shrink.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}

/// Text-like bytes lz4 shrinks to well under half.
fn text(len: usize, seed: usize) -> Vec<u8> {
    let words = [
        b"regia ".as_slice(),
        b"terrain ",
        b"chunk ",
        b"lod ",
        b"material ",
    ];
    let mut out = Vec::with_capacity(len);
    let mut i = seed;
    while out.len() < len {
        out.extend_from_slice(words[i % words.len()]);
        i = i.wrapping_mul(31).wrapping_add(7);
    }
    out.truncate(len);
    out
}

/// Bytes lz4 shrinks by roughly 10 %: kept at `min_ratio` 0, stored raw at 0.15.
fn barely_compressible(len: usize, seed: u64) -> Vec<u8> {
    let mut bytes = noise(len, seed);
    for (i, b) in bytes.iter_mut().enumerate() {
        if (i / 64) % 9 == 0 {
            *b = 0;
        }
    }
    bytes
}

/// One cooked asset: id, type path, manifest path, bytes.
struct Asset {
    id: AssetId,
    type_path: &'static str,
    path: Option<String>,
    bytes: Vec<u8>,
}

fn assets() -> Vec<Asset> {
    let block = FPAK_COMPRESS_BLOCK_SIZE;
    let shared = text(3 * block + 99, 4);
    let mut list = vec![
        (1, "t::Small", text(700, 1)),
        (2, "t::Noise", noise(90_000, 2)),
        (3, "t::Empty", Vec::new()),
        (4, "t::MultiBlock", text(5 * block + 1234, 3)),
        (5, "t::Flat", vec![7u8; 4 * block]),
        (6, "t::Barely", barely_compressible(2 * block + 10, 6)),
        (7, "t::Shared", shared.clone()),
        (8, "t::SharedAlias", shared),
        (9, "t::Empty2", Vec::new()),
        (10, "t::Exact", text(block, 10)),
        (11, "t::NoiseBig", noise(2 * block + 3, 11)),
        (12, "t::Tiny", vec![1, 2, 3]),
        (13, "t::NoiseAlias", noise(90_000, 2)),
    ];
    // Ids out of order on purpose: both writers place entries by id.
    list.swap(0, 7);
    list.into_iter()
        .map(|(n, type_path, bytes)| Asset {
            id: id(n),
            type_path,
            path: (n % 3 != 0).then(|| format!("assets/{n:02}.bin")),
            bytes,
        })
        .collect()
}

/// The manifest: a row per asset with a path, plus one for an asset in another pak, sorted by
/// path as a cook's manifest is.
fn manifest(assets: &[Asset]) -> AssetManifest {
    let mut entries: Vec<ManifestEntry> = assets
        .iter()
        .filter_map(|a| {
            a.path.as_ref().map(|path| ManifestEntry {
                path: path.clone(),
                id: a.id,
                type_path: a.type_path.to_string(),
            })
        })
        .collect();
    entries.push(ManifestEntry {
        path: "assets/elsewhere.bin".into(),
        id: id(999),
        type_path: "t::Elsewhere".into(),
    });
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    AssetManifest { entries }
}

fn write_cooked(dir: &Path, assets: &[Asset]) {
    std::fs::create_dir_all(dir).expect("cooked dir");
    for a in assets {
        std::fs::write(dir.join(cooked_file_name(a.id)), &a.bytes).expect("cooked file");
    }
}

/// Writes the pak with the streaming writer: entries in id order from the cooked files (or from
/// memory), then the manifest rows in manifest order.
fn stream_pak(
    out: &Path,
    cooked: &Path,
    assets: &[Asset],
    manifest: &AssetManifest,
    options: PakStreamOptions,
    from_memory: bool,
) {
    let mut sorted: Vec<&Asset> = assets.iter().collect();
    sorted.sort_by_key(|a| a.id);
    let mut w = PakStreamWriter::create(out, options).expect("create");
    for a in sorted {
        if from_memory {
            w.add_blob(a.id, a.type_path, None, &a.bytes).expect("add_blob");
        } else {
            let mut file = std::fs::File::open(cooked.join(cooked_file_name(a.id))).expect("open cooked");
            w.add_reader(
                a.id,
                TypePathHash::of(a.type_path),
                None,
                &mut file,
                a.bytes.len() as u64,
            )
            .expect("add_reader");
        }
    }
    for row in &manifest.entries {
        w.add_manifest_entry(row.clone());
    }
    let toc = w.finish().expect("finish");
    assert_eq!(toc.manifest, manifest.entries);
}

fn check_parity(tag: &str, compress: bool, min_ratio: f32, dependencies: &[&str]) {
    let root = regia_test_utils::unique_temp_dir(tag);
    let cooked = root.join("cooked");
    let assets = assets();
    write_cooked(&cooked, &assets);
    let manifest = manifest(&assets);
    let entries: Vec<(AssetId, TypePathHash)> = assets
        .iter()
        .map(|a| (a.id, TypePathHash::of(a.type_path)))
        .collect();
    let dependencies: Vec<String> = dependencies.iter().map(|d| (*d).to_string()).collect();

    let expected_path = root.join("expected.fpak");
    let options = PakWriteOptions {
        compress,
        min_ratio,
        dependencies: dependencies.clone(),
        ..PakWriteOptions::default()
    };
    write_pak(&expected_path, &cooked, &entries, &manifest, &options).expect("write_pak");
    let expected = std::fs::read(&expected_path).expect("read expected");

    for from_memory in [false, true] {
        let got_path = root.join(format!("streamed_{from_memory}.fpak"));
        let stream_options = PakStreamOptions {
            compress,
            min_ratio,
            dependencies: dependencies.clone(),
        };
        stream_pak(
            &got_path,
            &cooked,
            &assets,
            &manifest,
            stream_options,
            from_memory,
        );
        let got = std::fs::read(&got_path).expect("read streamed");
        assert_eq!(
            got.len(),
            expected.len(),
            "{tag} from_memory={from_memory}: pak length"
        );
        if let Some(at) = got.iter().zip(&expected).position(|(a, b)| a != b) {
            panic!("{tag} from_memory={from_memory}: first differing byte at {at}");
        }
        let reader = PakReader::open(&got_path).expect("open streamed");
        for a in &assets {
            assert_eq!(
                reader.read_decompressed(a.id).expect("read entry"),
                a.bytes,
                "{tag}"
            );
        }
        assert_eq!(
            regia_asset::verify_pak_file(&got_path).expect("verify"),
            regia_asset::PakIntegrity::Ok,
            "{tag}"
        );
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn compressed_pak_matches_write_pak() {
    check_parity("pak-stream-parity-lz4", true, 0.0, &[]);
}

#[test]
fn ship_ratio_pak_matches_write_pak() {
    check_parity("pak-stream-parity-ship", true, SHIP_MIN_RATIO, &["base.fpak"]);
}

#[test]
fn uncompressed_pak_matches_write_pak() {
    check_parity("pak-stream-parity-raw", false, 0.0, &["base.fpak", "dlc_a.fpak"]);
}

/// The layout decisions the inputs are meant to cover all happen (so parity is not vacuous).
#[test]
fn inputs_cover_every_storage_decision() {
    let root = regia_test_utils::unique_temp_dir("pak-stream-parity-cover");
    let assets = assets();
    let manifest = manifest(&assets);
    let path = root.join("cover.fpak");
    stream_pak(
        &path,
        &root,
        &assets,
        &manifest,
        PakStreamOptions {
            min_ratio: SHIP_MIN_RATIO,
            ..PakStreamOptions::default()
        },
        true,
    );
    let reader = PakReader::open(&path).expect("open");
    let entry = |n| {
        reader
            .toc
            .entries
            .iter()
            .find(|e| e.id == id(n))
            .expect("entry")
            .clone()
    };
    assert!(
        entry(4).compressed_size < entry(4).size,
        "multi-block text stays lz4"
    );
    assert_eq!(entry(2).compressed_size, entry(2).size, "noise is stored raw");
    assert_eq!(
        entry(5).compressed_size,
        entry(5).size,
        "a flat run past the bomb ratio is raw"
    );
    assert_eq!(
        entry(6).compressed_size,
        entry(6).size,
        "under the ship ratio is raw"
    );
    assert_eq!(entry(7).offset, entry(8).offset, "identical bytes share a blob");
    assert_eq!(
        entry(2).offset,
        entry(13).offset,
        "identical raw bytes share a blob"
    );
    assert_eq!(entry(3).offset, entry(9).offset, "empty entries share a slot");
    drop(reader);

    let lenient = root.join("lenient.fpak");
    stream_pak(
        &lenient,
        &root,
        &assets,
        &manifest,
        PakStreamOptions::default(),
        true,
    );
    let reader = PakReader::open(&lenient).expect("open");
    let barely = reader.toc.entries.iter().find(|e| e.id == id(6)).expect("entry");
    assert!(barely.compressed_size < barely.size, "kept lz4 at min_ratio 0");
    drop(reader);
    let _ = std::fs::remove_dir_all(root);
}
