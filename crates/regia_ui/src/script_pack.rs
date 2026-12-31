// SPDX-License-Identifier: MPL-2.0
//! Optional CJK and Indic script font pack (`font-packs/script-coverage/`, ADR-15348).
//!
//! Upstream SIL Open Font License 1.1 fonts (Noto Sans CJK JP/SC/TC/KR and Noto Sans
//! Devanagari/Bengali/Tamil/Telugu/Kannada/Malayalam/Gujarati/Gurmukhi) ship outside
//! the base engine binary so base downloads stay compact. The editor installs the pack
//! on demand into the user's data directory, and `regia package` pulls only the fonts
//! (and OFL notices) required by a project's shipping locales into
//! `assets/fonts/script-pack/`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use unicode_script::Script;

use crate::loc_glyphs::FontCoverage;
use crate::localization::Localization;
use crate::text::{Text, TextSystem};

/// Identifier of the optional CJK and Indic script font pack.
pub const SCRIPT_PACK_ID: &str = "script-coverage";

/// Manifest filename inside a script font pack directory.
pub const SCRIPT_PACK_MANIFEST_FILE: &str = "pack.ron";

/// Environment variable that overrides the installed script font pack directory.
pub const SCRIPT_PACK_DIR_ENV: &str = "REGIA_SCRIPT_FONT_PACK_DIR";

/// Subdirectory under a packaged game's `assets/` folder that holds exported script pack fonts.
pub const EXPORTED_SCRIPT_PACK_SUBDIR: &str = "fonts/script-pack";

/// Supported `format_version` of `pack.ron`.
pub const SCRIPT_PACK_FORMAT_VERSION: u32 = 1;

/// Maximum number of missing code points returned in a [`LocaleFontCoverage`] report.
const MAX_MISSING_CODEPOINTS: usize = 32;

/// Counter for unique temporary filenames during atomic writes.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors returned by optional script font pack operations.
#[derive(Debug, thiserror::Error)]
pub enum ScriptPackError {
    /// Reading or writing a pack file failed.
    #[error("script font pack I/O error at {path}: {source}")]
    Io {
        /// File or directory path involved.
        path: String,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// Parsing `pack.ron` failed.
    #[error("script font pack manifest parse error: {0}")]
    ManifestParse(String),
    /// Manifest declares an unsupported `format_version`.
    #[error("script font pack manifest version {found} is unsupported (expected {expected})")]
    UnsupportedVersion {
        /// Version present in the file.
        found: u32,
        /// Version supported by this engine build.
        expected: u32,
    },
    /// A path in the manifest attempted directory traversal or was empty.
    #[error("script font pack manifest contains an invalid file path: {0}")]
    InvalidPath(String),
    /// A font file listed in the manifest is missing or unreadable.
    #[error("script font pack file missing: {0}")]
    MissingFile(String),
    /// A font file listed in the manifest did not parse as a valid OpenType/TrueType font.
    #[error("script font pack font is invalid: {0}")]
    InvalidFont(String),
    /// Manifest serialization failed.
    #[error("script font pack manifest encode error: {0}")]
    ManifestEncode(String),
}

impl ScriptPackError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            source,
        }
    }
}

/// One font face listed in a script font pack manifest (`pack.ron`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptFontEntry {
    /// Stable entry id (e.g. `"cjk-jp"`, `"indic-bengali"`).
    pub id: String,
    /// Relative filename inside the pack directory (no path separators).
    pub file: String,
    /// OpenType family name registered in the font's `name` table.
    pub family: String,
    /// Unicode script names covered by this font (e.g. `["Bengali"]`).
    pub scripts: Vec<String>,
    /// BCP 47 locale prefixes routed to this font (e.g. `["bn", "as"]`).
    pub locales: Vec<String>,
    /// Expected file size in bytes.
    pub bytes: u64,
    /// Expected lowercase hex SHA-256 digest of the file.
    pub sha256: String,
    /// OFL license file beside the font inside the pack.
    pub license_file: String,
    /// Upstream release URL and version string.
    pub upstream_source: String,
}

/// Manifest (`pack.ron`) describing an optional script font pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptPackManifest {
    /// Always [`SCRIPT_PACK_FORMAT_VERSION`].
    pub format_version: u32,
    /// Pack identifier (`"script-coverage"`).
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Pack semantic version.
    pub version: String,
    /// SPDX license identifier (`"OFL-1.1"`).
    pub license: String,
    /// License and notice filenames shipped in the pack directory.
    pub license_files: Vec<String>,
    /// Fonts contained in the pack.
    pub fonts: Vec<ScriptFontEntry>,
}

/// Installation inspection summary for a script font pack directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPackStatus {
    /// Pack identifier (`"script-coverage"`).
    pub pack_id: String,
    /// `true` when `pack.ron`, all listed fonts, and all license files are present.
    pub installed: bool,
    /// Directory that was inspected.
    pub install_dir: Option<PathBuf>,
    /// Pack version from `pack.ron`, when present.
    pub version: Option<String>,
    /// Family names of fonts present in the directory.
    pub installed_fonts: Vec<String>,
    /// Filenames listed in `pack.ron` that were missing on disk.
    pub missing_files: Vec<String>,
    /// Clear human-readable status message when the pack is missing or incomplete.
    pub message: Option<String>,
}

