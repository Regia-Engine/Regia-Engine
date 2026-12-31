// SPDX-License-Identifier: MPL-2.0
//! A file cut short imports its readable part with exactly one warning, for the formats where a
//! partial mesh is still a mesh (OBJ, PLY, STL); a cut that leaves nothing readable fails with the
//! format's `*_truncated` code. No GPU, no goldens, no clock.

use regia_asset_pipeline::obj_import::{ObjImportSettings, convert_obj_to_glb};
use regia_asset_pipeline::ply_import::{PlyEncoding, PlyImportSettings, convert_ply_to_glb, cube_fixture};
use regia_asset_pipeline::stl_import::{
    StlImportSettings, convert_stl_to_glb, cube_fixture_ascii, cube_fixture_binary,
};

/// Two triangles, two more vertices, then a quad (two more triangles). Single-digit numbers, so a
/// cut can only shorten a statement, never turn one number into another.
const OBJ: &str = "v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf 1 2 3\nf 1 3 4\nv 0 0 1\nv 1 0 1\nf 1 2 6 5\n";

/// `OBJ` cut right after `needle` (its first occurrence).
fn obj_cut_after(needle: &str) -> &'static str {
    let at = OBJ.find(needle).map(|i| i + needle.len()).unwrap_or(0);
    &OBJ[..at]
}

#[test]
fn a_cut_obj_keeps_the_statements_before_the_cut() {
    let s = ObjImportSettings::default();
    // (cut, triangles kept)
    let cases = [
        // Inside the quad: two corners left.
        (&OBJ[..OBJ.len() - 4], 2usize),
        (&OBJ[..OBJ.len() - 5], 2),
        // Inside the sixth vertex: two numbers left.
        (obj_cut_after("v 0 0 1\nv 1 0"), 2),
        (obj_cut_after("v 1 0 1\nf"), 2),
        // Inside the second triangle.
        (obj_cut_after("f 1 3"), 1),
        (obj_cut_after("f 1 3 4\nv"), 2),
    ];
    for (cut, triangles) in cases {
        let c = convert_obj_to_glb(cut.as_bytes(), None, &s).unwrap_or_else(|e| panic!("{cut:?}: {e}"));
        assert_eq!(c.report.triangles, triangles, "{cut:?}");
        assert_eq!(c.report.warnings.len(), 1, "{cut:?}: {:?}", c.report.warnings);
        assert!(
            c.report.warnings[0].contains("truncated"),
            "{:?}",
            c.report.warnings
        );
    }
    // Nothing readable: no face before the cut.
    for cut in [obj_cut_after("v 1 1"), obj_cut_after("f 1 2")] {
        let e = convert_obj_to_glb(cut.as_bytes(), None, &s).expect_err(cut);
        assert_eq!(e.code(), "obj_truncated", "{cut:?}: {e}");
    }
}

#[test]
fn every_cut_of_an_obj_imports_or_fails_as_truncated() {
    let s = ObjImportSettings::default();
    let full = convert_obj_to_glb(OBJ.as_bytes(), None, &s).expect("full file");
    assert!(full.report.warnings.is_empty());
    for len in 1..OBJ.len() {
        let cut = &OBJ[..len];
        match convert_obj_to_glb(cut.as_bytes(), None, &s) {
            // A cut that still parses (a whole statement, or a face that kept three corners) cannot
            // be told from a complete file; any other cut carries exactly one warning.
            Ok(c) => assert!(c.report.warnings.len() <= 1, "{cut:?}: {:?}", c.report.warnings),
            Err(e) => assert!(
                matches!(e.code(), "obj_truncated" | "obj_no_mesh"),
                "{cut:?}: {e}"
            ),
        }
    }
}

/// The byte where the PLY body starts.
fn ply_body(bytes: &[u8]) -> usize {
    let marker = b"end_header\n";
    bytes
        .windows(marker.len())
        .position(|w| w == marker)
        .map_or(0, |i| i + marker.len())
}

