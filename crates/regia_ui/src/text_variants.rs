// SPDX-License-Identifier: MIT OR Apache-2.0
// Portions (`covers` and `maps_sequence`) ported from storytold/photocraft @ 7e8ac26e9cd0ebe8a077a4b485305652ae4d814c
// (MIT OR Apache-2.0), crates/text/src/fonts.rs (https://github.com/storytold/photocraft).
// Copyright (c) 2026 ArtCraft Team and the PhotoCraft contributors.
// Dual-licensed MIT OR Apache-2.0; used here under the MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Which face draws a grapheme cluster that holds a variation selector (ADR-16755).
//!
//! The shaper falls back by coverage of the characters it is given and knows nothing of what a selector asks for: the
//! color emoji face comes first in the common fallback list, so "❤︎" (U+FE0E, text presentation) drew in color in a
//! span whose family has no heart, and an ideographic variation sequence stayed in the first face with the base
//! character even when a later one maps the sequence. This module picks the family before shaping, one per cluster:
//!
//! - U+FE0F: the color emoji face ([`crate::text::font_runs`] marks these; nothing to do here).
//! - U+FE0E: the first face without color tables that covers the cluster.
//! - Any other selector (U+FE00..=U+FE0D, U+E0100..=U+E01EF): the first face whose format 14 character map has the
//!   sequence. When none has it the selector is ignored, as Unicode asks.
//!
//! The rule for "covers" follows the OpenType `cmap` format 14 semantics: a default mapping needs the base character's
//! own glyph, a non-default mapping names its glyph.

use std::collections::HashMap;
use std::sync::Arc;

use cosmic_text as ct;
use cosmic_text::fontdb;
use cosmic_text::skrifa::charmap::MapVariant;
use cosmic_text::skrifa::raw::types::Tag;
use cosmic_text::skrifa::{FontRef, MetadataProvider};
use unicode_segmentation::UnicodeSegmentation;

/// Text presentation selector.
const VS15: char = '\u{FE0E}';
/// Emoji presentation selector.
const VS16: char = '\u{FE0F}';
/// Clusters remembered before the cache starts over.
const MAX_CACHED: usize = 1024;

/// True for the variation selectors and the ideographic variation selectors.
fn is_selector(c: char) -> bool {
    matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}')
}

/// What a cluster's selector asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wants {
    /// U+FE0E: a face without color.
    Text,
    /// A sequence only a format 14 character map can answer.
    Sequence(char, char),
}

/// What `cluster` asks for; `None` for a cluster the other rules already place.
fn wants(cluster: &str) -> Option<Wants> {
    let mut previous = None;
    let mut found = None;
    for c in cluster.chars() {
        // An emoji presentation or skin tone anywhere makes the whole cluster an emoji (UTS #51).
        if c == VS16 || ('\u{1F3FB}'..='\u{1F3FF}').contains(&c) {
            return None;
        }
        if found.is_none()
            && is_selector(c)
            && let Some(base) = previous
        {
            found = Some(if c == VS15 {
                Wants::Text
            } else {
                Wants::Sequence(base, c)
            });
        }
        previous = Some(c);
    }
    found
}

/// The clusters of `s` that hold a selector this module places, as byte ranges.
pub(crate) fn clusters(s: &str) -> Vec<std::ops::Range<usize>> {
    if !s.chars().any(|c| is_selector(c) && c != VS16) {
        return Vec::new();
    }
    s.grapheme_indices(true)
        .filter(|(_, g)| wants(g).is_some())
        .map(|(at, g)| at..at + g.len())
        .collect()
}

/// The face a cluster was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placed {
    /// The family to ask the shaper for.
    pub(crate) family: Arc<str>,
    /// The weight to ask for: the shaper skips a named family that has no face of the span's weight.
    pub(crate) weight: ct::Weight,
}

/// Remembered answers, for one state of the font database.
#[derive(Debug, Default)]
pub(crate) struct VariantCache {
    placed: HashMap<(String, String, u16), Option<Placed>>,
    /// Faces the answers were given for: `TextSystem::font_system` is public, so a caller can load a font past it.
    faces: usize,
    /// Faces whose character map has format 14 mappings; most faces have none, so a sequence asks only these.
    with_sequences: Option<Vec<fontdb::ID>>,
}

impl VariantCache {
    /// Forgets every answer (the fonts, the default family or the fallback locale changed).
    pub(crate) fn clear(&mut self) {
        self.placed.clear();
        self.with_sequences = None;
    }