/// Result of installing a script font pack from a source directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPackInstallReport {
    /// Pack identifier.
    pub pack_id: String,
    /// Destination directory where the pack was installed.
    pub install_dir: PathBuf,
    /// Installed pack version.
    pub version: String,
    /// Filenames installed (fonts, notices, licenses, `pack.ron`).
    pub installed_files: Vec<String>,
    /// Total bytes written across all installed files.
    pub total_bytes: u64,
}

/// Result of staging only the script pack fonts required by a project's locales for export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptPackExportReport {
    /// Normalized locales inspected for the export.
    pub locales_inspected: Vec<String>,
    /// Font family names required by those locales.
    pub required_fonts: Vec<String>,
    /// Filenames copied into `<dest>/fonts/script-pack/`.
    pub staged_files: Vec<String>,
    /// Required font family names that could not be staged because the pack was missing.
    pub missing_fonts: Vec<String>,
    /// Clear actionable message when required pack fonts could not be staged.
    pub missing_message: Option<String>,
}

/// Coverage report for one locale returned by [`evaluate_locale_coverage`] and `text.font_coverage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocaleFontCoverage {
    /// Requested BCP 47 locale tag.
    pub locale: String,
    /// Unicode script names associated with `locale`.
    pub scripts: Vec<String>,
    /// Ordered per-script font fallback chain active for `locale`.
    pub fallback_chain: Vec<String>,
    /// Optional pack id (`"script-coverage"`).
    pub pack_id: String,
    /// Whether `locale` needs fonts from the optional script pack for full coverage.
    pub pack_required: bool,
    /// Whether every required optional pack font for `locale` is loaded in `TextSystem`.
    pub pack_installed: bool,
    /// Optional pack font family names required by `locale`.
    pub required_pack_fonts: Vec<String>,
    /// Optional pack font family names currently loaded in `TextSystem`.
    pub loaded_pack_fonts: Vec<String>,
    /// Required optional pack font family names that are not loaded.
    pub missing_pack_fonts: Vec<String>,
    /// String that was shaped to verify coverage.
    pub probe_text: String,
    /// `true` when the probe text shaped with zero `.notdef` glyphs and at least one glyph.
    pub covered: bool,
    /// Total shaped glyphs produced for `probe_text`.
    pub glyph_count: usize,
    /// Number of `.notdef` (tofu) glyphs produced for `probe_text`.
    pub missing_glyphs: usize,
    /// Distinct uncovered code points as `"U+XXXX"` strings (capped at 32).
    pub missing_codepoints: Vec<String>,
    /// Font family names chosen by the shaper, in first-use order.
    pub fonts_used: Vec<String>,
    /// For Indic locales, whether complex shaping reduced conjunct code points into fewer glyphs.
    pub indic_conjunct_shaped: Option<bool>,
    /// Clear actionable message when the optional script pack is missing for `locale`.
    pub message: Option<String>,
}

/// Metadata describing one logical script font slot in the optional pack.
#[derive(Debug, Clone, Copy)]
struct PackSlot {
    id: &'static str,
    family: &'static str,
    indic: bool,
    probe: &'static str,
}

const PACK_SLOTS: &[PackSlot] = &[
    PackSlot {
        id: "cjk-jp",
        family: "Noto Sans CJK JP",
        indic: false,
        probe: "日本語の設定画面を開いて鬱陶しい鍵を確認する",
    },
    PackSlot {
        id: "cjk-sc",
        family: "Noto Sans CJK SC",
        indic: false,
        probe: "简体中文设置界面与渲染测试",
    },
    PackSlot {
        id: "cjk-tc",
        family: "Noto Sans CJK TC",
        indic: false,
        probe: "繁體中文設定畫面與儲存檔案",
    },
    PackSlot {
        id: "cjk-kr",
        family: "Noto Sans CJK KR",
        indic: false,
        probe: "한국어 설정 화면과 韓國語 텍스트",
    },
    PackSlot {
        id: "indic-devanagari",
        family: "Noto Sans Devanagari",
        indic: true,
        probe: "नमस्ते दुनिया — क्षत्रिय ज्ञान स्त्री",
    },
    PackSlot {
        id: "indic-bengali",
        family: "Noto Sans Bengali",
        indic: true,
        probe: "বাংলা স্বাগতম — যুক্তাক্ষর ক্ষ বিজ্ঞান",
    },
    PackSlot {
        id: "indic-tamil",
        family: "Noto Sans Tamil",
        indic: true,
        probe: "தமிழ் வணக்கம் — க்ஷ ஸ்ரீ கூட்டம்",
    },
    PackSlot {
        id: "indic-telugu",
        family: "Noto Sans Telugu",
        indic: true,
        probe: "తెలుగు స్వాగతం — అక్షరాలు క్ష",
    },
    PackSlot {
        id: "indic-kannada",
        family: "Noto Sans Kannada",
        indic: true,
        probe: "ಕನ್ನಡ ಸ್ವಾಗತ — ಅಕ್ಷರಗಳು ಕ್ಷ",
    },
    PackSlot {
        id: "indic-malayalam",
        family: "Noto Sans Malayalam",
        indic: true,
        probe: "മലയാളം സ്വാഗതം — അക്ഷരങ്ങൾ ക്ഷ",
    },
    PackSlot {
        id: "indic-gujarati",
        family: "Noto Sans Gujarati",
        indic: true,
        probe: "ગુજરાતી સ્વાગત — અક્ષરો ક્ષ",
    },
    PackSlot {
        id: "indic-gurmukhi",
        family: "Noto Sans Gurmukhi",
        indic: true,
        probe: "ਪੰਜਾਬੀ ਸਵਾਗਤ — ਅੱਖਰ ਪ੍ਰ",
    },
];

