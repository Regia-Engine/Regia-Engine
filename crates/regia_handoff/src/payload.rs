// SPDX-License-Identifier: MPL-2.0
//! Pairing URI `regia-companion:1?...`. Parsing returns an error and does not panic.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::addrs::MAX_ADDRESSES;
use crate::crypto::{decode_key, encode_hex, proof};
use crate::error::HandoffError;

/// URI scheme and version prefix.
pub const URI_PREFIX: &str = "regia-companion:1";

/// Manifest path written into a new pairing URI.
pub const DEFAULT_MANIFEST_PATH: &str = "/manifest";

const MAX_URI: usize = 8192;
const KEYS: &[&str] = &["a", "e", "g", "k", "m", "p", "port", "v"];

/// What a paired device needs to pull one bundle. The 32-byte `key` is the only secret, and the
/// `Debug` text leaves it out.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingPayload {
    /// URI version. This crate writes `1`.
    pub version: u32,
    /// Game id, matching the manifest.
    pub game_id: String,
    /// Package id of the phone or desktop app that should receive the bundle.
    pub package_id: String,
    /// LAN addresses to try, in order. Loopback is last when this crate builds the list.
    pub addresses: Vec<String>,
    /// TCP port of the bundle server.
    pub port: u16,
    /// 256-bit pairing secret.
    pub key: [u8; 32],
    /// Unix seconds when the key stops being accepted.
    pub expiry_unix: u64,
    /// Absolute HTTP path of the manifest. Always begins with `/`.
    pub manifest_path: String,
}

impl std::fmt::Debug for PairingPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingPayload")
            .field("version", &self.version)
            .field("game_id", &self.game_id)
            .field("package_id", &self.package_id)
            .field("addresses", &self.addresses)
            .field("port", &self.port)
            .field("key", &format_args!("<secret>"))
            .field("expiry_unix", &self.expiry_unix)
            .field("manifest_path", &self.manifest_path)
            .finish()
    }
}

impl PairingPayload {
    /// Parse a pairing URI. Hostile and truncated input returns [`HandoffError::BadPayload`].
    pub fn parse(uri: &str) -> Result<Self, HandoffError> {
        if uri.len() > MAX_URI {
            return Err(bad("length"));
        }
        let Some(query) = uri.strip_prefix(URI_PREFIX) else {
            return Err(bad("scheme"));
        };
        let Some(query) = query.strip_prefix('?') else {
            return Err(bad("query"));
        };
        if query.is_empty() {
            return Err(bad("query"));
        }
        let map = parse_query(query)?;
        if map.len() != KEYS.len() || KEYS.iter().any(|key| !map.contains_key(*key)) {
            return Err(bad("fields"));
        }
        let version: u32 = field(&map, "v")?.parse().map_err(|_| bad("version"))?;
        if version != 1 {
            return Err(bad("version"));
        }
        let port: u16 = field(&map, "port")?.parse().map_err(|_| bad("port"))?;
        if port == 0 {
            return Err(bad("port"));
        }
        let expiry_unix: u64 = field(&map, "e")?.parse().map_err(|_| bad("expiry"))?;
        let key = decode_key(field(&map, "k")?)?;
        let addresses = split_addresses(field(&map, "a")?)?;
        let payload = Self {
            version,
            game_id: field(&map, "g")?.to_string(),
            package_id: field(&map, "p")?.to_string(),
            addresses,
            port,
            key,
            expiry_unix,
            manifest_path: field(&map, "m")?.to_string(),
        };
        payload.check_fields()?;
        Ok(payload)
    }

    /// Format this payload. The result parses back to the same fields.
    pub fn to_uri(&self) -> Result<String, HandoffError> {
        self.check_fields()?;
        let addresses = self.addresses.join(",");
        let uri = format!(
            "{URI_PREFIX}?v={}&g={}&p={}&a={}&port={}&k={}&e={}&m={}",
            self.version,
            percent(&self.game_id),
            percent(&self.package_id),
            percent(&addresses),
            self.port,
            encode_hex(&self.key),
            self.expiry_unix,
            percent(&self.manifest_path),
        );
        if uri.len() > MAX_URI {
            return Err(bad("length"));
        }
        Ok(uri)
    }

