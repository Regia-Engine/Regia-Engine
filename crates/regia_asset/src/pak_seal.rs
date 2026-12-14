// SPDX-License-Identifier: MPL-2.0
//! Sealed paks: optional encryption of packaged content (`docs/specs/21-tooling-and-packaging.md`
//! § 4, "Build profiles"; ADR-13430).
//!
//! A build profile that sets `encrypt_content = true` ships its `.fpak` sealed: the unchanged
//! FPAK bytes wrapped in an authenticated envelope encrypted with the project's content key. The
//! FPAK format itself does not change; a sealed file starts with [`SEAL_MAGIC`] instead of `FPAK`,
//! and [`PakReader::open`](crate::pak::PakReader::open) unseals it in memory with the active key
//! ([`active_content_key`]) before it parses the plain pak.
//!
//! **What this is not.** The key is compiled into the game binary, so anyone with the game and a
//! debugger can recover it. Sealing deters casual extraction (unpacking a shipped pak with a
//! generic tool); it is not copy protection.
//!
//! # Envelope
//!
//! A fixed 59-byte header, integers little-endian:
//!
//! | Bytes | Field |
//! |-------|-------|
//! | 0..8 | [`SEAL_MAGIC`] |
//! | 8..12 | envelope version ([`SEAL_VERSION`]) |
//! | 12..16 | plaintext chunk size |
//! | 16..24 | plaintext length |
//! | 24..32 | key id: a one-way fingerprint of the key ([`ContentKey::key_id`]), not the key |
//! | 32..40 | reserved, zero |
//! | 40..59 | nonce prefix |
//!
//! Then the chunks: the plaintext cut into `chunk size` pieces (the last one shorter; a
//! zero-length plaintext is one empty chunk), each encrypted with XChaCha20-Poly1305 and followed
//! by its 16-byte tag.
//!
//! Each chunk's 24-byte nonce is the nonce prefix, the chunk index (`u32` big-endian) and a
//! last-chunk byte (1 on the final chunk, 0 before it): the online-AEAD "STREAM" construction, so
//! a reordered, dropped, duplicated or truncated chunk fails authentication. The whole 59-byte
//! header is every chunk's associated data, so a header edit fails it too.
//!
//! The nonce prefix is a keyed BLAKE3 hash of the plaintext (a synthetic nonce): sealing is
//! deterministic, so a reproducible build stays reproducible, and two different paks get
//! different prefixes except with probability about 2^-152 per pair. The AEAD key, the nonce key
//! and the key id are derived from the project key with BLAKE3 `derive_key` under separate context
//! strings, so the project key itself is never used by two primitives.

use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::sync::RwLock;

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce};
use zeroize::Zeroize;

/// First bytes of a sealed pak.
pub const SEAL_MAGIC: [u8; 8] = *b"RGSEALPK";

/// Envelope version this runtime reads and writes.
pub const SEAL_VERSION: u32 = 1;

/// Length of the sealed header, nonce prefix included.
pub const SEAL_HEADER_LEN: usize = 59;

/// Plaintext bytes per chunk written by [`seal`].
pub const SEAL_CHUNK_BYTES: u32 = 64 * 1024;

/// Largest chunk size a reader accepts (a hostile header must not ask for a huge buffer).
const MAX_CHUNK_BYTES: u32 = 16 << 20;

/// Poly1305 tag length.
const TAG_LEN: usize = 16;

/// Nonce prefix length (the 24-byte XChaCha nonce less the index and the last-chunk byte).
const PREFIX_LEN: usize = 19;

/// Compile-time environment variable the packager sets on the game build of an encrypting
/// profile: the content key as 64 hex digits, compiled into this crate ([`built_in_content_key`]).
/// Never set it in a shell profile or a committed file.
pub const CONTENT_KEY_EMBED_ENV: &str = "REGIA_CONTENT_KEY_EMBED";

const CTX_AEAD: &str = "regia content seal v1 xchacha20poly1305 key";
const CTX_NONCE: &str = "regia content seal v1 synthetic nonce key";
const CTX_KEY_ID: &str = "regia content seal v1 key id";

