// SPDX-License-Identifier: MPL-2.0
//! `regia package --platform macos`: the Apple Silicon `.app` bundle and its `.dmg` (ADR-8821
//! item 3b, ADR-8827, spec 21 § macOS).
//!
//! Everything here is target-independent Rust that the Linux tests cover: the `Info.plist` writer,
//! the ICNS writer and reader, the bundle assembly from a flat staging directory, and the command
//! lines of `codesign`, `hdiutil`, `xcrun notarytool` and `xcrun stapler`. Only running those
//! commands (and the `aarch64-apple-darwin` build) needs a Mac; `package.rs` refuses other hosts
//! with `package_needs_macos_host` before it cooks or builds anything.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::package_ios;

/// The one macOS target Regia Engine ships: Apple Silicon (ADR-8821 item 1; no Intel, no universal
/// binary).
pub const MACOS_TARGET: &str = "aarch64-apple-darwin";

/// The oldest macOS a package starts on: `LSMinimumSystemVersion` and the build's
/// `MACOSX_DEPLOYMENT_TARGET` (ADR-8821 item 2).
pub const MIN_MACOS: &str = "13.0";

/// `LSApplicationCategoryType` of a game.
pub const GAMES_CATEGORY: &str = "public.app-category.games";

/// File name of the bundle icon under `Contents/Resources` (`CFBundleIconFile`).
pub const ICON_FILE: &str = "AppIcon.icns";

/// `NSMicrophoneUsageDescription` when the game enables voice chat and `[platforms.macos]
/// microphone_usage` names no text of its own. macOS shows it when the game first opens the
/// microphone.
pub const DEFAULT_MICROPHONE_USAGE: &str = "Voice chat uses the microphone while you talk to other players.";

/// `NSLocalNetworkUsageDescription`, in every bundle. macOS 15 and later show it the first time the
/// game reaches a device on the local network: a LAN discovery broadcast (`regia_net`'s
/// `LanSocket`), a LAN host joined by address, or a LAN peer. Until the player allows it, those
/// sends fail with `EHOSTUNREACH`. A game that never touches the local network never shows it
/// (ADR-10942, PO-412).
pub const LOCAL_NETWORK_USAGE: &str = "Multiplayer finds and joins games on your local network.";

/// The ICNS entries written, in file order: the four-character type and the pixel size of its
/// PNG. `icp4`/`icp5` are the 16 and 32 point images, `ic11`..`ic14` the @2x images of 16, 32,
/// 128 and 256 points, `ic07`..`ic10` 128, 256, 512 and 512@2x (1024). Every entry holds PNG
/// data, which macOS reads for each of these types (`docs/provenance.md`, ADR-8827).
pub const ICNS_ENTRIES: [([u8; 4], u32); 10] = [
    (*b"icp4", 16),
    (*b"icp5", 32),
    (*b"ic11", 32),
    (*b"ic12", 64),
    (*b"ic07", 128),
    (*b"ic13", 256),
    (*b"ic08", 256),
    (*b"ic14", 512),
    (*b"ic09", 512),
    (*b"ic10", 1024),
];

/// What `Info.plist` says about the game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleInfo {
    /// `CFBundleName` and `CFBundleDisplayName`: the project name.
    pub name: String,
    /// `CFBundleExecutable`: the file name under `Contents/MacOS`.
    pub executable: String,
    /// `CFBundleIdentifier` ([`bundle_identifier`] of the manifest id).
    pub identifier: String,
    /// `CFBundleShortVersionString` ([`short_version`] of the manifest version).
    pub short_version: String,
    /// `CFBundleVersion`: the manifest's `build_number`.
    pub build_number: u32,
    /// `NSMicrophoneUsageDescription`, present only when the game enables voice chat.
    pub microphone_usage: Option<String>,
    /// `NSCameraUsageDescription` of the companion handoff. Present only with the handoff, whose
    /// Bonjour service and local network text go into the bundle with it.
    pub handoff_camera_usage: Option<String>,
}

/// A plist value this writer emits.
enum Value {
    Text(String),
    Bool(bool),
    /// An array of strings.
    Texts(Vec<String>),
}

/// Text that goes into the XML plist: refuses characters XML 1.0 cannot carry (control
/// characters other than tab and newline, U+FFFE, U+FFFF), so a manifest value can never produce
/// a plist that macOS refuses to read.
fn check_text(key: &str, text: &str) -> Result<()> {
    if let Some(bad) = text
        .chars()
        .find(|&c| (c.is_control() && c != '\t' && c != '\n') || c == '\u{FFFE}' || c == '\u{FFFF}')
    {
        bail!(
            "macos_plist_text_invalid: {key} contains the character U+{:04X}, which an XML property list cannot hold",
            u32::from(bad)
        );
    }
    Ok(())
}