fn slot_by_id(id: &str) -> Option<&'static PackSlot> {
    PACK_SLOTS.iter().find(|s| s.id == id)
}

/// Normalizes a BCP 47 or POSIX locale tag into lowercase `-`-separated subtags.
#[must_use]
pub fn normalize_locale(locale: &str) -> String {
    let trimmed = locale.trim();
    let base = trimmed.split(['.', '@']).next().unwrap_or(trimmed);
    base.to_ascii_lowercase().replace('_', "-")
}

/// Returns the optional script pack font entry ids required for `locale`.
///
/// Latin, Cyrillic, Greek, Arabic, Hebrew, and Thai locales return an empty list because
/// the base embedded font set covers them.
#[must_use]
pub fn required_font_ids_for_locale(locale: &str) -> Vec<&'static str> {
    let norm = normalize_locale(locale);
    let mut parts = norm.split('-');
    let lang = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    match lang {
        "ja" => vec!["cjk-jp"],
        "zh" => {
            if rest.iter().any(|sub| matches!(*sub, "hant" | "tw" | "hk" | "mo")) {
                vec!["cjk-tc"]
            } else {
                vec!["cjk-sc"]
            }
        }
        "ko" => vec!["cjk-kr"],
        "hi" | "mr" | "ne" | "sa" | "kok" | "mai" | "bho" => vec!["indic-devanagari"],
        "bn" | "as" => vec!["indic-bengali"],
        "ta" => vec!["indic-tamil"],
        "te" => vec!["indic-telugu"],
        "kn" => vec!["indic-kannada"],
        "ml" => vec!["indic-malayalam"],
        "gu" => vec!["indic-gujarati"],
        "pa" => vec!["indic-gurmukhi"],
        _ => Vec::new(),
    }
}

/// Returns the deduplicated, sorted list of optional pack font entry ids needed across `locales`.
#[must_use]
pub fn required_font_ids_for_locales(locales: &[String]) -> Vec<&'static str> {
    let mut ids: BTreeSet<&'static str> = BTreeSet::new();
    for locale in locales {
        for id in required_font_ids_for_locale(locale) {
            ids.insert(id);
        }
    }
    ids.into_iter().collect()
}

/// Returns the optional pack font family names required for `locale`.
#[must_use]
pub fn required_families_for_locale(locale: &str) -> Vec<&'static str> {
    required_font_ids_for_locale(locale)
        .into_iter()
        .filter_map(slot_by_id)
        .map(|s| s.family)
        .collect()
}

/// Returns the Unicode scripts associated with `locale` for fallback and coverage reporting.
#[must_use]
pub fn scripts_for_locale(locale: &str) -> Vec<(Script, &'static str)> {
    let norm = normalize_locale(locale);
    let lang = norm.split('-').next().unwrap_or("");
    match lang {
        "ja" => vec![
            (Script::Han, "Han"),
            (Script::Hiragana, "Hiragana"),
            (Script::Katakana, "Katakana"),
        ],
        "zh" => {
            if norm.contains("-hant") || norm.contains("-tw") || norm.contains("-hk") {
                vec![(Script::Han, "Han"), (Script::Bopomofo, "Bopomofo")]
            } else {
                vec![(Script::Han, "Han")]
            }
        }
        "ko" => vec![(Script::Hangul, "Hangul"), (Script::Han, "Han")],
        "hi" | "mr" | "ne" | "sa" | "kok" | "mai" | "bho" => {
            vec![(Script::Devanagari, "Devanagari")]
        }
        "bn" | "as" => vec![(Script::Bengali, "Bengali")],
        "ta" => vec![(Script::Tamil, "Tamil")],
        "te" => vec![(Script::Telugu, "Telugu")],
        "kn" => vec![(Script::Kannada, "Kannada")],
        "ml" => vec![(Script::Malayalam, "Malayalam")],
        "gu" => vec![(Script::Gujarati, "Gujarati")],
        "pa" => vec![(Script::Gurmukhi, "Gurmukhi")],
        "ar" | "fa" | "ur" => vec![(Script::Arabic, "Arabic")],
        "he" | "iw" => vec![(Script::Hebrew, "Hebrew")],
        "th" => vec![(Script::Thai, "Thai")],
        "ru" | "uk" | "be" | "bg" | "sr" => vec![(Script::Cyrillic, "Cyrillic")],
        "el" => vec![(Script::Greek, "Greek")],
        _ => vec![(Script::Latin, "Latin")],
    }
}

/// Returns `true` when `locale` uses an Indic script with complex conjunct shaping.
#[must_use]
pub fn is_indic_locale(locale: &str) -> bool {
    required_font_ids_for_locale(locale)
        .into_iter()
        .filter_map(slot_by_id)
        .any(|s| s.indic)
}

