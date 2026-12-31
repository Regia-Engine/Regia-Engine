// SPDX-License-Identifier: MPL-2.0
//! `regia package --platform ios`: the iPhone and iPad `.app` bundle and its `.ipa` (spec 140 § 5,
//! ADR-10926).
//!
//! Everything here is target-independent Rust that the Linux tests cover: the XML property-list
//! writer and reader, the `Info.plist` keys per mode, the app icons, the provisioning-profile
//! reader and its refusals, the entitlements derived from a profile, the flat bundle assembly and
//! check, the `.ipa` (ZIP) writer and reader, and the command lines of `codesign` and
//! `plutil`. Only running those commands (and the iOS build) needs a Mac; `package.rs` refuses other
//! hosts with `ios_needs_macos` before it cooks or builds anything.
//!
//! Users sign with their own Apple team (a free personal team works for testing); nothing in the
//! repository names a team, an identity or a profile.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::manifest::{IosDevices, IosOrientation};

/// The device target (iPhone and iPad hardware).
pub const IOS_DEVICE_TARGET: &str = "aarch64-apple-ios";

/// The Simulator target on an Apple-silicon Mac.
pub const IOS_SIM_TARGET: &str = "aarch64-apple-ios-sim";

/// The oldest iOS a package starts on: `MinimumOSVersion` and the build's
/// `IPHONEOS_DEPLOYMENT_TARGET` (spec 140 § 2).
pub const MIN_IOS: &str = "16.0";

/// The class winit's iOS backend registers as the window scene's delegate (`vendor/winit`,
/// ADR-10753). UIKit creates it by this name from the scene manifest, and refuses an app linked
/// against SDK 27 or later that has none.
pub const SCENE_DELEGATE: &str = "RegiaWindowSceneDelegate";

/// The provisioning profile's file name inside a device bundle.
pub const PROFILE_FILE: &str = "embedded.mobileprovision";

/// The Bonjour service the device agent listener advertises (spec 140 § 6.5).
pub const BONJOUR_SERVICE: &str = "_regia-agent._tcp";

/// The Bonjour service the companion handoff desktop server advertises (spec 146 § 7, ADR-16560).
pub const HANDOFF_BONJOUR_SERVICE: &str = "_regia-handoff._tcp";

/// Uniform Type Identifier exported by every Regia game for share-sheet bundle imports (ADR-16560).
pub const BUNDLE_UTTYPE: &str = "org.regiaengine.bundle";

/// Filename extension associated with [`BUNDLE_UTTYPE`] (without the leading dot).
pub const BUNDLE_EXTENSION: &str = "regiabundle";

/// `NSLocalNetworkUsageDescription` when `[platforms.ios] local_network_usage` names none.
pub const DEFAULT_LOCAL_NETWORK_USAGE: &str =
    "Development builds accept the Regia Engine agent connection from your Mac on the local network.";

/// `NSLocalNetworkUsageDescription` when companion handoff is enabled and no custom text is set.
pub const DEFAULT_HANDOFF_LOCAL_NETWORK_USAGE: &str =
    "Connect to your computer on the local network to transfer player-owned game bundles.";

/// `NSCameraUsageDescription` when companion handoff QR scanning is enabled and no custom text is set.
pub const DEFAULT_CAMERA_USAGE: &str =
    "Scan a pairing QR code on your computer to transfer player-owned game bundles over the local network.";

/// `PkgInfo`: the package type and creator code.
pub const PKG_INFO: &[u8] = b"APPL????";

/// The iPhone home-screen icons: file name and pixel size (60 points at 2x and 3x).
pub const IPHONE_ICONS: [(&str, u32); 2] = [("AppIcon60x60@2x.png", 120), ("AppIcon60x60@3x.png", 180)];

/// The iPad home-screen icons: file name and pixel size (76 and 83.5 points at 2x).
pub const IPAD_ICONS: [(&str, u32); 2] = [
    ("AppIcon76x76@2x~ipad.png", 152),
    ("AppIcon83.5x83.5@2x~ipad.png", 167),
];

/// Which iOS a package runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IosTarget {
    /// The iOS Simulator (`--sim`): ad-hoc signed, no account needed.
    Simulator,
    /// iPhone and iPad hardware (`--device`): signed with the user's team and profile.
    Device,
}

impl IosTarget {
    /// The Rust target triple.
    #[must_use]
    pub fn triple(self) -> &'static str {
        match self {
            Self::Simulator => IOS_SIM_TARGET,
            Self::Device => IOS_DEVICE_TARGET,
        }
    }

    /// `CFBundleSupportedPlatforms`.
    #[must_use]
    pub fn plist_platform(self) -> &'static str {
        match self {
            Self::Simulator => "iPhoneSimulator",
            Self::Device => "iPhoneOS",
        }
    }

    /// `simulator` or `device` (`build_info.json`, `--json`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Simulator => "simulator",
            Self::Device => "device",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// XML property lists
// ---------------------------------------------------------------------------------------------

/// One value of an XML property list.
#[derive(Debug, Clone, PartialEq)]
pub enum PlistValue {
    /// `<string>`.
    String(String),
    /// `<true/>` or `<false/>`.
    Bool(bool),
    /// `<integer>`.
    Integer(i64),
    /// `<real>`, kept as its text.
    Real(String),
    /// `<date>`, kept as its ISO 8601 text.
    Date(String),
    /// `<data>`, kept as its base64 text.
    Data(String),
    /// `<array>`.
    Array(Vec<PlistValue>),
    /// `<dict>`, keys sorted.
    Dict(BTreeMap<String, PlistValue>),
}

impl PlistValue {
    /// The dictionary, when this is one.
    #[must_use]
    pub fn as_dict(&self) -> Option<&BTreeMap<String, PlistValue>> {
        match self {
            Self::Dict(dict) => Some(dict),
            _ => None,
        }
    }

    /// The string, when this is one.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }
}