/// A project content key: 32 bytes. `Debug` prints only the key id; there is no `Display`, and
/// the bytes are wiped when the key is dropped.
#[derive(Clone, PartialEq, Eq)]
pub struct ContentKey([u8; 32]);

impl ContentKey {
    /// Wraps 32 key bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Parses 64 hex digits (surrounding whitespace ignored, either case).
    ///
    /// # Errors
    ///
    /// [`SealError::BadKey`] when the text is not exactly 64 hex digits. The message never
    /// repeats the text.
    pub fn from_hex(text: &str) -> Result<Self, SealError> {
        let text = text.trim().as_bytes();
        if text.len() != 64 {
            return Err(SealError::BadKey(format!(
                "a content key is 64 hex digits; got {} characters",
                text.len()
            )));
        }
        let mut out = [0u8; 32];
        for (byte, pair) in out.iter_mut().zip(text.as_chunks::<2>().0) {
            let (Some(hi), Some(lo)) = (hex_digit(pair[0]), hex_digit(pair[1])) else {
                out.zeroize();
                return Err(SealError::BadKey(
                    "a content key holds only hex digits".to_owned(),
                ));
            };
            *byte = (hi << 4) | lo;
        }
        Ok(Self(out))
    }

    /// The key's fingerprint: 8 bytes derived from it with a one-way function. Safe to show; it
    /// tells keys apart without revealing them.
    #[must_use]
    pub fn key_id(&self) -> [u8; 8] {
        let full = blake3::derive_key(CTX_KEY_ID, &self.0);
        let mut id = [0u8; 8];
        id.copy_from_slice(&full[..8]);
        id
    }

    /// The key itself as 64 hex digits, for writing a key file. The text is wiped when dropped;
    /// never print or log it.
    #[must_use]
    pub fn reveal_hex(&self) -> zeroize::Zeroizing<String> {
        zeroize::Zeroizing::new(hex(&self.0))
    }

    /// [`Self::key_id`] as 16 hex digits.
    #[must_use]
    pub fn key_id_hex(&self) -> String {
        hex(&self.key_id())
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        let mut key = blake3::derive_key(CTX_AEAD, &self.0);
        let cipher = XChaCha20Poly1305::new(&key.into());
        key.zeroize();
        cipher
    }

    fn nonce_prefix(&self, plaintext: &[u8]) -> [u8; PREFIX_LEN] {
        let mut nonce_key = blake3::derive_key(CTX_NONCE, &self.0);
        let hash = blake3::keyed_hash(&nonce_key, plaintext);
        nonce_key.zeroize();
        let mut prefix = [0u8; PREFIX_LEN];
        prefix.copy_from_slice(&hash.as_bytes()[..PREFIX_LEN]);
        prefix
    }
}

impl fmt::Debug for ContentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentKey(<redacted>, id {})", self.key_id_hex())
    }
}

impl Drop for ContentKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Why sealing or unsealing failed. No message carries key material.
#[derive(Debug, thiserror::Error)]
pub enum SealError {
    /// The pak is sealed and no content key is active (none installed, none built in).
    #[error("the pak is encrypted and this build has no content key")]
    NoKey,
    /// The pak was sealed with another key.
    #[error("the pak is encrypted with another content key (pak key id {pak}, active key id {active})")]
    WrongKey {
        /// Key id in the pak's header.
        pak: String,
        /// Key id of the active key.
        active: String,
    },
    /// A key text is malformed.
    #[error("bad content key: {0}")]
    BadKey(String),
    /// The header is malformed (bad magic, unknown version, impossible sizes).
    #[error("bad sealed pak header: {0}")]
    BadHeader(String),
    /// The file length does not match its header (truncated or extended).
    #[error("sealed pak is {actual} bytes; its header needs {expected}")]
    Length {
        /// Length the header implies.
        expected: u64,
        /// Length of the data.
        actual: u64,
    },
    /// A chunk failed authentication: the file is corrupt or was modified.
    #[error("sealed pak chunk {chunk} failed authentication (corrupt or modified)")]
    Tampered {
        /// Index of the first chunk that failed.
        chunk: u64,
    },
    /// The plaintext is too large for the envelope (more than 2^32 chunks).
    #[error("content too large to seal")]
    TooLarge,
    /// IO error.
    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

/// The parsed fixed header of a sealed pak.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SealHeader {
    /// Plaintext bytes per chunk.
    pub chunk_bytes: u32,
    /// Length of the sealed FPAK.
    pub plaintext_len: u64,
    /// Fingerprint of the sealing key ([`ContentKey::key_id`]).
    pub key_id: [u8; 8],
    nonce_prefix: [u8; PREFIX_LEN],
}