/// Returns a deterministic representative probe string for `locale`.
///
/// For Indic locales the probe includes real conjunct clusters; for CJK locales it includes
/// regional ideographs, kana/hangul, and punctuation.
#[must_use]
pub fn locale_probe_text(locale: &str) -> &'static str {
    if let Some(first_id) = required_font_ids_for_locale(locale).first()
        && let Some(slot) = slot_by_id(first_id)
    {
        return slot.probe;
    }
    let norm = normalize_locale(locale);
    let lang = norm.split('-').next().unwrap_or("");
    match lang {
        "ar" => "مرحبا بالعالم — النص العربي",
        "he" | "iw" => "שלום עולם — טקסט בעברית",
        "th" => "สวัสดีชาวโลก — ข้อความภาษาไทย",
        "ru" | "uk" | "be" => "Привет, мир 0123456789",
        "el" => "Ελληνικά αβγδ ΩΣΦ",
        _ => "The quick brown fox 0123456789",
    }
}

/// Builds a clear, actionable message explaining that the optional script font pack is missing.
#[must_use]
pub fn missing_pack_message(locale: &str, missing_fonts: &[String]) -> String {
    let fonts = if missing_fonts.is_empty() {
        "CJK/Indic script fonts".to_owned()
    } else {
        missing_fonts.join(", ")
    };
    format!(
        "Optional script font pack '{SCRIPT_PACK_ID}' is not installed (missing {fonts} for \
         locale '{locale}'). Install it from the Regia Editor (Localization panel -> Script Font \
         Pack) or set {SCRIPT_PACK_DIR_ENV}; exports pull in only the pack fonts required by a \
         project's locales."
    )
}

/// Validates that `name` is a single relative filename with no directory traversal.
fn validate_filename(name: &str) -> Result<(), ScriptPackError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
    {
        return Err(ScriptPackError::InvalidPath(name.to_owned()));
    }
    Ok(())
}

/// Parses a `pack.ron` manifest string and validates its version and filenames.
///
/// # Errors
/// Returns [`ScriptPackError`] when parsing fails, `format_version` is unsupported, or any
/// listed filename contains path separators.
pub fn parse_manifest(ron_str: &str) -> Result<ScriptPackManifest, ScriptPackError> {
    let manifest: ScriptPackManifest =
        ron::from_str(ron_str).map_err(|e| ScriptPackError::ManifestParse(e.to_string()))?;
    if manifest.format_version != SCRIPT_PACK_FORMAT_VERSION {
        return Err(ScriptPackError::UnsupportedVersion {
            found: manifest.format_version,
            expected: SCRIPT_PACK_FORMAT_VERSION,
        });
    }
    for f in &manifest.license_files {
        validate_filename(f)?;
    }
    for entry in &manifest.fonts {
        validate_filename(&entry.file)?;
        validate_filename(&entry.license_file)?;
    }
    Ok(manifest)
}

/// Reads and validates `pack.ron` inside `pack_dir`.
///
/// # Errors
/// Returns [`ScriptPackError`] when `pack.ron` cannot be read or is invalid.
pub fn read_manifest(pack_dir: &Path) -> Result<ScriptPackManifest, ScriptPackError> {
    let path = pack_dir.join(SCRIPT_PACK_MANIFEST_FILE);
    let text = std::fs::read_to_string(&path).map_err(|e| ScriptPackError::io(&path, e))?;
    parse_manifest(&text)
}

/// Default per-user installation directory for the optional script font pack.
///
/// Respects [`SCRIPT_PACK_DIR_ENV`] when set to a non-empty path; otherwise uses the OS user
/// data directory (`$XDG_DATA_HOME` / `~/.local/share` on Linux, `%LOCALAPPDATA%` on Windows,
/// `~/Library/Application Support` on macOS). Returns `None` on targets without a user data
/// directory (such as `wasm32` or Android).
#[must_use]
pub fn default_install_dir() -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os(SCRIPT_PACK_DIR_ENV)
        && !override_dir.is_empty()
    {
        return Some(PathBuf::from(override_dir));
    }
    platform_data_root().map(|root| root.join("regia").join("font-packs").join(SCRIPT_PACK_ID))
}

#[cfg(windows)]
fn platform_data_root() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn platform_data_root() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join("Library").join("Application Support"))
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "android"))))]
fn platform_data_root() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local").join("share"))
}

#[cfg(any(target_os = "android", target_arch = "wasm32"))]
fn platform_data_root() -> Option<PathBuf> {
    None
}

/// Inspects `pack_dir` and returns its installation status without loading font outlines.
#[must_use]
pub fn inspect_pack_dir(pack_dir: &Path) -> ScriptPackStatus {
    let Ok(manifest) = read_manifest(pack_dir) else {
        return ScriptPackStatus {
            pack_id: SCRIPT_PACK_ID.to_owned(),
            installed: false,
            install_dir: Some(pack_dir.to_path_buf()),
            version: None,
            installed_fonts: Vec::new(),
            missing_files: vec![SCRIPT_PACK_MANIFEST_FILE.to_owned()],
            message: Some(format!(
                "Optional script font pack '{SCRIPT_PACK_ID}' is not installed at {}. Install it \
                 from the Regia Editor (Localization panel -> Script Font Pack) or set \
                 {SCRIPT_PACK_DIR_ENV}.",
                pack_dir.display()
            )),
        };
    };
    let mut installed_fonts = Vec::new();
    let mut missing_files = Vec::new();
    for entry in &manifest.fonts {
        let font_path = pack_dir.join(&entry.file);
        if font_path.is_file() {
            installed_fonts.push(entry.family.clone());
        } else {
            missing_files.push(entry.file.clone());
        }
    }
    for lic in &manifest.license_files {
        if !pack_dir.join(lic).is_file() {
            missing_files.push(lic.clone());
        }
    }
    let installed = missing_files.is_empty() && !installed_fonts.is_empty();
    let message = (!installed).then(|| {
        format!(
            "Optional script font pack '{SCRIPT_PACK_ID}' at {} is incomplete (missing: {}). \
             Reinstall it from the Regia Editor (Localization panel -> Script Font Pack).",
            pack_dir.display(),
            missing_files.join(", ")
        )
    });
    ScriptPackStatus {
        pack_id: manifest.id,
        installed,
        install_dir: Some(pack_dir.to_path_buf()),
        version: Some(manifest.version),
        installed_fonts,
        missing_files,
        message,
    }
}

