// SPDX-License-Identifier: MPL-2.0
//! Signed `SHA256SUMS`: the trust root of an engine or editor release (ADR-15344).
//!
//! A release publishes its archives, a `SHA256SUMS` file with one GNU `sha256sum` line per archive, and
//! `SHA256SUMS.minisig`, a minisign signature of that file made with the release signer's key. The signature is
//! checked against one or more pinned [`Signer`]s before a single line of `SHA256SUMS` is parsed, so a hash is only
//! ever trusted when it comes from the signer; a file is then trusted only when its SHA-256 equals the signed line.
//!
//! The signature is the minisign format in its prehashed mode (Ed25519 over the BLAKE2b-512 of the file, plus a
//! second Ed25519 signature over the first one and the trusted comment), which the stock `minisign -S` writes.
//! The older non-prehashed mode is refused. Verification runs through the `minisign-verify` crate; this module adds
//! the size limits, the signer selection and the `SHA256SUMS` parser.
//!
//! Generating and keeping the signer's private key is a release maintainer step (`book/user-guide/release-signing.md`):
//! nothing in the engine generates, reads or stores a private minisign key.

use std::io::Read;
use std::path::Path;

use regia_core::regular_file;

use crate::digest;
use crate::hex;

/// File name of the sums file in a release.
pub const SUMS_FILE: &str = "SHA256SUMS";
/// File name of the sums file's minisign signature in a release.
pub const SIGNATURE_FILE: &str = "SHA256SUMS.minisig";
/// Largest `SHA256SUMS` read, in bytes: a release lists a few dozen archives.
pub const MAX_SUMS: u64 = 1024 * 1024;
/// Largest signature file read, in bytes: four short lines.
pub const MAX_SIGNATURE: u64 = 4096;
/// Most entries one `SHA256SUMS` may list.
pub const MAX_ENTRIES: usize = 4096;
/// Longest file name one line may carry, in bytes.
pub const MAX_NAME: usize = 255;
/// Most signers trusted at once: the current key and the next one during a key rotation.
pub const MAX_SIGNERS: usize = 2;

/// Why a release was not trusted. [`SumsError::code`] is the stable machine code the CLI and the book use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SumsError {
    /// No signer is pinned and none was given.
    NoPinnedKey,
    /// More signers than [`MAX_SIGNERS`] were given.
    TooManyKeys,
    /// A signer key does not parse as a minisign public key.
    BadKey(String),
    /// The signature file is not a minisign signature this module accepts (malformed, too large, or the
    /// non-prehashed mode).
    BadSignatureFile(String),
    /// The signature was made by a key that is not pinned. Holds the signature's key id.
    WrongSigner(String),
    /// The signature names a pinned key but does not verify: `SHA256SUMS` or the signature was changed.
    BadSignature,
    /// `SHA256SUMS` is too large, is not UTF-8, or holds a line that is not one safe `sha256sum` entry.
    BadSums(String),
    /// The file is not listed in `SHA256SUMS`.
    NotListed(String),
    /// The file's SHA-256 is not the signed one: it was changed, or the download is cut short.
    HashMismatch {
        /// The file name as listed.
        name: String,
        /// Lowercase hex SHA-256 the signed line names.
        expected: String,
        /// Lowercase hex SHA-256 of the file on disk.
        actual: String,
        /// Bytes read from the file.
        size: u64,
    },
    /// A file could not be read.
    Io(String),
}

impl SumsError {
    /// The stable, lowercase machine code for this error.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoPinnedKey => "no_pinned_key",
            Self::TooManyKeys => "too_many_keys",
            Self::BadKey(_) => "bad_key",
            Self::BadSignatureFile(_) => "bad_signature_file",
            Self::WrongSigner(_) => "wrong_signer",
            Self::BadSignature => "bad_signature",
            Self::BadSums(_) => "bad_sums",
            Self::NotListed(_) => "not_listed",
            Self::HashMismatch { .. } => "hash_mismatch",
            Self::Io(_) => "io",
        }
    }
}

