// SPDX-License-Identifier: MPL-2.0
//! On-demand font subsets (ADR-16755): a subset made for a list of code points holds the glyphs those characters
//! draw with, the glyphs these need, and no others, and it draws them as the source font does.

use std::collections::BTreeSet;

use cosmic_text as ct;
use regia_asset_pipeline::font_subset::{
    BAD_CODEPOINTS, FontSubsetError, MAX_CODEPOINTS, PlannedFont, parse_codepoints, plan_codepoints,
    run_plan, summary_line,
};
use regia_asset_pipeline::font_subset_fixture::{gid, tiny_collection, tiny_font};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::raw::{FontRef, TableProvider};
use skrifa::{GlyphId, MetadataProvider};

/// Outline commands as text (identical paths give identical strings).
#[derive(Default)]
struct Commands(String);

impl OutlinePen for Commands {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0 += &format!("M{x} {y} ");
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0 += &format!("L{x} {y} ");
    }
    fn quad_to(&mut self, a: f32, b: f32, x: f32, y: f32) {
        self.0 += &format!("Q{a} {b} {x} {y} ");
    }
    fn curve_to(&mut self, a: f32, b: f32, c: f32, d: f32, x: f32, y: f32) {
        self.0 += &format!("C{a} {b} {c} {d} {x} {y} ");
    }
    fn close(&mut self) {
        self.0 += "Z ";
    }
}

fn outline(data: &[u8], glyph: u16) -> String {
    let font = FontRef::new(data).expect("parses");
    let outlines = font.outline_glyphs();
    let outline = outlines
        .get(GlyphId::new(u32::from(glyph)))
        .expect("the glyph exists");
    let mut pen = Commands::default();
    outline
        .draw(
            DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
            &mut pen,
        )
        .expect("draws");
    pen.0
}

fn glyph_count(data: &[u8]) -> u16 {
    FontRef::new(data)
        .expect("parses")
        .maxp()
        .expect("maxp")
        .num_glyphs()
}

/// The glyphs that draw something.
fn drawn(data: &[u8]) -> BTreeSet<u16> {
    (0..glyph_count(data))
        .filter(|glyph| !outline(data, *glyph).is_empty())
        .collect()
}

/// The glyph ids the engine's shaper picks for `text` with `data` as the only font.
fn shape(data: &[u8], text: &str) -> Vec<u16> {
    let mut db = ct::fontdb::Database::new();
    db.load_font_data(data.to_vec());
    let family = db.faces().next().expect("a face").families[0].0.clone();
    let mut system = ct::FontSystem::new_with_locale_and_db("en-US".to_owned(), db);
    let mut buffer = ct::Buffer::new_empty(ct::Metrics::new(32.0, 40.0));
    buffer.set_size(Some(4096.0), Some(256.0));
    let attrs = ct::Attrs::new().family(ct::Family::Name(&family));
    buffer.set_text(text, &attrs, ct::Shaping::Advanced, None);
    buffer.shape_until_scroll(&mut system, false);
    buffer
        .layout_runs()
        .flat_map(|run| run.glyphs.iter().map(|g| g.glyph_id).collect::<Vec<_>>())
        .collect()
}

fn subset(data: &[u8], list: &str) -> PlannedFont {
    let chars = parse_codepoints(list).expect("the list parses");
    let plan = plan_codepoints(&chars, data);
    run_plan("font.ttf", data, &plan)
}

fn inter() -> &'static [u8] {
    regia_ui::text::embedded_font_data()[0].1
}

#[test]
fn a_subset_holds_the_listed_glyphs_and_what_they_need_and_nothing_else() {
    let source = tiny_font();
    let all = drawn(&source);
    let cases: [(&str, &[u16]); 4] = [
        // `z`: nothing refers to it and it needs nothing.
        ("U+007A", &[gid::NOTDEF, gid::Z]),
        // U+0113 is a composite of a composite: its parts come with it, though none is listed.
        (
            "113",
            &[gid::NOTDEF, gid::E_MACRON, gid::E_ACUTE, gid::E, gid::ACUTE],
        ),
        // `f` and `i` can join: the ligature comes with them.
        ("66, 69", &[gid::NOTDEF, gid::F, gid::I, gid::F_I]),
        // `f` alone cannot.
        ("66", &[gid::NOTDEF, gid::F]),
    ];
    for (list, wanted) in cases {
        let made = subset(&source, list);
        let wanted: BTreeSet<u16> = wanted.iter().copied().collect();
        let expected: BTreeSet<u16> = wanted.intersection(&all).copied().collect();
        assert_eq!(drawn(&made.bytes), expected, "{list}");
        assert_eq!(made.summary.glyphs_kept as usize, wanted.len(), "{list}");
        assert_eq!(made.summary.mode, "codepoints");
        assert!(made.summary.subset, "{list}: smaller than the source");
        assert!(made.summary.locales.is_empty());
        for glyph in &wanted {
            assert_eq!(
                outline(&made.bytes, *glyph),
                outline(&source, *glyph),
                "{list}: glyph {glyph} draws as in the source"
            );
        }
    }
}

