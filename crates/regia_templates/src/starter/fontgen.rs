// SPDX-License-Identifier: MPL-2.0
//! The starter UI font: a hand-drawn 5x7 pixel face for printable ASCII (U+0020..U+007E),
//! written as a TrueType file. Each lit pixel row run becomes a clockwise rectangle contour
//! (runs repeated on following rows merge into one taller rectangle); `gpqy` sit two pixels
//! lower for their descenders. Tables: `OS/2 cmap glyf head hhea hmtx loca maxp name post`
//! (Apple TrueType Reference Manual and the OpenType specification); cmap format 4 maps the
//! whole range with one delta segment; loca is the long format. Nothing depends on a clock, so
//! the file is the same on every build.

/// The glyphs of U+0020..U+007E in order: seven rows of five pixels, `#` lit, top row first.
const GLYPHS: [&str; 95] = [
    "..... ..... ..... ..... ..... ..... .....", // space
    "..#.. ..#.. ..#.. ..#.. ..#.. ..... ..#..", // !
    ".#.#. .#.#. ..... ..... ..... ..... .....", // "
    ".#.#. .#.#. ##### .#.#. ##### .#.#. .#.#.", // #
    "..#.. .#### #.#.. .###. ..#.# ####. ..#..", // $
    "##..# ##.#. ...#. ..#.. .#... .#.## #..##", // %
    ".##.. #..#. #.#.. .#... #.#.# #..#. .##.#", // &
    "..#.. ..#.. ..... ..... ..... ..... .....", // '
    "...#. ..#.. .#... .#... .#... ..#.. ...#.", // (
    ".#... ..#.. ...#. ...#. ...#. ..#.. .#...", // )
    "..... ..#.. #.#.# .###. #.#.# ..#.. .....", // *
    "..... ..#.. ..#.. ##### ..#.. ..#.. .....", // +
    "..... ..... ..... ..... .##.. ..#.. .#...", // ,
    "..... ..... ..... ##### ..... ..... .....", // -
    "..... ..... ..... ..... ..... .##.. .##..", // .
    "....# ...#. ...#. ..#.. .#... .#... #....", // /
    ".###. #...# #..## #.#.# ##..# #...# .###.", // 0
    "..#.. .##.. ..#.. ..#.. ..#.. ..#.. .###.", // 1
    ".###. #...# ....# ...#. ..#.. .#... #####", // 2
    "##### ...#. ..#.. ...#. ....# #...# .###.", // 3
    "...#. ..##. .#.#. #..#. ##### ...#. ...#.", // 4
    "##### #.... ####. ....# ....# #...# .###.", // 5
    "..##. .#... #.... ####. #...# #...# .###.", // 6
    "##### ....# ...#. ..#.. .#... .#... .#...", // 7
    ".###. #...# #...# .###. #...# #...# .###.", // 8
    ".###. #...# #...# .#### ....# ...#. .##..", // 9
    "..... .##.. .##.. ..... .##.. .##.. .....", // :
    "..... .##.. .##.. ..... .##.. ..#.. .#...", // ;
    "...#. ..#.. .#... #.... .#... ..#.. ...#.", // <
    "..... ..... ##### ..... ##### ..... .....", // =
    ".#... ..#.. ...#. ....# ...#. ..#.. .#...", // >
    ".###. #...# ....# ...#. ..#.. ..... ..#..", // ?
    ".###. #...# ....# .##.# #.#.# #.#.# .###.", // @
    ".###. #...# #...# ##### #...# #...# #...#", // A
    "####. #...# #...# ####. #...# #...# ####.", // B
    ".###. #...# #.... #.... #.... #...# .###.", // C
    "###.. #..#. #...# #...# #...# #..#. ###..", // D
    "##### #.... #.... ####. #.... #.... #####", // E
    "##### #.... #.... ####. #.... #.... #....", // F
    ".###. #...# #.... #.### #...# #...# .####", // G
    "#...# #...# #...# ##### #...# #...# #...#", // H
    ".###. ..#.. ..#.. ..#.. ..#.. ..#.. .###.", // I
    "..### ...#. ...#. ...#. ...#. #..#. .##..", // J
    "#...# #..#. #.#.. ##... #.#.. #..#. #...#", // K
    "#.... #.... #.... #.... #.... #.... #####", // L
    "#...# ##.## #.#.# #.#.# #...# #...# #...#", // M
    "#...# #...# ##..# #.#.# #..## #...# #...#", // N
    ".###. #...# #...# #...# #...# #...# .###.", // O
    "####. #...# #...# ####. #.... #.... #....", // P
    ".###. #...# #...# #...# #.#.# #..#. .##.#", // Q
    "####. #...# #...# ####. #.#.. #..#. #...#", // R
    ".#### #.... #.... .###. ....# ....# ####.", // S
    "##### ..#.. ..#.. ..#.. ..#.. ..#.. ..#..", // T
    "#...# #...# #...# #...# #...# #...# .###.", // U
    "#...# #...# #...# #...# #...# .#.#. ..#..", // V
    "#...# #...# #...# #.#.# #.#.# #.#.# .#.#.", // W
    "#...# #...# .#.#. ..#.. .#.#. #...# #...#", // X
    "#...# #...# .#.#. ..#.. ..#.. ..#.. ..#..", // Y
    "##### ....# ...#. ..#.. .#... #.... #####", // Z
    ".###. .#... .#... .#... .#... .#... .###.", // [
    "#.... .#... .#... ..#.. ...#. ...#. ....#", // backslash
    ".###. ...#. ...#. ...#. ...#. ...#. .###.", // ]
    "..#.. .#.#. #...# ..... ..... ..... .....", // ^
    "..... ..... ..... ..... ..... ..... #####", // _
    ".#... ..#.. ..... ..... ..... ..... .....", // `
    "..... ..... .###. ....# .#### #...# .####", // a
    "#.... #.... #.##. ##..# #...# #...# ####.", // b
    "..... ..... .###. #.... #.... #...# .###.", // c
    "....# ....# .##.# #..## #...# #...# .####", // d
    "..... ..... .###. #...# ##### #.... .###.", // e
    "..##. .#..# .#... ###.. .#... .#... .#...", // f
    ".#### #...# #...# #...# .#### ....# .###.", // g (two pixels down)
    "#.... #.... #.##. ##..# #...# #...# #...#", // h
    "..#.. ..... .##.. ..#.. ..#.. ..#.. .###.", // i
    "...#. ..... ..##. ...#. ...#. #..#. .##..", // j
    "#.... #.... #..#. #.#.. ##... #.#.. #..#.", // k
    ".##.. ..#.. ..#.. ..#.. ..#.. ..#.. .###.", // l
    "..... ..... ##.#. #.#.# #.#.# #.#.# #...#", // m
    "..... ..... #.##. ##..# #...# #...# #...#", // n
    "..... ..... .###. #...# #...# #...# .###.", // o
    "####. #...# #...# #...# ####. #.... #....", // p (two pixels down)
    ".#### #...# #...# #...# .#### ....# ....#", // q (two pixels down)
    "..... ..... #.##. ##..# #.... #.... #....", // r
    "..... ..... .#### #.... .###. ....# ####.", // s
    ".#... .#... ###.. .#... .#... .#..# ..##.", // t
    "..... ..... #...# #...# #...# #..## .##.#", // u
    "..... ..... #...# #...# #...# .#.#. ..#..", // v
    "..... ..... #...# #...# #.#.# #.#.# .#.#.", // w
    "..... ..... #...# .#.#. ..#.. .#.#. #...#", // x
    "#...# #...# #...# #...# .#### ....# .###.", // y (two pixels down)
    "..... ..... ##### ...#. ..#.. .#... #####", // z
    "...## ..#.. ..#.. ##... ..#.. ..#.. ...##", // {
    "..#.. ..#.. ..#.. ..#.. ..#.. ..#.. ..#..", // |
    "##... ..#.. ..#.. ...## ..#.. ..#.. ##...", // }
    "..... ..... .#... #.#.# ...#. ..... .....", // ~
];