#[test]
fn a_cut_binary_ply_keeps_its_whole_faces() {
    let s = PlyImportSettings::default();
    for encoding in [PlyEncoding::BinaryLittleEndian, PlyEncoding::BinaryBigEndian] {
        let cube = cube_fixture(encoding);
        // 8 vertices of 35 bytes, then 6 quads of 17 bytes (a count byte and four int32 indices).
        let faces_at = ply_body(&cube) + 8 * 35;
        assert_eq!(cube.len(), faces_at + 6 * 17, "{encoding:?} fixture layout");
        for (len, triangles) in [
            (faces_at + 3 * 17 + 5, 6usize),
            (faces_at + 5 * 17 + 1, 10),
            (faces_at + 16, 0),
            (cube.len() - 1, 10),
            (faces_at + 4 * 17, 8),
        ] {
            let what = format!("{encoding:?} cut at {len}");
            match convert_ply_to_glb(&cube[..len], &s) {
                Ok(c) => {
                    assert_eq!(c.report.triangles, triangles, "{what}");
                    assert_eq!(c.report.warnings.len(), 1, "{what}: {:?}", c.report.warnings);
                    assert!(c.report.warnings[0].contains("truncated"), "{what}");
                }
                Err(e) => {
                    assert_eq!(triangles, 0, "{what}: {e}");
                    assert_eq!(e.code(), "ply_truncated", "{what}: {e}");
                }
            }
        }
        // A cut in the vertex element leaves no face.
        let e = convert_ply_to_glb(&cube[..faces_at - 3], &s).expect_err("cut in the vertices");
        assert_eq!(e.code(), "ply_truncated", "{e}");
    }
}

#[test]
fn every_cut_of_a_ply_body_imports_or_fails_as_truncated() {
    let s = PlyImportSettings::default();
    for encoding in [
        PlyEncoding::Ascii,
        PlyEncoding::BinaryLittleEndian,
        PlyEncoding::BinaryBigEndian,
    ] {
        let cube = cube_fixture(encoding);
        let mut imported = 0usize;
        for len in ply_body(&cube)..cube.len() {
            match convert_ply_to_glb(&cube[..len], &s) {
                Ok(c) => {
                    // ASCII: a cut that drops only the final line break leaves a whole file.
                    let whole = c.report.triangles == 12;
                    assert_eq!(
                        c.report.warnings.len(),
                        usize::from(!whole),
                        "{encoding:?} cut at {len}: {:?}",
                        c.report.warnings
                    );
                    imported += 1;
                }
                Err(e) => assert_eq!(e.code(), "ply_truncated", "{encoding:?} cut at {len}: {e}"),
            }
        }
        assert!(imported > 0, "{encoding:?}: some cut lands after a whole face");
    }
}

#[test]
fn a_cut_ascii_ply_keeps_its_whole_faces() {
    let cube = cube_fixture(PlyEncoding::Ascii);
    let text = String::from_utf8_lossy(&cube).into_owned();
    // Cut inside the fourth face line ("4 2 3 7 6"), after its third index.
    let at = text.find("4 2 3 7").map(|i| i + "4 2 3 7".len()).unwrap_or(0);
    let c = convert_ply_to_glb(&cube[..at], &PlyImportSettings::default()).expect("three whole faces");
    assert_eq!(c.report.triangles, 6);
    assert_eq!(c.report.warnings.len(), 1, "{:?}", c.report.warnings);
}