/// Escapes `&`, `<`, `>`, `"` and `'` for XML character data.
fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// The bundle's `Info.plist` as an XML property list: keys sorted, tab indented, `\n` line ends,
/// so the same manifest always gives the same bytes.
///
/// # Errors
/// A value holds a character XML cannot carry (`macos_plist_text_invalid`).
pub fn info_plist(info: &BundleInfo) -> Result<String> {
    let mut keys: BTreeMap<&str, Value> = BTreeMap::new();
    keys.insert("CFBundleDevelopmentRegion", Value::Text("en".into()));
    keys.insert("CFBundleDisplayName", Value::Text(info.name.clone()));
    keys.insert("CFBundleExecutable", Value::Text(info.executable.clone()));
    keys.insert("CFBundleIconFile", Value::Text(ICON_FILE.into()));
    keys.insert("CFBundleIdentifier", Value::Text(info.identifier.clone()));
    keys.insert("CFBundleInfoDictionaryVersion", Value::Text("6.0".into()));
    keys.insert("CFBundleName", Value::Text(info.name.clone()));
    keys.insert("CFBundlePackageType", Value::Text("APPL".into()));
    keys.insert(
        "CFBundleShortVersionString",
        Value::Text(info.short_version.clone()),
    );
    keys.insert("CFBundleVersion", Value::Text(info.build_number.to_string()));
    keys.insert("LSApplicationCategoryType", Value::Text(GAMES_CATEGORY.into()));
    keys.insert("LSMinimumSystemVersion", Value::Text(MIN_MACOS.into()));
    keys.insert("NSHighResolutionCapable", Value::Bool(true));
    let mut local_network = LOCAL_NETWORK_USAGE.to_owned();
    if let Some(usage) = &info.handoff_camera_usage {
        local_network.push(' ');
        local_network.push_str(package_ios::DEFAULT_HANDOFF_LOCAL_NETWORK_USAGE);
        keys.insert("NSCameraUsageDescription", Value::Text(usage.clone()));
        keys.insert(
            "NSBonjourServices",
            Value::Texts(vec![package_ios::HANDOFF_BONJOUR_SERVICE.into()]),
        );
    }
    keys.insert("NSLocalNetworkUsageDescription", Value::Text(local_network));
    if let Some(usage) = &info.microphone_usage {
        keys.insert("NSMicrophoneUsageDescription", Value::Text(usage.clone()));
    }
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    for (key, value) in &keys {
        out.push_str(&format!("\t<key>{key}</key>\n"));
        match value {
            Value::Text(text) => {
                check_text(key, text)?;
                out.push_str(&format!("\t<string>{}</string>\n", escape_xml(text)));
            }
            Value::Bool(true) => out.push_str("\t<true/>\n"),
            Value::Bool(false) => out.push_str("\t<false/>\n"),
            Value::Texts(items) => {
                out.push_str("\t<array>\n");
                for text in items {
                    check_text(key, text)?;
                    out.push_str(&format!("\t\t<string>{}</string>\n", escape_xml(text)));
                }
                out.push_str("\t</array>\n");
            }
        }
    }
    out.push_str("</dict>\n</plist>\n");
    Ok(out)
}

/// `CFBundleIdentifier` from the manifest id: Apple allows ASCII letters, digits, `-` and `.`.
/// An underscore (valid in an Android application id) becomes `-`.
///
/// # Errors
/// An empty id, or a character no bundle identifier may hold (`macos_bundle_id_invalid`).
pub fn bundle_identifier(id: &str) -> Result<String> {
    let mapped: String = id
        .trim()
        .chars()
        .map(|c| if c == '_' { '-' } else { c })
        .collect();
    if mapped.is_empty()
        || mapped.starts_with('.')
        || mapped.ends_with('.')
        || mapped.contains("..")
        || !mapped
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        bail!(
            "macos_bundle_id_invalid: [project] id {id:?} is no macOS bundle identifier \
             (reverse DNS of ASCII letters, digits, `-` and `.`, such as `com.example.mygame`)"
        );
    }
    Ok(mapped)
}

/// `CFBundleShortVersionString` from the manifest version: up to three dot-separated integers, the
/// numeric prefix of the version (`1.2.3-beta.1` → `1.2.3`, `2` → `2`).
///
/// # Errors
/// A version without a leading number (`macos_version_invalid`).
pub fn short_version(version: &str) -> Result<String> {
    let parts: Vec<&str> = version
        .trim()
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()
        .unwrap_or_default()
        .split('.')
        .take_while(|part| !part.is_empty())
        .take(3)
        .collect();
    if parts.is_empty() {
        bail!(
            "macos_version_invalid: [project] version {version:?} does not start with a number \
             (`CFBundleShortVersionString` is `major.minor.patch`)"
        );
    }
    Ok(parts.join("."))
}

/// The bundle directory name, `<Project Name>.app`. `/` and `:` (path separators on macOS) become
/// `-`; a name that is empty, `.`/`..` or holds a control character is refused.
///
/// # Errors
/// A name that cannot be a directory name (`macos_app_name_invalid`).
pub fn app_dir_name(name: &str) -> Result<String> {
    let mapped: String = name
        .trim()
        .chars()
        .map(|c| if c == '/' || c == ':' { '-' } else { c })
        .collect();
    if mapped.is_empty() || mapped == "." || mapped == ".." || mapped.chars().any(char::is_control) {
        bail!("macos_app_name_invalid: [project] name {name:?} cannot name a macOS app bundle");
    }
    Ok(format!("{mapped}.app"))
}

/// True when a cargo manifest's text turns on Regia Engine's voice chat: a `regia` dependency
/// (any dependency table) whose `features` list `voice-net` or `voice-opus`, or a `[features]`
/// entry that enables `regia/voice-net` or `regia/voice-opus`.
#[must_use]
pub fn cargo_manifest_enables_voice(text: &str) -> bool {
    const VOICE: [&str; 2] = ["voice-net", "voice-opus"];
    let Ok(doc) = toml::from_str::<toml::Table>(text) else {
        return false;
    };
    let lists_voice = |value: Option<&toml::Value>| {
        value.and_then(toml::Value::as_array).is_some_and(|list| {
            list.iter()
                .filter_map(toml::Value::as_str)
                .any(|f| VOICE.contains(&f))
        })
    };
    let dependency_tables = ["dependencies", "dev-dependencies", "build-dependencies"];
    let mut tables: Vec<&toml::Table> = dependency_tables
        .iter()
        .filter_map(|name| doc.get(*name).and_then(toml::Value::as_table))
        .collect();
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            tables.extend(
                dependency_tables
                    .iter()
                    .filter_map(|name| target.get(*name).and_then(toml::Value::as_table)),
            );
        }
    }
    if tables
        .iter()
        .any(|table| lists_voice(table.get("regia").and_then(|dep| dep.get("features"))))
    {
        return true;
    }
    doc.get("features")
        .and_then(toml::Value::as_table)
        .is_some_and(|features| {
            features.values().filter_map(toml::Value::as_array).any(|list| {
                list.iter()
                    .filter_map(toml::Value::as_str)
                    .any(|f| f.strip_prefix("regia/").is_some_and(|rest| VOICE.contains(&rest)))
            })
        })
}