/// Text that goes into the XML plist: refuses characters XML 1.0 cannot carry (control characters
/// other than tab and newline, U+FFFE, U+FFFF), so a manifest value never produces a plist iOS
/// refuses to read.
fn check_text(text: &str) -> Result<()> {
    if let Some(bad) = text
        .chars()
        .find(|&c| (c.is_control() && c != '\t' && c != '\n') || c == '\u{FFFE}' || c == '\u{FFFF}')
    {
        bail!(
            "ios_plist_text_invalid: the text {text:?} contains U+{:04X}, which an XML property list cannot hold",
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

fn write_value(value: &PlistValue, depth: usize, out: &mut String) -> Result<()> {
    let indent = "\t".repeat(depth);
    match value {
        PlistValue::String(text) => {
            check_text(text)?;
            out.push_str(&format!("{indent}<string>{}</string>\n", escape_xml(text)));
        }
        PlistValue::Bool(true) => out.push_str(&format!("{indent}<true/>\n")),
        PlistValue::Bool(false) => out.push_str(&format!("{indent}<false/>\n")),
        PlistValue::Integer(n) => out.push_str(&format!("{indent}<integer>{n}</integer>\n")),
        PlistValue::Real(text) => {
            check_text(text)?;
            out.push_str(&format!("{indent}<real>{}</real>\n", escape_xml(text)));
        }
        PlistValue::Date(text) => {
            check_text(text)?;
            out.push_str(&format!("{indent}<date>{}</date>\n", escape_xml(text)));
        }
        PlistValue::Data(text) => {
            check_text(text)?;
            out.push_str(&format!("{indent}<data>{}</data>\n", escape_xml(text.trim())));
        }
        PlistValue::Array(items) if items.is_empty() => out.push_str(&format!("{indent}<array/>\n")),
        PlistValue::Array(items) => {
            out.push_str(&format!("{indent}<array>\n"));
            for item in items {
                write_value(item, depth + 1, out)?;
            }
            out.push_str(&format!("{indent}</array>\n"));
        }
        PlistValue::Dict(dict) if dict.is_empty() => out.push_str(&format!("{indent}<dict/>\n")),
        PlistValue::Dict(dict) => {
            out.push_str(&format!("{indent}<dict>\n"));
            for (key, item) in dict {
                check_text(key)?;
                out.push_str(&format!("{indent}\t<key>{}</key>\n", escape_xml(key)));
                write_value(item, depth + 1, out)?;
            }
            out.push_str(&format!("{indent}</dict>\n"));
        }
    }
    Ok(())
}

/// An XML property list of `root`: keys sorted, tab indented, `\n` line ends, so the same input
/// always gives the same bytes.
///
/// # Errors
/// A string holds a character XML cannot carry (`ios_plist_text_invalid`).
pub fn write_plist(root: &PlistValue) -> Result<String> {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n",
    );
    write_value(root, 0, &mut out)?;
    out.push_str("</plist>\n");
    Ok(out)
}

/// A cursor over XML property-list text.
struct PlistReader<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> PlistReader<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    /// Skips white space, comments, the XML declaration and the doctype.
    fn skip_misc(&mut self) -> Result<()> {
        loop {
            let trimmed = self.rest().trim_start();
            self.at = self.text.len() - trimmed.len();
            let end = if trimmed.starts_with("<!--") {
                trimmed.find("-->").map(|i| i + 3)
            } else if trimmed.starts_with("<?") {
                trimmed.find("?>").map(|i| i + 2)
            } else if trimmed.starts_with("<!") {
                trimmed.find('>').map(|i| i + 1)
            } else {
                return Ok(());
            };
            let Some(end) = end else {
                bail!("ios_plist_invalid: an unterminated comment or declaration");
            };
            self.at += end;
        }
    }

    /// Reads the next tag (`<name ...>`, `</name>` or `<name/>`): its name, whether it closes and
    /// whether it is empty.
    fn tag(&mut self) -> Result<(&'a str, bool, bool)> {
        self.skip_misc()?;
        let rest = self.rest();
        if !rest.starts_with('<') {
            bail!("ios_plist_invalid: expected a tag at byte {}", self.at);
        }
        let end = rest
            .find('>')
            .ok_or_else(|| anyhow::anyhow!("ios_plist_invalid: an unterminated tag at byte {}", self.at))?;
        let inner = &rest[1..end];
        self.at += end + 1;
        let closing = inner.starts_with('/');
        let empty = inner.ends_with('/');
        let inner = inner.trim_start_matches('/').trim_end_matches('/');
        let name = inner.split_whitespace().next().unwrap_or_default();
        Ok((name, closing, empty))
    }

    /// The character data up to `</name>`, unescaped.
    fn text_until(&mut self, name: &str) -> Result<String> {
        let close = format!("</{name}>");
        let rest = self.rest();
        let end = rest
            .find(&close)
            .ok_or_else(|| anyhow::anyhow!("ios_plist_invalid: <{name}> is not closed"))?;
        let raw = &rest[..end];
        self.at += end + close.len();
        unescape_xml(raw)
    }

    fn expect_close(&mut self, name: &str) -> Result<()> {
        let (found, closing, _) = self.tag()?;
        if !closing || found != name {
            bail!("ios_plist_invalid: expected </{name}>, found <{found}>");
        }
        Ok(())
    }

    /// One value whose opening tag has been read.
    fn value_after(&mut self, name: &str, empty: bool, depth: usize) -> Result<PlistValue> {
        if depth > 64 {
            bail!("ios_plist_invalid: nested more than 64 levels");
        }
        let text = |reader: &mut Self| -> Result<String> {
            if empty {
                Ok(String::new())
            } else {
                reader.text_until(name)
            }
        };
        Ok(match name {
            "string" => PlistValue::String(text(self)?),
            "true" => PlistValue::Bool(true),
            "false" => PlistValue::Bool(false),
            "integer" => {
                let raw = text(self)?;
                PlistValue::Integer(
                    raw.trim()
                        .parse()
                        .map_err(|_| anyhow::anyhow!("ios_plist_invalid: <integer>{raw}</integer>"))?,
                )
            }
            "real" => PlistValue::Real(text(self)?.trim().to_owned()),
            "date" => PlistValue::Date(text(self)?.trim().to_owned()),
            "data" => PlistValue::Data(text(self)?.split_whitespace().collect()),
            "array" => {
                let mut items = Vec::new();
                if !empty {
                    loop {
                        let (child, closing, child_empty) = self.tag()?;
                        if closing {
                            if child != "array" {
                                bail!("ios_plist_invalid: </{child}> inside <array>");
                            }
                            break;
                        }
                        items.push(self.value_after(child, child_empty, depth + 1)?);
                    }
                }
                PlistValue::Array(items)
            }
            "dict" => {
                let mut dict = BTreeMap::new();
                if !empty {
                    loop {
                        let (child, closing, child_empty) = self.tag()?;
                        if closing {
                            if child != "dict" {
                                bail!("ios_plist_invalid: </{child}> inside <dict>");
                            }
                            break;
                        }
                        if child != "key" || child_empty {
                            bail!("ios_plist_invalid: <{child}> where a <key> belongs");
                        }
                        let key = self.text_until("key")?;
                        let (value, closing, value_empty) = self.tag()?;
                        if closing {
                            bail!("ios_plist_invalid: the key {key:?} has no value");
                        }
                        let value = self.value_after(value, value_empty, depth + 1)?;
                        dict.insert(key, value);
                    }
                }
                PlistValue::Dict(dict)
            }
            other => bail!("ios_plist_invalid: unknown element <{other}>"),
        })
    }
}

/// Undoes the five predefined XML entities and numeric character references.
fn unescape_xml(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let end = after
            .find(';')
            .ok_or_else(|| anyhow::anyhow!("ios_plist_invalid: an unterminated entity"))?;
        let entity = &after[..end];
        let c = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    entity.strip_prefix('#').and_then(|dec| dec.parse().ok())
                };
                code.and_then(char::from_u32)
                    .ok_or_else(|| anyhow::anyhow!("ios_plist_invalid: unknown entity &{entity};"))?
            }
        };
        out.push(c);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Reads an XML property list (what [`write_plist`] writes, and what `security cms -D` prints for
/// a provisioning profile).
///
/// # Errors
/// Text that is not an XML property list (`ios_plist_invalid`).
pub fn parse_plist(text: &str) -> Result<PlistValue> {
    let mut reader = PlistReader { text, at: 0 };
    let (name, closing, empty) = reader.tag()?;
    if name != "plist" || closing || empty {
        bail!("ios_plist_invalid: the document is not a <plist>");
    }
    let (name, closing, empty) = reader.tag()?;
    if closing {
        bail!("ios_plist_invalid: an empty <plist>");
    }
    let root = reader.value_after(name, empty, 0)?;
    reader.expect_close("plist")?;
    reader.skip_misc()?;
    if !reader.rest().trim().is_empty() {
        bail!("ios_plist_invalid: text after </plist>");
    }
    Ok(root)
}

// ---------------------------------------------------------------------------------------------
// Info.plist
// ---------------------------------------------------------------------------------------------

/// What `Info.plist` says about the game (spec 140 § 5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleInfo {
    /// `CFBundleName` and `CFBundleDisplayName`: the project name.
    pub name: String,
    /// `CFBundleExecutable`: the executable at the bundle root.
    pub executable: String,
    /// `CFBundleIdentifier` (the manifest id, `package_macos::bundle_identifier`).
    pub identifier: String,
    /// `CFBundleShortVersionString`.
    pub short_version: String,
    /// `CFBundleVersion`: the manifest's `build_number`.
    pub build_number: u32,
    /// Simulator or device.
    pub target: IosTarget,
    /// `[platforms.ios] orientation`.
    pub orientation: IosOrientation,
    /// `[platforms.ios] devices`.
    pub devices: IosDevices,
    /// `NSLocalNetworkUsageDescription`; when present the bundle also gets `NSBonjourServices`.
    pub local_network_usage: Option<String>,
    /// `NSMicrophoneUsageDescription`, present only when the game enables voice chat.
    pub microphone_usage: Option<String>,
    /// `NSCameraUsageDescription`, present when companion handoff QR scanning is enabled.
    pub camera_usage: Option<String>,
    /// Include [`HANDOFF_BONJOUR_SERVICE`] in `NSBonjourServices` alongside (or instead of) the
    /// agent service when `local_network_usage` is present.
    pub handoff_bonjour: bool,
    /// Include [`BONJOUR_SERVICE`] (`_regia-agent._tcp`) in `NSBonjourServices` when
    /// `local_network_usage` is present. Defaults to `true` when `handoff_bonjour` is `false`.
    pub agent_bonjour: bool,
}