#[test]
fn a_subset_of_a_real_font_renders_its_characters_and_leaves_out_the_common_ones() {
    let source = inter();
    let text = "Ωж€";
    let made = subset(source, "U+03A9 U+0436 U+20AC");
    assert_eq!(shape(&made.bytes, text), shape(source, text));
    for glyph in shape(source, text) {
        let path = outline(&made.bytes, glyph);
        assert!(!path.is_empty(), "glyph {glyph} draws");
        assert_eq!(path, outline(source, glyph));
    }
    // ASCII, the engine punctuation and the pseudo-locale letters of a cook subset are not added to a list.
    for glyph in shape(source, "Q7…") {
        assert_eq!(outline(&made.bytes, glyph), "", "glyph {glyph} was not listed");
    }
    assert!(made.bytes.len() * 2 < source.len(), "{} bytes", made.bytes.len());
    assert!(made.summary.missing.is_empty(), "{:?}", made.summary.missing);
}

/// The shaper composes `e` + U+0301 into the glyph of U+00E9. Both listed characters draw together only when that glyph
/// is kept.
#[test]
fn a_listed_letter_and_mark_keep_the_glyph_the_shaper_composes_them_to() {
    let source = tiny_font();
    let text = "e\u{301}";
    let made = subset(&source, "65,301");
    assert_eq!(shape(&made.bytes, text), [gid::E_ACUTE]);
    assert_eq!(outline(&made.bytes, gid::E_ACUTE), outline(&source, gid::E_ACUTE));
}

#[test]
fn a_listed_character_the_font_does_not_map_is_reported() {
    let source = tiny_font();
    let made = subset(&source, "7A,68,FE0F");
    let missing: Vec<(&str, &str)> = made
        .summary
        .missing
        .iter()
        .map(|(from, chars)| (from.as_str(), chars.as_str()))
        .collect();
    assert_eq!(
        missing,
        [("codepoints", "h")],
        "a selector draws nothing by itself and is not reported"
    );
    let line = summary_line(&made.summary);
    assert!(line.ends_with("(code point list)"), "{line}");
}

#[test]
fn a_font_kind_that_ships_whole_says_so() {
    let made = subset(&tiny_collection(), "7A");
    assert_eq!(made.summary.code.as_deref(), Some("font_subset_collection_kept"));
    assert_eq!(made.bytes, tiny_collection());
}

#[test]
fn the_same_list_gives_the_same_bytes_and_order_does_not_matter() {
    let source = inter();
    let a = subset(source, "U+41-43,U+61");
    let b = subset(source, "61 43 42 41 41");
    assert_eq!(a.bytes, b.bytes);
    let chars = parse_codepoints("41-43,61").expect("parses");
    let other = parse_codepoints("41-43").expect("parses");
    let print = |c| plan_codepoints(c, source).fingerprint;
    assert_ne!(print(&chars), print(&other));
}

#[test]
fn a_list_is_hexadecimal_code_points_and_ranges() {
    let set = |list: &str| -> String {
        parse_codepoints(list)
            .unwrap_or_else(|e| panic!("{list}: {e}"))
            .into_iter()
            .collect()
    };
    assert_eq!(set("U+0041"), "A");
    assert_eq!(set("u+41, 0x42,43"), "ABC");
    assert_eq!(set("U+41-44"), "ABCD");
    assert_eq!(set("U+41-U+43\n1F600"), "ABC😀");
    assert_eq!(set(" 41 ,, 41 "), "A", "empty items and repeats are ignored");
    assert_eq!(
        parse_codepoints("D7FF-E000")
            .expect("steps over the surrogates")
            .len(),
        2,
        "a range across the surrogate block holds the characters around it"
    );
}

#[test]
fn a_bad_list_is_refused_with_its_code_and_names_the_item() {
    for (list, named) in [
        ("", "empty"),
        (" , ", "empty"),
        ("U+", "U+"),
        ("41,zz", "zz"),
        ("+41", "+41"),
        ("44-41", "44-41"),
        ("41-", "41-"),
        ("41-42-43", "41-42-43"),
        ("D800", "D800"),
        ("D800-DFFF", "D800-DFFF"),
        ("110000", "110000"),
        ("FFFFFFFFFF", "FFFFFFFFFF"),
    ] {
        let err = parse_codepoints(list).expect_err(list);
        assert!(matches!(err, FontSubsetError::BadCodepoints(_)), "{list}: {err}");
        assert_eq!(err.code(), BAD_CODEPOINTS, "{list}");
        assert!(err.to_string().contains(named), "{list}: {err}");
    }
    // One more character than a font can hold glyphs. The range is refused before it is expanded.
    let err = parse_codepoints("0-10FFFF").expect_err("too many");
    assert!(err.to_string().contains(&MAX_CODEPOINTS.to_string()), "{err}");
}

/// Two marks on one letter compose in two steps, to a glyph no single listed character names.
#[test]
fn listed_marks_that_stack_on_a_letter_keep_the_glyph_of_the_whole_stack() {
    let source = inter();
    let text = "e\u{302}\u{301}";
    let made = subset(source, "65,301,302");
    let glyphs = shape(source, text);
    assert_eq!(glyphs.len(), 1, "the font has U+1EBF: {glyphs:?}");
    assert_eq!(shape(&made.bytes, text), glyphs);
    let path = outline(&made.bytes, glyphs[0]);
    assert!(!path.is_empty());
    assert_eq!(path, outline(source, glyphs[0]));
    // `a` was not listed, so its accented forms are not needed.
    for glyph in shape(source, "\u{E1}") {
        assert_eq!(outline(&made.bytes, glyph), "");
    }
}