/// Characters drawn two pixels below the others.
const DESCENDERS: &str = "gpqy";
/// Font units per pixel.
const PX: i16 = 100;
const UNITS_PER_EM: u16 = 1000;
const ADVANCE: u16 = 600;
const ASCENT: i16 = 800;
const DESCENT: i16 = -200;

/// The family name in the `name` table.
pub(crate) const FAMILY: &str = "Regia Pixel";

/// The lit pixels of a glyph as `(column, row)`, row 0 at the top of the cap height.
pub(crate) fn glyph_pixels(c: char) -> Vec<(i16, i16)> {
    let code = c as u32;
    if !(0x20..=0x7e).contains(&code) {
        return Vec::new();
    }
    let drop = if DESCENDERS.contains(c) { 2 } else { 0 };
    let mut out = Vec::new();
    for (row, bits) in GLYPHS[(code - 0x20) as usize].split(' ').enumerate() {
        for (col, b) in bits.chars().enumerate() {
            if b == '#' {
                out.push((col as i16, row as i16 + drop));
            }
        }
    }
    out
}

/// A glyph's rectangles in font units: `(x0, y0, x1, y1)`, y up from the baseline.
fn glyph_rects(c: char) -> Vec<(i16, i16, i16, i16)> {
    let pixels = glyph_pixels(c);
    let lit = |col: i16, row: i16| pixels.contains(&(col, row));
    // Row runs, then merge a run into the one directly above when both span the same columns.
    let mut runs: Vec<(i16, i16, i16, i16)> = Vec::new(); // (col0, col1, row0, row1) inclusive rows
    for row in 0..9 {
        let mut col = 0;
        while col < 5 {
            if !lit(col, row) {
                col += 1;
                continue;
            }
            let start = col;
            while col < 5 && lit(col, row) {
                col += 1;
            }
            if let Some(run) = runs
                .iter_mut()
                .find(|r| r.0 == start && r.1 == col && r.3 == row - 1)
            {
                run.3 = row;
            } else {
                runs.push((start, col, row, row));
            }
        }
    }
    runs.iter()
        .map(|&(c0, c1, r0, r1)| (c0 * PX, (7 - r1 - 1) * PX, c1 * PX, (7 - r0) * PX))
        .collect()
}

