// SPDX-License-Identifier: MPL-2.0
//! Variation sequences in font fallback (ADR-16755): U+FE0F asks for the color emoji face, U+FE0E for a text face, an
//! ideographic variation selector for a face whose character map has the sequence, and one grapheme cluster is always
//! drawn from one face. Headless and GPU-free, on the embedded font set.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_ui::Localization;
use regia_ui::text::{ShapedText, Text, TextStyle, TextSystem, embedded_font_data};

const EMOJI: &str = "Noto Color Emoji";

fn shape(sys: &mut TextSystem, s: &str, style: TextStyle) -> ShapedText {
    sys.shape(
        &Text::new(s).with_style(style),
        1.0,
        None,
        &Localization::default(),
    )
}

/// The family of the face behind every glyph, in glyph order.
fn families(sys: &TextSystem, shaped: &ShapedText) -> Vec<String> {
    shaped
        .glyphs
        .iter()
        .map(|glyph| {
            sys.font_system
                .db()
                .faces()
                .find(|f| f.id == glyph.cache_key.font_id)
                .and_then(|f| f.families.first().map(|(n, _)| n.to_owned()))
                .expect("a loaded face")
        })
        .collect()
}

fn named(family: &str) -> TextStyle {
    TextStyle {
        family: Some(family.to_owned()),
        ..TextStyle::default()
    }
}

#[test]
fn a_variation_selector_16_takes_the_emoji_face_for_the_whole_cluster() {
    let mut sys = TextSystem::embedded_only();
    for style in [TextStyle::default(), named("Inter"), named("Noto Sans SC")] {
        for text in ["\u{2764}\u{FE0F}", "\u{2600}\u{FE0F}", "\u{26A0}\u{FE0F}"] {
            let shaped = shape(&mut sys, text, style.clone());
            let used = families(&sys, &shaped);
            assert!(!used.is_empty(), "{text:?} draws something");
            assert!(
                used.iter().all(|f| f == EMOJI),
                "{text:?} in {:?}: {used:?}",
                style.family
            );
            assert_eq!(shaped.missing_glyphs, 0, "{text:?}");
        }
    }
}

#[test]
fn a_variation_selector_15_keeps_text_presentation() {
    let mut sys = TextSystem::embedded_only();
    let bold = TextStyle {
        bold: true,
        ..named("Noto Sans SC")
    };
    // The Chinese and Hebrew faces have no heart, and the color face comes first in the common fallback list.
    for style in [
        TextStyle::default(),
        named("Noto Sans SC"),
        named("Noto Sans Hebrew"),
        bold,
    ] {
        for text in ["\u{2764}\u{FE0E}", "\u{2600}\u{FE0E}", "\u{26A0}\u{FE0E}"] {
            let shaped = shape(&mut sys, text, style.clone());
            let used = families(&sys, &shaped);
            assert!(!used.is_empty(), "{text:?} draws something");
            assert!(
                used.iter().all(|f| f == "Inter"),
                "{text:?} in {:?} (bold {}): {used:?}",
                style.family,
                style.bold
            );
            assert_eq!(shaped.missing_glyphs, 0, "{text:?}");
        }
    }
}

#[test]
fn the_two_presentations_of_one_character_stay_apart_in_one_label() {
    let mut sys = TextSystem::embedded_only();
    let shaped = shape(
        &mut sys,
        "\u{2764}\u{FE0E}\u{2764}\u{FE0F}",
        named("Noto Sans SC"),
    );
    let mut used = families(&sys, &shaped);
    used.dedup();
    assert_eq!(used, ["Inter", EMOJI]);
}

#[test]
fn a_text_selector_only_the_color_face_can_draw_still_draws() {
    let mut sys = TextSystem::embedded_only();
    // U+2714 is in no embedded text face: the color glyph is better than a box.
    let shaped = shape(&mut sys, "\u{2714}\u{FE0E}", TextStyle::default());
    assert_eq!(shaped.missing_glyphs, 0);
    assert!(families(&sys, &shaped).iter().all(|f| f == EMOJI));
}

fn be16(data: &[u8], at: usize) -> usize {
    usize::from(u16::from_be_bytes([data[at], data[at + 1]]))
}

fn be32(data: &[u8], at: usize) -> usize {
    u32::from_be_bytes(data[at..at + 4].try_into().expect("four bytes")) as usize
}

fn replace_all(data: &mut [u8], from: &[u8], to: &[u8]) -> usize {
    assert_eq!(from.len(), to.len());
    let mut count = 0;
    let mut at = 0;
    while at + from.len() <= data.len() {
        if &data[at..at + from.len()] == from {
            data[at..at + from.len()].copy_from_slice(to);
            count += 1;
            at += from.len();
        } else {
            at += 1;
        }
    }
    count
}

