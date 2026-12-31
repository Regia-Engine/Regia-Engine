// SPDX-License-Identifier: MPL-2.0
//! `.tune.ron` v1 (ADR-16389): parse, then write the canonical text.

use regia_tune::canonical_from_text;

use super::{FuzzInput, FuzzTarget};

fn fixture() -> String {
    "(\n    format: \"regia-tune\",\n    version: 1,\n    dials: [\n        (id: \"a.b\", value: 1.5),\n    ],\n    presets: [\n        (\n            name: \"arcade\",\n            kind: \"game\",\n            note: \"snappier\",\n            values: [\n                (id: \"a.b\", value: 2),\n            ],\n        ),\n    ],\n)\n"
        .to_string()
}

fn load(text: &str) -> Result<String, String> {
    canonical_from_text(text).map_err(|err| err.to_string())
}

#[doc(hidden)]
pub fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "tune_parse",
        format: Some("tune"),
        format_version: 1,
        round_trip: true,
        input: FuzzInput::Text { fixture, load },
    }]
}
