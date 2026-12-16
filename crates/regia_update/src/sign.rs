// SPDX-License-Identifier: MPL-2.0
//! Release side (feature `signing`): make a key pair, write and sign a manifest.
//!
//! The private key is a 32-byte Ed25519 seed written as 64 hex digits, kept off the repository by the release
//! owner. The game trusts the public key as `ed25519:<64 hex digits>` ([`SigningKey::public_key_text`]) through
//! [`Trust::from_key_texts`](crate::Trust::from_key_texts).

use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::hex;
use crate::manifest::FORMAT;

/// Largest key file read, in bytes: a seed is 64 hex digits plus white space.
const MAX_KEY_FILE: u64 = 4096;

/// An Ed25519 private key.
pub struct SigningKey {
    pair: ring::signature::Ed25519KeyPair,
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigningKey")
            .field("public_key", &hex::encode(&self.public_key()))
            .finish_non_exhaustive()
    }
}

impl SigningKey {
    /// From a 32-byte seed.
    ///
    /// # Errors
    /// The seed was refused.
    pub fn from_seed(seed: &[u8; 32]) -> Result<Self, String> {
        ring::signature::Ed25519KeyPair::from_seed_unchecked(seed)
            .map(|pair| Self { pair })
            .map_err(|_| "the signing key was refused".to_owned())
    }

    /// From the hex text of a key file (surrounding white space is ignored).
    ///
    /// # Errors
    /// The text is not 64 hex digits.
    pub fn from_hex(text: &str) -> Result<Self, String> {
        let seed = hex::decode::<32>(text).ok_or("the signing key is not 64 hex digits")?;
        Self::from_seed(&seed)
    }

    /// Reads a key file of at most 4 KiB.
    ///
    /// # Errors
    /// The file cannot be read, is larger than 4 KiB, or does not hold 64 hex digits.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|err| format!("cannot read the key file: {err}"))?;
        let mut bytes = Vec::new();
        file.take(MAX_KEY_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("cannot read the key file: {err}"))?;
        if bytes.len() as u64 > MAX_KEY_FILE {
            return Err("the key file is larger than 4 KiB".to_owned());
        }
        Self::from_hex(std::str::from_utf8(&bytes).map_err(|_| "the key file is not text".to_owned())?)
    }

    /// A new random key from the OS random source, and its seed as hex (to store in the key file).
    ///
    /// # Errors
    /// The OS random source failed.
    pub fn generate() -> Result<(Self, String), String> {
        use ring::rand::SecureRandom;
        let mut seed = [0u8; 32];
        ring::rand::SystemRandom::new()
            .fill(&mut seed)
            .map_err(|_| "no system randomness".to_owned())?;
        let key = Self::from_seed(&seed)?;
        Ok((key, hex::encode(&seed)))
    }

    /// The 32-byte public key.
    #[must_use]
    pub fn public_key(&self) -> [u8; 32] {
        use ring::signature::KeyPair;
        let mut out = [0u8; 32];
        out.copy_from_slice(self.pair.public_key().as_ref());
        out
    }

    /// The public key as `ed25519:<64 hex digits>`, the text a game passes to
    /// [`Trust::from_key_texts`](crate::Trust::from_key_texts).
    #[must_use]
    pub fn public_key_text(&self) -> String {
        regia_asset::content::format_public_key(&self.public_key())
    }

    /// Signs bytes as they are, with no context in front.
    #[must_use]
    pub fn sign_raw(&self, message: &[u8]) -> [u8; 64] {
        let mut out = [0u8; 64];
        out.copy_from_slice(self.pair.sign(message).as_ref());
        out
    }
}