fn be16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn bei16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn be32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for chunk in data.chunks(4) {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    sum
}

/// One glyph's `glyf` record (empty for no rectangles) and its bounding box.
fn glyph_record(rects: &[(i16, i16, i16, i16)]) -> (Vec<u8>, [i16; 4], u16) {
    if rects.is_empty() {
        return (Vec::new(), [0; 4], 0);
    }
    let bbox = rects
        .iter()
        .fold([i16::MAX, i16::MAX, i16::MIN, i16::MIN], |b, r| {
            [b[0].min(r.0), b[1].min(r.1), b[2].max(r.2), b[3].max(r.3)]
        });
    let mut out = Vec::new();
    bei16(&mut out, rects.len() as i16);
    for v in bbox {
        bei16(&mut out, v);
    }
    let mut points: Vec<(i16, i16)> = Vec::new();
    for (i, &(x0, y0, x1, y1)) in rects.iter().enumerate() {
        // Clockwise with y up: bottom-left, top-left, top-right, bottom-right.
        points.extend([(x0, y0), (x0, y1), (x1, y1), (x1, y0)]);
        be16(&mut out, (i * 4 + 3) as u16);
    }
    be16(&mut out, 0); // no instructions
    out.extend(std::iter::repeat_n(0x01u8, points.len())); // on-curve, full-size deltas
    let mut prev = 0i16;
    for p in &points {
        bei16(&mut out, p.0 - prev);
        prev = p.0;
    }
    prev = 0;
    for p in &points {
        bei16(&mut out, p.1 - prev);
        prev = p.1;
    }
    while out.len() % 4 != 0 {
        out.push(0);
    }
    (out, bbox, points.len() as u16)
}