impl SealHeader {
    /// Parses the header at the start of `bytes`.
    ///
    /// # Errors
    ///
    /// [`SealError::BadHeader`] for a short buffer, wrong magic, an unknown version, a zero or
    /// oversized chunk size, or a reserved byte that is not zero.
    pub fn parse(bytes: &[u8]) -> Result<Self, SealError> {
        let Some(head) = bytes.get(..SEAL_HEADER_LEN) else {
            return Err(SealError::BadHeader("shorter than the header".to_owned()));
        };
        if head[..8] != SEAL_MAGIC {
            return Err(SealError::BadHeader("not a sealed pak (bad magic)".to_owned()));
        }
        let version = u32::from_le_bytes([head[8], head[9], head[10], head[11]]);
        if version != SEAL_VERSION {
            return Err(SealError::BadHeader(format!(
                "envelope version {version} (this runtime reads {SEAL_VERSION})"
            )));
        }
        let chunk_bytes = u32::from_le_bytes([head[12], head[13], head[14], head[15]]);
        if chunk_bytes == 0 || chunk_bytes > MAX_CHUNK_BYTES {
            return Err(SealError::BadHeader(format!("chunk size {chunk_bytes}")));
        }
        let mut len = [0u8; 8];
        len.copy_from_slice(&head[16..24]);
        let mut key_id = [0u8; 8];
        key_id.copy_from_slice(&head[24..32]);
        if head[32..40].iter().any(|&b| b != 0) {
            return Err(SealError::BadHeader("reserved bytes are not zero".to_owned()));
        }
        let mut nonce_prefix = [0u8; PREFIX_LEN];
        nonce_prefix.copy_from_slice(&head[40..SEAL_HEADER_LEN]);
        Ok(Self {
            chunk_bytes,
            plaintext_len: u64::from_le_bytes(len),
            key_id,
            nonce_prefix,
        })
    }

    fn encode(&self) -> [u8; SEAL_HEADER_LEN] {
        let mut out = [0u8; SEAL_HEADER_LEN];
        out[..8].copy_from_slice(&SEAL_MAGIC);
        out[8..12].copy_from_slice(&SEAL_VERSION.to_le_bytes());
        out[12..16].copy_from_slice(&self.chunk_bytes.to_le_bytes());
        out[16..24].copy_from_slice(&self.plaintext_len.to_le_bytes());
        out[24..32].copy_from_slice(&self.key_id);
        out[40..SEAL_HEADER_LEN].copy_from_slice(&self.nonce_prefix);
        out
    }

    /// How many chunks the envelope holds (at least one).
    #[must_use]
    pub fn chunk_count(&self) -> u64 {
        self.plaintext_len.div_ceil(u64::from(self.chunk_bytes)).max(1)
    }

    /// The sealed file's length the header implies (`None` on overflow).
    #[must_use]
    pub fn sealed_len(&self) -> Option<u64> {
        let tags = self.chunk_count().checked_mul(TAG_LEN as u64)?;
        (SEAL_HEADER_LEN as u64)
            .checked_add(self.plaintext_len)?
            .checked_add(tags)
    }

    fn nonce(&self, index: u64, last: bool) -> Result<XNonce, SealError> {
        let index = u32::try_from(index).map_err(|_| SealError::TooLarge)?;
        let mut nonce = [0u8; 24];
        nonce[..PREFIX_LEN].copy_from_slice(&self.nonce_prefix);
        nonce[PREFIX_LEN..PREFIX_LEN + 4].copy_from_slice(&index.to_be_bytes());
        nonce[23] = u8::from(last);
        Ok(nonce.into())
    }
}

/// Whether `bytes` start like a sealed pak (magic only; [`SealHeader::parse`] checks the rest).
#[must_use]
pub fn is_sealed(bytes: &[u8]) -> bool {
    bytes.get(..8) == Some(&SEAL_MAGIC[..])
}