/// Atomically writes `bytes` to `dest` via a unique sibling temporary file and rename.
fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), ScriptPackError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| ScriptPackError::io(parent, e))?;
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("packfile");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, bytes) {
        // A full disk leaves a partial file behind.
        let _ = std::fs::remove_file(&tmp);
        return Err(ScriptPackError::io(&tmp, err));
    }
    if let Err(err) = regia_core::atomic_file::rename_replace(
        &regia_core::atomic_file::HostFileOps,
        &tmp,
        dest,
        regia_core::atomic_file::ReadOnlyTarget::Refuse,
    ) {
        let _ = std::fs::remove_file(&tmp);
        return Err(ScriptPackError::io(dest, err));
    }
    Ok(())
}

/// Installs the optional script font pack from `source_dir` into `install_dir`.
///
/// Validates `pack.ron`, verifies every font file parses as a valid OpenType/TrueType font,
/// and copies all font files, OFL license texts, notices, and the manifest atomically.
///
/// # Errors
/// Returns [`ScriptPackError`] if `source_dir` is missing files, contains an invalid font,
/// or writing to `install_dir` fails.
pub fn install_pack(
    source_dir: &Path,
    install_dir: &Path,
) -> Result<ScriptPackInstallReport, ScriptPackError> {
    let manifest = read_manifest(source_dir)?;
    std::fs::create_dir_all(install_dir).map_err(|e| ScriptPackError::io(install_dir, e))?;

    let mut installed_files = Vec::new();
    let mut total_bytes = 0u64;

    for entry in &manifest.fonts {
        let src = source_dir.join(&entry.file);
        if !src.is_file() {
            return Err(ScriptPackError::MissingFile(entry.file.clone()));
        }
        let bytes = std::fs::read(&src).map_err(|e| ScriptPackError::io(&src, e))?;
        if FontCoverage::from_font_data(&entry.file, &bytes).is_none() {
            return Err(ScriptPackError::InvalidFont(entry.file.clone()));
        }
        write_atomic(&install_dir.join(&entry.file), &bytes)?;
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        installed_files.push(entry.file.clone());
    }

    for lic in &manifest.license_files {
        let src = source_dir.join(lic);
        if !src.is_file() {
            return Err(ScriptPackError::MissingFile(lic.clone()));
        }
        let bytes = std::fs::read(&src).map_err(|e| ScriptPackError::io(&src, e))?;
        write_atomic(&install_dir.join(lic), &bytes)?;
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        installed_files.push(lic.clone());
    }

    let manifest_src = source_dir.join(SCRIPT_PACK_MANIFEST_FILE);
    let manifest_bytes = std::fs::read(&manifest_src).map_err(|e| ScriptPackError::io(&manifest_src, e))?;
    write_atomic(&install_dir.join(SCRIPT_PACK_MANIFEST_FILE), &manifest_bytes)?;
    total_bytes = total_bytes.saturating_add(manifest_bytes.len() as u64);
    installed_files.push(SCRIPT_PACK_MANIFEST_FILE.to_owned());

    Ok(ScriptPackInstallReport {
        pack_id: manifest.id,
        install_dir: install_dir.to_path_buf(),
        version: manifest.version,
        installed_files,
        total_bytes,
    })
}

/// Removes an installed script font pack directory. Returns `true` if a directory was removed.
///
/// # Errors
/// Returns [`ScriptPackError`] if removing the directory fails.
pub fn uninstall_pack(install_dir: &Path) -> Result<bool, ScriptPackError> {
    if !install_dir.exists() {
        return Ok(false);
    }
    std::fs::remove_dir_all(install_dir).map_err(|e| ScriptPackError::io(install_dir, e))?;
    Ok(true)
}

