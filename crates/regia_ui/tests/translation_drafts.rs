// SPDX-License-Identifier: MPL-2.0
//! Draft translations (ADR-16755): an entry marked `# regia-draft:` is not a reviewed translation, so the
//! shipping bundle leaves it out, the coverage counts it as untranslated and exporters do not hand it out as
//! the locale's text.

use regia_ui::loc_bundle::normalize_locale;
use regia_ui::loc_po::{ExportFilter, ExportInput, coverage, export_po, ftl_blocks};

fn files(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect()
}

#[test]
fn a_draft_entry_is_not_in_the_shipping_bundle() {
    let out = normalize_locale(&files(&[(
        "fr/main.ftl",
        "hello = Bonjour\n\n# regia-draft: machine\nbye = Adieu\n\n# regia-draft:\nlater = Plus tard\n",
    )]));
    assert_eq!(out.text, "hello = Bonjour\n");
    assert_eq!(out.messages, 1);
}

#[test]
fn a_draft_entry_does_not_hide_the_reviewed_text_of_an_earlier_file() {
    let out = normalize_locale(&files(&[
        ("fr/a.ftl", "bye = Au revoir\n"),
        ("fr/b.ftl", "# regia-draft: machine\nbye = Adieu\n"),
    ]));
    assert_eq!(out.text, "bye = Au revoir\n");
}

#[test]
fn a_draft_term_is_not_in_the_shipping_bundle() {
    let out = normalize_locale(&files(&[(
        "fr/main.ftl",
        "# regia-draft: human\n-brand = Marque\nhello = Bonjour\n",
    )]));
    assert_eq!(out.text, "hello = Bonjour\n");
}

#[test]
fn a_draft_entry_counts_as_untranslated() {
    let source = files(&[("en/main.ftl", "hello = Hello\nbye = Bye\n")]);
    let target = files(&[(
        "fr/main.ftl",
        "hello = Bonjour\n# regia-draft: machine\nbye = Adieu\n",
    )]);
    let c = coverage("fr", &source, &target);
    assert_eq!((c.messages, c.translated, c.untranslated), (2, 1, 1));
    assert_eq!(c.placeholders, 0, "a draft is not a gather placeholder");
}

#[test]
fn an_export_offers_a_draft_entry_as_untranslated() {
    let out = export_po(&ExportInput {
        project: "demo 1.0".into(),
        source: "en".into(),
        locale: "fr".into(),
        source_files: files(&[("en/main.ftl", "hello = Hello\nbye = Bye\n")]),
        target_files: files(&[(
            "fr/main.ftl",
            "hello = Bonjour\n# regia-draft: machine\nbye = Adieu\n",
        )]),
        filter: ExportFilter::Untranslated,
        ..ExportInput::default()
    });
    let entries: Vec<(&str, &str)> = out
        .file
        .entries
        .iter()
        .map(|e| (e.ctxt.as_str(), e.msgstr.as_str()))
        .collect();
    assert_eq!(entries, [("bye", "")]);
}

#[test]
fn the_draft_marker_is_not_translator_context() {
    let blocks = ftl_blocks("# Farewell on the exit screen\n# regia-draft: machine\nbye = Adieu\n");
    assert_eq!(blocks[0].context, ["Farewell on the exit screen"]);
}