impl std::fmt::Display for SumsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPinnedKey => {
                f.write_str("no release signer key is pinned in this build and none was given")
            }
            Self::TooManyKeys => write!(
                f,
                "at most {MAX_SIGNERS} release signer keys may be trusted at once"
            ),
            Self::BadKey(detail) => write!(f, "a release signer key is not a minisign public key: {detail}"),
            Self::BadSignatureFile(detail) => {
                write!(f, "{SIGNATURE_FILE} is not a usable minisign signature: {detail}")
            }
            Self::WrongSigner(id) => write!(
                f,
                "{SUMS_FILE} is signed by key {id}, which is not a trusted release signer"
            ),
            Self::BadSignature => write!(
                f,
                "the signature does not match {SUMS_FILE}: the file or its signature was changed"
            ),
            Self::BadSums(detail) => write!(f, "{SUMS_FILE} is not a usable sums file: {detail}"),
            Self::NotListed(name) => write!(f, "{name} is not listed in {SUMS_FILE}"),
            Self::HashMismatch { name, size, .. } => write!(
                f,
                "{name} does not match its signed SHA-256 ({size} bytes read): it was changed or the download is \
                 incomplete"
            ),
            Self::Io(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for SumsError {}

/// A pinned release signer: one minisign public key.
#[derive(Clone)]
pub struct Signer {
    key: minisign_verify::PublicKey,
    id: [u8; 8],
}

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signer")
            .field("key_id", &self.key_id())
            .finish_non_exhaustive()
    }
}

impl Signer {
    /// From a minisign public key: either the bare base64 line (`RW...`) or the whole `minisign.pub` text with its
    /// `untrusted comment:` line.
    ///
    /// # Errors
    /// [`SumsError::BadKey`] when the text holds no minisign Ed25519 public key.
    pub fn parse(text: &str) -> Result<Self, SumsError> {
        let line = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("untrusted comment:"))
            .collect::<Vec<_>>();
        let [line] = line.as_slice() else {
            return Err(SumsError::BadKey("expected one base64 key line".to_owned()));
        };
        let raw =
            base64_decode(line).ok_or_else(|| SumsError::BadKey("the key line is not base64".to_owned()))?;
        let [b'E', b'd', id @ .., _] = raw.as_slice() else {
            return Err(SumsError::BadKey("not an Ed25519 minisign key".to_owned()));
        };
        if raw.len() != 42 {
            return Err(SumsError::BadKey(format!("{} key bytes, expected 42", raw.len())));
        }
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&id[..8]);
        let key = minisign_verify::PublicKey::from_base64(line)
            .map_err(|err| SumsError::BadKey(format!("{err:?}")))?;
        Ok(Self { key, id: key_id })
    }

    /// The key id as minisign prints it: 16 uppercase hex digits.
    #[must_use]
    pub fn key_id(&self) -> String {
        key_id_text(self.id)
    }
}

fn key_id_text(id: [u8; 8]) -> String {
    format!("{:016X}", u64::from_le_bytes(id))
}

/// One `SHA256SUMS` line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SumEntry {
    /// The file name: one plain name, no folder.
    pub name: String,
    /// The signed SHA-256.
    pub sha256: [u8; 32],
}

/// A `SHA256SUMS` whose signature verified under a pinned signer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedSums {
    entries: Vec<SumEntry>,
    signer: String,
    trusted_comment: String,
}

impl SignedSums {
    /// The signed entries, in file order.
    #[must_use]
    pub fn entries(&self) -> &[SumEntry] {
        &self.entries
    }

    /// The signed SHA-256 for `name`.
    #[must_use]
    pub fn sha256(&self, name: &str) -> Option<[u8; 32]> {
        self.entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.sha256)
    }

    /// The key id of the signer whose signature verified.
    #[must_use]
    pub fn signer(&self) -> &str {
        &self.signer
    }

    /// The signature's trusted comment (signed, so it can carry the version the release names).
    #[must_use]
    pub fn trusted_comment(&self) -> &str {
        &self.trusted_comment
    }

    /// Checks the file at `path` against the signed line for `name`, hashing it as a stream. Returns the size read.
    ///
    /// # Errors
    /// [`SumsError::NotListed`], [`SumsError::HashMismatch`] (a changed or cut-short file) or [`SumsError::Io`].
    pub fn check_file(&self, name: &str, path: &Path) -> Result<u64, SumsError> {
        let expected = self
            .sha256(name)
            .ok_or_else(|| SumsError::NotListed(name.to_owned()))?;
        let file = regular_file::open(path)
            .map_err(|err| SumsError::Io(format!("cannot read {}: {err}", path.display())))?;
        let (actual, size) = digest::sha256_reader(file)
            .map_err(|err| SumsError::Io(format!("cannot read {}: {err}", path.display())))?;
        if actual != expected {
            return Err(SumsError::HashMismatch {
                name: name.to_owned(),
                expected: hex::encode(&expected),
                actual: hex::encode(&actual),
                size,
            });
        }
        Ok(size)
    }
}