/// Stages ONLY the optional script pack font files (plus their OFL notices and a trimmed
/// `pack.ron`) required by `locales` into `<dest_assets_dir>/fonts/script-pack/`.
///
/// When `locales` require no optional pack fonts (for example Latin-only projects), nothing
/// is created under `dest_assets_dir`. When required fonts are needed but `pack_dir` is `None`
/// or incomplete, the report lists `missing_fonts` and a clear `missing_message` without
/// panicking.
///
/// # Errors
/// Returns [`ScriptPackError`] on file I/O or manifest encoding errors while staging files.
pub fn stage_pack_for_locales(
    pack_dir: Option<&Path>,
    dest_assets_dir: &Path,
    locales: &[String],
) -> Result<ScriptPackExportReport, ScriptPackError> {
    let required_ids = required_font_ids_for_locales(locales);
    let required_fonts: Vec<String> = required_ids
        .iter()
        .filter_map(|id| slot_by_id(id).map(|s| s.family.to_owned()))
        .collect();

    let locales_inspected: Vec<String> = locales.iter().map(|l| normalize_locale(l)).collect();
    if required_ids.is_empty() {
        return Ok(ScriptPackExportReport {
            locales_inspected,
            required_fonts,
            staged_files: Vec::new(),
            missing_fonts: Vec::new(),
            missing_message: None,
        });
    }

    let Some(pack_dir) = pack_dir else {
        let locale_summary = locales_inspected.join(", ");
        let msg = missing_pack_message(&locale_summary, &required_fonts);
        return Ok(ScriptPackExportReport {
            locales_inspected,
            required_fonts: required_fonts.clone(),
            staged_files: Vec::new(),
            missing_fonts: required_fonts,
            missing_message: Some(msg),
        });
    };

    let Ok(manifest) = read_manifest(pack_dir) else {
        let locale_summary = locales_inspected.join(", ");
        let msg = missing_pack_message(&locale_summary, &required_fonts);
        return Ok(ScriptPackExportReport {
            locales_inspected,
            required_fonts: required_fonts.clone(),
            staged_files: Vec::new(),
            missing_fonts: required_fonts,
            missing_message: Some(msg),
        });
    };

    let out_dir = dest_assets_dir.join(EXPORTED_SCRIPT_PACK_SUBDIR);
    let mut staged_entries = Vec::new();
    let mut staged_files = Vec::new();
    let mut missing_fonts = Vec::new();
    let mut needed_licenses: BTreeSet<String> = BTreeSet::new();

    for req_id in &required_ids {
        let Some(entry) = manifest.fonts.iter().find(|f| f.id == *req_id) else {
            if let Some(slot) = slot_by_id(req_id) {
                missing_fonts.push(slot.family.to_owned());
            }
            continue;
        };
        let src = pack_dir.join(&entry.file);
        if !src.is_file() {
            missing_fonts.push(entry.family.clone());
            continue;
        }
        let bytes = std::fs::read(&src).map_err(|e| ScriptPackError::io(&src, e))?;
        write_atomic(&out_dir.join(&entry.file), &bytes)?;
        staged_files.push(entry.file.clone());
        needed_licenses.insert(entry.license_file.clone());
        staged_entries.push(entry.clone());
    }

    if !staged_entries.is_empty() {
        for general_lic in ["LICENSE-OFL-1.1.txt", "NOTICES.md"] {
            if manifest.license_files.iter().any(|l| l == general_lic) {
                needed_licenses.insert(general_lic.to_owned());
            }
        }
        let mut staged_licenses = Vec::new();
        for lic in &needed_licenses {
            let src = pack_dir.join(lic);
            if src.is_file() {
                let bytes = std::fs::read(&src).map_err(|e| ScriptPackError::io(&src, e))?;
                write_atomic(&out_dir.join(lic), &bytes)?;
                staged_files.push(lic.clone());
                staged_licenses.push(lic.clone());
            }
        }
        let trimmed = ScriptPackManifest {
            format_version: manifest.format_version,
            id: manifest.id,
            name: manifest.name,
            version: manifest.version,
            license: manifest.license,
            license_files: staged_licenses,
            fonts: staged_entries,
        };
        let ron_text = ron::ser::to_string_pretty(&trimmed, regia_core::ron_pretty())
            .map_err(|e| ScriptPackError::ManifestEncode(e.to_string()))?;
        write_atomic(&out_dir.join(SCRIPT_PACK_MANIFEST_FILE), ron_text.as_bytes())?;
        staged_files.push(SCRIPT_PACK_MANIFEST_FILE.to_owned());
    }

    let missing_message = (!missing_fonts.is_empty()).then(|| {
        let locale_summary = locales_inspected.join(", ");
        missing_pack_message(&locale_summary, &missing_fonts)
    });

    Ok(ScriptPackExportReport {
        locales_inspected,
        required_fonts,
        staged_files,
        missing_fonts,
        missing_message,
    })
}

/// Loads all valid fonts from `pack_dir` into `text` and returns the loaded family names.
///
/// # Errors
/// Returns [`ScriptPackError`] when `pack.ron` cannot be read or a listed font is invalid.
pub fn load_pack_into_text_system(
    text: &mut TextSystem,
    pack_dir: &Path,
) -> Result<Vec<String>, ScriptPackError> {
    let manifest = read_manifest(pack_dir)?;
    let mut loaded = Vec::new();
    for entry in &manifest.fonts {
        let path = pack_dir.join(&entry.file);
        if !path.is_file() {
            continue;
        }
        let bytes = std::fs::read(&path).map_err(|e| ScriptPackError::io(&path, e))?;
        if FontCoverage::from_font_data(&entry.file, &bytes).is_none() {
            return Err(ScriptPackError::InvalidFont(entry.file.clone()));
        }
        text.load_script_pack_font(&entry.family, Arc::from(bytes));
        loaded.push(entry.family.clone());
    }
    Ok(loaded)
}

