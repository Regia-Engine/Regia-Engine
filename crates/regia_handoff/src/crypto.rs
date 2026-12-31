// SPDX-License-Identifier: MPL-2.0
//! Chunk sealing and the pairing proof.
//!
//! The AEAD key is HKDF-SHA256 of the pairing secret (salt `regia-handoff/1`, info `chunk-key`).
//! The 12-byte nonce is the chunk index as a little-endian `u64` followed by four zero bytes.
//! The pairing proof is HMAC-SHA256 over `regia-handoff/1`, the game id, and the manifest path.
//! The manifest proof is HMAC-SHA256 with the same key over its own domain line, the same request
//! fields, and the manifest bytes. No field can hold a newline, so the messages cannot collide.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, MAX_TAG_LEN, NONCE_LEN, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};

use crate::error::HandoffError;

const SALT: &[u8] = b"regia-handoff/1";
const INFO: &[u8] = b"chunk-key";
const PROOF_PREFIX: &[u8] = b"regia-handoff/1\n";
const MANIFEST_PREFIX: &str = "regia-handoff manifest";

/// Version of the request and response exchange. Version 1 sent the manifest without a proof.
pub(crate) const EXCHANGE_VERSION: u32 = 2;

/// Reason token of a sender that does not prove its manifest.
pub(crate) const MANIFEST_UNPROVEN: &str = "manifest_unproven";

/// Authentication tag length appended to each sealed chunk.
pub(crate) const TAG_LEN: usize = MAX_TAG_LEN;

struct KeyLen;

impl KeyType for KeyLen {
    fn len(&self) -> usize {
        32
    }
}

/// 32 random bytes for a new pairing key.
pub(crate) fn random_key() -> Result<[u8; 32], HandoffError> {
    let mut key = [0u8; 32];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| HandoffError::Protocol("random key".to_string()))?;
    Ok(key)
}

/// HKDF-SHA256 chunk key derived from the pairing secret.
pub(crate) fn chunk_key(secret: &[u8; 32]) -> Result<[u8; 32], HandoffError> {
    let salt = Salt::new(HKDF_SHA256, SALT);
    let prk = salt.extract(secret);
    let okm = prk
        .expand(&[INFO], KeyLen)
        .map_err(|_| HandoffError::Protocol("hkdf".to_string()))?;
    let mut out = [0u8; 32];
    okm.fill(&mut out)
        .map_err(|_| HandoffError::Protocol("hkdf".to_string()))?;
    Ok(out)
}

fn aead(secret: &[u8; 32]) -> Result<LessSafeKey, HandoffError> {
    let raw = chunk_key(secret)?;
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &raw)
        .map_err(|_| HandoffError::Protocol("aead key".to_string()))?;
    Ok(LessSafeKey::new(unbound))
}

fn nonce_for(index: u64) -> Nonce {
    let mut bytes = [0u8; NONCE_LEN];
    bytes[..8].copy_from_slice(&index.to_le_bytes());
    Nonce::assume_unique_for_key(bytes)
}

/// Seal `plain` as chunk `index`. The returned buffer is plaintext plus the tag.
pub(crate) fn seal(secret: &[u8; 32], index: u64, plain: &[u8]) -> Result<Vec<u8>, HandoffError> {
    let key = aead(secret)?;
    let mut buf = plain.to_vec();
    key.seal_in_place_append_tag(nonce_for(index), Aad::empty(), &mut buf)
        .map_err(|_| HandoffError::Protocol("seal".to_string()))?;
    Ok(buf)
}

/// Open a sealed chunk in place. The returned slice is the plaintext prefix of `sealed`.
pub(crate) fn open<'a>(
    secret: &[u8; 32],
    index: u64,
    sealed: &'a mut [u8],
) -> Result<&'a mut [u8], HandoffError> {
    let key = aead(secret)?;
    key.open_in_place(nonce_for(index), Aad::empty(), sealed)
        .map_err(|_| HandoffError::Tampered)
}

fn proof_message(game_id: &str, manifest_path: &str) -> Vec<u8> {
    let mut msg = Vec::with_capacity(PROOF_PREFIX.len() + game_id.len() + 1 + manifest_path.len());
    msg.extend_from_slice(PROOF_PREFIX);
    msg.extend_from_slice(game_id.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(manifest_path.as_bytes());
    msg
}

/// HMAC-SHA256 pairing proof for the game id and manifest path.
pub(crate) fn proof(secret: &[u8; 32], game_id: &str, manifest_path: &str) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let tag = hmac::sign(&key, &proof_message(game_id, manifest_path));
    let mut out = [0u8; 32];
    let src = tag.as_ref();
    let n = src.len().min(out.len());
    out[..n].copy_from_slice(&src[..n]);
    out
}

