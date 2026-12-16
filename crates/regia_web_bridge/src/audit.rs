// SPDX-License-Identifier: MPL-2.0
//! Shipping audit: proves a browser package carries no development bridge (spec 141 § 10,
//! ADR-11328). The web packager runs it on every shipping package; a development package is the
//! only kind allowed to contain the facade, and it must say so explicitly.
//!
//! A wasm module is walked section by section (WebAssembly core specification, binary format
//! § 5.5): every export name is checked against the facade's export prefix, and the data and custom
//! sections are scanned for the facade's marker strings. Loader, page and manifest text files are
//! scanned for the same markers and for token parameters.

use serde::Serialize;

/// Prefix of every wasm export the `facade-js` feature adds (`#[wasm_bindgen(js_name = ...)]`).
pub const FACADE_EXPORT_PREFIX: &str = "regia_web_bridge_";

/// Strings only a module or loader with the bridge contains.
pub const BRIDGE_MARKERS: &[&str] = &[
    crate::wire::BRIDGE_PROTOCOL,
    "regiaAgent",
    FACADE_EXPORT_PREFIX,
    "regia_bridge_token",
];

/// Whether a package is meant to carry the bridge. The packager passes this explicitly; there is
/// no default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageProfile {
    /// A development package: the bridge is expected.
    Development,
    /// A shipping package: the bridge must be absent.
    Shipping,
}

/// One reason a shipping package fails the audit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// The package file.
    pub file: String,
    /// What was found (`export:<name>`, `marker:<text>`, `malformed_wasm:<why>`).
    pub what: String,
}

/// Audits a package's files. `Development` accepts anything; `Shipping` returns every finding.
pub fn audit_package<'a>(
    profile: PackageProfile,
    files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
) -> Vec<Finding> {
    if profile == PackageProfile::Development {
        return Vec::new();
    }
    let mut findings = Vec::new();
    for (name, bytes) in files {
        if name.ends_with(".wasm") {
            match wasm_exports_and_blobs(bytes) {
                Ok((exports, blobs)) => {
                    for export in exports {
                        if export.starts_with(FACADE_EXPORT_PREFIX) {
                            findings.push(Finding {
                                file: name.into(),
                                what: format!("export:{export}"),
                            });
                        }
                    }
                    for blob in blobs {
                        scan_markers(name, blob, &mut findings);
                    }
                }
                Err(why) => findings.push(Finding {
                    file: name.into(),
                    what: format!("malformed_wasm:{why}"),
                }),
            }
        } else {
            scan_markers(name, bytes, &mut findings);
        }
    }
    findings.sort_by(|a, b| (&a.file, &a.what).cmp(&(&b.file, &b.what)));
    findings.dedup();
    findings
}

fn scan_markers(file: &str, bytes: &[u8], findings: &mut Vec<Finding>) {
    for marker in BRIDGE_MARKERS {
        if contains(bytes, marker.as_bytes()) {
            findings.push(Finding {
                file: file.into(),
                what: format!("marker:{marker}"),
            });
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// The export names of a wasm module, and the payloads of its data and custom sections.
pub fn wasm_exports_and_blobs(bytes: &[u8]) -> Result<(Vec<String>, Vec<&[u8]>), &'static str> {
    let rest = bytes.strip_prefix(b"\0asm").ok_or("no wasm magic")?;
    let mut rest = rest.strip_prefix(&[1, 0, 0, 0]).ok_or("not wasm version 1")?;
    let mut exports = Vec::new();
    let mut blobs = Vec::new();
    while let Some((&id, after)) = rest.split_first() {
        let (size, after) = leb_u32(after)?;
        let size = size as usize;
        if after.len() < size {
            return Err("section runs past the end");
        }
        let (payload, next) = after.split_at(size);
        match id {
            7 => {
                let (count, mut cursor) = leb_u32(payload)?;
                for _ in 0..count {
                    let (len, after) = leb_u32(cursor)?;
                    let len = len as usize;
                    if after.len() < len {
                        return Err("export name runs past its section");
                    }
                    let (name, after) = after.split_at(len);
                    exports.push(String::from_utf8_lossy(name).into_owned());
                    // kind byte, then the index.
                    let (_, after) = after.split_first().ok_or("export without a kind")?;
                    let (_, after) = leb_u32(after)?;
                    cursor = after;
                }
            }
            0 | 11 => blobs.push(payload),
            _ => {}
        }
        rest = next;
    }
    Ok((exports, blobs))
}

/// Reads an unsigned LEB128 `u32` (at most five bytes).
fn leb_u32(bytes: &[u8]) -> Result<(u32, &[u8]), &'static str> {
    let mut value: u32 = 0;
    for (i, &byte) in bytes.iter().enumerate().take(5) {
        let bits = u32::from(byte & 0x7f);
        if i == 4 && bits > 0x0f {
            return Err("LEB128 overflows u32");
        }
        value |= bits << (7 * i);
        if byte & 0x80 == 0 {
            return Ok((value, &bytes[i + 1..]));
        }
    }
    Err("truncated or overlong LEB128")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leb128() {
        assert_eq!(leb_u32(&[0x00]).expect("0").0, 0);
        assert_eq!(leb_u32(&[0xe5, 0x8e, 0x26]).expect("624485").0, 624_485);
        assert!(leb_u32(&[0x80]).is_err());
        assert!(leb_u32(&[0xff, 0xff, 0xff, 0xff, 0x7f]).is_err());
    }
}