    /// The face for `cluster`, trying the families of `order` first (the span's own family leads) and then every other
    /// loaded face. `None` leaves the cluster to the shaper's own fallback.
    pub(crate) fn place(
        &mut self,
        db: &fontdb::Database,
        cluster: &str,
        order: &[&str],
        weight: ct::Weight,
    ) -> Option<Placed> {
        let wants = wants(cluster)?;
        if self.faces != db.len() {
            self.clear();
            self.faces = db.len();
        }
        let key = (
            cluster.to_owned(),
            order.first().copied().unwrap_or_default().to_owned(),
            weight.0,
        );
        if let Some(known) = self.placed.get(&key) {
            return known.clone();
        }
        let with_sequences = self.with_sequences.get_or_insert_with(|| {
            db.faces()
                .map(|f| f.id)
                .filter(|id| face(db, *id, |font| font.charmap().has_variant_map()).unwrap_or(false))
                .collect()
        });
        let fits = |info: &fontdb::FaceInfo| {
            match wants {
                Wants::Text => face(db, info.id, |font| !has_color(font) && covers(font, cluster)),
                Wants::Sequence(base, selector) => with_sequences.contains(&info.id).then(|| {
                    face(db, info.id, |font| {
                        maps_sequence(font, base, selector) && covers(font, cluster)
                    })
                    .unwrap_or(false)
                }),
            }
            .unwrap_or(false)
        };
        let named = |info: &fontdb::FaceInfo, family: &str| info.families.iter().any(|(n, _)| n == family);
        let found = order
            .iter()
            .find_map(|family| db.faces().find(|f| named(f, family) && fits(f)))
            .or_else(|| db.faces().find(|f| fits(f)));
        let placed = found.and_then(|info| {
            let (family, _) = info.families.first()?;
            Some(Placed {
                family: family.as_str().into(),
                weight: usable_weight(db, family, info, weight),
            })
        });
        if self.placed.len() >= MAX_CACHED {
            self.placed.clear();
        }
        self.placed.insert(key, placed.clone());
        placed
    }
}

/// `weight` when the family can be asked for it, else the weight of `info`.
fn usable_weight(
    db: &fontdb::Database,
    family: &str,
    info: &fontdb::FaceInfo,
    weight: ct::Weight,
) -> ct::Weight {
    let exact = db
        .faces()
        .any(|f| f.weight == weight && f.families.iter().any(|(n, _)| n == family));
    let variable = || {
        face(db, info.id, |font| {
            font.axes()
                .get_by_tag(Tag::new(b"wght"))
                .is_some_and(|axis| (axis.min_value()..=axis.max_value()).contains(&f32::from(weight.0)))
        })
        .unwrap_or(false)
    };
    if exact || variable() { weight } else { info.weight }
}

/// Runs `read` on a face; `None` when its file is gone or does not parse.
fn face<T>(db: &fontdb::Database, id: fontdb::ID, read: impl FnOnce(&FontRef<'_>) -> T) -> Option<T> {
    db.with_face_data(id, |data, index| {
        FontRef::from_index(data, index).ok().map(|font| read(&font))
    })
    .flatten()
}

/// The face has a table of color glyphs.
fn has_color(font: &FontRef<'_>) -> bool {
    [b"COLR", b"CBDT", b"sbix", b"SVG "]
        .iter()
        .any(|tag| font.table_data(Tag::new(tag)).is_some())
}

/// The character map has (`base`, `selector`).
fn maps_sequence(font: &FontRef<'_>, base: char, selector: char) -> bool {
    match font.charmap().map_variant(base, selector) {
        Some(MapVariant::UseDefault) => font.charmap().map(base).is_some_and(|g| g.to_u32() != 0),
        Some(MapVariant::Variant(glyph)) => glyph.to_u32() != 0,
        None => false,
    }
}

/// The face has a glyph for every character of `cluster` that draws. A base whose sequence is mapped needs no glyph of
/// its own; an unmapped selector draws nothing and is not asked for.
fn covers(font: &FontRef<'_>, cluster: &str) -> bool {
    let charmap = font.charmap();
    let mut chars = cluster.chars().peekable();
    while let Some(c) = chars.next() {
        if crate::text::is_invisible_control(c) {
            continue;
        }
        let selector = chars.peek().copied().filter(|n| is_selector(*n));
        let mapped = selector.is_some_and(|s| maps_sequence(font, c, s));
        if !mapped && charmap.map(c).is_none_or(|g| g.to_u32() == 0) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cluster_asks_for_what_its_first_selector_says() {
        assert_eq!(wants("\u{2764}\u{FE0E}"), Some(Wants::Text));
        assert_eq!(
            wants("\u{845B}\u{E0100}"),
            Some(Wants::Sequence('\u{845B}', '\u{E0100}'))
        );
        assert_eq!(
            wants("\u{2229}\u{FE00}"),
            Some(Wants::Sequence('\u{2229}', '\u{FE00}'))
        );
        for other in [
            "\u{2764}",
            "\u{2764}\u{FE0F}",
            "\u{270C}\u{FE0E}\u{1F3FD}",
            "\u{FE0E}",
            "ab",
        ] {
            assert_eq!(wants(other), None, "{other:?}");
        }
    }

    #[test]
    fn only_clusters_with_a_selector_are_listed() {
        assert!(clusters("plain \u{2764}\u{FE0F}").is_empty());
        assert_eq!(
            clusters("a\u{2764}\u{FE0E}\u{0301}b\u{56FD}\u{E0101}"),
            [1..9, 10..17]
        );
    }
}
