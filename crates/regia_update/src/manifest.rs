// SPDX-License-Identifier: MPL-2.0
//! The signed update manifest (`docs/formats/update-manifest-v1.md`).
//!
//! On the wire it is one JSON object, the envelope:
//!
//! ```json
//! {"signed": "<manifest JSON as one string>", "signature": "<128 hex digits>"}
//! ```
//!
//! The signature is Ed25519 over the game's signing context ([`Trust::context`], [`DEFAULT_CONTEXT`] unless the
//! game sets its own) followed by the exact UTF-8 bytes of `signed`. The context keeps a signature made for any
//! other purpose with the same key from verifying here. Nothing inside `signed` is read before the signature
//! checks out against one of the game's trusted keys. The manifest:
//!
//! ```json
//! {"format": 1, "version": "0.1.1", "protocol": 17, "min_launcher": "0.1.0",
//!  "halt": false, "message": "",
//!  "platforms": {"linux-x86_64": {"url": "https://...", "size": 123, "sha256": "<64 hex>"}}}
//! ```

use std::collections::BTreeMap;

use regia_asset::content::{MAX_TRUSTED_KEYS, parse_public_key};
use semver::{Prerelease, Version};

use crate::hex;

/// The signing context a game uses unless it sets its own: a game that shares a key between products gives each
/// product its own context, so a manifest signed for one never verifies for another.
pub const DEFAULT_CONTEXT: &[u8] = b"regia-update-manifest-v1\n";

/// The manifest format this crate reads and writes.
pub const FORMAT: u64 = 1;

/// [`FORMAT`] as the format registry's `u32` (`cargo xtask check-formats`).
pub const UPDATE_MANIFEST_FORMAT_VERSION: u32 = 1;

/// Largest envelope accepted, in bytes.
pub const MAX_ENVELOPE: usize = 64 * 1024;

/// Largest archive a manifest may name, in bytes.
pub const MAX_ARCHIVE: u64 = 2 * 1024 * 1024 * 1024;

/// The field list of the signed manifest, in document order, for `cargo xtask check-formats`: a field added,
/// renamed or moved changes it.
#[must_use]
pub fn update_manifest_schema_fingerprint() -> &'static str {
    "envelope:signed,signature;manifest:format,version,protocol,min_launcher,halt,message,platforms;\
     platform:url,size,sha256"
}

/// The keys and signing context a game trusts for its update manifests.
///
/// One key normally; two while the game rotates from the current key to its successor
/// ([`MAX_TRUSTED_KEYS`], the same limit as signed content). A manifest verifies when either key signed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trust {
    /// Ed25519 public keys, one or two.
    pub keys: Vec<[u8; 32]>,
    /// Bytes signed in front of the manifest text; not empty.
    pub context: Vec<u8>,
}

impl Trust {
    /// Trust `keys` under `context`.
    ///
    /// # Errors
    /// [`ManifestError::NoKey`] for no key; [`ManifestError::TrustSetup`] for more than [`MAX_TRUSTED_KEYS`], a
    /// repeated key or an empty context.
    pub fn new(keys: Vec<[u8; 32]>, context: impl Into<Vec<u8>>) -> Result<Self, ManifestError> {
        let trust = Self {
            keys,
            context: context.into(),
        };
        trust.validate()?;
        Ok(trust)
    }

    /// Trust keys written as `ed25519:<64 hex digits>` (the text `regia assets keygen` prints) under `context`.
    ///
    /// # Errors
    /// As [`Trust::new`], plus [`ManifestError::TrustSetup`] naming a key that does not parse.
    pub fn from_key_texts(texts: &[&str], context: impl Into<Vec<u8>>) -> Result<Self, ManifestError> {
        let keys = texts
            .iter()
            .map(|text| parse_public_key(text).map_err(ManifestError::TrustSetup))
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(keys, context)
    }

    /// Checks the rules [`Trust::new`] enforces, for a `Trust` built field by field.
    ///
    /// # Errors
    /// As [`Trust::new`].
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.keys.is_empty() {
            return Err(ManifestError::NoKey);
        }
        if self.keys.len() > MAX_TRUSTED_KEYS {
            return Err(ManifestError::TrustSetup(format!(
                "{} trusted update keys; at most {MAX_TRUSTED_KEYS} (the current key and its successor)",
                self.keys.len()
            )));
        }
        if self.keys.len() == 2 && self.keys[0] == self.keys[1] {
            return Err(ManifestError::TrustSetup(
                "the same update key is trusted twice".to_owned(),
            ));
        }
        if self.context.is_empty() {
            return Err(ManifestError::TrustSetup(
                "the update signing context is empty".to_owned(),
            ));
        }
        Ok(())
    }
}

/// One platform's archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    /// Where to download it: `https://`, or `http://127.0.0.1:<port>/` for a local test server.
    pub url: String,
    /// Exact size in bytes.
    pub size: u64,
    /// SHA-256 of the whole archive.
    pub sha256: [u8; 32],
}

impl Artifact {
    /// What kind of archive the URL names, from its path suffix (query and fragment ignored, case-sensitive).
    #[must_use]
    pub fn kind(&self) -> Option<ArchiveKind> {
        let path = self.url.split(['?', '#']).next().unwrap_or("");
        if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
            Some(ArchiveKind::TarGz)
        } else if path.ends_with(".zip") {
            Some(ArchiveKind::Zip)
        } else {
            None
        }
    }
}

/// Archive formats the installer unpacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    /// A gzip-compressed tarball (`.tar.gz`, `.tgz`).
    TarGz,
    /// A zip with stored or deflated entries (`.zip`).
    Zip,
}

/// A verified manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    /// The release version.
    pub version: Version,
    /// The network protocol of that release (informational: a menu may show it).
    pub protocol: u32,
    /// The oldest launcher that may install this release by itself.
    pub min_launcher: Version,
    /// Kill switch: when true, nothing is downloaded or installed.
    pub halt: bool,
    /// Optional one-line message from the release owner (shown with the halt).
    pub message: String,
    /// Archives by platform key ([`platform_key`]).
    pub platforms: BTreeMap<String, Artifact>,
}

/// This build's platform key: `<os>-<arch>` from [`std::env::consts`], for example `linux-x86_64`,
/// `linux-aarch64`, `windows-x86_64`, `macos-aarch64`, `android-aarch64` or `ios-aarch64`. A manifest names its
/// archives by these keys.
#[must_use]
pub fn platform_key() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Why a manifest was refused. Display gives a player-facing next step without field names;
/// Debug retains the diagnostic detail. Neither includes the manifest itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// Larger than [`MAX_ENVELOPE`].
    TooLarge,
    /// Not the envelope shape.
    Envelope(&'static str),
    /// The signature is missing, malformed or does not verify with a trusted key.
    BadSignature,
    /// This build trusts no key, so it cannot trust any manifest.
    NoKey,
    /// The game's trust settings are wrong (too many keys, a repeated or malformed key, an empty context).
    TrustSetup(String),
    /// Signed, but a field is wrong.
    Field(&'static str),
    /// Signed by a trusted key with a newer format than this launcher reads.
    NewerFormat(u64),
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => f.write_str(
                "the update information is too large. Try again later; if this continues, report it with update.log",
            ),
            Self::Envelope(_) | Self::Field(_) => f.write_str(
                "the update information could not be read. Try again later; if this continues, report it with update.log",
            ),
            Self::BadSignature => f.write_str(
                "the update information could not be verified as an official release. Report this with update.log",
            ),
            Self::NoKey | Self::TrustSetup(_) => f.write_str(
                "this copy cannot verify automatic updates. Download the latest release from the game's download page",
            ),
            Self::NewerFormat(_) => f.write_str(
                "this launcher is too old to read the update information. Download the latest release from the game's download page",
            ),
        }
    }
}

impl std::error::Error for ManifestError {}

/// Checks the envelope's signature under `trust` and parses the manifest inside.
///
/// # Errors
/// [`ManifestError`]: the size cap, the trust settings, the envelope shape, the signature (no trusted key
/// verifies `context || signed`), then the signed fields.
pub fn verify(envelope: &[u8], trust: &Trust) -> Result<Manifest, ManifestError> {
    if envelope.len() > MAX_ENVELOPE {
        return Err(ManifestError::TooLarge);
    }
    trust.validate()?;
    // A flat object of strings, never a `serde_json::Value`: the unsigned bytes are attacker-controlled, and
    // a Value read of serde_json's raw-value key restarts the depth limit for each nested layer
    // (RUSTSEC-2026-0650), so a 64 KiB envelope could overflow the stack. A string-to-string map has no
    // recursion and refuses arrays, numbers and nested members outright.
    let object: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(envelope).map_err(|_| ManifestError::Envelope("not an object of strings"))?;
    let signed = object
        .get("signed")
        .ok_or(ManifestError::Envelope("no signed text"))?;
    let signature = object.get("signature").ok_or(ManifestError::BadSignature)?;
    let signature = hex::decode::<64>(signature).ok_or(ManifestError::BadSignature)?;
    let mut message = Vec::with_capacity(trust.context.len() + signed.len());
    message.extend_from_slice(&trust.context);
    message.extend_from_slice(signed.as_bytes());
    let verified = trust.keys.iter().any(|key| {
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
            .verify(&message, &signature)
            .is_ok()
    });
    if !verified {
        return Err(ManifestError::BadSignature);
    }
    parse_signed(signed)
}