/// Whether the file at `path` starts like a sealed pak (`false` when it cannot be read).
#[must_use]
pub fn is_sealed_file(path: &Path) -> bool {
    let mut head = [0u8; 8];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok_and(|()| is_sealed(&head))
}

/// Seals `plaintext` (an FPAK) with `key`. Deterministic: the same bytes and key give the same
/// output.
///
/// # Errors
///
/// [`SealError::TooLarge`] past 2^32 chunks.
pub fn seal(plaintext: &[u8], key: &ContentKey) -> Result<Vec<u8>, SealError> {
    seal_with_chunk(plaintext, key, SEAL_CHUNK_BYTES)
}

fn seal_with_chunk(plaintext: &[u8], key: &ContentKey, chunk_bytes: u32) -> Result<Vec<u8>, SealError> {
    let _span = tracing::info_span!("pak_seal", bytes = plaintext.len()).entered();
    let header = SealHeader {
        chunk_bytes,
        plaintext_len: plaintext.len() as u64,
        key_id: key.key_id(),
        nonce_prefix: key.nonce_prefix(plaintext),
    };
    let total = header.sealed_len().ok_or(SealError::TooLarge)?;
    let count = header.chunk_count();
    u32::try_from(count - 1).map_err(|_| SealError::TooLarge)?;
    let aad = header.encode();
    let cipher = key.cipher();
    let mut out = Vec::with_capacity(usize::try_from(total).map_err(|_| SealError::TooLarge)?);
    out.extend_from_slice(&aad);
    let pieces: Box<dyn Iterator<Item = &[u8]>> = if plaintext.is_empty() {
        Box::new(std::iter::once(&plaintext[..0]))
    } else {
        Box::new(plaintext.chunks(chunk_bytes as usize))
    };
    for (index, piece) in pieces.enumerate() {
        let index = index as u64;
        let start = out.len();
        out.extend_from_slice(piece);
        let nonce = header.nonce(index, index + 1 == count)?;
        let tag = cipher
            .encrypt_inout_detached(&nonce, &aad, (&mut out[start..]).into())
            .map_err(|_| SealError::TooLarge)?;
        out.extend_from_slice(&tag);
    }
    Ok(out)
}

/// Unseals a sealed pak held in memory, authenticating every chunk.
///
/// # Errors
///
/// [`SealError::BadHeader`], [`SealError::WrongKey`], [`SealError::Length`] or
/// [`SealError::Tampered`].
pub fn unseal(sealed: &[u8], key: &ContentKey) -> Result<Vec<u8>, SealError> {
    let _span = tracing::info_span!("pak_unseal", bytes = sealed.len()).entered();
    let header = checked_header(sealed, key, sealed.len() as u64)?;
    let aad = &sealed[..SEAL_HEADER_LEN];
    let cipher = key.cipher();
    let plain_len = usize::try_from(header.plaintext_len).map_err(|_| SealError::TooLarge)?;
    let mut out = Vec::with_capacity(plain_len);
    let chunk = header.chunk_bytes as usize;
    let count = header.chunk_count();
    let mut at = SEAL_HEADER_LEN;
    for index in 0..count {
        let len = chunk.min(plain_len - out.len());
        let start = out.len();
        out.extend_from_slice(&sealed[at..at + len]);
        let tag_bytes: [u8; TAG_LEN] = sealed[at + len..at + len + TAG_LEN]
            .try_into()
            .map_err(|_| SealError::Tampered { chunk: index })?;
        let tag = Tag::from(tag_bytes);
        let nonce = header.nonce(index, index + 1 == count)?;
        cipher
            .decrypt_inout_detached(&nonce, aad, (&mut out[start..]).into(), &tag)
            .map_err(|_| SealError::Tampered { chunk: index })?;
        at += len + TAG_LEN;
    }
    Ok(out)
}