#[test]
fn a_cut_binary_stl_keeps_its_whole_triangles() {
    let s = StlImportSettings::default();
    let cube = cube_fixture_binary(10.0);
    for (len, triangles) in [(84 + 5 * 50 + 20, 5usize), (84 + 11 * 50 + 49, 11), (84 + 50, 1)] {
        let c = convert_stl_to_glb(&cube[..len], &s).unwrap_or_else(|e| panic!("cut at {len}: {e}"));
        assert_eq!(c.report.encoding, "binary");
        assert_eq!(c.report.triangles_in, triangles, "cut at {len}");
        assert_eq!(
            c.report.warnings.len(),
            1,
            "cut at {len}: {:?}",
            c.report.warnings
        );
        assert!(
            c.report.warnings[0].contains("truncated"),
            "{:?}",
            c.report.warnings
        );
    }
    for len in [84, 84 + 49] {
        let e = convert_stl_to_glb(&cube[..len], &s).expect_err("no whole triangle");
        assert_eq!(e.code(), "stl_truncated", "cut at {len}: {e}");
    }
    for len in 84..cube.len() {
        let c = convert_stl_to_glb(&cube[..len], &s);
        match c {
            Ok(c) => {
                assert_eq!(c.report.triangles_in, (len - 84) / 50, "cut at {len}");
                assert_eq!(c.report.warnings.len(), 1, "cut at {len}");
            }
            Err(e) => assert_eq!(e.code(), "stl_truncated", "cut at {len}: {e}"),
        }
    }
}

#[test]
fn a_cut_ascii_stl_keeps_its_whole_facets() {
    let s = StlImportSettings::default();
    let text = cube_fixture_ascii(1.0);
    // The end of the third facet, then cuts inside the fourth one and inside `endsolid`.
    let third_end = text
        .match_indices("endfacet\n")
        .nth(2)
        .map_or(0, |(i, m)| i + m.len());
    let fourth_vertex = text[third_end..].find("vertex").map_or(0, |i| third_end + i);
    for (len, triangles) in [
        (fourth_vertex + "vertex 0".len(), 3usize),
        (third_end + 4, 3),
        (third_end, 3),
        (text.len() - 10, 12),
        (text.len() - "endsolid cube\n".len(), 12),
    ] {
        let cut = &text[..len];
        let c = convert_stl_to_glb(cut.as_bytes(), &s).unwrap_or_else(|e| panic!("cut at {len}: {e}"));
        assert_eq!(c.report.encoding, "ascii");
        assert_eq!(c.report.triangles_in, triangles, "cut at {len}");
        assert_eq!(
            c.report.warnings.len(),
            1,
            "cut at {len}: {:?}",
            c.report.warnings
        );
        assert!(
            c.report.warnings[0].contains("truncated"),
            "{:?}",
            c.report.warnings
        );
    }
    let first_end = text.find("endfacet\n").unwrap_or(0);
    let e = convert_stl_to_glb(&text.as_bytes()[..first_end], &s).expect_err("no whole facet");
    assert_eq!(e.code(), "stl_truncated", "{e}");
    let start = "solid cube\n".len();
    for len in start..text.len() {
        match convert_stl_to_glb(&text.as_bytes()[..len], &s) {
            Ok(c) => {
                let whole = c.report.triangles_in == 12 && text[..len].contains("endsolid");
                assert_eq!(
                    c.report.warnings.len(),
                    usize::from(!whole),
                    "cut at {len}: {:?}",
                    c.report.warnings
                );
            }
            Err(e) => assert_eq!(e.code(), "stl_truncated", "cut at {len}: {e}"),
        }
    }
}

#[test]
fn a_malformed_line_before_the_end_still_fails() {
    // Only the cut-off last line is forgiven: the same damage mid-file is a parse error.
    let obj = "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\nv 1 2\nv 0 0 0\n";
    let e = convert_obj_to_glb(obj.as_bytes(), None, &ObjImportSettings::default()).expect_err(obj);
    assert_eq!(e.code(), "obj_parse");
    let stl = "solid x\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\n\
               facet normal 0 0 1\nouter loop\nvertex 1 2\nvertex 0 0 0\n";
    let e = convert_stl_to_glb(stl.as_bytes(), &StlImportSettings::default()).expect_err(stl);
    assert_eq!(e.code(), "stl_parse");
}
