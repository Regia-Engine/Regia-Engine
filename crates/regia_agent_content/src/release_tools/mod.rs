// SPDX-License-Identifier: MPL-2.0
//! Offline release diagnostics: crash grouping, still comparison and player-binary literal
//! checks (ADR-11298). Inputs and outputs stay local.

mod crashes;
mod pixels;
pub use crashes::crash_bundles;
#[doc(hidden)]
pub use crashes::with_markers;
pub use pixels::{VIEWS, compare_stills};

use serde_json::{Value, json};

/// Check raw player bytes and verify each forbidden literal is live in dev bytes.
/// Rules are literal UTF-8 substrings, including across merged binary string literals.
/// The result contains rule indices only, never binary snippets or rule contents.
///
/// # Errors
/// `player_rules_invalid` for empty/duplicate rules or more than 4096 rules.
#[tracing::instrument(skip_all)]
pub fn player_bytes(player: &[u8], dev: &[u8], rules: &[String]) -> Result<Value, &'static str> {
    let unique: std::collections::BTreeSet<_> = rules.iter().collect();
    if rules.is_empty()
        || rules.len() > 4096
        || rules.iter().any(String::is_empty)
        || unique.len() != rules.len()
    {
        return Err("player_rules_invalid");
    }
    let has = |bytes: &[u8], rule: &str| bytes.windows(rule.len()).any(|w| w == rule.as_bytes());
    let hits: Vec<_> = rules
        .iter()
        .enumerate()
        .filter_map(|(i, r)| has(player, r).then_some(i))
        .collect();
    let dead: Vec<_> = rules
        .iter()
        .enumerate()
        .filter_map(|(i, r)| (!has(dev, r)).then_some(i))
        .collect();
    Ok(
        json!({"ok":hits.is_empty() && dead.is_empty(), "forbidden_hits":hits, "dead_rules":dead, "rules":rules.len(), "matching":"literal"}),
    )
}

#[cfg(test)]
mod tests;