/// Constant-time check of a presented pairing proof.
pub(crate) fn proof_ok(secret: &[u8; 32], game_id: &str, manifest_path: &str, presented: &[u8]) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    hmac::verify(&key, &proof_message(game_id, manifest_path), presented).is_ok()
}

fn manifest_message(game_id: &str, manifest_path: &str, manifest: &[u8]) -> Vec<u8> {
    let mut msg = format!("{MANIFEST_PREFIX}\n{EXCHANGE_VERSION}\n{game_id}\n{manifest_path}\n").into_bytes();
    msg.extend_from_slice(manifest);
    msg
}

/// Value of the manifest proof header: the exchange version, a space, and the hex HMAC.
pub(crate) fn manifest_proof(
    secret: &[u8; 32],
    game_id: &str,
    manifest_path: &str,
    manifest: &[u8],
) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let tag = hmac::sign(&key, &manifest_message(game_id, manifest_path, manifest));
    format!("{EXCHANGE_VERSION} {}", encode_hex(tag.as_ref()))
}

/// Check that the holder of the pairing key sent `manifest`, in constant time.
///
/// A sender that gives no proof of this version is [`HandoffError::Protocol`] with the detail
/// [`MANIFEST_UNPROVEN`]. A proof that does not match is [`HandoffError::Tampered`].
pub(crate) fn check_manifest_proof(
    secret: &[u8; 32],
    game_id: &str,
    manifest_path: &str,
    manifest: &[u8],
    presented: Option<&str>,
) -> Result<(), HandoffError> {
    let unproven = || HandoffError::Protocol(MANIFEST_UNPROVEN.to_string());
    let (version, hex) = presented
        .and_then(|text| text.split_once(' '))
        .ok_or_else(unproven)?;
    if version.parse() != Ok(EXCHANGE_VERSION) {
        return Err(unproven());
    }
    let tag = decode_key(hex).map_err(|_| unproven())?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    hmac::verify(&key, &manifest_message(game_id, manifest_path, manifest), &tag)
        .map_err(|_| HandoffError::Tampered)
}

/// Lowercase hex, two characters per byte.
pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decode a 64-character hex pairing key.
pub(crate) fn decode_key(text: &str) -> Result<[u8; 32], HandoffError> {
    let raw = text.as_bytes();
    let (chunks, rest) = raw.as_chunks::<2>();
    if !rest.is_empty() || chunks.len() != 32 {
        return Err(HandoffError::BadPayload("key".to_string()));
    }
    let mut out = [0u8; 32];
    for (i, [hi, lo]) in chunks.iter().enumerate() {
        let hi = hex_val(*hi).ok_or_else(|| HandoffError::BadPayload("key".to_string()))?;
        let lo = hex_val(*lo).ok_or_else(|| HandoffError::BadPayload("key".to_string()))?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

/// SHA-256 of `bytes`, lowercase hex.
#[cfg(test)]
pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    encode_hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

/// SHA-256 of the whole file at `path`, lowercase hex.
pub fn file_sha256(path: &Path) -> Result<String, HandoffError> {
    let mut file = File::open(path)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(encode_hex(ctx.finish().as_ref()))
}

/// SHA-256 of exactly `size` bytes. Extra trailing bytes are a mismatch.
pub(crate) fn sha256_exact(path: &Path, size: u64) -> Result<String, HandoffError> {
    let mut file = File::open(path)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut left = size;
    let mut buf = [0u8; 64 * 1024];
    let cap = u64::try_from(buf.len()).map_err(|_| HandoffError::Protocol("buffer".to_string()))?;
    while left > 0 {
        let want =
            usize::try_from(left.min(cap)).map_err(|_| HandoffError::Protocol("buffer".to_string()))?;
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            return Err(HandoffError::HashMismatch);
        }
        ctx.update(&buf[..n]);
        let n64 = u64::try_from(n).map_err(|_| HandoffError::Protocol("read".to_string()))?;
        left = left.saturating_sub(n64);
    }
    let extra = file.read(&mut buf[..1])?;
    if extra != 0 {
        return Err(HandoffError::HashMismatch);
    }
    Ok(encode_hex(ctx.finish().as_ref()))
}
