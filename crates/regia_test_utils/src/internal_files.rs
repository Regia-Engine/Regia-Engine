// SPDX-License-Identifier: MPL-2.0
//! Repository files the public export leaves out (ADR-11157).
//!
//! `cargo xtask public-export` drops internal records (per-lane release fragments, the perf log, the
//! release ledgers, most of `docs/evidence/`) and its own manifest `xtask/public-export.toml`. A test
//! that checks the text of such a record reads it with [`internal_text`]: in a public export the
//! record is absent and the test skips that check; in the private repository (which has the manifest)
//! a missing record still fails the test, so moving one cannot switch its check off.

use crate::book::workspace_root;

/// The public export's manifest, relative to the workspace root. Only the private repository has it.
pub const EXPORT_MANIFEST: &str = "xtask/public-export.toml";

/// Whether this tree is a public export: it has no [`EXPORT_MANIFEST`].
pub fn is_public_export() -> bool {
    !workspace_root().join(EXPORT_MANIFEST).exists()
}

/// The text of `rel` (relative to the workspace root), or `None` when this tree is a public export
/// without the file: the caller skips the check that needs it.
///
/// # Panics
///
/// When the file cannot be read in a tree that is not a public export (the private repository).
pub fn internal_text(rel: &str) -> Option<String> {
    let path = workspace_root().join(rel);
    match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && is_public_export() => {
            eprintln!("skipped: {rel} is not in this tree (a public export)");
            None
        }
        Err(err) => panic!("read {}: {err}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shipped_file_reads() {
        let text = internal_text("Cargo.toml").expect("the workspace manifest ships everywhere");
        assert!(text.contains("[workspace]"));
    }

    #[test]
    fn a_missing_record_fails_unless_this_is_a_public_export() {
        let read = std::panic::catch_unwind(|| internal_text("docs/no-such-internal-record.md"));
        if is_public_export() {
            assert!(matches!(read, Ok(None)), "a public export skips");
        } else {
            assert!(read.is_err(), "the private repository must have its records");
        }
    }
}
