// SPDX-License-Identifier: MPL-2.0
//! The relay request: `multipart/form-data` (RFC 7578) with a `manifest` JSON part and a `file`
//! ZIP part (spec 28 § 10.4).

use std::fmt::Write as _;

use super::bundle::json_string;
use super::{MAX_SUMMARY_CHARS, MAX_TESTER_CHARS, Reason};

/// The relay's `manifest` part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayManifest {
    /// Always [`super::APP`].
    pub app: String,
    /// The engine version ([`super::version`]).
    pub version: String,
    /// `linux`, `windows` or `macos`.
    pub platform: String,
    /// Why the report is sent.
    pub reason: Reason,
    /// The install id, when sharing is on.
    pub install: Option<String>,
    /// The GitHub login the user gave, if any.
    pub tester: Option<String>,
    /// One line on what went wrong, scrubbed, at most 300 characters.
    pub summary: Option<String>,
}

impl RelayManifest {
    /// A manifest for this build. `None` on a platform where sharing is not offered.
    #[must_use]
    pub fn new(
        reason: Reason,
        install: Option<String>,
        tester: Option<String>,
        summary: Option<&str>,
    ) -> Option<Self> {
        Some(Self {
            app: super::APP.to_owned(),
            version: super::version(),
            platform: super::platform()?.to_owned(),
            reason,
            install,
            tester: tester.map(|t| t.chars().take(MAX_TESTER_CHARS).collect()),
            summary: summary.map(one_line).filter(|s| !s.is_empty()),
        })
    }

    /// The JSON text of the `manifest` part (keys in a fixed order).
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut text = String::from("{");
        let _ = write!(
            text,
            "\"app\":{},\"version\":{},\"platform\":{},\"reason\":{}",
            json_string(&self.app),
            json_string(&self.version),
            json_string(&self.platform),
            json_string(self.reason.as_str())
        );
        for (key, value) in [
            ("install", &self.install),
            ("tester", &self.tester),
            ("summary", &self.summary),
        ] {
            if let Some(value) = value {
                let _ = write!(text, ",\"{key}\":{}", json_string(value));
            }
        }
        text.push('}');
        text
    }

    /// Reads back a manifest [`Self::to_json`] wrote (the outbox keeps it beside the ZIP). A
    /// small reader for exactly that shape: flat object, string values.
    #[must_use]
    pub fn from_json(text: &str) -> Option<Self> {
        let fields = parse_flat_object(text)?;
        let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        Some(Self {
            app: get("app")?,
            version: get("version")?,
            platform: get("platform")?,
            reason: Reason::parse(&get("reason")?)?,
            install: get("install"),
            tester: get("tester"),
            summary: get("summary"),
        })
    }
}

/// `text` as one line: line breaks and tabs become spaces, trimmed, at most 300 characters.
#[must_use]
pub fn one_line(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    flat.trim().chars().take(MAX_SUMMARY_CHARS).collect()
}

/// A request body and its `Content-Type`.
#[derive(Debug, Clone)]
pub struct Multipart {
    /// The body bytes.
    pub body: Vec<u8>,
    /// `multipart/form-data; boundary=...`.
    pub content_type: String,
}

/// Builds the request for `manifest` and `zip`. The boundary is derived from the ZIP's CRC and
/// length and checked not to occur in either part.
#[must_use]
pub fn build(manifest: &RelayManifest, zip: &[u8], file_name: &str) -> Multipart {
    let json = manifest.to_json();
    let mut salt = super::zip::crc32(zip) ^ (zip.len() as u32);
    let boundary = loop {
        let candidate = format!("regia-log-{salt:08x}-{:08x}", super::zip::crc32(json.as_bytes()));
        let needle = candidate.as_bytes();
        let clash = |hay: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
        if !clash(zip) && !clash(json.as_bytes()) {
            break candidate;
        }
        salt = salt.wrapping_mul(0x9E37_79B9).wrapping_add(1);
    };
    let safe_name: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut body = Vec::with_capacity(zip.len() + json.len() + 512);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"manifest\"\r\n");
    body.extend_from_slice(b"Content-Type: application/json\r\n\r\n");
    body.extend_from_slice(json.as_bytes());
    body.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n").as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: application/zip\r\n\r\n");
    body.extend_from_slice(zip);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Multipart {
        body,
        content_type: format!("multipart/form-data; boundary={boundary}"),
    }
}

/// Parses `{"k":"v",...}` with string values only (the escapes [`json_string`] writes).
fn parse_flat_object(text: &str) -> Option<Vec<(String, String)>> {
    let mut chars = text.trim().chars().peekable();
    if chars.next()? != '{' {
        return None;
    }
    let mut fields = Vec::new();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        match chars.peek()? {
            '}' => return Some(fields),
            '"' => {}
            _ => return None,
        }
        let key = read_string(&mut chars)?;
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.next()? != ':' {
            return None;
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let value = read_string(&mut chars)?;
        fields.push((key, value));
    }
}

fn read_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let hex: String = (0..4).filter_map(|_| chars.next()).collect();
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
}