/// The project's microphone usage text: `None` when voice chat is off, else the manifest's
/// `microphone_usage` or [`DEFAULT_MICROPHONE_USAGE`]. Voice is on when the project's root or
/// `launcher/` `Cargo.toml` enables it ([`cargo_manifest_enables_voice`]).
#[must_use]
pub fn microphone_usage(project_dir: &Path, configured: Option<&str>) -> Option<String> {
    let voice = [
        project_dir.join("Cargo.toml"),
        project_dir.join("launcher").join("Cargo.toml"),
    ]
    .iter()
    .filter_map(|path| std::fs::read_to_string(path).ok())
    .any(|text| cargo_manifest_enables_voice(&text));
    voice.then(|| {
        configured
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(DEFAULT_MICROPHONE_USAGE)
            .to_owned()
    })
}

/// Square `source` by cropping its centre (an icon is square; a wide PNG keeps its middle).
fn square(source: &image::DynamicImage) -> image::DynamicImage {
    let (w, h) = (source.width(), source.height());
    let side = w.min(h);
    source.crop_imm((w - side) / 2, (h - side) / 2, side, side)
}

/// An `.icns` file from one source image: every [`ICNS_ENTRIES`] size, resampled (Lanczos3) and
/// PNG-encoded. The container is the magic `icns`, the file length (big endian `u32`), then per
/// entry its type, its length including the 8-byte entry header, and the PNG bytes.
///
/// # Errors
/// An empty source image, or a PNG that cannot be encoded.
pub fn write_icns(source: &image::DynamicImage) -> Result<Vec<u8>> {
    if source.width() == 0 || source.height() == 0 {
        bail!("macos_icon_invalid: the icon image is empty");
    }
    let source = square(source);
    let mut encoded: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut body = Vec::new();
    for (kind, size) in ICNS_ENTRIES {
        let png = match encoded.entry(size) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let mut png = Vec::new();
                source
                    .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
                    .to_rgba8()
                    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                    .with_context(|| format!("encoding the {size}x{size} icon"))?;
                entry.insert(png)
            }
        };
        let length = u32::try_from(png.len() + 8).context("icon entry too large")?;
        body.extend_from_slice(&kind);
        body.extend_from_slice(&length.to_be_bytes());
        body.extend_from_slice(png);
    }
    let total = u32::try_from(body.len() + 8).context("icon file too large")?;
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// One entry of an `.icns` file read back by [`parse_icns`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcnsEntry {
    /// The four-character type (`ic10`, ...).
    pub kind: [u8; 4],
    /// Width from the PNG header.
    pub width: u32,
    /// Height from the PNG header.
    pub height: u32,
}

/// The PNG signature every entry [`write_icns`] writes starts with.
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let chunk: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(chunk))
}

/// Reads an `.icns` file of PNG entries back: each entry's type and the size its PNG header
/// (`IHDR`) states. Used by the tests and by `check_app_bundle`.
///
/// # Errors
/// A wrong magic or length, an entry running past the end, or an entry that is not a PNG.
pub fn parse_icns(bytes: &[u8]) -> Result<Vec<IcnsEntry>> {
    if bytes.get(..4) != Some(b"icns".as_slice()) {
        bail!("not an icns file (magic)");
    }
    let total = be_u32(bytes, 4).context("icns header truncated")? as usize;
    if total != bytes.len() {
        bail!(
            "icns length {total} does not match the file's {} bytes",
            bytes.len()
        );
    }
    let mut entries = Vec::new();
    let mut at = 8;
    while at < bytes.len() {
        let kind: [u8; 4] = bytes
            .get(at..at + 4)
            .and_then(|k| k.try_into().ok())
            .context("icns entry header truncated")?;
        let length = be_u32(bytes, at + 4).context("icns entry header truncated")? as usize;
        let end = at
            .checked_add(length)
            .filter(|&end| length >= 8 && end <= bytes.len());
        let Some(end) = end else {
            bail!(
                "icns entry {} runs past the end of the file",
                String::from_utf8_lossy(&kind)
            );
        };
        let data = &bytes[at + 8..end];
        if data.get(..8) != Some(PNG_SIGNATURE.as_slice()) || data.get(12..16) != Some(b"IHDR".as_slice()) {
            bail!("icns entry {} is not a PNG", String::from_utf8_lossy(&kind));
        }
        let width = be_u32(data, 16).context("PNG header truncated")?;
        let height = be_u32(data, 20).context("PNG header truncated")?;
        entries.push(IcnsEntry { kind, width, height });
        at = end;
    }
    Ok(entries)
}

/// `Contents/PkgInfo`: the package type and creator code (`APPL????`).
pub const PKG_INFO: &[u8] = b"APPL????";