/// Wraps `manifest_text` in an envelope signed over `context || manifest_text` (a JSON object on one line, then
/// a newline).
#[must_use]
pub fn sign_manifest(key: &SigningKey, context: &[u8], manifest_text: &str) -> String {
    let mut message = Vec::with_capacity(context.len() + manifest_text.len());
    message.extend_from_slice(context);
    message.extend_from_slice(manifest_text.as_bytes());
    let signature = key.sign_raw(&message);
    let mut out =
        serde_json::json!({ "signed": manifest_text, "signature": hex::encode(&signature) }).to_string();
    out.push('\n');
    out
}

/// One platform for [`manifest_text`].
#[derive(Clone, Copy, Debug)]
pub struct PlatformFile<'a> {
    /// Platform key ([`platform_key`](crate::platform_key)), for example `linux-x86_64`.
    pub platform: &'a str,
    /// Public download URL of the archive.
    pub url: &'a str,
    /// Archive size in bytes.
    pub size: u64,
    /// SHA-256 of the archive.
    pub sha256: [u8; 32],
}

/// The manifest JSON for a release.
#[must_use]
pub fn manifest_text(
    version: &str,
    protocol: u32,
    min_launcher: &str,
    halt: bool,
    message: &str,
    files: &[PlatformFile<'_>],
) -> String {
    let mut platforms = serde_json::Map::new();
    for file in files {
        platforms.insert(
            file.platform.to_owned(),
            serde_json::json!({ "url": file.url, "size": file.size, "sha256": hex::encode(&file.sha256) }),
        );
    }
    serde_json::json!({
        "format": FORMAT,
        "version": version,
        "protocol": protocol,
        "min_launcher": min_launcher,
        "halt": halt,
        "message": message,
        "platforms": platforms,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{DEFAULT_CONTEXT, Trust, verify};

    #[test]
    fn a_written_and_signed_manifest_verifies_under_the_printed_key() {
        let (key, seed) = SigningKey::generate().unwrap_or_else(|err| panic!("{err}"));
        let (other, _) = SigningKey::generate().unwrap_or_else(|err| panic!("{err}"));
        assert_ne!(key.public_key(), other.public_key(), "two generated keys differ");
        let again = SigningKey::from_hex(&format!("  {}\n", seed.to_uppercase()))
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(again.public_key(), key.public_key());

        let text = manifest_text(
            "1.4.0",
            3,
            "1.0.0",
            false,
            "",
            &[PlatformFile {
                platform: "windows-x86_64",
                url: "https://example.invalid/partner-game-1.4.0-windows.zip",
                size: 42,
                sha256: [3; 32],
            }],
        );
        let envelope = sign_manifest(&key, DEFAULT_CONTEXT, &text);
        assert!(envelope.ends_with('\n') && !envelope.trim_end().contains('\n'));
        let trust = Trust::from_key_texts(&[&key.public_key_text()], DEFAULT_CONTEXT)
            .unwrap_or_else(|err| panic!("{err}"));
        let manifest = verify(envelope.as_bytes(), &trust).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(manifest.version, semver::Version::new(1, 4, 0));
        assert_eq!(manifest.platforms["windows-x86_64"].size, 42);
        assert_eq!(
            format!("{key:?}").matches(&seed).count(),
            0,
            "Debug never prints the seed"
        );
    }

    #[test]
    fn key_files_are_bounded_hex() {
        let dir = std::env::temp_dir().join(format!("regia-update-sign-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("release.key");
        std::fs::write(&path, format!("{}\n", "07".repeat(32))).unwrap_or_else(|err| panic!("{err}"));
        let key = SigningKey::from_file(&path).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(
            key.public_key(),
            SigningKey::from_seed(&[7; 32])
                .map(|k| k.public_key())
                .unwrap_or([0; 32])
        );
        std::fs::write(&path, " ".repeat(5000)).unwrap_or_else(|err| panic!("{err}"));
        assert!(SigningKey::from_file(&path).is_err());
        std::fs::write(&path, "not hex").unwrap_or_else(|err| panic!("{err}"));
        assert!(SigningKey::from_file(&path).is_err());
        assert!(SigningKey::from_file(&dir.join("missing.key")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