fn parse_signed(text: &str) -> Result<Manifest, ManifestError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| ManifestError::Field("not JSON"))?;
    let object = value.as_object().ok_or(ManifestError::Field("not an object"))?;
    let format = object
        .get("format")
        .and_then(|v| v.as_u64())
        .ok_or(ManifestError::Field("format"))?;
    if format > FORMAT {
        return Err(ManifestError::NewerFormat(format));
    }
    if format != FORMAT {
        return Err(ManifestError::Field("format"));
    }
    let version = version_field(object.get("version")).ok_or(ManifestError::Field("version"))?;
    let protocol = object
        .get("protocol")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(ManifestError::Field("protocol"))?;
    let min_launcher =
        version_field(object.get("min_launcher")).ok_or(ManifestError::Field("min_launcher"))?;
    let halt = match object.get("halt") {
        None | Some(serde_json::Value::Null) => false,
        Some(value) => value.as_bool().ok_or(ManifestError::Field("halt"))?,
    };
    let message = match object.get("message") {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(value) => one_line(value.as_str().ok_or(ManifestError::Field("message"))?),
    };
    let mut platforms = BTreeMap::new();
    let listed = object
        .get("platforms")
        .and_then(|v| v.as_object())
        .ok_or(ManifestError::Field("platforms"))?;
    for (key, entry) in listed {
        if key.is_empty()
            || key.len() > 40
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(ManifestError::Field("platform name"));
        }
        platforms.insert(key.clone(), artifact(entry)?);
    }
    Ok(Manifest {
        version,
        protocol,
        min_launcher,
        halt,
        message,
        platforms,
    })
}

fn artifact(value: &serde_json::Value) -> Result<Artifact, ManifestError> {
    let object = value.as_object().ok_or(ManifestError::Field("platform entry"))?;
    let url = object
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or(ManifestError::Field("url"))?;
    if !url_acceptable(url) {
        return Err(ManifestError::Field("url"));
    }
    let size = object
        .get("size")
        .and_then(|v| v.as_u64())
        .ok_or(ManifestError::Field("size"))?;
    if size == 0 || size > MAX_ARCHIVE {
        return Err(ManifestError::Field("size"));
    }
    let sha256 = object
        .get("sha256")
        .and_then(|v| v.as_str())
        .and_then(hex::decode::<32>)
        .ok_or(ManifestError::Field("sha256"))?;
    let artifact = Artifact {
        url: url.to_owned(),
        size,
        sha256,
    };
    if artifact.kind().is_none() {
        return Err(ManifestError::Field("archive type"));
    }
    Ok(artifact)
}

/// An archive URL: printable ASCII with no spaces, at most 2048 bytes, `https://`, or `http://127.0.0.1:<port>/`
/// for a local test server (only a trusted key can sign one, and the fetch layer decides whether it connects to
/// it). The loopback form needs a port number and then `/`: a bare prefix match would accept
/// `http://127.0.0.1:@host/`, which a URL parser reads as plain http to `host`.
#[must_use]
pub fn url_acceptable(url: &str) -> bool {
    let printable = !url.is_empty() && url.len() <= 2048 && url.bytes().all(|b| b.is_ascii_graphic());
    printable && (url.starts_with("https://") || loopback_test_url(url))
}

/// `http://127.0.0.1:<port>/...` with a port from 1 to 65535.
fn loopback_test_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let port_ok = rest[..digits].parse::<u16>().is_ok_and(|port| port != 0);
    port_ok && rest[digits..].starts_with('/')
}

fn version_field(value: Option<&serde_json::Value>) -> Option<Version> {
    parse_version(value?.as_str()?)
}

/// Semver with an optional leading `v`; surrounding white space is ignored.
#[must_use]
pub fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim();
    let bare = text.strip_prefix('v').unwrap_or(text);
    Version::parse(bare).ok()
}

/// The part of a version that orders releases: semver precedence ignores build metadata, so `1.2.0+linux` and
/// `1.2.0+b8` are the same release. `Prerelease` orders an empty prerelease after any non-empty one.
fn precedence(v: &Version) -> (u64, u64, u64, &Prerelease) {
    (v.major, v.minor, v.patch, &v.pre)
}

/// Whether `offered` is a newer release than `current`: semver precedence only (build metadata
/// such as `+linux` never makes a release newer), and a prerelease only for a prerelease build.
#[must_use]
pub fn is_newer(offered: &Version, current: &Version) -> bool {
    precedence(offered) > precedence(current) && (offered.pre.is_empty() || !current.pre.is_empty())
}

fn one_line(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// What to do with a verified manifest on this install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The installed version is the newest (or newer).
    UpToDate,
    /// The release owner stopped updates (kill switch). The text is their message.
    Halted(String),
    /// A newer version exists, but not for this platform.
    NoBuild(Version),
    /// A newer version exists, but this launcher is older than the manifest allows.
    LauncherTooOld(Version),
    /// This version failed to start here before; it is not installed again.
    KnownBad(Version),
    /// Download and install this.
    Install(Version, Artifact),
}

