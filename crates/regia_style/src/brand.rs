// SPDX-License-Identifier: MPL-2.0
//! The brand token file (`assets/themes/regia-brand.tokens.ron`), compiled in. Its modes are
//! `dark` (the default), `amoled`, `light` and `high-contrast`; the contrast gate checks each one.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use crate::design_tokens::{DESIGN_TOKENS_FORMAT_VERSION, DesignTokenFile};

/// Source of the brand token file (`crates/regia_style/assets/themes/regia-brand.tokens.ron`).
pub const BUILTIN_BRAND_TOKENS_RON: &str = include_str!("../assets/themes/regia-brand.tokens.ron");

/// Name of the brand token theme.
pub const BRAND_THEME_NAME: &str = "regia-brand";

/// The parsed brand token file. Parsed on first use, then shared.
#[must_use]
pub fn builtin_brand_tokens() -> &'static DesignTokenFile {
    static BRAND: OnceLock<DesignTokenFile> = OnceLock::new();
    BRAND.get_or_init(|| {
        DesignTokenFile::from_ron_str(BUILTIN_BRAND_TOKENS_RON).unwrap_or_else(|e| {
            tracing::error!("built-in regia-brand.tokens.ron failed to parse: {e}");
            DesignTokenFile {
                format_version: DESIGN_TOKENS_FORMAT_VERSION,
                name: BRAND_THEME_NAME.to_owned(),
                default_mode: "dark".to_owned(),
                primitives: BTreeMap::new(),
                semantic: BTreeMap::new(),
                modes: BTreeMap::new(),
                contrast_pairs: Vec::new(),
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design_tokens::ContrastLevel;
    use crate::metrics::ThemeMetrics;

    #[test]
    fn every_brand_mode_resolves_and_passes_the_contrast_gate() {
        let brand = builtin_brand_tokens();
        assert_eq!(brand.name, BRAND_THEME_NAME);
        assert_eq!(brand.mode_names(), ["amoled", "dark", "high-contrast", "light"]);
        let report = brand
            .contrast_report(None, ContrastLevel::Aa)
            .expect("contrast report");
        assert!(
            report.passed,
            "failures: {:?}",
            report.failures().collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_brand_file_and_the_default_metrics_agree() {
        // The fallback differs from the brand in every key it could hide.
        let zero = {
            let mut m = ThemeMetrics::egui_stock();
            m.type_body = 1.0;
            m.item_spacing_y = 1.0;
            m
        };
        let resolved = builtin_brand_tokens()
            .resolve_mode(Some("dark"))
            .expect("dark resolves");
        assert_eq!(
            ThemeMetrics::from_resolved(&resolved, zero),
            ThemeMetrics::brand_default()
        );
    }
}