/// Moves a flat staging directory (the executable beside `content/`, `assets/`, `build_info.json`,
/// the notices and the SBOM, exactly what a Linux package holds) into a bundle at `app`:
/// `Contents/MacOS/<executable>`, every other entry under `Contents/Resources/`, plus
/// `Contents/Info.plist`, `Contents/PkgInfo` and `Contents/Resources/AppIcon.icns`. An old bundle
/// at `app` is removed first, and the emptied staging directory afterwards. Entries are renamed,
/// not copied, so `flat` and `app` must be on one volume (both live under the output directory).
///
/// The runtime finds `Contents/Resources` from the executable's directory
/// (`regia_core::package_dir`), so the game reads the same files a Linux package reads beside its
/// binary.
///
/// # Errors
/// The executable is missing from `flat`, or a file operation fails.
pub fn assemble_app(flat: &Path, app: &Path, executable: &str, plist: &str, icns: &[u8]) -> Result<()> {
    let exe = flat.join(executable);
    if !exe.is_file() {
        bail!("the staged executable {} is missing", exe.display());
    }
    if app.exists() {
        std::fs::remove_dir_all(app).with_context(|| format!("removing the old bundle {}", app.display()))?;
    }
    let contents = app.join("Contents");
    let macos = contents.join("MacOS");
    let resources = contents.join("Resources");
    std::fs::create_dir_all(&macos).with_context(|| format!("creating {}", macos.display()))?;
    std::fs::create_dir_all(&resources).with_context(|| format!("creating {}", resources.display()))?;
    std::fs::rename(&exe, macos.join(executable))
        .with_context(|| format!("moving {} into the bundle", exe.display()))?;
    let mut entries: Vec<PathBuf> = std::fs::read_dir(flat)
        .with_context(|| format!("reading {}", flat.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("reading {}", flat.display()))?;
    entries.sort();
    for from in entries {
        let Some(name) = from.file_name() else {
            continue;
        };
        std::fs::rename(&from, resources.join(name))
            .with_context(|| format!("moving {} into the bundle", from.display()))?;
    }
    std::fs::write(contents.join("Info.plist"), plist).context("writing Info.plist")?;
    std::fs::write(contents.join("PkgInfo"), PKG_INFO).context("writing PkgInfo")?;
    std::fs::write(resources.join(ICON_FILE), icns).context("writing the bundle icon")?;
    std::fs::remove_dir(flat).with_context(|| format!("removing the emptied staging {}", flat.display()))?;
    Ok(())
}

/// Checks a finished bundle's layout: `Info.plist` names an executable that exists under
/// `Contents/MacOS`, `Contents/MacOS` holds nothing else (codesign treats every file there as
/// code), and `AppIcon.icns` parses. Returns the bundle-relative paths of every file, sorted.
///
/// # Errors
/// The first layout problem found (`macos_bundle_invalid`).
pub fn check_app_bundle(app: &Path) -> Result<Vec<String>> {
    let contents = app.join("Contents");
    let plist = std::fs::read_to_string(contents.join("Info.plist")).map_err(|_| {
        anyhow::anyhow!(
            "macos_bundle_invalid: {} has no Contents/Info.plist",
            app.display()
        )
    })?;
    let executable = plist
        .split("<key>CFBundleExecutable</key>")
        .nth(1)
        .and_then(|rest| rest.split("<string>").nth(1))
        .and_then(|rest| rest.split("</string>").next())
        .ok_or_else(|| anyhow::anyhow!("macos_bundle_invalid: Info.plist names no CFBundleExecutable"))?;
    let macos: Vec<String> = std::fs::read_dir(contents.join("MacOS"))
        .map_err(|_| anyhow::anyhow!("macos_bundle_invalid: no Contents/MacOS"))?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    if macos != [executable] {
        bail!("macos_bundle_invalid: Contents/MacOS holds {macos:?}, expected only {executable:?}");
    }
    let icns = std::fs::read(contents.join("Resources").join(ICON_FILE))
        .map_err(|_| anyhow::anyhow!("macos_bundle_invalid: no Contents/Resources/{ICON_FILE}"))?;
    let entries = parse_icns(&icns).map_err(|e| anyhow::anyhow!("macos_bundle_invalid: {ICON_FILE}: {e}"))?;
    let sizes: Vec<([u8; 4], u32, u32)> = entries.iter().map(|e| (e.kind, e.width, e.height)).collect();
    let expected: Vec<([u8; 4], u32, u32)> = ICNS_ENTRIES
        .iter()
        .map(|&(kind, size)| (kind, size, size))
        .collect();
    if sizes != expected {
        bail!(
            "macos_bundle_invalid: {ICON_FILE} does not hold the {} expected sizes",
            ICNS_ENTRIES.len()
        );
    }
    let mut files = Vec::new();
    collect_files(app, app, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

fn path_arg(path: &Path) -> String {
    path.display().to_string()
}

/// The ad-hoc signature every arm64 executable needs to start (`codesign --sign -`). It is made
/// after the bundle is complete: editing a bundle after signing breaks its seal.
#[must_use]
pub fn adhoc_sign_command(app: &Path) -> Vec<String> {
    vec![
        "codesign".into(),
        "--force".into(),
        "--sign".into(),
        "-".into(),
        "--timestamp=none".into(),
        path_arg(app),
    ]
}

/// `xattr -cr` of the bundle: codesign refuses extended attributes such as Finder info or resource
/// forks ("resource fork, Finder information, or similar detritus not allowed"), which files copied
/// from the project can carry.
#[must_use]
pub fn clear_xattrs_command(app: &Path) -> Vec<String> {
    vec!["xattr".into(), "-cr".into(), path_arg(app)]
}

/// `codesign --verify --strict` of a signed bundle.
#[must_use]
pub fn verify_command(app: &Path) -> Vec<String> {
    vec![
        "codesign".into(),
        "--verify".into(),
        "--strict".into(),
        "--verbose=2".into(),
        path_arg(app),
    ]
}

/// `hdiutil create` of a compressed (UDZO) disk image from `src_folder` (the folder holding the
/// `.app` and an `Applications` link).
#[must_use]
pub fn dmg_command(volume_name: &str, src_folder: &Path, dmg: &Path) -> Vec<String> {
    vec![
        "hdiutil".into(),
        "create".into(),
        "-volname".into(),
        volume_name.into(),
        "-srcfolder".into(),
        path_arg(src_folder),
        "-ov".into(),
        "-format".into(),
        "UDZO".into(),
        path_arg(dmg),
    ]
}

/// `hdiutil attach` of a finished `.dmg`, read-only, at `mountpoint`, hidden from Finder and
/// never opened: the shipping audit reads the image's contents there (RF-026). The image's
/// checksums are verified on attach (no `-noverify`).
#[must_use]
pub fn dmg_attach_command(dmg: &Path, mountpoint: &Path) -> Vec<String> {
    vec![
        "hdiutil".into(),
        "attach".into(),
        "-readonly".into(),
        "-nobrowse".into(),
        "-noautoopen".into(),
        "-quiet".into(),
        "-mountpoint".into(),
        path_arg(mountpoint),
        path_arg(dmg),
    ]
}

/// `hdiutil detach` of the audit mount; `force` for the retry after a refused detach.
#[must_use]
pub fn dmg_detach_command(mountpoint: &Path, force: bool) -> Vec<String> {
    let mut command = vec!["hdiutil".into(), "detach".into(), "-quiet".into()];
    if force {
        command.push("-force".into());
    }
    command.push(path_arg(mountpoint));
    command
}

/// Check the root of a mounted package image: exactly the bundle `app_name` (a directory) and the
/// `Applications` link to `/Applications`, nothing else. Anything more would ship unaudited.
///
/// # Errors
/// `package_macos_dmg_layout` naming the first missing or unexpected entry.
pub fn check_dmg_volume(volume: &Path, app_name: &str) -> Result<()> {
    let layout = |what: String| anyhow::anyhow!("package_macos_dmg_layout: the disk image {what}");
    let mut names = Vec::new();
    for entry in std::fs::read_dir(volume).with_context(|| format!("reading {}", volume.display()))? {
        let entry = entry.with_context(|| format!("reading {}", volume.display()))?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    for name in &names {
        let path = volume.join(name);
        let meta = std::fs::symlink_metadata(&path).with_context(|| format!("reading {}", path.display()))?;
        if name == app_name {
            if !meta.is_dir() {
                return Err(layout(format!(
                    "holds {app_name} as something other than a directory"
                )));
            }
        } else if name == "Applications" {
            let target = std::fs::read_link(&path).ok();
            if !meta.file_type().is_symlink() || target.as_deref() != Some(Path::new("/Applications")) {
                return Err(layout(
                    "holds an Applications entry that is not the /Applications link".into(),
                ));
            }
        } else {
            return Err(layout(format!(
                "holds {name:?}, which is neither the bundle nor the Applications link"
            )));
        }
    }
    for want in [app_name, "Applications"] {
        if !names.iter().any(|name| name == want) {
            return Err(layout(format!("has no {want}")));
        }
    }
    Ok(())
}

/// The `[platforms.macos]` signing settings (ADR-8821 item 4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SigningSettings {
    /// `sign_identity`: `env:VAR` (the identity comes from `VAR`) or a literal identity name.
    pub sign_identity: Option<String>,
    /// `notarize`: submit the `.dmg` to Apple's notary service and staple the ticket.
    pub notarize: bool,
    /// `notary_profile`: `env:VAR` naming the `notarytool` keychain profile, or a literal name.
    pub notary_profile: Option<String>,
}

/// A setting as it appears in a printed command: `env:VAR` becomes `$VAR`, so a dry run never
/// prints a value read from the environment.
fn shown(setting: &str) -> String {
    match setting.strip_prefix("env:") {
        Some(var) => format!("${var}"),
        None => setting.to_owned(),
    }
}

/// The commands a signed release runs, in order, for `--sign-dry-run`: with no `sign_identity`
/// the ad-hoc signature, verify and disk image this version makes; with one, the Developer ID
/// signature with the hardened runtime and a secure timestamp, verify, disk image, the disk
/// image's own signature, and (with `notarize`) `xcrun notarytool submit --wait` and `xcrun
/// stapler staple` of the disk image. Values from `env:` settings are printed as `$VAR`.
///
/// # Errors
/// `notarize` without a `sign_identity` or without a `notary_profile`
/// (`macos_notarize_needs_identity`, `macos_notary_profile_missing`).
pub fn signing_commands(
    settings: &SigningSettings,
    app: &Path,
    dmg_root: &Path,
    dmg: &Path,
    volume_name: &str,
) -> Result<Vec<Vec<String>>> {
    let Some(identity) = settings.sign_identity.as_deref().filter(|s| !s.trim().is_empty()) else {
        if settings.notarize {
            bail!(
                "macos_notarize_needs_identity: [platforms.macos] notarize = true needs sign_identity \
                 (a Developer ID Application identity, as `env:VAR`)"
            );
        }
        return Ok(vec![
            adhoc_sign_command(app),
            verify_command(app),
            dmg_command(volume_name, dmg_root, dmg),
        ]);
    };
    let identity = shown(identity);
    let mut commands = vec![
        vec![
            "codesign".into(),
            "--force".into(),
            "--options".into(),
            "runtime".into(),
            "--timestamp".into(),
            "--sign".into(),
            identity.clone(),
            path_arg(app),
        ],
        verify_command(app),
        dmg_command(volume_name, dmg_root, dmg),
        vec![
            "codesign".into(),
            "--force".into(),
            "--timestamp".into(),
            "--sign".into(),
            identity,
            path_arg(dmg),
        ],
    ];
    if settings.notarize {
        let Some(profile) = settings
            .notary_profile
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            bail!(
                "macos_notary_profile_missing: [platforms.macos] notarize = true needs notary_profile \
                 (the `xcrun notarytool store-credentials` profile name, as `env:VAR`)"
            );
        };
        commands.push(vec![
            "xcrun".into(),
            "notarytool".into(),
            "submit".into(),
            path_arg(dmg),
            "--keychain-profile".into(),
            shown(profile),
            "--wait".into(),
        ]);
        commands.push(vec![
            "xcrun".into(),
            "stapler".into(),
            "staple".into(),
            path_arg(dmg),
        ]);
    }
    Ok(commands)
}

/// One command as a shell line: arguments with spaces or shell characters are single-quoted
/// (a `$VAR` placeholder is double-quoted so a shell expands it).
#[must_use]
pub fn shell_line(command: &[String]) -> String {
    command
        .iter()
        .map(|arg| {
            let plain = !arg.is_empty()
                && arg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@".contains(c));
            if plain {
                arg.clone()
            } else if arg.strip_prefix('$').is_some_and(|var| {
                !var.is_empty() && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            }) {
                format!("\"{arg}\"")
            } else {
                format!("'{}'", arg.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `package_needs_macos_host` refusal: the `aarch64-apple-darwin` build links against the
/// Apple SDK, which only a Mac has (ADR-8821 item 6), and `codesign`/`hdiutil` are macOS tools.
///
/// # Errors
/// `host_os` is not `macos`.
pub fn require_macos_host(host_os: &str) -> Result<()> {
    if host_os != "macos" {
        bail!(
            "package_needs_macos_host: `regia package --platform macos` builds on a Mac (Apple Silicon, \
             Xcode command-line tools); this host is {host_os}. `--dry-run` and `--sign-dry-run` work \
             on any host; run `regia doctor --platform macos` on the Mac first"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> BundleInfo {
        BundleInfo {
            name: "Tom & Jerry's <Game>".into(),
            executable: "my-game".into(),
            identifier: "com.example.my-game".into(),
            short_version: "1.2.3".into(),
            build_number: 42,
            microphone_usage: None,
            handoff_camera_usage: None,
        }
    }

    #[test]
    fn info_plist_bytes_for_a_fixture_manifest() -> Result<()> {
        let plist = info_plist(&fixture())?;
        let expected = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
\t<key>CFBundleDevelopmentRegion</key>
\t<string>en</string>
\t<key>CFBundleDisplayName</key>
\t<string>Tom &amp; Jerry&apos;s &lt;Game&gt;</string>
\t<key>CFBundleExecutable</key>
\t<string>my-game</string>
\t<key>CFBundleIconFile</key>
\t<string>AppIcon.icns</string>
\t<key>CFBundleIdentifier</key>
\t<string>com.example.my-game</string>
\t<key>CFBundleInfoDictionaryVersion</key>
\t<string>6.0</string>
\t<key>CFBundleName</key>
\t<string>Tom &amp; Jerry&apos;s &lt;Game&gt;</string>
\t<key>CFBundlePackageType</key>
\t<string>APPL</string>
\t<key>CFBundleShortVersionString</key>
\t<string>1.2.3</string>
\t<key>CFBundleVersion</key>
\t<string>42</string>
\t<key>LSApplicationCategoryType</key>
\t<string>public.app-category.games</string>
\t<key>LSMinimumSystemVersion</key>
\t<string>13.0</string>
\t<key>NSHighResolutionCapable</key>
\t<true/>
\t<key>NSLocalNetworkUsageDescription</key>
\t<string>Multiplayer finds and joins games on your local network.</string>
</dict>
</plist>
";
        assert_eq!(plist, expected);
        // Deterministic: the same input gives the same bytes.
        assert_eq!(info_plist(&fixture())?, plist);
        Ok(())
    }

    #[test]
    fn the_microphone_string_appears_only_with_voice() -> Result<()> {
        assert!(!info_plist(&fixture())?.contains("NSMicrophoneUsageDescription"));
        let mut voice = fixture();
        voice.microphone_usage = Some(DEFAULT_MICROPHONE_USAGE.into());
        let plist = info_plist(&voice)?;
        assert!(plist.contains(&format!(
            "\t<key>NSMicrophoneUsageDescription</key>\n\t<string>{DEFAULT_MICROPHONE_USAGE}</string>\n"
        )));
        Ok(())
    }

    /// PO-412: on macOS 15 and later a LAN broadcast or a LAN host fails with `EHOSTUNREACH` until
    /// the player allows Local Network access, and the system asks with this text. Every bundle
    /// carries it, with or without voice chat, as a string XML can hold unescaped.
    #[test]
    fn every_bundle_carries_the_local_network_usage_string() -> Result<()> {
        let mut voice = fixture();
        voice.microphone_usage = Some(DEFAULT_MICROPHONE_USAGE.into());
        let entry = format!(
            "\t<key>NSLocalNetworkUsageDescription</key>\n\t<string>{LOCAL_NETWORK_USAGE}</string>\n"
        );
        for info in [fixture(), voice] {
            let plist = info_plist(&info)?;
            assert_eq!(plist.matches(&entry).count(), 1, "{plist}");
        }
        assert_eq!(escape_xml(LOCAL_NETWORK_USAGE), LOCAL_NETWORK_USAGE);
        assert!(check_text("NSLocalNetworkUsageDescription", LOCAL_NETWORK_USAGE).is_ok());
        Ok(())
    }

    #[test]
    fn control_characters_never_reach_the_plist() {
        let mut bad = fixture();
        bad.name = "Game\u{1}".into();
        let error = info_plist(&bad).expect_err("control char");
        assert!(
            error.to_string().starts_with("macos_plist_text_invalid:"),
            "{error}"
        );
    }

    #[test]
    fn bundle_ids_versions_and_names_are_normalized_or_refused() -> Result<()> {
        assert_eq!(bundle_identifier("com.example.my_game")?, "com.example.my-game");
        for bad in ["", "com..x", ".com.x", "com.x.", "com.ex ample", "com.é"] {
            let error = bundle_identifier(bad).expect_err(bad);
            assert!(
                error.to_string().starts_with("macos_bundle_id_invalid:"),
                "{error}"
            );
        }
        assert_eq!(short_version("1.2.3")?, "1.2.3");
        assert_eq!(short_version("1.2.3-beta.1")?, "1.2.3");
        assert_eq!(short_version("2")?, "2");
        assert_eq!(short_version("1.2.3.4")?, "1.2.3");
        assert!(short_version("v1").is_err());
        assert_eq!(app_dir_name("My Game")?, "My Game.app");
        assert_eq!(app_dir_name("A/B:C")?, "A-B-C.app");
        assert!(app_dir_name("..").is_err());
        Ok(())
    }

    #[test]
    fn voice_is_read_from_the_game_cargo_manifest() {
        assert!(cargo_manifest_enables_voice(
            "[dependencies]\nregia = { path = \"x\", features = [\"ui\", \"voice-net\"] }\n"
        ));
        assert!(cargo_manifest_enables_voice(
            "[target.'cfg(unix)'.dependencies]\nregia = { version = \"0.6\", features = [\"voice-opus\"] }\n"
        ));
        assert!(cargo_manifest_enables_voice(
            "[features]\ndefault = [\"chat\"]\nchat = [\"regia/voice-net\"]\n"
        ));
        assert!(!cargo_manifest_enables_voice(
            "[dependencies]\nregia = { path = \"x\", features = [\"ui\"] }\n"
        ));
        assert!(!cargo_manifest_enables_voice("not toml ["));
    }

    #[test]
    fn icns_round_trip_reads_back_every_size_and_png_header() -> Result<()> {
        // A non-square source is centre-cropped.
        let source = image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(300, 200, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 0x80, 0xFF])
        }));
        let bytes = write_icns(&source)?;
        assert_eq!(&bytes[..4], b"icns");
        assert_eq!(
            u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize,
            bytes.len()
        );
        let entries = parse_icns(&bytes)?;
        let got: Vec<([u8; 4], u32, u32)> = entries.iter().map(|e| (e.kind, e.width, e.height)).collect();
        let want: Vec<([u8; 4], u32, u32)> = ICNS_ENTRIES.iter().map(|(k, s)| (*k, *s, *s)).collect();
        assert_eq!(got, want);
        // Deterministic bytes.
        assert_eq!(write_icns(&source)?, bytes);
        // Each entry decodes as a PNG of its size.
        let mut at = 8;
        while at < bytes.len() {
            let len =
                u32::from_be_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]]) as usize;
            let decoded =
                image::load_from_memory_with_format(&bytes[at + 8..at + len], image::ImageFormat::Png)?;
            assert_eq!(decoded.width(), decoded.height());
            at += len;
        }
        Ok(())
    }

    #[test]
    fn a_damaged_icns_is_refused() -> Result<()> {
        let source = image::DynamicImage::ImageRgba8(image::RgbaImage::new(16, 16));
        let bytes = write_icns(&source)?;
        assert!(parse_icns(b"nope").is_err());
        assert!(parse_icns(&bytes[..bytes.len() - 1]).is_err());
        let mut bad_len = bytes.clone();
        bad_len[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse_icns(&bad_len).is_err());
        let mut not_png = bytes;
        not_png[16] = 0;
        assert!(parse_icns(&not_png).is_err());
        assert!(write_icns(&image::DynamicImage::ImageRgba8(image::RgbaImage::new(0, 0))).is_err());
        Ok(())
    }

    #[test]
    fn the_bundle_tree_is_built_from_a_fake_build_dir() -> Result<()> {
        let out = regia_test_utils::unique_temp_dir("macos-bundle");
        let flat = out.join("my_game");
        std::fs::create_dir_all(flat.join("content"))?;
        std::fs::create_dir_all(flat.join("assets/config"))?;
        std::fs::write(flat.join("my-game"), b"\xCF\xFA\xED\xFEfake mach-o")?;
        std::fs::write(flat.join("content/base.fpak"), b"pak")?;
        std::fs::write(flat.join("assets/config/boot.ron"), b"()")?;
        std::fs::write(flat.join("build_info.json"), b"{}")?;
        std::fs::write(flat.join("sbom.json"), b"{}")?;
        std::fs::write(flat.join("THIRD_PARTY_NOTICES.md"), b"notices")?;
        let app = out.join("My Game.app");
        // A stale bundle is replaced, not merged.
        std::fs::create_dir_all(app.join("Contents/MacOS"))?;
        std::fs::write(app.join("Contents/MacOS/old-exe"), b"old")?;
        let plist = info_plist(&BundleInfo {
            name: "My Game".into(),
            executable: "my-game".into(),
            identifier: "com.example.mygame".into(),
            short_version: "0.1.0".into(),
            build_number: 1,
            microphone_usage: None,
            handoff_camera_usage: None,
        })?;
        let icns = write_icns(&image::DynamicImage::ImageRgba8(image::RgbaImage::new(64, 64)))?;
        assemble_app(&flat, &app, "my-game", &plist, &icns)?;
        assert!(!flat.exists(), "the staging dir is emptied and removed");
        assert_eq!(
            check_app_bundle(&app)?,
            [
                "Contents/Info.plist",
                "Contents/MacOS/my-game",
                "Contents/PkgInfo",
                "Contents/Resources/AppIcon.icns",
                "Contents/Resources/THIRD_PARTY_NOTICES.md",
                "Contents/Resources/assets/config/boot.ron",
                "Contents/Resources/build_info.json",
                "Contents/Resources/content/base.fpak",
                "Contents/Resources/sbom.json",
            ]
        );
        assert_eq!(std::fs::read(app.join("Contents/PkgInfo"))?, PKG_INFO);
        // A stray file under Contents/MacOS is a layout error (codesign would treat it as code).
        std::fs::write(app.join("Contents/MacOS/content"), b"x")?;
        let error = check_app_bundle(&app).expect_err("stray file");
        assert!(error.to_string().starts_with("macos_bundle_invalid:"), "{error}");
        // A missing executable fails before anything is moved.
        let empty = out.join("empty");
        std::fs::create_dir_all(&empty)?;
        assert!(assemble_app(&empty, &out.join("E.app"), "nope", &plist, &icns).is_err());
        let _ = std::fs::remove_dir_all(&out);
        Ok(())
    }

    #[test]
    fn the_sign_dry_run_lists_adhoc_then_developer_id_and_notary_commands() -> Result<()> {
        let app = Path::new("/out/My Game.app");
        let root = Path::new("/out/dmg-root");
        let dmg = Path::new("/out/my_game-macos.dmg");
        let lines = |settings: &SigningSettings| -> Result<Vec<String>> {
            Ok(signing_commands(settings, app, root, dmg, "My Game")?
                .iter()
                .map(|c| shell_line(c))
                .collect())
        };
        assert_eq!(
            shell_line(&clear_xattrs_command(app)),
            "xattr -cr '/out/My Game.app'"
        );
        assert_eq!(
            lines(&SigningSettings::default())?,
            [
                "codesign --force --sign - --timestamp=none '/out/My Game.app'",
                "codesign --verify --strict --verbose=2 '/out/My Game.app'",
                "hdiutil create -volname 'My Game' -srcfolder /out/dmg-root -ov -format UDZO /out/my_game-macos.dmg",
            ]
        );
        let signed = SigningSettings {
            sign_identity: Some("env:REGIA_MACOS_IDENTITY".into()),
            notarize: true,
            notary_profile: Some("env:REGIA_NOTARY_PROFILE".into()),
        };
        assert_eq!(
            lines(&signed)?,
            [
                "codesign --force --options runtime --timestamp --sign \"$REGIA_MACOS_IDENTITY\" '/out/My Game.app'",
                "codesign --verify --strict --verbose=2 '/out/My Game.app'",
                "hdiutil create -volname 'My Game' -srcfolder /out/dmg-root -ov -format UDZO /out/my_game-macos.dmg",
                "codesign --force --timestamp --sign \"$REGIA_MACOS_IDENTITY\" /out/my_game-macos.dmg",
                "xcrun notarytool submit /out/my_game-macos.dmg --keychain-profile \"$REGIA_NOTARY_PROFILE\" --wait",
                "xcrun stapler staple /out/my_game-macos.dmg",
            ]
        );
        let no_identity = SigningSettings {
            notarize: true,
            ..SigningSettings::default()
        };
        let error = signing_commands(&no_identity, app, root, dmg, "x").expect_err("needs identity");
        assert!(
            error.to_string().starts_with("macos_notarize_needs_identity:"),
            "{error}"
        );
        let no_profile = SigningSettings {
            notary_profile: None,
            ..signed
        };
        let error = signing_commands(&no_profile, app, root, dmg, "x").expect_err("needs profile");
        assert!(
            error.to_string().starts_with("macos_notary_profile_missing:"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn other_hosts_get_the_stable_refusal() {
        assert!(require_macos_host("macos").is_ok());
        for host in ["linux", "windows"] {
            let error = require_macos_host(host).expect_err(host);
            assert!(
                error.to_string().starts_with("package_needs_macos_host:"),
                "{error}"
            );
        }
    }

    #[test]
    fn dmg_audit_mount_commands_are_read_only_and_hidden() {
        let attach = dmg_attach_command(Path::new("/out/g-macos.dmg"), Path::new("/out/g-dmg-audit"));
        assert_eq!(
            shell_line(&attach),
            "hdiutil attach -readonly -nobrowse -noautoopen -quiet -mountpoint /out/g-dmg-audit /out/g-macos.dmg"
        );
        assert!(
            !attach.iter().any(|arg| arg == "-noverify"),
            "attach verifies the checksums"
        );
        assert_eq!(
            shell_line(&dmg_detach_command(Path::new("/out/g-dmg-audit"), false)),
            "hdiutil detach -quiet /out/g-dmg-audit"
        );
        assert_eq!(
            shell_line(&dmg_detach_command(Path::new("/out/g-dmg-audit"), true)),
            "hdiutil detach -quiet -force /out/g-dmg-audit"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dmg_volume_holds_exactly_the_bundle_and_the_applications_link() -> Result<()> {
        use std::os::unix::fs::symlink;
        let volume = regia_test_utils::unique_temp_dir("package-macos-dmg-volume");
        let layout =
            |volume: &Path| check_dmg_volume(volume, "My Game.app").map_err(|error| error.to_string());
        std::fs::create_dir_all(volume.join("My Game.app/Contents"))?;
        let missing = layout(&volume).expect_err("no link");
        assert!(
            missing.starts_with("package_macos_dmg_layout:") && missing.contains("Applications"),
            "{missing}"
        );
        symlink("/Applications", volume.join("Applications"))?;
        assert_eq!(layout(&volume), Ok(()));
        std::fs::write(volume.join(".DS_Store"), b"x")?;
        let extra = layout(&volume).expect_err("extra entry");
        assert!(extra.contains(".DS_Store"), "{extra}");
        std::fs::remove_file(volume.join(".DS_Store"))?;
        std::fs::remove_file(volume.join("Applications"))?;
        symlink("/Users/someone", volume.join("Applications"))?;
        assert!(layout(&volume).is_err(), "the link must point at /Applications");
        std::fs::remove_file(volume.join("Applications"))?;
        std::fs::create_dir(volume.join("Applications"))?;
        assert!(
            layout(&volume).is_err(),
            "a real Applications folder is not the link"
        );
        std::fs::remove_dir_all(&volume)?;
        Ok(())
    }
}