/// Compares `manifest` with the running version and the launcher's own version.
///
/// A prerelease is offered only to a build that is itself a prerelease. `bad` is the version
/// that was rolled back last, if any; it matches the offer by precedence, so a rebuild that only changes build
/// metadata stays refused. A halt reaches every install that is not newer than the version it names, the
/// installed release itself included: halting a bad release tells the players who already run it (and they keep
/// running it).
#[must_use]
pub fn decide(
    manifest: &Manifest,
    current: &Version,
    launcher: &Version,
    platform: &str,
    bad: Option<&Version>,
) -> Decision {
    let offered_to_this_build = manifest.version.pre.is_empty() || !current.pre.is_empty();
    if manifest.halt && offered_to_this_build && precedence(current) <= precedence(&manifest.version) {
        return Decision::Halted(manifest.message.clone());
    }
    if !is_newer(&manifest.version, current) {
        return Decision::UpToDate;
    }
    if bad.is_some_and(|bad| precedence(bad) == precedence(&manifest.version)) {
        return Decision::KnownBad(manifest.version.clone());
    }
    if precedence(launcher) < precedence(&manifest.min_launcher) {
        return Decision::LauncherTooOld(manifest.version.clone());
    }
    match manifest.platforms.get(platform) {
        Some(artifact) => Decision::Install(manifest.version.clone(), artifact.clone()),
        None => Decision::NoBuild(manifest.version.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sign::{SigningKey, sign_manifest};

    /// `verify` under the default context with one key, or none.
    fn verify_with(envelope: &[u8], key: Option<&[u8; 32]>) -> Result<Manifest, ManifestError> {
        let trust = Trust {
            keys: key.into_iter().copied().collect(),
            context: DEFAULT_CONTEXT.to_vec(),
        };
        verify(envelope, &trust)
    }

    fn key() -> SigningKey {
        SigningKey::from_seed(&[7u8; 32]).unwrap_or_else(|err| panic!("{err}"))
    }

    fn body(version: &str, extra: &str) -> String {
        format!(
            r#"{{"format":1,"version":"{version}","protocol":17,"min_launcher":"0.0.1"{extra},"platforms":{{"linux-x86_64":{{"url":"https://example.invalid/partner-game-v{version}-linux-x86_64.tar.gz","size":10,"sha256":"{}"}}}}}}"#,
            "ab".repeat(32)
        )
    }

    fn signed(text: &str) -> Vec<u8> {
        sign_manifest(&key(), DEFAULT_CONTEXT, text).into_bytes()
    }

    #[test]
    fn newer_means_precedence_without_build_metadata() {
        let v = |t: &str| parse_version(t).unwrap_or_else(|| panic!("{t}"));
        assert!(is_newer(&v("1.2.4"), &v("1.2.3")));
        assert!(
            !is_newer(&v("1.2.3+linux"), &v("1.2.3")),
            "build metadata is not a newer release"
        );
        assert!(!is_newer(&v("1.2.3+b"), &v("1.2.3+a")));
        assert!(is_newer(&v("1.2.4"), &v("1.2.3+linux")));
        assert!(
            !is_newer(&v("1.2.4-rc1"), &v("1.2.3")),
            "no prerelease for a stable build"
        );
        assert!(is_newer(&v("1.2.4-rc1"), &v("1.2.3-rc1")));
        assert!(is_newer(&v("1.2.4"), &v("1.2.4-rc2")));
        assert!(!is_newer(&v("1.2.2"), &v("1.2.3")), "never a downgrade");
    }

    #[test]
    fn a_signed_manifest_verifies_and_parses() {
        let pk = key().public_key();
        let manifest =
            verify_with(&signed(&body("0.1.1", "")), Some(&pk)).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.version, Version::new(0, 1, 1));
        assert_eq!(manifest.protocol, 17);
        assert!(!manifest.halt);
        let art = &manifest.platforms["linux-x86_64"];
        assert_eq!(art.size, 10);
        assert_eq!(art.sha256, [0xab; 32]);
        assert_eq!(art.kind(), Some(ArchiveKind::TarGz));
    }

    #[test]
    fn unsigned_tampered_and_foreign_key_manifests_are_refused() {
        let pk = key().public_key();
        let text = body("0.1.1", "");
        let unsigned = serde_json::json!({ "signed": text }).to_string();
        assert_eq!(
            verify_with(unsigned.as_bytes(), Some(&pk)),
            Err(ManifestError::BadSignature)
        );

        let envelope = String::from_utf8(signed(&text)).unwrap_or_default();
        let tampered = envelope.replace("0.1.1", "0.1.2");
        assert_eq!(
            verify_with(tampered.as_bytes(), Some(&pk)),
            Err(ManifestError::BadSignature)
        );

        let other = SigningKey::from_seed(&[9u8; 32]).unwrap_or_else(|err| panic!("{err}"));
        let foreign = sign_manifest(&other, DEFAULT_CONTEXT, &text);
        assert_eq!(
            verify_with(foreign.as_bytes(), Some(&pk)),
            Err(ManifestError::BadSignature)
        );

        let short = serde_json::json!({ "signed": text, "signature": "abcd" }).to_string();
        assert_eq!(
            verify_with(short.as_bytes(), Some(&pk)),
            Err(ManifestError::BadSignature)
        );

        assert_eq!(verify_with(&signed(&text), None), Err(ManifestError::NoKey));
        assert!(matches!(
            verify_with(b"<html>", Some(&pk)),
            Err(ManifestError::Envelope(_))
        ));
        let huge = vec![b' '; MAX_ENVELOPE + 1];
        assert_eq!(verify_with(&huge, Some(&pk)), Err(ManifestError::TooLarge));
    }

    /// `layers` objects keyed by serde_json's raw-value token, each holding the next layer as an escaped
    /// string inside 120 array levels: every layer is parsed by a fresh deserializer with its own depth limit.
    fn raw_value_nest(layers: usize) -> String {
        let mut nested = "1".to_string();
        for _ in 0..layers {
            let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
                .replace('\\', "\\u005c")
                .replace('"', "\\u0022");
            nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
        }
        nested
    }

    #[test]
    fn a_deeply_nested_unsigned_envelope_is_refused_on_a_small_stack() {
        let pk = key().public_key();
        let mut layers = 1;
        while raw_value_nest(layers + 1).len() <= MAX_ENVELOPE {
            layers += 1;
        }
        let nest = raw_value_nest(layers);
        assert!(
            layers > 40 && nest.len() <= MAX_ENVELOPE,
            "{layers} layers, {} bytes",
            nest.len()
        );
        let as_member = format!(
            r#"{{"signed":"x","signature":"{}","extra":{nest}}}"#,
            "0".repeat(128)
        );
        let valid = signed(&body("0.1.1", ""));
        // A 256 KiB stack holds a legitimate check; the nest must be refused without a stack overflow,
        // which would abort the whole process rather than fail this test.
        let outcome = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                (
                    verify_with(&valid, Some(&pk)).is_ok(),
                    verify_with(nest.as_bytes(), Some(&pk)),
                    verify_with(as_member.as_bytes(), Some(&pk)),
                )
            })
            .unwrap_or_else(|err| panic!("{err}"))
            .join()
            .unwrap_or_else(|_| panic!("the check panicked"));
        assert!(outcome.0, "the legitimate envelope verifies");
        assert!(
            matches!(outcome.1, Err(ManifestError::Envelope(_))),
            "{:?}",
            outcome.1
        );
        assert!(
            matches!(outcome.2, Err(ManifestError::Envelope(_))),
            "{:?}",
            outcome.2
        );
    }

    #[test]
    fn signature_without_the_context_prefix_does_not_verify() {
        let pk = key().public_key();
        let text = body("0.1.1", "");
        let raw = key().sign_raw(text.as_bytes());
        let envelope = serde_json::json!({ "signed": text, "signature": hex::encode(&raw) }).to_string();
        assert_eq!(
            verify_with(envelope.as_bytes(), Some(&pk)),
            Err(ManifestError::BadSignature)
        );
    }

    #[test]
    fn signed_but_wrong_fields_are_refused() {
        let pk = key().public_key();
        let bad_hash = body("0.1.1", "").replace(&"ab".repeat(32), "xyz");
        assert_eq!(
            verify_with(&signed(&bad_hash), Some(&pk)),
            Err(ManifestError::Field("sha256"))
        );
        let plain_http = body("0.1.1", "").replace("https://example.invalid", "http://example.invalid");
        assert_eq!(
            verify_with(&signed(&plain_http), Some(&pk)),
            Err(ManifestError::Field("url"))
        );
        let exe = body("0.1.1", "").replace(".tar.gz", ".exe");
        assert_eq!(
            verify_with(&signed(&exe), Some(&pk)),
            Err(ManifestError::Field("archive type"))
        );
        let newer = body("0.1.1", "").replace("\"format\":1", "\"format\":2");
        assert_eq!(
            verify_with(&signed(&newer), Some(&pk)),
            Err(ManifestError::NewerFormat(2))
        );
        let junk_version = body("not-semver", "");
        assert_eq!(
            verify_with(&signed(&junk_version), Some(&pk)),
            Err(ManifestError::Field("version"))
        );
        let zero = body("0.1.1", "").replace("\"size\":10", "\"size\":0");
        assert_eq!(
            verify_with(&signed(&zero), Some(&pk)),
            Err(ManifestError::Field("size"))
        );
    }

    /// The plan for a bad first stable release: halt the version the players already run, so
    /// its launchers say why and keep starting it. A halt of an older release stays silent on
    /// a newer install, and a halt never asks for an install.
    #[test]
    fn a_halt_of_the_installed_version_reaches_its_players() {
        let pk = key().public_key();
        let v = |s: &str| parse_version(s).unwrap_or_else(|| panic!("{s}"));
        let halted = verify_with(
            &signed(&body("0.2.0", r#","halt":true,"message":"wait for 0.2.1""#)),
            Some(&pk),
        )
        .unwrap_or_else(|err| panic!("{err}"));
        for installed in ["0.2.0", "0.2.0+linux", "0.1.0"] {
            assert_eq!(
                decide(&halted, &v(installed), &v("0.2.0"), "linux-x86_64", None),
                Decision::Halted("wait for 0.2.1".into()),
                "{installed}"
            );
        }
        // Known bad here, or a launcher too old: the halt still says why nothing happens.
        assert_eq!(
            decide(
                &halted,
                &v("0.2.0"),
                &v("0.2.0"),
                "linux-x86_64",
                Some(&v("0.2.0"))
            ),
            Decision::Halted("wait for 0.2.1".into())
        );
        for newer in ["0.2.1", "0.3.0"] {
            assert_eq!(
                decide(&halted, &v(newer), &v(newer), "linux-x86_64", None),
                Decision::UpToDate,
                "{newer}"
            );
        }
        // A pre-release build of the same version (an RC) is older than the release: halted.
        assert_eq!(
            decide(&halted, &v("0.2.0-rc.5"), &v("0.2.0-rc.5"), "linux-x86_64", None),
            Decision::Halted("wait for 0.2.1".into())
        );
        // A halted pre-release is for pre-release builds only, like an unhalted one.
        let rc = verify_with(&signed(&body("0.3.0-rc.1", r#","halt":true"#)), Some(&pk))
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            decide(&rc, &v("0.2.0"), &v("0.2.0"), "linux-x86_64", None),
            Decision::UpToDate
        );
        assert_eq!(
            decide(&rc, &v("0.3.0-rc.1"), &v("0.2.0"), "linux-x86_64", None),
            Decision::Halted(String::new())
        );
        // An unhalted manifest of the installed version stays up to date (a replay after a halt).
        let plain = verify_with(&signed(&body("0.2.0", "")), Some(&pk)).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            decide(&plain, &v("0.2.0"), &v("0.2.0"), "linux-x86_64", None),
            Decision::UpToDate
        );
    }

    #[test]
    fn decisions_cover_halt_bad_old_launcher_and_platform() {
        let pk = key().public_key();
        let m = verify_with(&signed(&body("0.2.0", "")), Some(&pk)).unwrap_or_else(|err| panic!("{err}"));
        let v = |s: &str| parse_version(s).unwrap_or_else(|| panic!("{s}"));
        let current = v("0.1.0");
        assert!(matches!(
            decide(&m, &current, &current, "linux-x86_64", None),
            Decision::Install(..)
        ));
        assert_eq!(
            decide(&m, &v("0.2.0"), &current, "linux-x86_64", None),
            Decision::UpToDate
        );
        assert_eq!(
            decide(&m, &v("0.3.0"), &current, "linux-x86_64", None),
            Decision::UpToDate
        );
        assert_eq!(
            decide(&m, &current, &current, "windows-x86_64", None),
            Decision::NoBuild(v("0.2.0"))
        );
        assert_eq!(
            decide(&m, &current, &current, "linux-x86_64", Some(&v("0.2.0"))),
            Decision::KnownBad(v("0.2.0"))
        );
        assert!(matches!(
            decide(&m, &current, &current, "linux-x86_64", Some(&v("0.1.5"))),
            Decision::Install(..)
        ));

        let halted = verify_with(
            &signed(&body("0.2.0", r#","halt":true,"message":"bad build\nsorry""#)),
            Some(&pk),
        )
        .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            decide(&halted, &current, &current, "linux-x86_64", None),
            Decision::Halted("bad buildsorry".into())
        );

        let strict = verify_with(
            &signed(&body("0.2.0", "").replace("\"min_launcher\":\"0.0.1\"", "\"min_launcher\":\"0.1.5\"")),
            Some(&pk),
        )
        .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            decide(&strict, &current, &current, "linux-x86_64", None),
            Decision::LauncherTooOld(v("0.2.0"))
        );

        let pre =
            verify_with(&signed(&body("0.2.0-rc.1", "")), Some(&pk)).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            decide(&pre, &current, &current, "linux-x86_64", None),
            Decision::UpToDate
        );
        assert!(matches!(
            decide(&pre, &v("0.2.0-rc.0"), &current, "linux-x86_64", None),
            Decision::Install(..)
        ));
    }

    // ---- Edge cases for the parser, on synthetic manifests signed with the throw-away key ----

    /// The required manifest fields, without `platforms`.
    fn base_map() -> serde_json::Map<String, serde_json::Value> {
        let mut m = serde_json::Map::new();
        m.insert("format".into(), serde_json::json!(1));
        m.insert("version".into(), serde_json::json!("0.1.1"));
        m.insert("protocol".into(), serde_json::json!(17));
        m.insert("min_launcher".into(), serde_json::json!("0.0.1"));
        m
    }

    /// A valid artifact entry.
    fn artifact_map() -> serde_json::Map<String, serde_json::Value> {
        let mut a = serde_json::Map::new();
        a.insert(
            "url".into(),
            serde_json::json!("https://example.invalid/partner-game-v0.1.1-linux-x86_64.tar.gz"),
        );
        a.insert("size".into(), serde_json::json!(10));
        a.insert("sha256".into(), serde_json::json!("ab".repeat(32)));
        a
    }

    /// A manifest whose `platforms` holds `names`, each with a valid artifact.
    fn map_for(names: &[&str]) -> serde_json::Map<String, serde_json::Value> {
        let mut platforms = serde_json::Map::new();
        for &name in names {
            platforms.insert(name.to_owned(), serde_json::Value::Object(artifact_map()));
        }
        let mut m = base_map();
        m.insert("platforms".into(), serde_json::Value::Object(platforms));
        m
    }

    /// A valid manifest for this build's platform.
    fn default_map() -> serde_json::Map<String, serde_json::Value> {
        let platform = platform_key();
        map_for(&[platform.as_str()])
    }

    /// A manifest with this build's artifact entry changed by `change`.
    fn map_with_artifact(
        change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut artifact = artifact_map();
        change(&mut artifact);
        let mut platforms = serde_json::Map::new();
        platforms.insert(platform_key(), serde_json::Value::Object(artifact));
        let mut m = base_map();
        m.insert("platforms".into(), serde_json::Value::Object(platforms));
        m
    }

    /// A manifest with one field of this build's artifact entry set to `value`.
    fn map_with_field(field: &str, value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        map_with_artifact(|a| {
            a.insert(field.to_owned(), value);
        })
    }

    /// A manifest with one field of this build's artifact entry missing.
    fn map_without_field(field: &str) -> serde_json::Map<String, serde_json::Value> {
        map_with_artifact(|a| {
            a.remove(field);
        })
    }

    /// Sign `map` with the throw-away key and verify it against its public half.
    fn check(map: &serde_json::Map<String, serde_json::Value>) -> Result<Manifest, ManifestError> {
        let text = serde_json::Value::Object(map.clone()).to_string();
        verify_with(&signed(&text), Some(&key().public_key()))
    }

    #[test]
    fn version_numbers_compare_numerically_at_every_level() {
        let v = |t: &str| parse_version(t).unwrap_or_else(|| panic!("{t}"));
        assert!(is_newer(&v("1.10.0"), &v("1.9.0")), "10 > 9, not text order");
        assert!(is_newer(&v("1.0.10"), &v("1.0.9")));
        assert!(!is_newer(&v("1.9.0"), &v("1.10.0")));
        assert!(!is_newer(&v("1.0.9"), &v("1.0.10")));
        assert!(
            is_newer(&v("2.0.0"), &v("1.99.99")),
            "a higher major beats every lower field"
        );
        assert!(!is_newer(&v("1.99.99"), &v("2.0.0")));
        assert!(!is_newer(&v("1.2.3"), &v("1.2.3")), "equal is not newer");
        assert!(
            !is_newer(&v("1.2.3+later"), &v("1.2.3+early")),
            "metadata never counts"
        );
    }

    #[test]
    fn prerelease_precedence_follows_the_semver_rules() {
        let v = |t: &str| parse_version(t).unwrap_or_else(|| panic!("{t}"));
        // The release replaces its own prerelease, never the other way round.
        assert!(is_newer(&v("1.2.3"), &v("1.2.3-rc.1")));
        assert!(!is_newer(&v("1.2.3-rc.1"), &v("1.2.3")));
        // Numeric identifiers compare numerically: 10 > 2.
        assert!(is_newer(&v("1.0.0-10"), &v("1.0.0-2")));
        assert!(!is_newer(&v("1.0.0-2"), &v("1.0.0-10")));
        // A longer identifier list wins: alpha.1 > alpha.
        assert!(is_newer(&v("1.0.0-alpha.1"), &v("1.0.0-alpha")));
        assert!(!is_newer(&v("1.0.0-alpha"), &v("1.0.0-alpha.1")));
        // Identifiers compare left to right, alphabetically when both are words.
        assert!(is_newer(&v("1.0.0-beta.alpha"), &v("1.0.0-alpha.beta")));
        assert!(!is_newer(&v("1.0.0-alpha.beta"), &v("1.0.0-beta.alpha")));
        // Numeric identifiers sort below word identifiers.
        assert!(is_newer(&v("1.0.0-alpha"), &v("1.0.0-2")));
        assert!(!is_newer(&v("1.0.0-2"), &v("1.0.0-alpha")));
        // An equal prerelease is not newer.
        assert!(!is_newer(&v("1.0.0-rc.1"), &v("1.0.0-rc.1")));
        // A prerelease is offered to a prerelease build only (rest covered above).
        assert!(is_newer(&v("1.0.1-rc.1"), &v("1.0.0-rc.1")));
        assert!(!is_newer(&v("1.0.1-rc.1"), &v("1.0.0")));
    }

    #[test]
    fn parse_version_takes_semver_with_optional_v_and_space() {
        assert_eq!(parse_version("1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_version("v1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_version(" 1.2.3 "), Some(Version::new(1, 2, 3)));
        assert_eq!(
            parse_version("1.2.3\n"),
            Some(Version::new(1, 2, 3)),
            "a VERSION file line"
        );
        assert_eq!(
            parse_version("1.2.3+b").map(|parsed| parsed.to_string()),
            Some("1.2.3+b".to_owned()),
            "build metadata is kept but never compared"
        );
        for bad in [
            "", " ", "V1.2.3", "vv1.2.3", "1.2", "1.2.3.4", "01.2.3", "1.02.3", "1.2.3-", "1.2.3+", "x.y.z",
        ] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
    }

    #[test]
    fn unknown_fields_are_ignored_at_every_level() {
        // In the manifest: a string, and a nested object.
        let mut m = default_map();
        m.insert("notes".into(), serde_json::json!("a future field"));
        m.insert("future".into(), serde_json::json!({ "list": [1, 2] }));
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.version, Version::new(0, 1, 1));
        assert_eq!(manifest.platforms.len(), 1);

        // In a platform entry.
        let m = map_with_field("sha512", serde_json::json!("ignored"));
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.platforms[&platform_key()].size, 10);

        // In the envelope, next to the signature (which may be upper-case hex: decode is either case).
        let text = serde_json::Value::Object(default_map()).to_string();
        let message = [DEFAULT_CONTEXT, text.as_bytes()].concat();
        let envelope = serde_json::json!({
            "signed": text,
            "signature": hex::encode(&key().sign_raw(&message)).to_uppercase(),
            "channel": "stable",
        })
        .to_string();
        assert!(verify_with(envelope.as_bytes(), Some(&key().public_key())).is_ok());
    }

    #[test]
    fn halt_and_message_default_when_absent_or_null() {
        let manifest = check(&default_map()).unwrap_or_else(|err| panic!("{err}"));
        assert!(!manifest.halt);
        assert_eq!(manifest.message, "");

        let mut m = default_map();
        m.insert("halt".into(), serde_json::json!(null));
        m.insert("message".into(), serde_json::json!(null));
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert!(!manifest.halt);
        assert_eq!(manifest.message, "");

        m.insert("halt".into(), serde_json::json!("yes"));
        assert_eq!(check(&m), Err(ManifestError::Field("halt")));
        m.insert("halt".into(), serde_json::json!(2));
        assert_eq!(check(&m), Err(ManifestError::Field("halt")));
        m.insert("halt".into(), serde_json::json!(true));
        m.insert("message".into(), serde_json::json!(7));
        assert_eq!(check(&m), Err(ManifestError::Field("message")));
    }

    #[test]
    fn long_messages_are_shortened_and_control_characters_removed() {
        let mut m = default_map();
        m.insert("message".into(), serde_json::json!("x".repeat(250)));
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.message, "x".repeat(200));

        let mut m = default_map();
        m.insert(
            "message".into(),
            serde_json::json!(format!("a\tb\nc\rd{}", "y".repeat(300))),
        );
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.message.len(), 200);
        assert!(manifest.message.starts_with("abcd"));
        assert!(!manifest.message.contains('\t'));
        assert!(!manifest.message.contains('\n'));
        assert!(!manifest.message.contains('\r'));
    }

    #[test]
    fn a_manifest_without_this_platforms_archive_offers_no_build() {
        let v = |s: &str| parse_version(s).unwrap_or_else(|| panic!("{s}"));
        let current = v("0.1.0");

        // An empty platforms map parses; there is simply nothing to install.
        let empty = check(&map_for(&[])).unwrap_or_else(|err| panic!("{err}"));
        assert!(empty.platforms.is_empty());
        assert_eq!(
            decide(&empty, &current, &current, &platform_key(), None),
            Decision::NoBuild(Version::new(0, 1, 1))
        );

        // Another platform's archive is not this platform's.
        let foreign = if platform_key() == "windows-x86_64" {
            "linux-x86_64"
        } else {
            "windows-x86_64"
        };
        let other = check(&map_for(&[foreign])).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            decide(&other, &current, &current, &platform_key(), None),
            Decision::NoBuild(Version::new(0, 1, 1))
        );
        assert!(matches!(
            decide(&other, &current, &current, foreign, None),
            Decision::Install(..)
        ));

        // This build's key is matched exactly, not by prefix.
        let mine = check(&default_map()).unwrap_or_else(|err| panic!("{err}"));
        assert!(matches!(
            decide(&mine, &current, &current, &platform_key(), None),
            Decision::Install(..)
        ));
        let platform = platform_key();
        let near = check(&map_for(&[&format!("{platform}-x")])).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            decide(&near, &current, &current, &platform_key(), None),
            Decision::NoBuild(Version::new(0, 1, 1))
        );
    }

    #[test]
    fn platforms_must_be_an_object_of_objects() {
        let mut m = base_map();
        m.insert("platforms".into(), serde_json::json!([]));
        assert_eq!(check(&m), Err(ManifestError::Field("platforms")), "an array");
        m.insert("platforms".into(), serde_json::json!("linux-x86_64"));
        assert_eq!(check(&m), Err(ManifestError::Field("platforms")), "a string");
        assert_eq!(
            check(&base_map()),
            Err(ManifestError::Field("platforms")),
            "missing"
        );

        let mut platforms = serde_json::Map::new();
        platforms.insert(platform_key(), serde_json::json!(5));
        m.insert("platforms".into(), serde_json::Value::Object(platforms));
        assert_eq!(
            check(&m),
            Err(ManifestError::Field("platform entry")),
            "not an object"
        );
        let mut platforms = serde_json::Map::new();
        platforms.insert(platform_key(), serde_json::json!([]));
        m.insert("platforms".into(), serde_json::Value::Object(platforms));
        assert_eq!(
            check(&m),
            Err(ManifestError::Field("platform entry")),
            "an array entry"
        );
    }

    #[test]
    fn platform_names_use_a_limited_alphabet() {
        let max = "x".repeat(40);
        let over = "x".repeat(41);
        for name in ["a", "b-c_d", "linux-x86_64", "windows-x86_64", max.as_str()] {
            let manifest = check(&map_for(&[name])).unwrap_or_else(|err| panic!("{name}: {err}"));
            assert!(manifest.platforms.contains_key(name), "{name}");
        }
        for name in [
            "",
            "linux.x86_64",
            "linux x86_64",
            "linux/x86_64",
            "a+b",
            "léa",
            "a\nb",
            over.as_str(),
        ] {
            assert_eq!(
                check(&map_for(&[name])),
                Err(ManifestError::Field("platform name")),
                "{name:?}"
            );
        }
    }

    #[test]
    fn sha256_must_be_exactly_32_bytes_of_hex() {
        for wrong in [
            "a".repeat(63),
            "a".repeat(65),
            "a".repeat(128),
            "ag".repeat(32),
            String::new(),
        ] {
            let m = map_with_field("sha256", serde_json::json!(wrong));
            assert_eq!(
                check(&m),
                Err(ManifestError::Field("sha256")),
                "length {}",
                wrong.len()
            );
        }
        assert_eq!(
            check(&map_with_field("sha256", serde_json::json!(5))),
            Err(ManifestError::Field("sha256")),
            "not a string"
        );
        assert_eq!(
            check(&map_without_field("sha256")),
            Err(ManifestError::Field("sha256"))
        );

        // Upper-case hex decodes to the same bytes (either case is accepted)...
        let upper = "ab".repeat(32).to_uppercase();
        let m = map_with_field("sha256", serde_json::json!(upper));
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.platforms[&platform_key()].sha256, [0xab; 32]);
        // ...and surrounding white space is trimmed away, as for the key files.
        let padded = format!(" {} ", "ab".repeat(32));
        let m = map_with_field("sha256", serde_json::json!(padded));
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.platforms[&platform_key()].sha256, [0xab; 32]);
    }

    #[test]
    fn artifact_size_must_be_a_nonzero_u64_under_the_cap() {
        assert!(
            check(&map_with_field("size", serde_json::json!(MAX_ARCHIVE))).is_ok(),
            "at the cap"
        );
        for bad in [MAX_ARCHIVE + 1, u64::MAX] {
            let m = map_with_field("size", serde_json::json!(bad));
            assert_eq!(check(&m), Err(ManifestError::Field("size")), "{bad}");
        }
        assert!(check(&map_with_field("size", serde_json::json!(1))).is_ok());
        assert_eq!(
            check(&map_with_field("size", serde_json::json!(0))),
            Err(ManifestError::Field("size")),
            "an empty archive"
        );
        for bad in [
            serde_json::json!("10"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
        ] {
            let m = map_with_field("size", bad.clone());
            assert_eq!(check(&m), Err(ManifestError::Field("size")), "{bad}");
        }
        assert_eq!(
            check(&map_without_field("size")),
            Err(ManifestError::Field("size"))
        );
    }

    #[test]
    fn urls_must_be_https_printable_and_at_most_2048_bytes() {
        // Exactly 2048 bytes is fine.
        let stem = 2048 - "https://example.invalid/".len() - ".tar.gz".len();
        let url = format!("https://example.invalid/{}.tar.gz", "x".repeat(stem));
        assert_eq!(url.len(), 2048);
        let m = map_with_field("url", serde_json::json!(url));
        assert!(check(&m).is_ok());

        // One byte more, a space, a control character: not fine.
        let long = format!("https://example.invalid/{}.tar.gz", "x".repeat(stem + 1));
        for url in [
            long,
            "https://ex ample.invalid/x.tar.gz".to_owned(),
            "https://e.invalid/x\there.tar.gz".to_owned(),
        ] {
            let m = map_with_field("url", serde_json::json!(url));
            assert_eq!(
                check(&m),
                Err(ManifestError::Field("url")),
                "length {}",
                url.len()
            );
        }
        assert_eq!(
            check(&map_with_field("url", serde_json::json!(1))),
            Err(ManifestError::Field("url")),
            "not a string"
        );
        assert_eq!(check(&map_without_field("url")), Err(ManifestError::Field("url")));
    }

    #[test]
    fn the_archive_kind_comes_from_the_url_suffix() {
        for (url, kind) in [
            (
                "https://example.invalid/partner-game.tar.gz",
                Some(ArchiveKind::TarGz),
            ),
            (
                "https://example.invalid/partner-game.tgz",
                Some(ArchiveKind::TarGz),
            ),
            ("https://example.invalid/partner-game.zip", Some(ArchiveKind::Zip)),
            (
                "https://example.invalid/partner-game.tar.gz?token=1",
                Some(ArchiveKind::TarGz),
            ),
            (
                "https://example.invalid/partner-game.zip#sha",
                Some(ArchiveKind::Zip),
            ),
        ] {
            let m = map_with_field("url", serde_json::json!(url));
            let manifest = check(&m).unwrap_or_else(|err| panic!("{url}: {err}"));
            assert_eq!(manifest.platforms[&platform_key()].kind(), kind, "{url}");
        }
        // Not an archive the installer unpacks; the suffix is case-sensitive.
        for url in [
            "https://example.invalid/partner-game.exe",
            "https://example.invalid/partner-game.ZIP",
            "https://example.invalid/partner-game.tar.gz.bak",
            "https://example.invalid/partner-game",
        ] {
            let m = map_with_field("url", serde_json::json!(url));
            assert_eq!(check(&m), Err(ManifestError::Field("archive type")), "{url}");
        }
    }

    #[test]
    fn the_envelope_shape_and_signature_length() {
        let pk = key().public_key();
        let text = serde_json::Value::Object(default_map()).to_string();

        // A signature that is not exactly 128 hex digits never verifies.
        for len in [0usize, 127, 129, 130] {
            let envelope = serde_json::json!({ "signed": text, "signature": "0".repeat(len) }).to_string();
            assert_eq!(
                verify_with(envelope.as_bytes(), Some(&pk)),
                Err(ManifestError::BadSignature),
                "{len}"
            );
        }
        let envelope = serde_json::json!({ "signed": text, "signature": "g".repeat(128) }).to_string();
        assert_eq!(
            verify_with(envelope.as_bytes(), Some(&pk)),
            Err(ManifestError::BadSignature),
            "not hex"
        );

        // The envelope itself must be an object with a string "signed".
        let array = serde_json::json!([text]).to_string();
        assert!(
            matches!(
                verify_with(array.as_bytes(), Some(&pk)),
                Err(ManifestError::Envelope(_))
            ),
            "an array"
        );
        let missing = serde_json::json!({ "signature": "0".repeat(128) }).to_string();
        assert!(
            matches!(
                verify_with(missing.as_bytes(), Some(&pk)),
                Err(ManifestError::Envelope(_))
            ),
            "no signed text"
        );
        let number = serde_json::json!({ "signed": 5, "signature": "0".repeat(128) }).to_string();
        assert!(
            matches!(
                verify_with(number.as_bytes(), Some(&pk)),
                Err(ManifestError::Envelope(_))
            ),
            "signed is not a string"
        );

        // Every member is a string, even one the reader ignores, and the signature cannot rescue a tree.
        let message = [DEFAULT_CONTEXT, text.as_bytes()].concat();
        let good = hex::encode(&key().sign_raw(&message));
        for extra in [
            serde_json::json!(null),
            serde_json::json!(1),
            serde_json::json!([]),
            serde_json::json!({}),
        ] {
            let envelope =
                serde_json::json!({ "signed": text, "signature": good, "channel": extra }).to_string();
            assert!(
                matches!(
                    verify_with(envelope.as_bytes(), Some(&pk)),
                    Err(ManifestError::Envelope(_))
                ),
                "{extra}"
            );
        }
        let pair = serde_json::json!([text, good]).to_string();
        assert!(
            matches!(
                verify_with(pair.as_bytes(), Some(&pk)),
                Err(ManifestError::Envelope(_))
            ),
            "the two strings as an array"
        );

        // A correctly signed text that is not JSON: the signature is fine, the manifest is not.
        let message = [DEFAULT_CONTEXT, b"not json".as_slice()].concat();
        let envelope = serde_json::json!({
            "signed": "not json",
            "signature": hex::encode(&key().sign_raw(&message)),
        })
        .to_string();
        assert_eq!(
            verify_with(envelope.as_bytes(), Some(&pk)),
            Err(ManifestError::Field("not JSON"))
        );
    }

    #[test]
    fn an_envelope_at_the_size_limit_passes_one_more_byte_does_not() {
        let pk = key().public_key();
        let build = |pad: usize| {
            let mut m = default_map();
            m.insert("pad".into(), serde_json::json!("x".repeat(pad)));
            let text = serde_json::Value::Object(m).to_string();
            sign_manifest(&key(), DEFAULT_CONTEXT, &text).into_bytes()
        };
        let probe = build(0);
        let pad = MAX_ENVELOPE - probe.len();
        let exact = build(pad);
        assert_eq!(exact.len(), MAX_ENVELOPE, "pad {pad}");
        assert!(verify_with(&exact, Some(&pk)).is_ok());
        let mut over = exact;
        over.push(b' ');
        assert_eq!(verify_with(&over, Some(&pk)), Err(ManifestError::TooLarge));
    }

    #[test]
    fn wrong_field_types_are_refused_with_their_field_name() {
        let mut m = default_map();
        m.insert("version".into(), serde_json::json!(11));
        assert_eq!(check(&m), Err(ManifestError::Field("version")));
        m.insert("version".into(), serde_json::json!("0.1.1"));

        m.remove("min_launcher");
        assert_eq!(check(&m), Err(ManifestError::Field("min_launcher")));
        m.insert("min_launcher".into(), serde_json::json!(true));
        assert_eq!(check(&m), Err(ManifestError::Field("min_launcher")));
        m.insert("min_launcher".into(), serde_json::json!("v0.0.1"));

        m.insert("protocol".into(), serde_json::json!("17"));
        assert_eq!(check(&m), Err(ManifestError::Field("protocol")));
        m.insert("protocol".into(), serde_json::json!(u64::from(u32::MAX) + 1));
        assert_eq!(check(&m), Err(ManifestError::Field("protocol")), "over u32");
        m.remove("protocol");
        assert_eq!(check(&m), Err(ManifestError::Field("protocol")));
        m.insert("protocol".into(), serde_json::json!(17));

        for raw in [
            serde_json::json!(0),
            serde_json::json!("1"),
            serde_json::json!(1.5),
        ] {
            m.insert("format".into(), raw.clone());
            assert_eq!(check(&m), Err(ManifestError::Field("format")), "{raw}");
        }
        m.remove("format");
        assert_eq!(check(&m), Err(ManifestError::Field("format")));
        m.insert("format".into(), serde_json::json!(1));
        assert!(check(&m).is_ok(), "the map is valid again");
    }

    #[test]
    fn manifest_versions_may_carry_a_leading_v() {
        let mut m = default_map();
        m.insert("version".into(), serde_json::json!("v0.1.1"));
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.version, Version::new(0, 1, 1));
        m.insert("min_launcher".into(), serde_json::json!("v0.0.1"));
        let manifest = check(&m).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.min_launcher, Version::new(0, 0, 1));
    }

    #[test]
    fn a_release_replaces_its_own_prerelease() {
        let v = |s: &str| parse_version(s).unwrap_or_else(|| panic!("{s}"));
        let manifest = check(&default_map()).unwrap_or_else(|err| panic!("{err}")); // 0.1.1
        let current = v("0.1.0");
        assert!(
            matches!(
                decide(&manifest, &v("0.1.1-rc.1"), &current, &platform_key(), None),
                Decision::Install(..)
            ),
            "the release itself replaces its rc"
        );
        assert_eq!(
            decide(&manifest, &v("0.1.1"), &current, &platform_key(), None),
            Decision::UpToDate
        );
    }

    #[test]
    fn url_acceptable_takes_https_or_loopback_only() {
        assert!(url_acceptable("https://example.invalid/partner-game.tar.gz"));
        assert!(url_acceptable(
            "https://example.invalid/partner-game.tar.gz?token=1&exp=2"
        ));
        assert!(url_acceptable(
            "https://example.invalid/partner-game.tar.gz#fragment"
        ));
        // The manifest parser allows loopback http; only the fetch client limits it to tests.
        assert!(url_acceptable("http://127.0.0.1:9/partner-game.tar.gz"));
        for refused in [
            "HTTP://example.invalid/partner-game.tar.gz",
            "http://example.invalid/partner-game.tar.gz",
            "http://localhost:9/partner-game.tar.gz",
            "",
            "https://ex ample.invalid/partner-game.tar.gz",
            "https://e.invalid/partner-game\there.tar.gz",
            // Userinfo or a longer host after the loopback prefix: a URL parser connects to the other host.
            "http://127.0.0.1:@evil.invalid/partner-game.tar.gz",
            "http://127.0.0.1:9@evil.invalid/partner-game.tar.gz",
            "http://127.0.0.1:9.evil.invalid/partner-game.tar.gz",
            "http://127.0.0.1:/partner-game.tar.gz",
            "http://127.0.0.1:65536/partner-game.tar.gz",
            "http://127.0.0.1:9",
        ] {
            assert!(!url_acceptable(refused), "{refused}");
        }
    }

    // ---- The halt decision, every combination: installed version x halted version x pre-release
    // flags x message, with and without the stopped release's archive in the manifest.
    // Synthetic manifests, the throw-away key. ----

    /// Stable neighbours of two releases and their pre-releases, one of each kind with build
    /// metadata: the installed versions and the halted versions of the cross product.
    const HALT_VERSIONS: [&str; 12] = [
        "0.1.9",
        "0.2.0",
        "0.2.1",
        "0.3.0",
        "0.1.9-rc.1",
        "0.2.0-alpha",
        "0.2.0-rc.1",
        "0.2.0-rc.2",
        "0.2.1-rc.1",
        "0.3.0-rc.1",
        "0.2.0+linux",
        "0.2.0-rc.1+linux",
    ];

    /// `map` signed with the throw-away key and verified: the manifest a launcher holds once
    /// the signature has checked out.
    fn verified(map: &serde_json::Map<String, serde_json::Value>) -> Manifest {
        check(map).unwrap_or_else(|err| panic!("{err}"))
    }

    /// A manifest naming `version` with its `halt` field set to `halt` (`None` leaves the field
    /// out). `message` is the `message` field, `None` for none. With `archive` the manifest
    /// still offers this build's archive: a release that was published, then stopped.
    fn halt_map(
        version: &str,
        halt: Option<serde_json::Value>,
        message: Option<serde_json::Value>,
        archive: bool,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut m = if archive { default_map() } else { map_for(&[]) };
        m.insert("version".into(), serde_json::json!(version));
        if let Some(halt) = halt {
            m.insert("halt".into(), halt);
        }
        if let Some(message) = message {
            m.insert("message".into(), message);
        }
        m
    }

    /// The `message` field as the owner writes it, and the text the halt carries: left out,
    /// null, empty, a line, at the cap of 200 characters, one over it, far over it, with
    /// control characters (dropped first, so they take none of the 200), control characters
    /// only, and characters wider than one byte (counted, never cut in two).
    fn message_variants() -> Vec<(Option<serde_json::Value>, String)> {
        let long = format!("wait for 0.2.1 {}", "y".repeat(300));
        let long_cut = format!("wait for 0.2.1 {}", "y".repeat(185));
        let noisy = format!("a\tb\nc\rd\0e\u{7f}f\u{85}{}", "y".repeat(250));
        let noisy_cut = format!("abcdef{}", "y".repeat(194));
        // Both cut texts are exactly the cap, 200 characters.
        assert_eq!(long_cut.chars().count(), 200);
        assert_eq!(noisy_cut.chars().count(), 200);
        vec![
            (None, String::new()),
            (Some(serde_json::json!(null)), String::new()),
            (Some(serde_json::json!("")), String::new()),
            (
                Some(serde_json::json!("wait for 0.2.1")),
                "wait for 0.2.1".to_owned(),
            ),
            (Some(serde_json::json!("x".repeat(200))), "x".repeat(200)),
            (Some(serde_json::json!("x".repeat(201))), "x".repeat(200)),
            (Some(serde_json::json!(long)), long_cut),
            (
                Some(serde_json::json!("bad build\nsorry")),
                "bad buildsorry".to_owned(),
            ),
            (Some(serde_json::json!(noisy)), noisy_cut),
            (Some(serde_json::json!("\n\t\u{7f}")), String::new()),
            (Some(serde_json::json!("é".repeat(250))), "é".repeat(200)),
        ]
    }

    /// The rule case by case, every outcome written out: a halt reaches each install that is
    /// not newer than the version it names, that release included; a stopped pre-release
    /// reaches pre-release builds only; a newer install ignores an old halt.
    #[test]
    fn a_halt_reaches_exactly_the_installs_this_table_names() {
        let v = |s: &str| parse_version(s).unwrap_or_else(|| panic!("{s}"));
        // (installed, halted, the halt reaches it, why)
        let cases = [
            // A stopped stable release, 0.2.0.
            ("0.1.9", "0.2.0", true, "an older release"),
            ("0.2.0", "0.2.0", true, "the stopped release itself"),
            (
                "0.2.0+linux",
                "0.2.0",
                true,
                "the same release: build metadata never counts",
            ),
            (
                "0.2.0-rc.5",
                "0.2.0",
                true,
                "a pre-release of the stopped release is older than it",
            ),
            ("0.1.9-rc.1", "0.2.0", true, "an older pre-release build"),
            ("0.2.1", "0.2.0", false, "a newer install ignores an old halt"),
            ("0.3.0", "0.2.0", false, "a newer install ignores an old halt"),
            (
                "0.2.1-rc.1",
                "0.2.0",
                false,
                "a newer pre-release build is newer than the halt",
            ),
            // A stopped pre-release, 0.3.0-rc.1: pre-release builds only.
            ("0.3.0-rc.1", "0.3.0-rc.1", true, "the stopped pre-release itself"),
            (
                "0.3.0-rc.1+linux",
                "0.3.0-rc.1",
                true,
                "the same pre-release: build metadata never counts",
            ),
            ("0.3.0-rc.0", "0.3.0-rc.1", true, "an older rc"),
            (
                "0.3.0-rc",
                "0.3.0-rc.1",
                true,
                "rc.1 has one identifier more than rc",
            ),
            ("0.3.0-alpha", "0.3.0-rc.1", true, "alpha sorts below rc"),
            (
                "0.3.0-1",
                "0.3.0-rc.1",
                true,
                "a numeric identifier sorts below a word",
            ),
            ("0.2.0-rc.1", "0.3.0-rc.1", true, "an older pre-release build"),
            ("0.3.0-rc.2", "0.3.0-rc.1", false, "a newer rc ignores it"),
            (
                "0.3.1-rc.1",
                "0.3.0-rc.1",
                false,
                "a newer pre-release build ignores it",
            ),
            (
                "0.2.0",
                "0.3.0-rc.1",
                false,
                "a stable build never takes a pre-release, stopped or not",
            ),
            (
                "0.2.9",
                "0.3.0-rc.1",
                false,
                "a stable build never takes a pre-release, stopped or not",
            ),
            (
                "0.3.0",
                "0.3.0-rc.1",
                false,
                "the release is newer than its rc, and not a pre-release build",
            ),
            // A stopped pre-release of a release the install already runs.
            (
                "0.1.0",
                "0.2.0-rc.1",
                false,
                "a stable build never takes a pre-release, stopped or not",
            ),
            (
                "0.2.0",
                "0.2.0-rc.1",
                false,
                "the release is newer than its rc, and not a pre-release build",
            ),
            ("0.2.0-rc.1", "0.2.0-rc.1", true, "the stopped pre-release itself"),
            ("0.1.0-rc.1", "0.2.0-rc.1", true, "an older pre-release build"),
        ];
        for (current, halted, reaches, why) in cases {
            let manifest = verified(&halt_map(
                halted,
                Some(serde_json::json!(true)),
                Some(serde_json::json!(format!("stopped: {halted}"))),
                false,
            ));
            let expected = if reaches {
                Decision::Halted(format!("stopped: {halted}"))
            } else {
                Decision::UpToDate
            };
            assert_eq!(
                decide(&manifest, &v(current), &v(current), &platform_key(), None),
                expected,
                "install {current}, halt {halted}: {why}"
            );
        }
    }

    /// `version` by precedence alone: the same version without its build metadata. (The semver
    /// crate's own ordering puts `0.2.0+linux` after `0.2.0`; for a release, they are one.)
    fn precedence(version: &Version) -> Version {
        Version {
            build: semver::BuildMetadata::EMPTY,
            ..version.clone()
        }
    }

    /// Every installed version of [`HALT_VERSIONS`] against every halted version of it, for
    /// every message variant, with and without the stopped release's archive in the manifest.
    /// The outcome is the documented rule, said with the semver crate's ordering of both
    /// versions by precedence alone: the halted release is offered to this build (a pre-release
    /// only to a pre-release build) and the install is not newer than it.
    #[test]
    fn every_install_meets_every_halt_and_every_message_with_and_without_an_archive() {
        let versions: Vec<Version> = HALT_VERSIONS
            .iter()
            .map(|t| parse_version(t).unwrap_or_else(|| panic!("{t}")))
            .collect();
        let variants = message_variants();
        let this = platform_key();
        let pairs = versions.len() * versions.len();
        for archive in [false, true] {
            let mut reached = 0;
            for halted in &versions {
                for (message, text) in variants.iter().cloned() {
                    let written = format!("{message:?}");
                    let manifest = verified(&halt_map(
                        &halted.to_string(),
                        Some(serde_json::json!(true)),
                        message,
                        archive,
                    ));
                    assert_eq!(
                        manifest.platforms.len(),
                        usize::from(archive),
                        "halt {halted}, archive {archive}"
                    );
                    for current in &versions {
                        let offered = halted.pre.is_empty() || !current.pre.is_empty();
                        let expected = if offered && precedence(current) <= precedence(halted) {
                            reached += 1;
                            Decision::Halted(text.clone())
                        } else {
                            Decision::UpToDate
                        };
                        assert_eq!(
                            decide(&manifest, current, current, &this, None),
                            expected,
                            "install {current}, halt {halted}, archive {archive}, message {written}"
                        );
                    }
                }
            }
            // Counted by hand from the list, for each message variant: 40 installs are not newer
            // than a stopped stable release and 29 pre-release builds are not newer than a
            // stopped pre-release; the other 75 of the 144 pairs are newer, or a stable build
            // that is not offered the pre-release.
            assert_eq!(
                (reached, pairs * variants.len() - reached),
                (69 * variants.len(), 75 * variants.len()),
                "archive {archive}"
            );
        }
    }

    /// A manifest can hold a halt and a newer release's archive at once (a release that was
    /// published, then stopped). Whatever the manifest would otherwise make this install do,
    /// the halt comes first, and nothing is installed.
    #[test]
    fn a_halt_next_to_a_newer_release_wins_over_every_other_decision() {
        let v = |s: &str| parse_version(s).unwrap_or_else(|| panic!("{s}"));
        let current = v("0.1.0");
        let this = platform_key();
        let offered = v("0.2.0");
        let note = serde_json::json!("wait for 0.2.1");
        let stopped = verified(&halt_map(
            "0.2.0",
            Some(serde_json::json!(true)),
            Some(note.clone()),
            true,
        ));
        let running = verified(&halt_map(
            "0.2.0",
            Some(serde_json::json!(false)),
            Some(note),
            true,
        ));
        assert_eq!(
            stopped.platforms.len(),
            1,
            "the stopped release still has its archive"
        );
        assert_eq!(stopped.platforms, running.platforms);
        let artifact = stopped.platforms[&this].clone();
        let wait = Decision::Halted("wait for 0.2.1".into());

        // Install: this platform's archive, a launcher that is new enough.
        assert_eq!(
            decide(&running, &current, &offered, &this, None),
            Decision::Install(offered.clone(), artifact.clone())
        );
        assert_eq!(decide(&stopped, &current, &offered, &this, None), wait);
        // No build: only another platform's archive.
        assert_eq!(
            decide(&running, &current, &offered, "no-such-platform", None),
            Decision::NoBuild(offered.clone())
        );
        assert_eq!(
            decide(&stopped, &current, &offered, "no-such-platform", None),
            wait
        );
        // A launcher older than the manifest allows.
        assert_eq!(
            decide(&running, &current, &v("0.0.0"), &this, None),
            Decision::LauncherTooOld(offered.clone())
        );
        assert_eq!(decide(&stopped, &current, &v("0.0.0"), &this, None), wait);
        // Known bad: this install rolled that release back.
        assert_eq!(
            decide(&running, &current, &offered, &this, Some(&offered)),
            Decision::KnownBad(offered.clone())
        );
        assert_eq!(decide(&stopped, &current, &offered, &this, Some(&offered)), wait);
        // From an install that already runs the stopped release.
        assert_eq!(decide(&stopped, &offered, &offered, &this, Some(&offered)), wait);
    }

    /// The message is the halt's text and nothing else: with no halt (the field left out, null
    /// or false) it changes no decision.
    #[test]
    fn a_message_without_a_halt_changes_no_decision() {
        let v = |s: &str| parse_version(s).unwrap_or_else(|| panic!("{s}"));
        let current = v("0.1.0");
        let this = platform_key();
        let variants = message_variants();
        for halt in [
            None,
            Some(serde_json::json!(null)),
            Some(serde_json::json!(false)),
        ] {
            for (message, _) in &variants {
                let written = format!("halt {halt:?}, message {message:?}");
                let manifest = verified(&halt_map("0.1.1", halt.clone(), message.clone(), true));
                assert!(!manifest.halt, "{written}");
                assert!(
                    matches!(
                        decide(&manifest, &current, &current, &this, None),
                        Decision::Install(..)
                    ),
                    "an older install still updates: {written}"
                );
                for installed in ["0.1.1", "0.2.0"] {
                    assert_eq!(
                        decide(&manifest, &v(installed), &current, &this, None),
                        Decision::UpToDate,
                        "{installed}: {written}"
                    );
                }
            }
        }
    }

    fn seeded(seed: u8) -> SigningKey {
        SigningKey::from_seed(&[seed; 32]).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Key rotation: during the overlap a game trusts its current key and the successor, and a manifest signed by
    /// either verifies; a third key never does.
    #[test]
    fn a_two_key_trust_accepts_either_key_and_refuses_a_third() {
        let (current, successor, stranger) = (seeded(11), seeded(12), seeded(13));
        let trust = Trust::new(
            vec![current.public_key(), successor.public_key()],
            DEFAULT_CONTEXT,
        )
        .unwrap_or_else(|err| panic!("{err}"));
        let text = body("0.1.1", "");
        for signer in [&current, &successor] {
            let envelope = sign_manifest(signer, DEFAULT_CONTEXT, &text);
            let manifest = verify(envelope.as_bytes(), &trust).unwrap_or_else(|err| panic!("{err}"));
            assert_eq!(manifest.version, Version::new(0, 1, 1));
        }
        let envelope = sign_manifest(&stranger, DEFAULT_CONTEXT, &text);
        assert_eq!(
            verify(envelope.as_bytes(), &trust),
            Err(ManifestError::BadSignature)
        );
    }

    #[test]
    fn a_manifest_signed_under_another_context_is_refused() {
        let signer = seeded(21);
        let text = body("0.1.1", "");
        let ours = Trust::new(vec![signer.public_key()], b"partner-game-updates-v1\n".to_vec())
            .unwrap_or_else(|err| panic!("{err}"));
        let envelope = sign_manifest(&signer, b"partner-game-updates-v1\n", &text);
        assert!(verify(envelope.as_bytes(), &ours).is_ok());
        let default = sign_manifest(&signer, DEFAULT_CONTEXT, &text);
        assert_eq!(
            verify(default.as_bytes(), &ours),
            Err(ManifestError::BadSignature)
        );
        let sibling = sign_manifest(&signer, b"partner-game-updates-v1\nX", &text);
        assert_eq!(
            verify(sibling.as_bytes(), &ours),
            Err(ManifestError::BadSignature)
        );
    }

    #[test]
    fn trust_settings_take_one_or_two_distinct_keys_and_a_context() {
        let (a, b, c) = (
            seeded(31).public_key(),
            seeded(32).public_key(),
            seeded(33).public_key(),
        );
        let text_a = regia_asset::content::format_public_key(&a);
        let text_b = regia_asset::content::format_public_key(&b)
            .to_uppercase()
            .replace("ED25519:", "ed25519:");
        let trust = Trust::from_key_texts(&[&text_a, &format!(" {text_b}\n")], DEFAULT_CONTEXT)
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(trust.keys, vec![a, b]);
        assert_eq!(
            Trust::from_key_texts(&[], DEFAULT_CONTEXT),
            Err(ManifestError::NoKey)
        );
        assert!(matches!(
            Trust::new(vec![a, b, c], DEFAULT_CONTEXT),
            Err(ManifestError::TrustSetup(_))
        ));
        assert!(matches!(
            Trust::new(vec![a, a], DEFAULT_CONTEXT),
            Err(ManifestError::TrustSetup(_))
        ));
        assert!(matches!(
            Trust::new(vec![a], Vec::new()),
            Err(ManifestError::TrustSetup(_))
        ));
        for bad in [
            "",
            "ed25519:",
            "ed25519:abcd",
            &hex::encode(&a),
            &format!("ed25519:{}", "zz".repeat(32)),
        ] {
            assert!(
                matches!(
                    Trust::from_key_texts(&[bad], DEFAULT_CONTEXT),
                    Err(ManifestError::TrustSetup(_))
                ),
                "{bad:?}"
            );
        }
        // A `Trust` built field by field is checked when it is used.
        let unchecked = Trust {
            keys: vec![a, b, c],
            context: DEFAULT_CONTEXT.to_vec(),
        };
        let envelope = sign_manifest(&seeded(31), DEFAULT_CONTEXT, &body("0.1.1", ""));
        assert!(matches!(
            verify(envelope.as_bytes(), &unchecked),
            Err(ManifestError::TrustSetup(_))
        ));
        assert_eq!(
            ManifestError::TrustSetup("detail".into()).to_string(),
            ManifestError::NoKey.to_string(),
            "players see the same next step; the detail is for the log"
        );
    }

    /// A rolled-back release stays refused when the manifest offers the same release with other build metadata,
    /// and the launcher check orders by precedence too.
    #[test]
    fn a_known_bad_release_matches_by_precedence_not_build_metadata() {
        let v = |s: &str| parse_version(s).unwrap_or_else(|| panic!("{s}"));
        let rebuilt = verify_with(&signed(&body("1.2.0+b8", "")), Some(&key().public_key()))
            .unwrap_or_else(|err| panic!("{err}"));
        let current = v("1.1.0");
        assert_eq!(
            decide(&rebuilt, &current, &current, "linux-x86_64", Some(&v("1.2.0+b7"))),
            Decision::KnownBad(v("1.2.0+b8"))
        );
        assert_eq!(
            decide(&rebuilt, &current, &current, "linux-x86_64", Some(&v("1.2.0"))),
            Decision::KnownBad(v("1.2.0+b8"))
        );
        assert!(matches!(
            decide(
                &rebuilt,
                &current,
                &current,
                "linux-x86_64",
                Some(&v("1.2.0-rc.1"))
            ),
            Decision::Install(..)
        ));
        let strict = verify_with(
            &signed(&body("1.2.0", "").replace("\"min_launcher\":\"0.0.1\"", "\"min_launcher\":\"1.1.0+a\"")),
            Some(&key().public_key()),
        )
        .unwrap_or_else(|err| panic!("{err}"));
        assert!(matches!(
            decide(&strict, &current, &v("1.1.0+b"), "linux-x86_64", None),
            Decision::Install(..)
        ));
        assert_eq!(
            decide(&strict, &current, &v("1.1.0-rc.1+a"), "linux-x86_64", None),
            Decision::LauncherTooOld(v("1.2.0"))
        );
    }
}
