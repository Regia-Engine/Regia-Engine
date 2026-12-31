// SPDX-License-Identifier: MPL-2.0
//! A `.tmj` tile layer's base64 zlib/gzip data was inflated into an unbounded
//! buffer before its length was checked against the map size, so a small file whose layer is the
//! gzip of gigabytes of zeros exhausted memory during a cook. This binary records the largest
//! single allocation request while such a map is imported. Its own test binary: it installs a
//! global allocator.

use std::io::Write;

use base64::Engine;
use regia_asset_pipeline::tiled_import::import_tiled;

use regia_test_utils::alloc_counter::{self, CountingAlloc};

// The shared counting allocator (ADR-3291): the largest single request of any thread.
#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// A 2 x 2 map whose single tile layer is `inflated` zero bytes, compressed with `codec`.
fn map_json(codec: &str, inflated: usize) -> String {
    let zeros = vec![0u8; 1 << 20];
    let mut left = inflated;
    let compressed = match codec {
        "gzip" => {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            while left > 0 {
                let n = left.min(zeros.len());
                enc.write_all(&zeros[..n]).expect("gzip in memory");
                left -= n;
            }
            enc.finish().expect("gzip in memory")
        }
        _ => {
            let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
            while left > 0 {
                let n = left.min(zeros.len());
                enc.write_all(&zeros[..n]).expect("zlib in memory");
                left -= n;
            }
            enc.finish().expect("zlib in memory")
        }
    };
    let data = base64::engine::general_purpose::STANDARD.encode(compressed);
    format!(
        r#"{{"width": 2, "height": 2, "tilewidth": 8, "tileheight": 8, "orientation": "orthogonal",
            "layers": [{{"type": "tilelayer", "name": "ground", "width": 2, "height": 2,
                         "encoding": "base64", "compression": "{codec}", "data": "{data}"}}]}}"#
    )
}