/// The bundled Chinese face under the family name `Noto Sans SX`, with a format 14 character map that sends
/// (`base`, `selector`) to `glyph`.
fn face_with_sequence(base: char, selector: char, glyph: u16) -> Vec<u8> {
    let (_, source) = embedded_font_data()
        .into_iter()
        .find(|(name, _)| name.starts_with("NotoSansSC"))
        .expect("the bundled Chinese face");
    let mut font = source.to_vec();
    let wide = |s: &str| s.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>();
    let renamed = replace_all(&mut font, &wide("Noto Sans SC"), &wide("Noto Sans SX"))
        + replace_all(&mut font, b"Noto Sans SC", b"Noto Sans SX");
    assert!(renamed > 0, "the family name is in the name table");

    let record = (0..be16(&font, 4))
        .map(|i| 12 + 16 * i)
        .find(|at| &font[*at..at + 4] == b"cmap")
        .expect("a cmap table");
    let (offset, length) = (be32(&font, record + 8), be32(&font, record + 12));
    let old = font[offset..offset + length].to_vec();
    let count = be16(&old, 2);
    // One more encoding record moves every subtable by its 8 bytes; the new subtable goes last.
    let mut records: Vec<(usize, usize, usize)> = (0..count)
        .map(|i| 4 + 8 * i)
        .map(|at| (be16(&old, at), be16(&old, at + 2), be32(&old, at + 4) + 8))
        .collect();
    records.push((0, 5, old.len() + 8));
    records.sort_unstable();
    let mut cmap = vec![0, 0];
    cmap.extend((records.len() as u16).to_be_bytes());
    for (platform, encoding, at) in records {
        cmap.extend((platform as u16).to_be_bytes());
        cmap.extend((encoding as u16).to_be_bytes());
        cmap.extend((at as u32).to_be_bytes());
    }
    cmap.extend(&old[4 + 8 * count..]);
    let u24 = |c: char| (c as u32).to_be_bytes()[1..].to_vec();
    cmap.extend(14u16.to_be_bytes());
    cmap.extend(30u32.to_be_bytes()); // subtable length
    cmap.extend(1u32.to_be_bytes()); // one selector
    cmap.extend(u24(selector));
    cmap.extend(0u32.to_be_bytes()); // no default sequences
    cmap.extend(21u32.to_be_bytes()); // offset of the non-default sequences
    cmap.extend(1u32.to_be_bytes());
    cmap.extend(u24(base));
    cmap.extend(glyph.to_be_bytes());

    font.resize(font.len().next_multiple_of(4), 0);
    let at = font.len() as u32;
    font[record + 8..record + 12].copy_from_slice(&at.to_be_bytes());
    font[record + 12..record + 16].copy_from_slice(&(cmap.len() as u32).to_be_bytes());
    font.extend(cmap);
    font
}

#[test]
fn an_ideographic_variation_sequence_takes_the_face_that_maps_it() {
    const BASE: char = '\u{56FD}';
    const SELECTOR: char = '\u{E0100}';
    let mut sys = TextSystem::embedded_only();
    sys.set_locale("zh-Hans");
    // Another character's glyph stands in for the variant form, so its id tells the two apart.
    let other = shape(&mut sys, "\u{4E2D}", TextStyle::default()).glyphs[0]
        .cache_key
        .glyph_id;
    let plain = shape(&mut sys, "\u{56FD}", TextStyle::default()).glyphs[0]
        .cache_key
        .glyph_id;
    assert_ne!(other, plain);
    sys.load_font(face_with_sequence(BASE, SELECTOR, other).into());

    for style in [
        TextStyle::default(),
        named("Noto Sans SC"),
        TextStyle {
            bold: true,
            ..TextStyle::default()
        },
    ] {
        let sequence = format!("{BASE}{SELECTOR}");
        let shaped = shape(&mut sys, &sequence, style.clone());
        assert_eq!(shaped.missing_glyphs, 0);
        let used = families(&sys, &shaped);
        assert!(used.iter().all(|f| f == "Noto Sans SX"), "one face: {used:?}");
        assert_eq!(shaped.glyphs[0].cache_key.glyph_id, other, "the variant glyph");
    }

    // The bare character, and a sequence no face maps, keep the locale's face and the ordinary glyph.
    for text in ["\u{56FD}", "\u{56FD}\u{E0101}"] {
        let shaped = shape(&mut sys, text, TextStyle::default());
        assert_eq!(shaped.missing_glyphs, 0, "{text:?}");
        assert_eq!(families(&sys, &shaped)[0], "Noto Sans SC", "{text:?}");
        assert_eq!(shaped.glyphs[0].cache_key.glyph_id, plain, "{text:?}");
    }
}

#[test]
fn a_cluster_with_a_selector_and_a_mark_comes_from_one_face() {
    let mut sys = TextSystem::embedded_only();
    let shaped = shape(&mut sys, "a\u{2600}\u{FE0E}\u{0308}b", named("Noto Sans SC"));
    assert_eq!(shaped.missing_glyphs, 0);
    let used = families(&sys, &shaped);
    let (first, last) = (used.first().expect("a"), used.last().expect("b"));
    assert_eq!([first.as_str(), last.as_str()], ["Noto Sans SC"; 2], "{used:?}");
    let cluster = &used[1..used.len() - 1];
    assert!(!cluster.is_empty());
    assert!(cluster.iter().all(|f| f == "Inter"), "{used:?}");
}