fn name_table() -> Vec<u8> {
    let names: [(u16, &str); 9] = [
        (0, "Dedicated to the public domain under CC0 1.0 Universal."),
        (1, FAMILY),
        (2, "Regular"),
        (3, "Regia Pixel Regular 1.000"),
        (4, "Regia Pixel Regular"),
        (5, "Version 1.000"),
        (6, "RegiaPixel-Regular"),
        (13, "CC0-1.0: no rights reserved."),
        (14, "https://creativecommons.org/publicdomain/zero/1.0/"),
    ];
    let mut strings = Vec::new();
    let mut out = Vec::new();
    be16(&mut out, 0);
    be16(&mut out, names.len() as u16);
    be16(&mut out, (6 + 12 * names.len()) as u16);
    for (id, text) in names {
        let encoded: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        for v in [3, 1, 0x0409, id, encoded.len() as u16, strings.len() as u16] {
            be16(&mut out, v);
        }
        strings.extend(encoded);
    }
    out.extend(strings);
    out
}

/// The TrueType bytes of the starter pixel font.
pub(crate) fn build_font() -> Vec<u8> {
    // Glyph 0 is .notdef (a hollow box); glyph 1 + (code - 0x20) is each character.
    let notdef = vec![
        (50, 0, 550, 100),
        (50, 600, 550, 700),
        (50, 100, 150, 600),
        (450, 100, 550, 600),
    ];
    let mut glyphs = vec![notdef];
    for code in 0x20u8..=0x7e {
        glyphs.push(glyph_rects(char::from(code)));
    }
    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    let mut hmtx = Vec::new();
    let mut font_box = [i16::MAX, i16::MAX, i16::MIN, i16::MIN];
    let (mut max_points, mut max_contours) = (0u16, 0u16);
    for rects in &glyphs {
        be32(&mut loca, glyf.len() as u32);
        let (record, bbox, points) = glyph_record(rects);
        if !rects.is_empty() {
            font_box = [
                font_box[0].min(bbox[0]),
                font_box[1].min(bbox[1]),
                font_box[2].max(bbox[2]),
                font_box[3].max(bbox[3]),
            ];
        }
        max_points = max_points.max(points);
        max_contours = max_contours.max(rects.len() as u16);
        be16(&mut hmtx, ADVANCE);
        bei16(&mut hmtx, bbox[0]);
        glyf.extend(record);
    }
    be32(&mut loca, glyf.len() as u32);
    let num_glyphs = glyphs.len() as u16;

    let mut head = Vec::new();
    be32(&mut head, 0x0001_0000);
    be32(&mut head, 0x0001_0000);
    be32(&mut head, 0); // checkSumAdjustment, patched below
    be32(&mut head, 0x5F0F_3CF5);
    be16(&mut head, 0x000B);
    be16(&mut head, UNITS_PER_EM);
    head.extend_from_slice(&[0; 16]); // created, modified
    for v in font_box {
        bei16(&mut head, v);
    }
    for v in [0u16, 8, 2, 1, 0] {
        be16(&mut head, v); // macStyle, lowestRecPPEM, fontDirectionHint, long loca, glyphDataFormat
    }

    let mut hhea = Vec::new();
    be32(&mut hhea, 0x0001_0000);
    bei16(&mut hhea, ASCENT);
    bei16(&mut hhea, DESCENT);
    bei16(&mut hhea, 0);
    be16(&mut hhea, ADVANCE);
    bei16(&mut hhea, 0); // minLeftSideBearing
    bei16(&mut hhea, ADVANCE as i16 - font_box[2]); // minRightSideBearing
    bei16(&mut hhea, font_box[2]); // xMaxExtent
    for v in [1i16, 0, 0, 0, 0, 0, 0, 0] {
        bei16(&mut hhea, v); // caret rise/run/offset, reserved x4, metricDataFormat
    }
    be16(&mut hhea, num_glyphs);

    let mut maxp = Vec::new();
    be32(&mut maxp, 0x0001_0000);
    for v in [
        num_glyphs,
        max_points,
        max_contours,
        0,
        0,
        2,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ] {
        be16(&mut maxp, v);
    }

    let mut cmap = Vec::new();
    for v in [0u16, 1, 3, 1] {
        be16(&mut cmap, v);
    }
    be32(&mut cmap, 12);
    // Format 4: [0x20, 0x7E] -> glyph 1.., then the 0xFFFF end segment.
    let delta = 1i32 - 0x20;
    for v in [
        4u16,
        32,
        0,
        4,
        4,
        1,
        0,
        0x7E,
        0xFFFF,
        0,
        0x20,
        0xFFFF,
        delta as i16 as u16,
        1,
        0,
        0,
    ] {
        be16(&mut cmap, v);
    }

    let mut os2 = Vec::new();
    for v in [
        4i16,
        ADVANCE as i16,
        400,
        5,
        0,
        500,
        500,
        0,
        100,
        500,
        500,
        0,
        400,
        100,
        300,
        0,
    ] {
        bei16(&mut os2, v);
    }
    os2.extend_from_slice(&[2, 0, 6, 9, 0, 0, 0, 0, 0, 0]); // panose: Latin text, monospaced
    for v in [1u32, 0, 0, 0] {
        be32(&mut os2, v); // Basic Latin
    }
    os2.extend_from_slice(b"NONE");
    for v in [0x0040u16, 0x20, 0x7e] {
        be16(&mut os2, v);
    }
    for v in [ASCENT, DESCENT, 0] {
        bei16(&mut os2, v);
    }
    be16(&mut os2, ASCENT as u16);
    be16(&mut os2, (-DESCENT) as u16);
    be32(&mut os2, 1);
    be32(&mut os2, 0);
    for v in [500u16, 700, 0, 0x20, 1] {
        be16(&mut os2, v);
    }

    let mut post = Vec::new();
    be32(&mut post, 0x0003_0000);
    be32(&mut post, 0);
    bei16(&mut post, -100);
    bei16(&mut post, 50);
    be32(&mut post, 1); // monospaced
    post.extend_from_slice(&[0; 16]);

    let tables: [(&[u8; 4], Vec<u8>); 10] = [
        (b"OS/2", os2),
        (b"cmap", cmap),
        (b"glyf", glyf),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", loca),
        (b"maxp", maxp),
        (b"name", name_table()),
        (b"post", post),
    ];
    let mut out = Vec::new();
    be32(&mut out, 0x0001_0000);
    for v in [10u16, 128, 3, 32] {
        be16(&mut out, v);
    }
    let mut offset = 12 + 16 * tables.len();
    let mut head_offset = 0;
    for (tag, data) in &tables {
        out.extend_from_slice(*tag);
        be32(&mut out, checksum(data));
        be32(&mut out, offset as u32);
        be32(&mut out, data.len() as u32);
        if *tag == b"head" {
            head_offset = offset;
        }
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in &tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    let adjust = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
    out[head_offset + 8..head_offset + 12].copy_from_slice(&adjust.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_glyph_is_five_by_seven() {
        for (i, g) in GLYPHS.iter().enumerate() {
            let rows: Vec<&str> = g.split(' ').collect();
            assert_eq!(rows.len(), 7, "glyph {i}");
            assert!(
                rows.iter()
                    .all(|r| r.len() == 5 && r.chars().all(|c| c == '#' || c == '.')),
                "glyph {i}"
            );
        }
    }

    #[test]
    fn rects_cover_exactly_the_lit_pixels() {
        for code in 0x21u8..=0x7e {
            let c = char::from(code);
            let lit = glyph_pixels(c).len() as i32;
            let area: i32 = glyph_rects(c)
                .iter()
                .map(|r| i32::from((r.2 - r.0) / PX) * i32::from((r.3 - r.1) / PX))
                .sum();
            assert_eq!(area, lit, "{c}");
        }
    }

    #[test]
    fn font_checksum_adjusts_to_the_magic() {
        let font = build_font();
        assert_eq!(&font[..4], &[0, 1, 0, 0]);
        assert_eq!(checksum(&font), 0xB1B0_AFBA);
    }
}