#[test]
fn a_compressed_tile_layer_does_not_inflate_past_the_map_size() {
    let dir = regia_test_utils::unique_temp_dir("tiled_inflate_alloc");
    for codec in ["gzip", "zlib"] {
        // 256 MiB of zeros: a few hundred KiB once compressed, far under the 32 MiB file cap.
        let path = dir.join(format!("bomb-{codec}.tmj"));
        std::fs::write(&path, map_json(codec, 256 << 20)).expect("write the map");
        alloc_counter::reset_largest_request();
        let result = import_tiled(&path);
        let largest = alloc_counter::largest_request();
        let err = result.expect_err("a layer that inflates past 2 x 2 tiles is an error");
        assert!(err.to_string().contains("inflates past"), "{codec}: {err}");
        assert!(
            largest < 16 << 20,
            "{codec}: importing the map asked for a {largest}-byte allocation"
        );
        // The same layer with exactly 2 x 2 tiles still imports.
        let good = dir.join(format!("good-{codec}.tmj"));
        std::fs::write(&good, map_json(codec, 16)).expect("write the map");
        let map = import_tiled(&good).unwrap_or_else(|e| panic!("{codec}: {e}")).map;
        assert_eq!((map.width, map.height), (2, 2));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A guard, not a red test: the tile map's own validation already refused such a map, but only
/// after every layer was decoded; the importer now refuses it before reading any layer data.
#[test]
fn a_map_claiming_too_many_tiles_is_refused() {
    let dir = regia_test_utils::unique_temp_dir("tiled_inflate_dims");
    let path = dir.join("huge.tmj");
    std::fs::write(
        &path,
        r#"{"width": 100000, "height": 100000, "tilewidth": 8, "tileheight": 8, "layers": []}"#,
    )
    .expect("write the map");
    import_tiled(&path).expect_err("a 10^10-tile map is refused");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `len` zero bytes, zlib-compressed and base64-encoded.
fn zlib_zeros(len: usize) -> String {
    let zeros = vec![0u8; 1 << 20];
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut left = len;
    while left > 0 {
        let n = left.min(zeros.len());
        enc.write_all(&zeros[..n]).expect("zlib in memory");
        left -= n;
    }
    base64::engine::general_purpose::STANDARD.encode(enc.finish().expect("zlib in memory"))
}

/// A 1 x 1 `.tmx` whose only layer has the XML `body`.
fn map_xml(infinite: u8, body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<map version="1.10" orientation="orthogonal" renderorder="right-down" width="1" height="1" tilewidth="8" tileheight="8" infinite="{infinite}">
 <layer id="1" name="ground" width="1" height="1">{body}</layer>
</map>"#
    )
}

/// The XML layer check reads the file as text. A comment that looks like markup, a second `<data>`
/// element or an infinite map's `<chunk>` made it skip a layer, and the `tiled` crate then
/// inflated that layer's data with no limit.
#[test]
fn no_tmx_markup_hides_a_layer_from_the_size_check() {
    let dir = regia_test_utils::unique_temp_dir("tiled_tmx_hidden_layer");
    let bomb = zlib_zeros(64 << 20);
    let one = zlib_zeros(4);
    let open = r#"<data encoding="base64" compression="zlib">"#;
    let data = |payload: &str| format!("{open}{payload}</data>");
    let cases = [
        (
            "comment-chunk",
            0,
            format!("<!-- <chunk -->{}", data(&bomb)),
            "inflates past",
        ),
        (
            "comment-end",
            0,
            format!("<!-- </layer> -->{}", data(&bomb)),
            "inflates past",
        ),
        (
            "comment-data",
            0,
            format!("<!-- {} -->{}", data(&one), data(&bomb)),
            "inflates past",
        ),
        (
            "second-data",
            0,
            format!("{}{}", data(&one), data(&bomb)),
            "more than one",
        ),
        (
            "infinite",
            1,
            format!(r#"{open}<chunk x="0" y="0" width="1" height="1">{bomb}</chunk></data>"#),
            "infinite map",
        ),
    ];
    for (name, infinite, body, expected) in cases {
        let path = dir.join(format!("{name}.tmx"));
        std::fs::write(&path, map_xml(infinite, &body)).expect("write the map");
        alloc_counter::reset_largest_request();
        let result = import_tiled(&path);
        let largest = alloc_counter::largest_request();
        let err = result.map(|_| ()).expect_err(name).to_string();
        assert!(err.contains(expected), "{name}: {err}");
        assert!(
            largest < 16 << 20,
            "{name}: importing the map asked for a {largest}-byte allocation"
        );
    }
    // Comments in a well-formed map stay legal.
    let path = dir.join("commented.tmx");
    std::fs::write(
        &path,
        map_xml(0, &format!("<!-- <chunk> </layer> -->{}", data(&one))),
    )
    .expect("write");
    import_tiled(&path).expect("a commented map imports");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each layer passed the per-layer limit on its own, so the layers of one small file added up to
/// any amount of memory.
#[test]
fn the_tiles_of_all_layers_together_are_limited() {
    let dir = regia_test_utils::unique_temp_dir("tiled_total_cells");
    let layer = zlib_zeros(8192 * 8192 * 4);
    let layers: Vec<String> = (0..5)
        .map(|i| {
            format!(
                r#"{{"type": "tilelayer", "name": "l{i}", "width": 8192, "height": 8192, "encoding": "base64", "compression": "zlib", "data": "{layer}"}}"#
            )
        })
        .collect();
    // Two of the layers sit in a group: nesting does not hide them.
    let tmj = dir.join("many.tmj");
    std::fs::write(
        &tmj,
        format!(
            r#"{{"width": 8192, "height": 8192, "tilewidth": 8, "tileheight": 8, "orientation": "orthogonal",
                "layers": [{}, {{"type": "group", "name": "g", "layers": [{}]}}]}}"#,
            layers[..3].join(","),
            layers[3..].join(",")
        ),
    )
    .expect("write the map");
    let xml_layers: String = (0..5)
        .map(|i| {
            format!(
                r#"<layer id="{i}" name="l{i}" width="8192" height="8192"><data encoding="base64" compression="zlib">{layer}</data></layer>"#
            )
        })
        .collect();
    let tmx = dir.join("many.tmx");
    std::fs::write(
        &tmx,
        format!(
            r#"<map version="1.10" orientation="orthogonal" renderorder="right-down" width="8192" height="8192" tilewidth="8" tileheight="8" infinite="0">{xml_layers}</map>"#
        ),
    )
    .expect("write the map");
    for path in [&tmj, &tmx] {
        let err = import_tiled(path).map(|_| ()).expect_err("refused").to_string();
        assert!(err.contains("tiles in all layers"), "{}: {err}", path.display());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An external JSON tileset was read whole whatever its size; every other Tiled file has a limit.
#[test]
fn an_oversized_external_json_tileset_is_refused_unread() {
    let dir = regia_test_utils::unique_temp_dir("tiled_big_tsj");
    let tsj = std::fs::File::create(dir.join("set.tsj")).expect("create");
    tsj.set_len(64 << 20).expect("sparse file");
    let path = dir.join("map.tmj");
    std::fs::write(
        &path,
        r#"{"width": 1, "height": 1, "tilewidth": 8, "tileheight": 8, "layers": [],
            "tilesets": [{"firstgid": 1, "source": "set.tsj"}]}"#,
    )
    .expect("write the map");
    alloc_counter::reset_largest_request();
    let result = import_tiled(&path);
    let largest = alloc_counter::largest_request();
    let err = result.map(|_| ()).expect_err("refused").to_string();
    assert!(err.contains("byte limit"), "{err}");
    assert!(largest < 16 << 20, "asked for a {largest}-byte allocation");
    let _ = std::fs::remove_dir_all(&dir);
}