/// Whether companion handoff (`regia_handoff`) is enabled for an iOS project: honors an explicit
/// `[platforms.ios] handoff` flag, else detects a `regia_handoff` dependency in `Cargo.toml` or
/// `launcher/Cargo.toml`.
#[must_use]
pub fn handoff_enabled(project_dir: &Path, configured: Option<bool>) -> bool {
    if let Some(explicit) = configured {
        return explicit;
    }
    [
        project_dir.join("Cargo.toml"),
        project_dir.join("launcher").join("Cargo.toml"),
    ]
    .iter()
    .filter_map(|path| std::fs::read_to_string(path).ok())
    .any(|text| text.contains("regia_handoff"))
}

/// The camera prompt's text: the project's `camera_usage`, or [`DEFAULT_CAMERA_USAGE`] when it is
/// unset or blank.
#[must_use]
pub fn camera_usage_text(configured: Option<&str>) -> &str {
    configured
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(DEFAULT_CAMERA_USAGE)
}

fn strings(items: &[&str]) -> PlistValue {
    PlistValue::Array(
        items
            .iter()
            .map(|s| PlistValue::String((*s).to_owned()))
            .collect(),
    )
}

fn dict(entries: Vec<(&str, PlistValue)>) -> PlistValue {
    PlistValue::Dict(entries.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

/// `UISupportedInterfaceOrientations` for the iPhone (`ipad == false`) or the iPad.
#[must_use]
pub fn orientations(orientation: IosOrientation, ipad: bool) -> Vec<&'static str> {
    const LEFT: &str = "UIInterfaceOrientationLandscapeLeft";
    const RIGHT: &str = "UIInterfaceOrientationLandscapeRight";
    const UP: &str = "UIInterfaceOrientationPortrait";
    const DOWN: &str = "UIInterfaceOrientationPortraitUpsideDown";
    match (orientation, ipad) {
        (IosOrientation::Landscape, _) => vec![LEFT, RIGHT],
        (IosOrientation::Portrait, false) => vec![UP],
        (IosOrientation::Portrait, true) => vec![UP, DOWN],
        (IosOrientation::All, false) => vec![UP, LEFT, RIGHT],
        (IosOrientation::All, true) => vec![UP, DOWN, LEFT, RIGHT],
    }
}

/// The icon file names (`CFBundleIconFiles` stems are these without the scale suffix) for the
/// device families.
#[must_use]
pub fn icon_files(devices: IosDevices) -> Vec<(&'static str, u32)> {
    match devices {
        IosDevices::Iphone => IPHONE_ICONS.to_vec(),
        IosDevices::Ipad => IPAD_ICONS.to_vec(),
        IosDevices::All => IPHONE_ICONS.iter().chain(IPAD_ICONS.iter()).copied().collect(),
    }
}

/// `UIApplicationSceneManifest`: the one window scene and its delegate ([`SCENE_DELEGATE`]).
fn scene_manifest() -> PlistValue {
    let scene = dict(vec![
        ("UISceneConfigurationName", PlistValue::String("Default".into())),
        (
            "UISceneDelegateClassName",
            PlistValue::String(SCENE_DELEGATE.into()),
        ),
    ]);
    dict(vec![
        ("UIApplicationSupportsMultipleScenes", PlistValue::Bool(false)),
        (
            "UISceneConfigurations",
            dict(vec![(
                "UIWindowSceneSessionRoleApplication",
                PlistValue::Array(vec![scene]),
            )]),
        ),
    ])
}

/// The bundle's `Info.plist` as an XML property list (spec 140 § 5.1).
///
/// # Errors
/// A value holds a character XML cannot carry (`ios_plist_text_invalid`).
pub fn info_plist(info: &BundleInfo) -> Result<String> {
    let text = |s: &str| PlistValue::String(s.to_owned());
    let (iphone, ipad) = match info.devices {
        IosDevices::All => (true, true),
        IosDevices::Iphone => (true, false),
        IosDevices::Ipad => (false, true),
    };
    let mut families = Vec::new();
    if iphone {
        families.push(PlistValue::Integer(1));
    }
    if ipad {
        families.push(PlistValue::Integer(2));
    }
    let mut keys: Vec<(&str, PlistValue)> = vec![
        ("CFBundleDevelopmentRegion", text("en")),
        ("CFBundleDisplayName", text(&info.name)),
        ("CFBundleExecutable", text(&info.executable)),
        ("CFBundleIdentifier", text(&info.identifier)),
        ("CFBundleInfoDictionaryVersion", text("6.0")),
        ("CFBundleName", text(&info.name)),
        ("CFBundlePackageType", text("APPL")),
        ("CFBundleShortVersionString", text(&info.short_version)),
        (
            "CFBundleSupportedPlatforms",
            strings(&[info.target.plist_platform()]),
        ),
        (
            "CFBundleVersion",
            PlistValue::String(info.build_number.to_string()),
        ),
        ("CADisableMinimumFrameDurationOnPhone", PlistValue::Bool(true)),
        ("LSRequiresIPhoneOS", PlistValue::Bool(true)),
        ("LSSupportsOpeningDocumentsInPlace", PlistValue::Bool(false)),
        ("MinimumOSVersion", text(MIN_IOS)),
        (
            "CFBundleDocumentTypes",
            PlistValue::Array(vec![dict(vec![
                ("CFBundleTypeName", text("Regia Game Bundle")),
                ("CFBundleTypeRole", text("Viewer")),
                ("LSHandlerRank", text("Owner")),
                ("LSItemContentTypes", strings(&[BUNDLE_UTTYPE])),
            ])]),
        ),
        (
            "UTExportedTypeDeclarations",
            PlistValue::Array(vec![dict(vec![
                ("UTTypeConformsTo", strings(&["public.data"])),
                ("UTTypeDescription", text("Regia Game Bundle")),
                ("UTTypeIdentifier", text(BUNDLE_UTTYPE)),
                (
                    "UTTypeTagSpecification",
                    dict(vec![("public.filename-extension", strings(&[BUNDLE_EXTENSION]))]),
                ),
            ])]),
        ),
        ("UIApplicationSceneManifest", scene_manifest()),
        ("UIApplicationSupportsIndirectInputEvents", PlistValue::Bool(true)),
        ("UIDeviceFamily", PlistValue::Array(families)),
        ("UILaunchScreen", PlistValue::Dict(BTreeMap::new())),
        ("UIRequiredDeviceCapabilities", strings(&["arm64", "metal"])),
        ("UIRequiresFullScreen", PlistValue::Bool(true)),
        ("UIStatusBarHidden", PlistValue::Bool(true)),
        (
            "UIViewControllerBasedStatusBarAppearance",
            PlistValue::Bool(false),
        ),
    ];
    let stems = |files: &[(&str, u32)]| -> PlistValue {
        let mut list: Vec<&str> = files
            .iter()
            .filter_map(|(file, _)| file.split('@').next())
            .collect();
        list.dedup();
        dict(vec![(
            "CFBundlePrimaryIcon",
            dict(vec![("CFBundleIconFiles", strings(&list))]),
        )])
    };
    if iphone {
        keys.push((
            "UISupportedInterfaceOrientations",
            strings(&orientations(info.orientation, false)),
        ));
        keys.push(("CFBundleIcons", stems(&IPHONE_ICONS)));
    }
    if ipad {
        keys.push((
            "UISupportedInterfaceOrientations~ipad",
            strings(&orientations(info.orientation, true)),
        ));
        keys.push(("CFBundleIcons~ipad", stems(&icon_files(info.devices))));
        if !iphone {
            // An iPad-only app still needs the base key (UIKit reads it first).
            keys.push((
                "UISupportedInterfaceOrientations",
                strings(&orientations(info.orientation, true)),
            ));
        }
    }
    if let Some(usage) = &info.local_network_usage {
        keys.push(("NSLocalNetworkUsageDescription", text(usage)));
        let mut services: Vec<&str> = Vec::new();
        if info.agent_bonjour || !info.handoff_bonjour {
            services.push(BONJOUR_SERVICE);
        }
        if info.handoff_bonjour {
            services.push(HANDOFF_BONJOUR_SERVICE);
        }
        keys.push(("NSBonjourServices", strings(&services)));
    }
    if let Some(usage) = &info.camera_usage {
        keys.push(("NSCameraUsageDescription", text(usage)));
    }
    if let Some(usage) = &info.microphone_usage {
        keys.push(("NSMicrophoneUsageDescription", text(usage)));
    }
    write_plist(&dict(keys))
}

// ---------------------------------------------------------------------------------------------
// Icons
// ---------------------------------------------------------------------------------------------

/// The home-screen icons from one source image: every [`icon_files`] size, centre-cropped to a
/// square, resampled (Lanczos3), composited over black (iOS icons carry no alpha) and
/// PNG-encoded. Returns `(file name, PNG bytes)` in [`icon_files`] order.
///
/// # Errors
/// An empty source image, or a PNG that cannot be encoded.
pub fn icon_pngs(source: &image::DynamicImage, devices: IosDevices) -> Result<Vec<(String, Vec<u8>)>> {
    let (w, h) = (source.width(), source.height());
    if w == 0 || h == 0 {
        bail!("ios_icon_invalid: the icon image is empty");
    }
    let side = w.min(h);
    let square = source.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    let mut out = Vec::new();
    for (file, size) in icon_files(devices) {
        let rgba = square
            .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
            .to_rgba8();
        let rgb = image::RgbImage::from_fn(size, size, |x, y| {
            let p = rgba.get_pixel(x, y).0;
            let over_black = |c: u8| u8::try_from(u16::from(c) * u16::from(p[3]) / 255).unwrap_or(u8::MAX);
            image::Rgb([over_black(p[0]), over_black(p[1]), over_black(p[2])])
        });
        let mut png = Vec::new();
        rgb.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .with_context(|| format!("encoding the {size}x{size} icon"))?;
        out.push((file.to_owned(), png));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Provisioning profiles
// ---------------------------------------------------------------------------------------------

/// What a provisioning profile says, read from its decoded plist (`security cms -D -i`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInfo {
    /// The profile's `Name` (may contain a person's name: never print it).
    pub name: String,
    /// `TeamIdentifier`'s first entry.
    pub team_id: String,
    /// The entitlements' `application-identifier` (`TEAM.bundle.id`, or a wildcard `TEAM.*`).
    pub app_id: String,
    /// `app_id` without the team prefix: an exact bundle id, `*`, or a prefix wildcard `com.x.*`.
    pub bundle_id: String,
    /// `ExpirationDate` as Unix seconds.
    pub expires_unix: i64,
    /// `ProvisionedDevices` (UDIDs); empty when the profile provisions all devices.
    pub devices: Vec<String>,
    /// `ProvisionsAllDevices` (enterprise and distribution profiles).
    pub all_devices: bool,
    /// The entitlements' `get-task-allow` (development profiles: debuggable).
    pub get_task_allow: bool,
    /// The profile's `Entitlements` dictionary as an XML property list.
    pub entitlements_xml: String,
}

/// Days from 1970-01-01 to the proleptic Gregorian date `y-m-d` (the civil-from-days inverse
/// published by Howard Hinnant, "chrono-compatible low-level date algorithms"; `docs/provenance.md`).
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Unix seconds of a plist `<date>` (`2026-12-01T20:53:00Z`).
///
/// # Errors
/// Text that is not `YYYY-MM-DDTHH:MM:SSZ` (`ios_profile_invalid`).
pub fn parse_plist_date(text: &str) -> Result<i64> {
    let bad = || anyhow::anyhow!("ios_profile_invalid: the date {text:?} is not YYYY-MM-DDTHH:MM:SSZ");
    let t = text.trim();
    let b = t.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return Err(bad());
    }
    let num = |range: std::ops::Range<usize>| -> Result<i64> {
        t.get(range).and_then(|s| s.parse().ok()).ok_or_else(bad)
    };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return Err(bad());
    }
    Ok(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// `YYYY-MM-DD` (UTC) of Unix seconds, for messages.
#[must_use]
pub fn utc_date(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    // Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Reads a decoded provisioning profile (the XML `security cms -D -i <profile>` prints).
///
/// # Errors
/// Not a property list, or a profile without `TeamIdentifier`, `ExpirationDate` or an
/// `application-identifier` entitlement (`ios_profile_invalid`).
pub fn parse_profile_plist(xml: &str) -> Result<ProfileInfo> {
    let root = parse_plist(xml)?;
    let top = root
        .as_dict()
        .ok_or_else(|| anyhow::anyhow!("ios_profile_invalid: the profile is not a dictionary"))?;
    let team_id = match top.get("TeamIdentifier") {
        Some(PlistValue::Array(items)) => items.iter().find_map(PlistValue::as_str).map(str::to_owned),
        _ => None,
    }
    .ok_or_else(|| anyhow::anyhow!("ios_profile_invalid: the profile names no TeamIdentifier"))?;
    let expires_unix = match top.get("ExpirationDate") {
        Some(PlistValue::Date(text)) => parse_plist_date(text)?,
        _ => bail!("ios_profile_invalid: the profile has no ExpirationDate"),
    };
    let entitlements = top
        .get("Entitlements")
        .filter(|value| value.as_dict().is_some())
        .ok_or_else(|| anyhow::anyhow!("ios_profile_invalid: the profile has no Entitlements"))?;
    let app_id = entitlements
        .as_dict()
        .and_then(|e| e.get("application-identifier"))
        .and_then(PlistValue::as_str)
        .ok_or_else(|| anyhow::anyhow!("ios_profile_invalid: the profile has no application-identifier"))?
        .to_owned();
    let bundle_id = app_id
        .split_once('.')
        .map_or_else(|| app_id.clone(), |(_, rest)| rest.to_owned());
    let get_task_allow = matches!(
        entitlements.as_dict().and_then(|e| e.get("get-task-allow")),
        Some(PlistValue::Bool(true))
    );
    let devices = match top.get("ProvisionedDevices") {
        Some(PlistValue::Array(items)) => items
            .iter()
            .filter_map(PlistValue::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let all_devices = matches!(top.get("ProvisionsAllDevices"), Some(PlistValue::Bool(true)));
    Ok(ProfileInfo {
        name: top
            .get("Name")
            .and_then(PlistValue::as_str)
            .unwrap_or_default()
            .to_owned(),
        team_id,
        app_id,
        bundle_id,
        expires_unix,
        devices,
        all_devices,
        get_task_allow,
        entitlements_xml: write_plist(entitlements)?,
    })
}

/// True when a profile's bundle id (exact, `*`, or a `prefix.*` wildcard) covers `bundle_id`.
#[must_use]
pub fn profile_covers_bundle(profile_bundle: &str, bundle_id: &str) -> bool {
    match profile_bundle.strip_suffix('*') {
        Some(prefix) => bundle_id.starts_with(prefix),
        None => profile_bundle == bundle_id,
    }
}

/// Refuses a profile that cannot sign `bundle_id` for `device` at `now_unix`: one for another
/// bundle id (`ios_profile_bundle_mismatch`), an expired one (`ios_profile_expired`), or one that
/// does not list the device (`ios_profile_missing_device`). Each message names the step that fixes it.
///
/// # Errors
/// The first refusal, in that order.
pub fn check_profile(
    profile: &ProfileInfo,
    bundle_id: &str,
    device: Option<&str>,
    now_unix: i64,
) -> Result<()> {
    let renew = "Renew it: open any Xcode project with this bundle id and your team, select your device and run \
                 it once (Xcode makes a new development profile), or set [platforms.ios] profile";
    if !profile_covers_bundle(&profile.bundle_id, bundle_id) {
        bail!(
            "ios_profile_bundle_mismatch: the provisioning profile is for {:?}, not {bundle_id:?}. {renew}",
            profile.bundle_id
        );
    }
    if profile.expires_unix <= now_unix {
        bail!(
            "ios_profile_expired: the provisioning profile for {bundle_id:?} expired on {} (free personal-team \
             profiles last 7 days). {renew}",
            utc_date(profile.expires_unix)
        );
    }
    if let Some(udid) = device
        && !profile.all_devices
        && !profile.devices.iter().any(|d| d.eq_ignore_ascii_case(udid))
    {
        bail!(
            "ios_profile_missing_device: the provisioning profile for {bundle_id:?} does not list the device \
             {udid}. Register the device with your team (Xcode > Window > Devices and Simulators) and renew \
             the profile. {renew}"
        );
    }
    Ok(())
}

/// The profile to sign with among `candidates`: those that pass [`check_profile`] (and belong to
/// `team` when one is configured), preferring an exact bundle id over a wildcard, then the latest
/// expiry. `None` when none qualifies.
#[must_use]
pub fn pick_profile(
    candidates: &[ProfileInfo],
    bundle_id: &str,
    device: Option<&str>,
    team: Option<&str>,
    now_unix: i64,
) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, p)| check_profile(p, bundle_id, device, now_unix).is_ok())
        .filter(|(_, p)| team.is_none_or(|t| p.team_id == t))
        .max_by_key(|(_, p)| (p.bundle_id == bundle_id, p.expires_unix))
        .map(|(i, _)| i)
}

/// The folders Xcode keeps provisioning profiles in, under the user's home folder (the Xcode 16+
/// location first).
#[must_use]
pub fn profile_dirs(home: &Path) -> [PathBuf; 2] {
    [
        home.join("Library/Developer/Xcode/UserData/Provisioning Profiles"),
        home.join("Library/MobileDevice/Provisioning Profiles"),
    ]
}

/// The App ID prefix of a profile: its `application-identifier` up to the first `.`. It usually
/// equals the team id, but older teams can have a different prefix (Apple QA1879), and the
/// signature must use the profile's.
#[must_use]
pub fn app_id_prefix(profile: &ProfileInfo) -> &str {
    profile
        .app_id
        .split_once('.')
        .map_or(profile.team_id.as_str(), |(prefix, _)| prefix)
}

/// One entitlement string the signature claims: a concrete value stays, a profile wildcard
/// `X.*` whose `X.` starts the exact App ID becomes that App ID, and any other wildcard (the
/// profile allows a family of values, the app claims none of them) is dropped.
fn concrete_claim(value: &str, app_id: &str) -> Option<String> {
    if !value.contains('*') {
        return Some(value.to_owned());
    }
    value
        .strip_suffix('*')
        .filter(|stem| stem.ends_with('.') && !stem.contains('*') && app_id.starts_with(stem))
        .map(|_| app_id.to_owned())
}

/// The entitlements a device build is signed with, as an XML property list. The profile's
/// `Entitlements` are an allowlist (Apple TN3125), not the app's claims, so the signature claims
/// the exact `application-identifier` (`<profile's App ID prefix>.<bundle id>`, the prefix kept
/// from the profile, QA1879) and the team id, keeps the profile's concrete values, turns a
/// wildcard that covers the App ID (`TEAM.*` in `keychain-access-groups`) into the App ID, and
/// drops every other wildcard (an array left empty is dropped too).
///
/// # Errors
/// The profile's entitlements do not parse.
pub fn derived_entitlements(profile: &ProfileInfo, bundle_id: &str) -> Result<String> {
    let app_id = format!("{}.{bundle_id}", app_id_prefix(profile));
    let mut entitlements = parse_plist(&profile.entitlements_xml)?;
    if let PlistValue::Dict(dict) = &mut entitlements {
        let keys: Vec<String> = dict.keys().cloned().collect();
        for key in keys {
            let keep = match dict.get_mut(&key) {
                Some(PlistValue::String(value)) => match concrete_claim(value, &app_id) {
                    Some(claim) => {
                        *value = claim;
                        true
                    }
                    None => false,
                },
                Some(PlistValue::Array(items)) => {
                    let mut claims: Vec<PlistValue> = Vec::with_capacity(items.len());
                    for item in items.drain(..) {
                        let claim = match item {
                            PlistValue::String(value) => {
                                concrete_claim(&value, &app_id).map(PlistValue::String)
                            }
                            other => Some(other),
                        };
                        if let Some(claim) = claim
                            && !claims.contains(&claim)
                        {
                            claims.push(claim);
                        }
                    }
                    *items = claims;
                    !items.is_empty()
                }
                _ => true,
            };
            if !keep {
                dict.remove(&key);
            }
        }
        dict.insert(
            "application-identifier".to_owned(),
            PlistValue::String(app_id.clone()),
        );
        dict.insert(
            "com.apple.developer.team-identifier".to_owned(),
            PlistValue::String(profile.team_id.clone()),
        );
    }
    write_plist(&entitlements)
}

// ---------------------------------------------------------------------------------------------
// The bundle
// ---------------------------------------------------------------------------------------------

/// Turns a flat staging directory (the executable beside `content/`, `assets/`, `build_info.json`,
/// the notices and the SBOM) into the flat iOS bundle at `app` (spec 140 § 5.2): the staging
/// directory is renamed to `app`, then `Info.plist`, `PkgInfo`, the icons and (device builds)
/// `embedded.mobileprovision` are written into it. An old bundle at `app` is removed first.
///
/// # Errors
/// The executable is missing from `flat`, the staging already holds a file the bundle writes, or
/// a file operation fails.
pub fn assemble_app(
    flat: &Path,
    app: &Path,
    executable: &str,
    plist: &str,
    icons: &[(String, Vec<u8>)],
    profile: Option<&[u8]>,
) -> Result<()> {
    if !flat.join(executable).is_file() {
        bail!(
            "the staged executable {} is missing",
            flat.join(executable).display()
        );
    }
    for reserved in ["Info.plist", "PkgInfo", PROFILE_FILE, "_CodeSignature"] {
        if flat.join(reserved).exists() {
            bail!("ios_bundle_invalid: the staging already holds {reserved}, which the bundle writes");
        }
    }
    if app.exists() {
        std::fs::remove_dir_all(app).with_context(|| format!("removing the old bundle {}", app.display()))?;
    }
    std::fs::rename(flat, app).with_context(|| format!("moving {} to {}", flat.display(), app.display()))?;
    std::fs::write(app.join("Info.plist"), plist).context("writing Info.plist")?;
    std::fs::write(app.join("PkgInfo"), PKG_INFO).context("writing PkgInfo")?;
    for (file, png) in icons {
        std::fs::write(app.join(file), png).with_context(|| format!("writing {file}"))?;
    }
    if let Some(bytes) = profile {
        std::fs::write(app.join(PROFILE_FILE), bytes).context("writing embedded.mobileprovision")?;
    }
    Ok(())
}

/// Checks a finished (unsigned or signed) bundle's layout: a flat bundle (no `Contents/`),
/// `Info.plist` parses and names an executable that exists at the root, `PkgInfo`, every icon the
/// plist lists, and (device) `embedded.mobileprovision`. Returns the bundle-relative paths of every
/// file, sorted.
///
/// # Errors
/// The first layout problem found (`ios_bundle_invalid`).
pub fn check_app_bundle(app: &Path, target: IosTarget) -> Result<Vec<String>> {
    let invalid = |what: String| anyhow::anyhow!("ios_bundle_invalid: {}: {what}", app.display());
    if app.join("Contents").exists() {
        return Err(invalid(
            "an iOS bundle is flat; it must not have a Contents folder".into(),
        ));
    }
    let text =
        std::fs::read_to_string(app.join("Info.plist")).map_err(|_| invalid("no Info.plist".into()))?;
    let plist = parse_plist(&text).map_err(|e| invalid(format!("Info.plist: {e}")))?;
    let keys = plist
        .as_dict()
        .ok_or_else(|| invalid("Info.plist is not a dictionary".into()))?;
    let executable = keys
        .get("CFBundleExecutable")
        .and_then(PlistValue::as_str)
        .ok_or_else(|| invalid("Info.plist names no CFBundleExecutable".into()))?;
    if !app.join(executable).is_file() {
        return Err(invalid(format!("the executable {executable} is missing")));
    }
    if std::fs::read(app.join("PkgInfo")).ok().as_deref() != Some(PKG_INFO) {
        return Err(invalid("PkgInfo is missing or wrong".into()));
    }
    for icons_key in ["CFBundleIcons", "CFBundleIcons~ipad"] {
        let stems: Vec<&str> = keys
            .get(icons_key)
            .and_then(PlistValue::as_dict)
            .and_then(|d| d.get("CFBundlePrimaryIcon"))
            .and_then(PlistValue::as_dict)
            .and_then(|d| d.get("CFBundleIconFiles"))
            .and_then(|v| match v {
                PlistValue::Array(items) => Some(items.iter().filter_map(PlistValue::as_str).collect()),
                _ => None,
            })
            .unwrap_or_default();
        for stem in stems {
            let found = std::fs::read_dir(app)
                .map_err(|_| invalid("unreadable".into()))?
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().starts_with(&format!("{stem}@")));
            if !found {
                return Err(invalid(format!(
                    "{icons_key} lists {stem} but no {stem}@*.png exists"
                )));
            }
        }
    }
    let platform = match keys.get("CFBundleSupportedPlatforms") {
        Some(PlistValue::Array(items)) => items.first().and_then(PlistValue::as_str).unwrap_or_default(),
        _ => "",
    };
    if platform != target.plist_platform() {
        return Err(invalid(format!(
            "CFBundleSupportedPlatforms is {platform:?}, expected {:?}",
            target.plist_platform()
        )));
    }
    if target == IosTarget::Device && !app.join(PROFILE_FILE).is_file() {
        return Err(invalid(format!("a device bundle needs {PROFILE_FILE}")));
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

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

fn path_arg(path: &Path) -> String {
    path.display().to_string()
}

/// `plutil -lint` of a property list.
#[must_use]
pub fn plutil_lint_command(plist: &Path) -> Vec<String> {
    vec!["plutil".into(), "-lint".into(), path_arg(plist)]
}

/// How a bundle is signed (spec 140 § 5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signing {
    /// The Simulator's ad-hoc signature (`codesign --sign -`; no account).
    AdHoc,
    /// A device build: the user's identity (a name or SHA-1), the derived entitlements file, and
    /// optionally a keychain to search.
    Identity {
        /// `Apple Development: …` or the identity's SHA-1.
        identity: String,
        /// The derived entitlements plist.
        entitlements: PathBuf,
        /// A keychain other than the default search list (`REGIA_IOS_KEYCHAIN`).
        keychain: Option<String>,
    },
}

/// The `codesign` call of a finished bundle. It runs last: editing a bundle after signing breaks
/// its seal.
#[must_use]
pub fn sign_command(app: &Path, signing: &Signing) -> Vec<String> {
    let mut command: Vec<String> = vec!["codesign".into(), "--force".into()];
    match signing {
        Signing::AdHoc => command.extend(["--sign".into(), "-".into()]),
        Signing::Identity {
            identity,
            entitlements,
            keychain,
        } => {
            if let Some(keychain) = keychain {
                command.extend(["--keychain".into(), keychain.clone()]);
            }
            command.extend([
                "--sign".into(),
                identity.clone(),
                "--entitlements".into(),
                path_arg(entitlements),
                "--generate-entitlement-der".into(),
            ]);
        }
    }
    command.extend(["--timestamp=none".into(), path_arg(app)]);
    command
}

/// `codesign --verify --deep --strict` of a signed bundle (the package fails on an error).
#[must_use]
pub fn verify_command(app: &Path) -> Vec<String> {
    vec![
        "codesign".into(),
        "--verify".into(),
        "--deep".into(),
        "--strict".into(),
        "--verbose=2".into(),
        path_arg(app),
    ]
}

/// `security cms -D -i <profile>`: the decoded plist of a provisioning profile on stdout.
#[must_use]
pub fn decode_profile_command(profile: &Path) -> Vec<String> {
    vec![
        "security".into(),
        "cms".into(),
        "-D".into(),
        "-i".into(),
        path_arg(profile),
    ]
}

/// Refuses every host but macOS: the iOS SDK, `codesign` and the Simulator exist only there.
///
/// # Errors
/// `ios_needs_macos` on any other host.
pub fn require_macos_host(host_os: &str) -> Result<()> {
    if host_os != "macos" {
        bail!(
            "ios_needs_macos: iOS packages are built on a Mac (the iOS SDK, codesign and the Simulator exist only \
             there); this host is {host_os}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// .ipa
// ---------------------------------------------------------------------------------------------

/// One entry of an `.ipa` (a ZIP): its path inside the archive (`/`-separated, directories end
/// with `/`), its Unix mode (permission bits) and its bytes (empty for a directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpaEntry {
    /// The archive path, `Payload/<Name>.app/...`.
    pub path: String,
    /// Unix permission bits (`0o755` for the executable and directories, `0o644` otherwise).
    pub mode: u32,
    /// The file's bytes; empty for a directory.
    pub data: Vec<u8>,
}

impl IpaEntry {
    fn is_dir(&self) -> bool {
        self.path.ends_with('/')
    }
}

/// The entries of `Payload/<App>.app/` for the bundle at `app`, directories first in each
/// folder, then files, both sorted, so the archive is the same for the same bundle.
///
/// # Errors
/// A file cannot be read, or a path is not UTF-8.
pub fn collect_ipa_entries(app: &Path, executable: &str) -> Result<Vec<IpaEntry>> {
    let name = app
        .file_name()
        .and_then(|n| n.to_str())
        .context("the bundle path has no UTF-8 name")?;
    let root = format!("Payload/{name}/");
    let mut entries = vec![
        IpaEntry {
            path: "Payload/".into(),
            mode: 0o755,
            data: Vec::new(),
        },
        IpaEntry {
            path: root.clone(),
            mode: 0o755,
            data: Vec::new(),
        },
    ];
    collect_ipa_dir(app, &root, executable, &mut entries)?;
    Ok(entries)
}

fn collect_ipa_dir(dir: &Path, prefix: &str, executable: &str, out: &mut Vec<IpaEntry>) -> Result<()> {
    let mut children: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let name = entry
            .file_name()
            .to_str()
            .map(str::to_owned)
            .with_context(|| format!("{} is not UTF-8", path.display()))?;
        children.push((name, path.clone(), path.is_dir()));
    }
    children.sort_by(|a, b| (!a.2, &a.0).cmp(&(!b.2, &b.0)));
    for (name, path, is_dir) in children {
        if is_dir {
            let sub = format!("{prefix}{name}/");
            out.push(IpaEntry {
                path: sub.clone(),
                mode: 0o755,
                data: Vec::new(),
            });
            collect_ipa_dir(&path, &sub, executable, out)?;
        } else {
            let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let is_exe = prefix.matches('/').count() == 2 && name == executable;
            out.push(IpaEntry {
                path: format!("{prefix}{name}"),
                mode: file_mode(&path, is_exe),
                data,
            });
        }
    }
    Ok(())
}

#[cfg(unix)]
fn file_mode(path: &Path, is_exe: bool) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let fallback = if is_exe { 0o755 } else { 0o644 };
    std::fs::metadata(path).map_or(fallback, |m| m.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn file_mode(_path: &Path, is_exe: bool) -> u32 {
    if is_exe { 0o755 } else { 0o644 }
}

const ZIP_LOCAL: u32 = 0x0403_4b50;
const ZIP_CENTRAL: u32 = 0x0201_4b50;
const ZIP_END: u32 = 0x0605_4b50;
/// DOS date of 1980-01-01, the earliest a ZIP can say: every entry gets it, so the same bundle
/// always zips to the same bytes.
const ZIP_DATE: u16 = (1 << 5) | 1;
/// General-purpose flag bit 11: names are UTF-8.
const ZIP_UTF8: u16 = 1 << 11;

fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

/// The bytes of an `.ipa` (a ZIP, APPNOTE 6.3) of `entries`: each file deflated (or stored when
/// deflate does not shrink it), Unix modes in the external attributes, fixed timestamps.
///
/// # Errors
/// An entry or the archive over the 32-bit ZIP limits (`ios_ipa_too_large`), or a deflate error.
pub fn ipa_bytes(entries: &[IpaEntry]) -> Result<Vec<u8>> {
    let too_large =
        || anyhow::anyhow!("ios_ipa_too_large: the bundle is over the 4 GiB / 65535-entry ZIP limits");
    let count = u16::try_from(entries.len()).map_err(|_| too_large())?;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for entry in entries {
        let offset = u32::try_from(out.len()).map_err(|_| too_large())?;
        let crc = crc32(&entry.data);
        let (method, body): (u16, Vec<u8>) = if entry.is_dir() || entry.data.is_empty() {
            (0, Vec::new())
        } else {
            let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&entry.data)?;
            let deflated = encoder.finish()?;
            if deflated.len() < entry.data.len() {
                (8, deflated)
            } else {
                (0, entry.data.clone())
            }
        };
        let compressed = u32::try_from(body.len()).map_err(|_| too_large())?;
        let size = u32::try_from(entry.data.len()).map_err(|_| too_large())?;
        let name = entry.path.as_bytes();
        let name_len = u16::try_from(name.len()).map_err(|_| too_large())?;
        // Local file header.
        out.extend_from_slice(&ZIP_LOCAL.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&ZIP_UTF8.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&ZIP_DATE.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&compressed.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&body);
        // Central directory entry: made by Unix (3), version 2.0.
        let kind: u32 = if entry.is_dir() { 0o040_000 } else { 0o100_000 };
        let external = ((kind | (entry.mode & 0o7777)) << 16) | (u32::from(entry.is_dir()) * 0x10);
        central.extend_from_slice(&ZIP_CENTRAL.to_le_bytes());
        central.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&ZIP_UTF8.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&ZIP_DATE.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&compressed.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&[0; 8]); // extra, comment, disk, internal attributes
        central.extend_from_slice(&external.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let central_offset = u32::try_from(out.len()).map_err(|_| too_large())?;
    let central_len = u32::try_from(central.len()).map_err(|_| too_large())?;
    out.extend_from_slice(&central);
    out.extend_from_slice(&ZIP_END.to_le_bytes());
    out.extend_from_slice(&[0; 4]); // this disk, the central directory's disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_len.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Reads an `.ipa` that [`ipa_bytes`] wrote back into its entries (through the central directory,
/// inflating each member and checking its CRC), for the round-trip check.
///
/// # Errors
/// A truncated or corrupt archive, an unknown compression method, or a CRC mismatch.
pub fn read_ipa(bytes: &[u8]) -> Result<Vec<IpaEntry>> {
    let corrupt = || anyhow::anyhow!("ios_ipa_invalid: the archive is truncated or corrupt");
    let end = bytes.len().checked_sub(22).ok_or_else(corrupt)?;
    if le32(bytes, end) != Some(ZIP_END) {
        return Err(corrupt());
    }
    let count = le16(bytes, end + 10).ok_or_else(corrupt)?;
    let mut at = le32(bytes, end + 16).ok_or_else(corrupt)? as usize;
    let mut entries = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        if le32(bytes, at) != Some(ZIP_CENTRAL) {
            return Err(corrupt());
        }
        let version_needed = le16(bytes, at + 6).ok_or_else(corrupt)?;
        let flags = le16(bytes, at + 8).ok_or_else(corrupt)?;
        let method = le16(bytes, at + 10).ok_or_else(corrupt)?;
        let time = le16(bytes, at + 12).ok_or_else(corrupt)?;
        let date = le16(bytes, at + 14).ok_or_else(corrupt)?;
        let crc = le32(bytes, at + 16).ok_or_else(corrupt)?;
        let compressed = le32(bytes, at + 20).ok_or_else(corrupt)? as usize;
        let size = le32(bytes, at + 24).ok_or_else(corrupt)? as usize;
        let name_len = usize::from(le16(bytes, at + 28).ok_or_else(corrupt)?);
        let skip = usize::from(le16(bytes, at + 30).ok_or_else(corrupt)?)
            + usize::from(le16(bytes, at + 32).ok_or_else(corrupt)?);
        let external = le32(bytes, at + 38).ok_or_else(corrupt)?;
        let local = le32(bytes, at + 42).ok_or_else(corrupt)? as usize;
        let name = bytes.get(at + 46..at + 46 + name_len).ok_or_else(corrupt)?;
        let path = String::from_utf8(name.to_vec()).map_err(|_| corrupt())?;
        at += 46 + name_len + skip;
        if le32(bytes, local) != Some(ZIP_LOCAL) {
            return Err(corrupt());
        }
        let local_name = usize::from(le16(bytes, local + 26).ok_or_else(corrupt)?);
        let local_extra = usize::from(le16(bytes, local + 28).ok_or_else(corrupt)?);
        if le16(bytes, local + 4) != Some(version_needed)
            || le16(bytes, local + 6) != Some(flags)
            || le16(bytes, local + 8) != Some(method)
            || le16(bytes, local + 10) != Some(time)
            || le16(bytes, local + 12) != Some(date)
            || le32(bytes, local + 14) != Some(crc)
            || le32(bytes, local + 18) != Some(u32::try_from(compressed).unwrap_or(u32::MAX))
            || le32(bytes, local + 22) != Some(u32::try_from(size).unwrap_or(u32::MAX))
            || local_name != name_len
            || bytes.get(local + 30..local + 30 + local_name) != Some(name)
        {
            return Err(corrupt());
        }
        let start = local + 30 + local_name + local_extra;
        let body = bytes.get(start..start + compressed).ok_or_else(corrupt)?;
        let data = match method {
            0 => body.to_vec(),
            8 => {
                let mut data = Vec::with_capacity(size);
                flate2::read::DeflateDecoder::new(body).read_to_end(&mut data)?;
                data
            }
            other => bail!("ios_ipa_invalid: {path} uses compression method {other}"),
        };
        if data.len() != size || crc32(&data) != crc {
            bail!("ios_ipa_invalid: {path} fails its size or CRC check");
        }
        entries.push(IpaEntry {
            path,
            mode: (external >> 16) & 0o7777,
            data,
        });
    }
    Ok(entries)
}

/// Writes `<ipa>` from the bundle at `app` (`Payload/<App>.app`, spec 140 § 5 step 6), atomically
/// (a temporary file beside it, then a rename).
///
/// # Errors
/// The bundle cannot be read, the archive is too large, or the file cannot be written.
pub fn write_ipa(app: &Path, executable: &str, ipa: &Path) -> Result<()> {
    let entries = collect_ipa_entries(app, executable)?;
    let bytes = ipa_bytes(&entries)?;
    // Read the archive back before it replaces the old one: every member inflates to the
    // bundle's bytes with its mode (spec 140 IOS-09).
    if read_ipa(&bytes)? != entries {
        bail!("ios_ipa_invalid: the written archive does not read back as the bundle");
    }
    let tmp = ipa.with_extension("ipa.tmp");
    std::fs::write(&tmp, &bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, ipa).with_context(|| format!("writing {}", ipa.display()))?;
    Ok(())
}

#[cfg(test)]
#[path = "package_ios/tests.rs"]
mod tests;