    /// `true` when `now` is at or past [`Self::expiry_unix`].
    pub fn expired(&self, now: SystemTime) -> bool {
        match now.duration_since(UNIX_EPOCH) {
            Ok(dur) => dur.as_secs() >= self.expiry_unix,
            Err(_) => true,
        }
    }

    /// Hex HMAC the receiver sends on its first request.
    pub fn token(&self) -> String {
        encode_hex(&proof(&self.key, &self.game_id, &self.manifest_path))
    }

    /// First eight hex characters of the key, for a person to confirm the code they typed.
    pub fn short_code(&self) -> String {
        let hex = encode_hex(&self.key);
        hex.get(..8).unwrap_or(&hex).to_string()
    }

    fn check_fields(&self) -> Result<(), HandoffError> {
        if self.version != 1 {
            return Err(bad("version"));
        }
        if self.port == 0 {
            return Err(bad("port"));
        }
        require_label(&self.game_id, 128)?;
        require_label(&self.package_id, 200)?;
        if self.addresses.is_empty() || self.addresses.len() > MAX_ADDRESSES {
            return Err(bad("address"));
        }
        for addr in &self.addresses {
            parse_v4(addr)?;
        }
        if !valid_manifest_path(&self.manifest_path) {
            return Err(bad("path"));
        }
        Ok(())
    }
}

/// `true` when `path` is a manifest path this server will answer. A space would end the path in the
/// request line, so it is not one.
pub(crate) fn valid_manifest_path(path: &str) -> bool {
    if path.len() > 200 || !path.starts_with('/') || path.contains(['?', '#', '\\', '\0']) {
        return false;
    }
    if path == "/chunk" || path.starts_with("/chunk/") {
        return false;
    }
    if path.split('/').any(|part| part == "..") {
        return false;
    }
    path.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn bad(what: &str) -> HandoffError {
    HandoffError::BadPayload(what.to_string())
}

fn field<'a>(map: &'a BTreeMap<String, String>, key: &str) -> Result<&'a str, HandoffError> {
    map.get(key).map(String::as_str).ok_or_else(|| bad("fields"))
}

fn require_label(text: &str, max: usize) -> Result<(), HandoffError> {
    if text.is_empty() || text.len() > max || text.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(bad("label"));
    }
    Ok(())
}

fn parse_v4(text: &str) -> Result<(), HandoffError> {
    let ip: std::net::Ipv4Addr = text.parse().map_err(|_| bad("address"))?;
    if ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
        return Err(bad("address"));
    }
    Ok(())
}

fn split_addresses(text: &str) -> Result<Vec<String>, HandoffError> {
    if text.is_empty() {
        return Err(bad("address"));
    }
    let mut out = Vec::new();
    for part in text.split(',') {
        if part.is_empty() {
            return Err(bad("address"));
        }
        parse_v4(part)?;
        out.push(part.to_string());
    }
    Ok(out)
}

fn parse_query(query: &str) -> Result<BTreeMap<String, String>, HandoffError> {
    let mut map = BTreeMap::new();
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(bad("pair"));
        };
        if key.is_empty() || map.contains_key(key) {
            return Err(bad("key"));
        }
        map.insert(key.to_string(), percent_decode(value)?);
    }
    Ok(map)
}

fn percent(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(hex_digit(byte >> 4));
            out.push(hex_digit(byte & 0x0f));
        }
    }
    out
}

fn hex_digit(n: u8) -> char {
    char::from(b"0123456789abcdef"[usize::from(n & 0x0f)])
}

fn percent_decode(text: &str) -> Result<String, HandoffError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(bad("encoding"));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| bad("encoding"))?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| bad("encoding"))?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| bad("encoding"))
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