/// Loads an exported subset script pack from `<assets_dir>/fonts/script-pack/` into `text`
/// when present. Returns an empty list if no exported script pack exists in `assets_dir`.
///
/// # Errors
/// Returns [`ScriptPackError`] if `pack.ron` exists in the exported directory but is corrupt.
pub fn load_exported_pack_into_text_system(
    text: &mut TextSystem,
    assets_dir: &Path,
) -> Result<Vec<String>, ScriptPackError> {
    let dir = assets_dir.join(EXPORTED_SCRIPT_PACK_SUBDIR);
    if !dir.join(SCRIPT_PACK_MANIFEST_FILE).is_file() {
        return Ok(Vec::new());
    }
    load_pack_into_text_system(text, &dir)
}

/// Startup system: loads any exported script font pack present in the runtime VFS
/// (`assets://fonts/script-pack/pack.ron`), or falls back to the user-installed pack directory
/// on desktop hosts. Silently no-ops when no pack is present.
pub fn load_startup_script_pack(world: &mut regia_app::prelude::World) {
    let mut loaded_from_vfs: Vec<(String, Arc<[u8]>)> = Vec::new();
    if let Some(vfs) = world.get_resource::<regia_platform::Vfs>()
        && let Ok(manifest_path) = regia_platform::VfsPath::parse(&format!(
            "assets://{EXPORTED_SCRIPT_PACK_SUBDIR}/{SCRIPT_PACK_MANIFEST_FILE}"
        ))
        && let Ok(bytes) = vfs.read_sync(&manifest_path)
    {
        match parse_manifest(&String::from_utf8_lossy(&bytes)) {
            Ok(manifest) => {
                for entry in &manifest.fonts {
                    let Ok(font_path) = regia_platform::VfsPath::parse(&format!(
                        "assets://{EXPORTED_SCRIPT_PACK_SUBDIR}/{}",
                        entry.file
                    )) else {
                        continue;
                    };
                    if let Ok(font_bytes) = vfs.read_sync(&font_path)
                        && FontCoverage::from_font_data(&entry.file, &font_bytes).is_some()
                    {
                        loaded_from_vfs.push((entry.family.clone(), font_bytes));
                    }
                }
            }
            Err(err) => {
                tracing::warn!(target: "regia_ui", "exported script font pack manifest invalid: {err}");
            }
        }
    }

    if !loaded_from_vfs.is_empty() {
        if let Some(mut text) = world.get_resource_mut::<TextSystem>() {
            for (family, bytes) in loaded_from_vfs {
                text.load_script_pack_font(&family, bytes);
            }
        }
        return;
    }

    if let Some(install_dir) = default_install_dir()
        && install_dir.join(SCRIPT_PACK_MANIFEST_FILE).is_file()
        && let Some(mut text) = world.get_resource_mut::<TextSystem>()
        && let Err(err) = load_pack_into_text_system(&mut text, &install_dir)
    {
        tracing::warn!(
            target: "regia_ui",
            path = %install_dir.display(),
            "installed script font pack could not be loaded: {err}"
        );
    }
}

/// Reads the font files of an installed pack directory as `(family_name, bytes)` pairs,
/// ordered with `locale`'s preferred regional fonts first (for egui/editor fallback chains).
///
/// # Errors
/// Returns [`ScriptPackError`] if `pack.ron` cannot be read or a font file cannot be read.
pub fn read_pack_fonts_for_locale(
    pack_dir: &Path,
    locale: &str,
) -> Result<Vec<(String, Vec<u8>)>, ScriptPackError> {
    let manifest = read_manifest(pack_dir)?;
    let preferred_ids = required_font_ids_for_locale(locale);
    let mut ordered: Vec<&ScriptFontEntry> = Vec::with_capacity(manifest.fonts.len());
    for pref in &preferred_ids {
        if let Some(entry) = manifest.fonts.iter().find(|e| e.id == *pref) {
            ordered.push(entry);
        }
    }
    for entry in &manifest.fonts {
        if !ordered.iter().any(|e| e.id == entry.id) {
            ordered.push(entry);
        }
    }
    let mut out = Vec::with_capacity(ordered.len());
    for entry in ordered {
        let path = pack_dir.join(&entry.file);
        if !path.is_file() {
            continue;
        }
        let bytes = std::fs::read(&path).map_err(|e| ScriptPackError::io(&path, e))?;
        if FontCoverage::from_font_data(&entry.file, &bytes).is_some() {
            out.push((entry.family.clone(), bytes));
        }
    }
    Ok(out)
}

