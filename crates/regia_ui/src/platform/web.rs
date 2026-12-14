// SPDX-License-Identifier: MPL-2.0
//! Browser fallback names from the already bundled font set; no system-font enumeration.

pub(super) const COMMON: &[&str] = &["Noto Color Emoji"];
pub(super) const HANGUL: &[&str] = &["Noto Sans KR"];
pub(super) const ARABIC: &[&str] = &["Noto Naskh Arabic"];

pub(super) mod han {
    pub(crate) const SIMPLIFIED: &[&str] = &["Noto Sans SC"];
    pub(crate) const JAPANESE: &[&str] = SIMPLIFIED;
    pub(crate) const KOREAN: &[&str] = SIMPLIFIED;
    pub(crate) const TRADITIONAL: &[&str] = SIMPLIFIED;
    pub(crate) const HONG_KONG: &[&str] = SIMPLIFIED;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_fallbacks_use_bundled_faces_without_native_system_names() {
        assert_eq!(COMMON, ["Noto Color Emoji"]);
        assert_eq!(HANGUL, ["Noto Sans KR"]);
        assert_eq!(ARABIC, ["Noto Naskh Arabic"]);
        for families in [
            han::SIMPLIFIED,
            han::JAPANESE,
            han::KOREAN,
            han::TRADITIONAL,
            han::HONG_KONG,
        ] {
            assert_eq!(families, ["Noto Sans SC"]);
        }
    }
}