/// Reads at most `cap` bytes of `path`, refusing a larger file.
///
/// # Errors
/// [`SumsError::Io`] when the file cannot be read; `too_large` builds the error for a file over `cap`.
pub fn read_capped(path: &Path, cap: u64, too_large: fn(String) -> SumsError) -> Result<Vec<u8>, SumsError> {
    let file = regular_file::open(path)
        .map_err(|err| SumsError::Io(format!("cannot read {}: {err}", path.display())))?;
    let mut bytes = Vec::new();
    file.take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| SumsError::Io(format!("cannot read {}: {err}", path.display())))?;
    if bytes.len() as u64 > cap {
        return Err(too_large(format!("larger than {cap} bytes")));
    }
    Ok(bytes)
}

/// Verifies `signature` (the text of `SHA256SUMS.minisig`) over `sums` under `signers`, then parses `sums`.
///
/// The signer is chosen by the signature's key id; a signature from any other key is [`SumsError::WrongSigner`],
/// whatever the file says. Nothing in `sums` is read before the signature verifies.
///
/// # Errors
/// Any [`SumsError`] but [`SumsError::NotListed`], [`SumsError::HashMismatch`] and [`SumsError::Io`].
pub fn verify(sums: &[u8], signature: &str, signers: &[Signer]) -> Result<SignedSums, SumsError> {
    if signers.is_empty() {
        return Err(SumsError::NoPinnedKey);
    }
    if signers.len() > MAX_SIGNERS {
        return Err(SumsError::TooManyKeys);
    }
    if sums.len() as u64 > MAX_SUMS {
        return Err(SumsError::BadSums(format!("larger than {MAX_SUMS} bytes")));
    }
    if signature.len() as u64 > MAX_SIGNATURE {
        return Err(SumsError::BadSignatureFile(format!(
            "larger than {MAX_SIGNATURE} bytes"
        )));
    }
    let id = signature_key_id(signature)?;
    let parsed = minisign_verify::Signature::decode(signature)
        .map_err(|err| SumsError::BadSignatureFile(format!("{err:?}")))?;
    let signer = signers
        .iter()
        .find(|signer| signer.id == id)
        .ok_or_else(|| SumsError::WrongSigner(key_id_text(id)))?;
    match signer.key.verify(sums, &parsed, false) {
        Ok(()) => {}
        Err(minisign_verify::Error::UnexpectedKeyId) => return Err(SumsError::WrongSigner(key_id_text(id))),
        Err(minisign_verify::Error::UnexpectedAlgorithm) => {
            return Err(SumsError::BadSignatureFile(
                "the legacy non-prehashed mode is refused; sign with a current minisign".to_owned(),
            ));
        }
        Err(_) => return Err(SumsError::BadSignature),
    }
    let text = std::str::from_utf8(sums).map_err(|_| SumsError::BadSums("not UTF-8".to_owned()))?;
    Ok(SignedSums {
        entries: parse(text)?,
        signer: signer.key_id(),
        trusted_comment: parsed.trusted_comment().to_owned(),
    })
}

/// The key id on the signature's second line (`ED` or `Ed`, the 8-byte key id, the 64-byte signature).
fn signature_key_id(signature: &str) -> Result<[u8; 8], SumsError> {
    let bad = |detail: &str| SumsError::BadSignatureFile(detail.to_owned());
    let line = signature
        .lines()
        .nth(1)
        .ok_or_else(|| bad("fewer than four lines"))?;
    let raw = base64_decode(line.trim()).ok_or_else(|| bad("the signature line is not base64"))?;
    if raw.len() != 74 {
        return Err(bad("the signature line is not 74 bytes"));
    }
    let mut id = [0u8; 8];
    id.copy_from_slice(&raw[2..10]);
    Ok(id)
}

/// Parses GNU `sha256sum` lines: `<64 hex>  <name>` (text mode) or `<64 hex> *<name>` (binary mode). Blank lines
/// are skipped. Each name must be one plain file name, listed once.
fn parse(text: &str) -> Result<Vec<SumEntry>, SumsError> {
    let mut entries: Vec<SumEntry> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        let bad = |detail: &str| SumsError::BadSums(format!("line {}: {detail}", index + 1));
        if entries.len() == MAX_ENTRIES {
            return Err(SumsError::BadSums(format!("more than {MAX_ENTRIES} entries")));
        }
        let (digits, rest) = line
            .split_at_checked(64)
            .ok_or_else(|| bad("shorter than a SHA-256 line"))?;
        let sha256 = hex::decode::<32>(digits).ok_or_else(|| bad("not 64 hex digits"))?;
        let name = rest
            .strip_prefix("  ")
            .or_else(|| rest.strip_prefix(" *"))
            .ok_or_else(|| bad("expected two spaces or ` *` after the hash"))?;
        if !safe_name(name) {
            return Err(bad("the file name is not one plain name"));
        }
        if entries.iter().any(|entry| entry.name == name) {
            return Err(bad("the file is listed twice"));
        }
        entries.push(SumEntry {
            name: name.to_owned(),
            sha256,
        });
    }
    if entries.is_empty() {
        return Err(SumsError::BadSums("no entries".to_owned()));
    }
    Ok(entries)
}