/// Authenticates a sealed pak read from `reader` without keeping its plaintext (integrity checks).
/// Holds one chunk at a time.
///
/// # Errors
///
/// As [`unseal`], plus [`SealError::Io`].
pub fn verify_sealed(mut reader: impl Read, len: u64, key: &ContentKey) -> Result<(), SealError> {
    let mut head = [0u8; SEAL_HEADER_LEN];
    reader.read_exact(&mut head).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => SealError::BadHeader("shorter than the header".to_owned()),
        _ => SealError::Io(e),
    })?;
    let header = checked_header(&head, key, len)?;
    let cipher = key.cipher();
    let count = header.chunk_count();
    let mut left = header.plaintext_len;
    let mut buf = vec![0u8; header.chunk_bytes as usize + TAG_LEN];
    for index in 0..count {
        let take =
            usize::try_from(left.min(u64::from(header.chunk_bytes))).map_err(|_| SealError::TooLarge)?;
        let piece = &mut buf[..take + TAG_LEN];
        reader.read_exact(piece).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => SealError::Tampered { chunk: index },
            _ => SealError::Io(e),
        })?;
        let (body, tag) = piece.split_at_mut(take);
        let tag_bytes: [u8; TAG_LEN] = (*tag)
            .try_into()
            .map_err(|_| SealError::Tampered { chunk: index })?;
        let tag = Tag::from(tag_bytes);
        let nonce = header.nonce(index, index + 1 == count)?;
        cipher
            .decrypt_inout_detached(&nonce, &head, body.into(), &tag)
            .map_err(|_| SealError::Tampered { chunk: index })?;
        left -= take as u64;
    }
    Ok(())
}

fn checked_header(bytes: &[u8], key: &ContentKey, actual_len: u64) -> Result<SealHeader, SealError> {
    let header = SealHeader::parse(bytes)?;
    if header.key_id != key.key_id() {
        return Err(SealError::WrongKey {
            pak: hex(&header.key_id),
            active: key.key_id_hex(),
        });
    }
    let expected = header
        .sealed_len()
        .ok_or_else(|| SealError::BadHeader("sizes overflow".to_owned()))?;
    if expected != actual_len {
        return Err(SealError::Length {
            expected,
            actual: actual_len,
        });
    }
    Ok(header)
}

/// Seals the plain pak at `path` in place (temp file + rename, so a reader never sees a half
/// file). A file that is already sealed with `key` is left alone.
///
/// # Errors
///
/// IO failures, [`SealError::WrongKey`] when the file is already sealed with another key,
/// [`SealError::Length`] when an already-sealed file's length disagrees with its header, or
/// [`SealError::BadHeader`] when the file is neither a valid sealed pak nor an FPAK.
pub fn seal_file_in_place(path: &Path, key: &ContentKey) -> Result<(), SealError> {
    let plain = std::fs::read(path)?;
    if is_sealed(&plain) {
        checked_header(&plain, key, plain.len() as u64)?;
        return Ok(());
    }
    if plain.get(..4) != Some(&crate::pak::FPAK_MAGIC[..]) {
        return Err(SealError::BadHeader(format!("{} is not a pak", path.display())));
    }
    let sealed = seal(&plain, key)?;
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".sealing");
    let tmp = path.with_file_name(tmp_name);
    std::fs::write(&tmp, &sealed)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

static INSTALLED: RwLock<Option<ContentKey>> = RwLock::new(None);

/// Installs `key` as the process's content key (replacing any earlier one); it wins over the
/// built-in key. For hosts that fetch or derive the key at run time; a packaged game normally
/// uses [`built_in_content_key`] and installs nothing.
pub fn install_content_key(key: ContentKey) {
    let mut slot = INSTALLED
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(key);
}

/// Removes the installed key (the built-in one, if any, applies again).
pub fn clear_installed_content_key() {
    let mut slot = INSTALLED
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = None;
}

/// The key compiled into this build through [`CONTENT_KEY_EMBED_ENV`] (`None` when the build
/// set none, or set a malformed one: that is logged without the value).
#[must_use]
pub fn built_in_content_key() -> Option<ContentKey> {
    let text = option_env!("REGIA_CONTENT_KEY_EMBED")?;
    match ContentKey::from_hex(text) {
        Ok(key) => Some(key),
        Err(e) => {
            tracing::warn!(target: "regia_asset", "built-in content key ignored: {e}");
            None
        }
    }
}

