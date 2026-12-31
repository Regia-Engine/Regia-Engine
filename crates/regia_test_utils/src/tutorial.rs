// SPDX-License-Identifier: MPL-2.0
//! The book's tutorial pages for the doc tests that run them (ADR-9810). The step language is
//! `regia_agent::tutorial`.

/// Reads `book/tutorials/<page>` of the workspace at run time (an edit to the page needs no
/// rebuild of the test).
///
/// # Errors
///
/// The page cannot be read.
pub fn read_page(page: &str) -> Result<String, String> {
    let path = crate::book::workspace_root().join("book/tutorials").join(page);
    std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
}