/// One plain file name that is safe on every host: no folder, no `.` or `..`, no control character, no character
/// Windows refuses, at most [`MAX_NAME`] bytes, no trailing dot or space.
pub fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name.starts_with(' ')
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard padded base64 (RFC 4648 § 4), the encoding minisign writes.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let quads = bytes.as_chunks::<4>().0;
    for (index, quad) in quads.iter().enumerate() {
        let last = index + 1 == quads.len();
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut value = 0u32;
        for &c in &quad[..4 - pad] {
            let digit = BASE64.iter().position(|&b| b == c)?;
            value = (value << 6) | u32::try_from(digit).ok()?;
        }
        value <<= 6 * pad as u32;
        let [_, a, b, c] = value.to_be_bytes();
        out.extend_from_slice(&[a, b, c][..3 - pad]);
    }
    Some(out)
}

#[cfg(any(test, feature = "test-support"))]
fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut buf = [0u8; 3];
        buf[..chunk.len()].copy_from_slice(chunk);
        let value = u32::from_be_bytes([0, buf[0], buf[1], buf[2]]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(BASE64[((value >> (18 - 6 * i)) & 0x3f) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A throwaway minisign signer for tests (feature `test-support`). It writes the same prehashed signature files the
/// stock `minisign -S` writes, from a fixed seed; it is never a release key.
#[cfg(any(test, feature = "test-support"))]
pub mod test_signer {
    use blake2::{Blake2b512, Digest};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    /// A throwaway Ed25519 key in minisign form.
    pub struct TestSigner {
        pair: Ed25519KeyPair,
        id: [u8; 8],
    }

    impl TestSigner {
        /// From a seed and a key id. Distinct seeds give distinct keys; the id is what minisign matches on.
        ///
        /// # Panics
        /// Never for a 32-byte seed (ring accepts every seed).
        #[must_use]
        pub fn new(seed: [u8; 32], id: [u8; 8]) -> Self {
            let pair = Ed25519KeyPair::from_seed_unchecked(&seed).expect("ring accepts every 32-byte seed");
            Self { pair, id }
        }

        /// The public key's base64 line, as the second line of `minisign.pub`.
        #[must_use]
        pub fn public_key(&self) -> String {
            let mut raw = Vec::with_capacity(42);
            raw.extend_from_slice(b"Ed");
            raw.extend_from_slice(&self.id);
            raw.extend_from_slice(self.pair.public_key().as_ref());
            super::base64_encode(&raw)
        }

        /// The whole `minisign.pub` text.
        #[must_use]
        pub fn public_key_file(&self) -> String {
            format!(
                "untrusted comment: minisign public key {}\n{}\n",
                super::key_id_text(self.id),
                self.public_key()
            )
        }

        /// A prehashed minisign signature file over `data` with `trusted` as the trusted comment.
        #[must_use]
        pub fn sign(&self, data: &[u8], trusted: &str) -> String {
            let prehash = Blake2b512::digest(data);
            let signature = self.pair.sign(prehash.as_slice());
            let mut first = Vec::with_capacity(74);
            first.extend_from_slice(b"ED");
            first.extend_from_slice(&self.id);
            first.extend_from_slice(signature.as_ref());
            let mut global = Vec::with_capacity(64 + trusted.len());
            global.extend_from_slice(signature.as_ref());
            global.extend_from_slice(trusted.as_bytes());
            let global = self.pair.sign(&global);
            format!(
                "untrusted comment: signature from minisign secret key\n{}\ntrusted comment: {trusted}\n{}\n",
                super::base64_encode(&first),
                super::base64_encode(global.as_ref())
            )
        }

        /// A legacy (non-prehashed) signature file, which [`super::verify`] refuses.
        #[must_use]
        pub fn sign_legacy(&self, data: &[u8], trusted: &str) -> String {
            let signature = self.pair.sign(data);
            let mut first = Vec::with_capacity(74);
            first.extend_from_slice(b"Ed");
            first.extend_from_slice(&self.id);
            first.extend_from_slice(signature.as_ref());
            let mut global = Vec::with_capacity(64 + trusted.len());
            global.extend_from_slice(signature.as_ref());
            global.extend_from_slice(trusted.as_bytes());
            let global = self.pair.sign(&global);
            format!(
                "untrusted comment: signature from minisign secret key\n{}\ntrusted comment: {trusted}\n{}\n",
                super::base64_encode(&first),
                super::base64_encode(global.as_ref())
            )
        }
    }
}

#[cfg(test)]
mod tests;