/// The key sealed paks open with: the installed key ([`install_content_key`]), else the built-in
/// one.
#[must_use]
pub fn active_content_key() -> Option<ContentKey> {
    let slot = INSTALLED
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    slot.clone().or_else(built_in_content_key)
}

/// The one key unit tests install process-wide ([`install_content_key`]): tests run in parallel
/// and share the slot, so they all install the same key.
#[cfg(test)]
pub(crate) fn tests_shared_key() -> [u8; 32] {
    [0x5a; 32]
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> ContentKey {
        ContentKey::from_bytes([n; 32])
    }

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn seal_round_trips_every_chunk_boundary() {
        for len in [0usize, 1, 99, 100, 101, 250, 1000] {
            let plain = sample(len);
            let sealed = seal_with_chunk(&plain, &key(7), 100).expect("seal");
            assert!(is_sealed(&sealed));
            let header = SealHeader::parse(&sealed).expect("header");
            assert_eq!(header.sealed_len(), Some(sealed.len() as u64), "len {len}");
            assert_eq!(unseal(&sealed, &key(7)).expect("unseal"), plain, "len {len}");
            verify_sealed(&sealed[..], sealed.len() as u64, &key(7)).expect("verify");
        }
    }

    #[test]
    fn sealed_bytes_hide_the_plaintext() {
        let plain = b"FPAK plain marker text that must not survive sealing".repeat(50);
        let sealed = seal(&plain, &key(1)).expect("seal");
        let needle = b"plain marker text";
        assert!(!sealed.windows(needle.len()).any(|w| w == needle));
    }

    #[test]
    fn seal_is_deterministic_and_key_dependent() {
        let plain = sample(5000);
        assert_eq!(seal(&plain, &key(1)).ok(), seal(&plain, &key(1)).ok());
        assert_ne!(seal(&plain, &key(1)).ok(), seal(&plain, &key(2)).ok());
    }

    #[test]
    fn wrong_key_is_refused_by_key_id() {
        let sealed = seal(&sample(300), &key(1)).expect("seal");
        assert!(matches!(
            unseal(&sealed, &key(2)),
            Err(SealError::WrongKey { .. })
        ));
    }

    #[test]
    fn tampered_chunk_fails_authentication() {
        let mut sealed = seal_with_chunk(&sample(300), &key(3), 100).expect("seal");
        let at = SEAL_HEADER_LEN + 100 + TAG_LEN + 5;
        sealed[at] ^= 1;
        assert!(matches!(
            unseal(&sealed, &key(3)),
            Err(SealError::Tampered { chunk: 1 })
        ));
        assert!(matches!(
            verify_sealed(&sealed[..], sealed.len() as u64, &key(3)),
            Err(SealError::Tampered { chunk: 1 })
        ));
    }

    #[test]
    fn reordered_or_duplicated_chunks_fail_authentication() {
        let key = key(3);
        let sealed = seal_with_chunk(&sample(300), &key, 100).expect("seal");
        let start = SEAL_HEADER_LEN;
        let width = 100 + TAG_LEN;
        for duplicate in [false, true] {
            let mut changed = sealed.clone();
            changed[start..start + width].copy_from_slice(&sealed[start + width..start + 2 * width]);
            if !duplicate {
                changed[start + width..start + 2 * width].copy_from_slice(&sealed[start..start + width]);
            }
            assert!(matches!(
                unseal(&changed, &key),
                Err(SealError::Tampered { chunk: 0 })
            ));
            assert!(matches!(
                verify_sealed(&changed[..], changed.len() as u64, &key),
                Err(SealError::Tampered { chunk: 0 })
            ));
        }
    }

    #[test]
    fn header_edit_fails_authentication() {
        let mut sealed = seal_with_chunk(&sample(300), &key(3), 100).expect("seal");
        // A nonce-prefix byte: the header is every chunk's associated data.
        sealed[45] ^= 0x80;
        assert!(matches!(
            unseal(&sealed, &key(3)),
            Err(SealError::Tampered { chunk: 0 })
        ));
    }

    #[test]
    fn truncated_or_extended_file_is_refused() {
        let sealed = seal_with_chunk(&sample(300), &key(4), 100).expect("seal");
        let short = &sealed[..sealed.len() - TAG_LEN - 100];
        assert!(matches!(unseal(short, &key(4)), Err(SealError::Length { .. })));
        let mut long = sealed.clone();
        long.extend_from_slice(&[0u8; 8]);
        assert!(matches!(unseal(&long, &key(4)), Err(SealError::Length { .. })));
        assert!(verify_sealed(short, short.len() as u64, &key(4)).is_err());
    }

    #[test]
    fn dropping_the_last_chunk_and_fixing_the_length_still_fails() {
        // Cut the final chunk and rewrite the length so the sizes agree: the header is every
        // chunk's associated data and the old chunk 1 was not sealed as the last one.
        let sealed = seal_with_chunk(&sample(250), &key(5), 100).expect("seal");
        let mut forged = sealed[..SEAL_HEADER_LEN + 2 * (100 + TAG_LEN)].to_vec();
        let mut header = SealHeader::parse(&forged).expect("header");
        header.plaintext_len = 200;
        forged[..SEAL_HEADER_LEN].copy_from_slice(&header.encode());
        assert!(matches!(
            unseal(&forged, &key(5)),
            Err(SealError::Tampered { chunk: 0 })
        ));
    }

    #[test]
    fn hostile_header_sizes_are_refused() {
        let mut sealed = seal(&sample(10), &key(6)).expect("seal");
        sealed[12..16].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(SealHeader::parse(&sealed), Err(SealError::BadHeader(_))));
        let mut sealed = seal(&sample(10), &key(6)).expect("seal");
        sealed[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(unseal(&sealed, &key(6)).is_err());
        let mut sealed = seal(&sample(10), &key(6)).expect("seal");
        sealed[8] = 9;
        assert!(matches!(unseal(&sealed, &key(6)), Err(SealError::BadHeader(_))));
    }

    #[test]
    fn key_hex_parses_and_debug_redacts() {
        let text = "00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";
        let key = ContentKey::from_hex(&format!("  {text}\n")).expect("hex");
        let debug = format!("{key:?}");
        assert!(debug.contains("redacted"), "{debug}");
        assert!(!debug.to_lowercase().contains("00112233"), "{debug}");
        assert_eq!(key.key_id_hex().len(), 16);
        let err = ContentKey::from_hex("zz").expect_err("short");
        assert!(!err.to_string().contains("zz"));
        let bad = format!("{}g", &text[..63]);
        let err = ContentKey::from_hex(&bad).expect_err("non-hex");
        assert!(!err.to_string().contains(&text[..20]));
    }

    #[test]
    fn seal_file_in_place_is_idempotent_and_refuses_non_paks() {
        let dir = regia_test_utils::unique_temp_dir("pak_seal_file");
        let path = dir.join("base.fpak");
        let mut plain = crate::pak::FPAK_MAGIC.to_vec();
        plain.extend_from_slice(&sample(500));
        std::fs::write(&path, &plain).expect("write");
        seal_file_in_place(&path, &key(8)).expect("seal");
        let once = std::fs::read(&path).expect("read");
        assert!(is_sealed_file(&path));
        seal_file_in_place(&path, &key(8)).expect("again");
        assert_eq!(std::fs::read(&path).expect("read"), once);
        assert_eq!(unseal(&once, &key(8)).expect("unseal"), plain);
        let other = dir.join("notes.txt");
        std::fs::write(&other, b"hello").expect("write");
        assert!(matches!(
            seal_file_in_place(&other, &key(8)),
            Err(SealError::BadHeader(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seal_file_in_place_refuses_file_already_sealed_with_other_key() {
        let dir = regia_test_utils::unique_temp_dir("pak_seal_wrong_key");
        let path = dir.join("base.fpak");
        let mut plain = crate::pak::FPAK_MAGIC.to_vec();
        plain.extend_from_slice(&sample(500));
        std::fs::write(&path, &plain).expect("write");
        seal_file_in_place(&path, &key(8)).expect("seal with first key");
        let before = std::fs::read(&path).expect("read sealed");
        let err = seal_file_in_place(&path, &key(9)).expect_err("re-sealing with a different key must fail");
        assert!(matches!(err, SealError::WrongKey { .. }), "{err}");
        assert_eq!(std::fs::read(&path).expect("read after"), before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
