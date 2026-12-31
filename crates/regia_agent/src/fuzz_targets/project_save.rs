// SPDX-License-Identifier: MPL-2.0
//! Guarded project manifest, lock and recovery readers.

use super::FuzzTarget;
use super::formats::{pretty, text};
use regia_core::project_save_format::{Holder, Manifest, Pending, VERSION};

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        text(
            "project-lock",
            Some("project-lock"),
            VERSION,
            true,
            || include_str!("../../tests/fixtures/format-corpus/project-lock/v1.ron").into(),
            |input| pretty(&Holder::parse(input.as_bytes())?),
        ),
        text(
            "project-save",
            Some("project-save"),
            VERSION,
            true,
            || include_str!("../../tests/fixtures/format-corpus/project-save/v1.ron").into(),
            |input| pretty(&Manifest::parse(input.as_bytes())?),
        ),
        text(
            "project-undo",
            Some("project-undo"),
            VERSION,
            true,
            || include_str!("../../tests/fixtures/format-corpus/project-undo/v1.ron").into(),
            |input| pretty(&Pending::parse(input.as_bytes())?),
        ),
    ]
}