/// Evaluates font coverage, active fallback chain, Indic conjunct shaping, and optional pack
/// status for `locale` against the live `text` system without permanently mutating its locale.
pub fn evaluate_locale_coverage(
    text: &mut TextSystem,
    locale: &str,
    probe_override: Option<&str>,
) -> LocaleFontCoverage {
    let required_pack_fonts: Vec<String> = required_families_for_locale(locale)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let pack_required = !required_pack_fonts.is_empty();
    let loaded_pack_fonts: Vec<String> = text.loaded_script_pack_families().to_vec();
    let missing_pack_fonts: Vec<String> = required_pack_fonts
        .iter()
        .filter(|fam| !loaded_pack_fonts.iter().any(|l| l.eq_ignore_ascii_case(fam)))
        .cloned()
        .collect();
    let pack_installed = !pack_required || missing_pack_fonts.is_empty();

    let scripts: Vec<String> = scripts_for_locale(locale)
        .into_iter()
        .map(|(_, name)| name.to_owned())
        .collect();
    let fallback_chain: Vec<String> = text
        .fallback_families_for_locale(locale)
        .into_iter()
        .map(str::to_owned)
        .collect();

    let probe_text = probe_override
        .unwrap_or_else(|| locale_probe_text(locale))
        .to_owned();

    let prev_locale = text.locale().to_owned();
    let switched = text.set_locale(locale);
    let loc = Localization::default();
    let shaped = text.shape(&Text::new(&probe_text), 1.0, None, &loc);

    let mut fonts_used: Vec<String> = Vec::new();
    for g in &shaped.glyphs {
        if let Some(face) = text.font_system.db().face(g.cache_key.font_id) {
            let name = face
                .families
                .first()
                .map_or_else(|| face.post_script_name.clone(), |(fam, _)| fam.clone());
            if !fonts_used.contains(&name) {
                fonts_used.push(name);
            }
        }
    }

    let mut missing_cp_set: BTreeSet<u32> = BTreeSet::new();
    if shaped.missing_glyphs > 0 {
        let chain = crate::loc_glyphs::FontChain::from_font_db(text.font_system.db());
        for ch in probe_text.chars() {
            if !crate::loc_glyphs::is_invisible(ch) && !chain.covers(ch) {
                missing_cp_set.insert(u32::from(ch));
            }
        }
    }
    let missing_codepoints: Vec<String> = missing_cp_set
        .into_iter()
        .take(MAX_MISSING_CODEPOINTS)
        .map(|cp| format!("U+{cp:04X}"))
        .collect();

    if switched {
        text.set_locale(&prev_locale);
    }

    let glyph_count = shaped.glyphs.len();
    let missing_glyphs = shaped.missing_glyphs as usize;
    let covered = glyph_count > 0 && missing_glyphs == 0;

    let indic_conjunct_shaped = if is_indic_locale(locale) {
        let non_ws_chars = probe_text
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '—' && *c != '-')
            .count();
        Some(missing_glyphs == 0 && glyph_count > 0 && glyph_count < non_ws_chars)
    } else {
        None
    };

    let message = if pack_required && !pack_installed {
        Some(missing_pack_message(locale, &missing_pack_fonts))
    } else {
        None
    };

    LocaleFontCoverage {
        locale: locale.to_owned(),
        scripts,
        fallback_chain,
        pack_id: SCRIPT_PACK_ID.to_owned(),
        pack_required,
        pack_installed,
        required_pack_fonts,
        loaded_pack_fonts,
        missing_pack_fonts,
        probe_text,
        covered,
        glyph_count,
        missing_glyphs,
        missing_codepoints,
        fonts_used,
        indic_conjunct_shaped,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_mapping_routes_cjk_and_indic_tags_accurately() {
        assert_eq!(required_font_ids_for_locale("ja"), vec!["cjk-jp"]);
        assert_eq!(required_font_ids_for_locale("ja-JP"), vec!["cjk-jp"]);
        assert_eq!(required_font_ids_for_locale("zh"), vec!["cjk-sc"]);
        assert_eq!(required_font_ids_for_locale("zh-Hans-CN"), vec!["cjk-sc"]);
        assert_eq!(required_font_ids_for_locale("zh-Hant"), vec!["cjk-tc"]);
        assert_eq!(required_font_ids_for_locale("zh-TW"), vec!["cjk-tc"]);
        assert_eq!(required_font_ids_for_locale("zh-HK"), vec!["cjk-tc"]);
        assert_eq!(required_font_ids_for_locale("ko_KR.UTF-8"), vec!["cjk-kr"]);
        assert_eq!(required_font_ids_for_locale("hi-IN"), vec!["indic-devanagari"]);
        assert_eq!(required_font_ids_for_locale("bn"), vec!["indic-bengali"]);
        assert_eq!(required_font_ids_for_locale("ta-IN"), vec!["indic-tamil"]);
        assert!(required_font_ids_for_locale("en-US").is_empty());
        assert!(required_font_ids_for_locale("fr").is_empty());
    }

    #[test]
    fn manifest_rejects_path_traversal_and_bad_version() {
        let bad_ver = r#"(format_version: 99, id: "x", name: "x", version: "1", license: "OFL-1.1", license_files: [], fonts: [])"#;
        assert!(matches!(
            parse_manifest(bad_ver),
            Err(ScriptPackError::UnsupportedVersion { found: 99, .. })
        ));
        let traversal = r#"(format_version: 1, id: "x", name: "x", version: "1", license: "OFL-1.1", license_files: ["../etc/passwd"], fonts: [])"#;
        assert!(matches!(
            parse_manifest(traversal),
            Err(ScriptPackError::InvalidPath(_))
        ));
    }

    /// The temporary files are links to `/dev/full`, so opening one works and writing fails, like a
    /// disk that fills up.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let dir = regia_test_utils::TempDir::new("script-pack-full");
        let next = TMP_COUNTER.load(Ordering::Relaxed);
        for seq in next..next + 64 {
            let tmp = dir
                .path()
                .join(format!(".font.ttf.{}.{seq}.tmp", std::process::id()));
            std::os::unix::fs::symlink("/dev/full", tmp).expect("link");
        }
        let count = || std::fs::read_dir(dir.path()).expect("dir").count();
        let before = count();
        assert!(write_atomic(&dir.path().join("font.ttf"), &[0; 64]).is_err());
        assert_eq!(count(), before - 1, "the file it wrote to is removed");
    }
}
