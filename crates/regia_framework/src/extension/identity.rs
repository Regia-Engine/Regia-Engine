// SPDX-License-Identifier: MPL-2.0
//! The identity record of a dynamic extension (`specs/57` § 2.8.1, ADR-12189).
//!
//! The ABI stamp ([`super::stamp`]) proves that a library matches this engine build; it does not
//! say *which* extension the library is. The identity record does: a second fixed-layout
//! `#[repr(C)]` record, exported as the data symbol [`IDENTITY_DATA_SYMBOL`], that carries the
//! extension id and version as written in the manifest the library embeds, and the same
//! `manifest_hash` the stamp carries. The host reads it from the **file**, with the same
//! bounds-checked object readers as the stamp, before the dynamic loader runs anything, and
//! refuses a library whose identity is missing, damaged or names another extension.
//!
//! `regia::extension!` builds the record at compile time with [`ExtensionIdentity::from_manifest`],
//! which reads the top-level `id = "..."` and `version = "..."` lines of the manifest (the part of
//! the manifest before its first `[table]`). The record is a statement the library makes about
//! itself; it is not a signature and not a security boundary (spec § 2.7).

use std::fmt;

use super::stamp::{ExtensionStamp, StampError, manifest_hash, padded};

/// The first eight bytes of every identity record.
pub const IDENTITY_MAGIC: [u8; 8] = *b"REGIAEID";
/// The identity layout version this build writes and reads.
pub const IDENTITY_VERSION: u32 = 1;
/// Size of the record in bytes.
pub const IDENTITY_SIZE: usize = 160;
/// Name of the exported identity **data** symbol, read from the library file without loading it.
pub const IDENTITY_DATA_SYMBOL: &str = "REGIA_EXTENSION_IDENTITY";
/// Bytes of the `id` field (an id is at most 32 characters, `specs/57` § 2.1; one NUL always ends it).
pub const IDENTITY_ID_BYTES: usize = 48;
/// Bytes of the `version` field (a semver text of at most 63 characters; one NUL always ends it).
pub const IDENTITY_VERSION_BYTES: usize = 64;

/// The fixed-layout record a dynamic extension exports next to its stamp (spec § 2.8.1).
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ExtensionIdentity {
    /// [`IDENTITY_MAGIC`].
    pub magic: [u8; 8],
    /// [`IDENTITY_VERSION`].
    pub identity_version: u32,
    /// Zero; keeps the text fields at an 8-byte offset.
    pub reserved: u32,
    /// The extension id from the manifest, NUL padded. All zero when the manifest has no
    /// top-level `id = "..."` line the compile-time reader understands.
    pub id: [u8; IDENTITY_ID_BYTES],
    /// The extension version text from the manifest, NUL padded. All zero when unreadable or longer
    /// than 63 bytes.
    pub version: [u8; IDENTITY_VERSION_BYTES],
    /// [`manifest_hash`] of the embedded manifest: the same value as the stamp's `manifest_hash`.
    pub manifest_hash: [u8; 32],
}

const _: () = assert!(std::mem::size_of::<ExtensionIdentity>() == IDENTITY_SIZE);

/// One field of the record: name, byte offset and length.
pub const IDENTITY_FIELDS: [(&str, usize, usize); 6] = [
    ("magic", 0, 8),
    ("identity_version", 8, 4),
    ("reserved", 12, 4),
    ("id", 16, IDENTITY_ID_BYTES),
    ("version", 64, IDENTITY_VERSION_BYTES),
    ("manifest_hash", 128, 32),
];

/// Whether `b` is a space or a tab.
const fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// The value of the top-level string key `key` in TOML text, as fixed bytes with one NUL at the end
/// at least; all zero when the key is absent before the first table header, its value is not a
/// one-line string without escapes, or the value does not fit.
///
/// A subset of TOML (`key = "value"` or `key = 'value'` on one line, blanks around `=`, comment
/// lines skipped), enough for the manifest lines `regia plugin new` writes. It runs at compile
/// time, so it is written without iterators or allocation.
const fn top_level_string<const N: usize>(text: &[u8], key: &[u8]) -> [u8; N] {
    let empty = [0u8; N];
    let mut at = 0;
    while at < text.len() {
        // At the start of a line: skip leading blanks.
        while at < text.len() && is_blank(text[at]) {
            at += 1;
        }
        if at < text.len() && text[at] == b'[' {
            return empty; // The first table header ends the top level.
        }
        // Does the line start with `key` followed by a blank or `=`?
        let mut k = 0;
        while k < key.len() && at + k < text.len() && text[at + k] == key[k] {
            k += 1;
        }
        let after = at + k;
        if k == key.len() && after < text.len() && (is_blank(text[after]) || text[after] == b'=') {
            let mut p = after;
            while p < text.len() && is_blank(text[p]) {
                p += 1;
            }
            if p >= text.len() || text[p] != b'=' {
                return empty;
            }
            p += 1;
            while p < text.len() && is_blank(text[p]) {
                p += 1;
            }
            if p >= text.len() || (text[p] != b'"' && text[p] != b'\'') {
                return empty;
            }
            let quote = text[p];
            p += 1;
            let mut out = [0u8; N];
            let mut n = 0;
            while p < text.len() && text[p] != quote {
                let b = text[p];
                if b == b'\n' || b == b'\r' || (quote == b'"' && b == b'\\') || n + 1 >= N {
                    return empty;
                }
                out[n] = b;
                n += 1;
                p += 1;
            }
            if p >= text.len() {
                return empty; // No closing quote.
            }
            return out;
        }
        // Skip the rest of the line.
        while at < text.len() && text[at] != b'\n' {
            at += 1;
        }
        at += 1;
    }
    empty
}

fn text_of(bytes: &[u8]) -> &str {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).unwrap_or("")
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })
}

impl ExtensionIdentity {
    /// The identity of the extension whose `regia-plugin.toml` bytes are `manifest`: its top-level
    /// `id` and `version` and the [`manifest_hash`] of the bytes. `const`, so `regia::extension!`
    /// bakes it into a `static` of the library.
    #[must_use]
    pub const fn from_manifest(manifest: &[u8]) -> Self {
        Self {
            magic: IDENTITY_MAGIC,
            identity_version: IDENTITY_VERSION,
            reserved: 0,
            id: top_level_string::<IDENTITY_ID_BYTES>(manifest, b"id"),
            version: top_level_string::<IDENTITY_VERSION_BYTES>(manifest, b"version"),
            manifest_hash: manifest_hash(manifest),
        }
    }

    /// A record from its parts (tools and tests). Text longer than its field keeps a NUL at the end
    /// and is cut there.
    #[must_use]
    pub const fn new(id: &str, version: &str, manifest_hash: [u8; 32]) -> Self {
        Self {
            magic: IDENTITY_MAGIC,
            identity_version: IDENTITY_VERSION,
            reserved: 0,
            id: padded::<IDENTITY_ID_BYTES>(id),
            version: padded::<IDENTITY_VERSION_BYTES>(version),
            manifest_hash,
        }
    }

    /// The record as bytes (little-endian numbers), the same bytes as its in-memory layout.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; IDENTITY_SIZE] {
        let mut out = [0u8; IDENTITY_SIZE];
        out[0..8].copy_from_slice(&self.magic);
        out[8..12].copy_from_slice(&self.identity_version.to_le_bytes());
        out[12..16].copy_from_slice(&self.reserved.to_le_bytes());
        out[16..64].copy_from_slice(&self.id);
        out[64..128].copy_from_slice(&self.version);
        out[128..160].copy_from_slice(&self.manifest_hash);
        out
    }

    /// Reads a record. Checks the length, the magic and the layout version only;
    /// [`Self::verify`] compares it with what the host expects.
    ///
    /// # Errors
    ///
    /// [`StampError::NotAnExtension`] for fewer than [`IDENTITY_SIZE`] bytes, a bad magic or an
    /// identity layout version this build does not read.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, StampError> {
        let Some(b) = bytes.get(..IDENTITY_SIZE) else {
            return Err(StampError::NotAnExtension(format!(
                "identity record is {} bytes, {IDENTITY_SIZE} expected",
                bytes.len()
            )));
        };
        if b[0..8] != IDENTITY_MAGIC {
            return Err(StampError::NotAnExtension("bad identity magic".into()));
        }
        let identity_version = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
        if identity_version != IDENTITY_VERSION {
            return Err(StampError::NotAnExtension(format!(
                "identity record version {identity_version}, this engine reads {IDENTITY_VERSION}; rebuild the extension with `regia plugin build`"
            )));
        }
        let mut identity = Self::new("", "", [0; 32]);
        identity.reserved = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
        identity.id.copy_from_slice(&b[16..64]);
        identity.version.copy_from_slice(&b[64..128]);
        identity.manifest_hash.copy_from_slice(&b[128..160]);
        Ok(identity)
    }

    /// Reads the record from the exported [`IDENTITY_DATA_SYMBOL`] of a library file (ELF, PE or
    /// Mach-O bytes), without loading it, through the file's own symbol table and address mapping
    /// (as the stamp, ADR-2844).
    ///
    /// # Errors
    ///
    /// [`StampError::NotAnExtension`] when the bytes are no supported object, the symbol is not
    /// exported, its bytes are not backed by the file, or the record is short or damaged.
    pub fn from_object_bytes(file: &[u8]) -> Result<Self, StampError> {
        use super::objfile::{ObjError, ObjFile};
        let object = ObjFile::parse(file).map_err(|e| StampError::NotAnExtension(e.to_string()))?;
        let bytes = object
            .exported_data(IDENTITY_DATA_SYMBOL, IDENTITY_SIZE)
            .map_err(|e| match e {
                ObjError::SymbolMissing => StampError::NotAnExtension(format!(
                    "no exported `{IDENTITY_DATA_SYMBOL}` symbol (the extension identity); rebuild the extension with `regia plugin build`"
                )),
                other => StampError::NotAnExtension(other.to_string()),
            })?;
        Self::from_bytes(bytes)
    }

    /// Checks that the record names extension `id` and the manifest the matching `stamp` was
    /// built from. Call it after the stamp itself passed.
    ///
    /// # Errors
    ///
    /// [`StampError::NotAnExtension`] when the id is empty or another id, or the manifest hash
    /// differs from the stamp's: the library does not say it is this extension.
    pub fn verify(&self, id: &str, stamp: &ExtensionStamp) -> Result<(), StampError> {
        if self.id().is_empty() {
            return Err(StampError::NotAnExtension(format!(
                "the identity record has no id; write `id = \"{id}\"` on its own line before the first table of the manifest and rebuild"
            )));
        }
        if self.id() != id {
            return Err(StampError::NotAnExtension(format!(
                "the library's identity is `{}`, the manifest says `{id}`",
                self.identity_string()
            )));
        }
        if self.manifest_hash != stamp.manifest_hash {
            return Err(StampError::NotAnExtension(
                "the identity record and the stamp name different manifests".into(),
            ));
        }
        Ok(())
    }

    /// The extension id without padding (empty when unreadable).
    #[must_use]
    pub fn id(&self) -> &str {
        text_of(&self.id)
    }

    /// The extension version text without padding (empty when unreadable).
    #[must_use]
    pub fn version(&self) -> &str {
        text_of(&self.version)
    }

    /// The identity as one string: `<id>@<version>#<first 8 bytes of manifest_hash, hex>`, for
    /// example `dialogue@1.4.2#0123456789abcdef`. Two extensions never share it; two builds of the
    /// same extension from the same manifest do.
    #[must_use]
    pub fn identity_string(&self) -> String {
        format!(
            "{}@{}#{}",
            self.id(),
            self.version(),
            hex(&self.manifest_hash[..8])
        )
    }

    /// The fields as JSON-friendly strings, for `plugin.info`.
    #[must_use]
    pub fn describe(&self) -> Vec<(&'static str, String)> {
        vec![
            ("identity", self.identity_string()),
            ("identity_version", self.identity_version.to_string()),
            ("id", self.id().to_owned()),
            ("version", self.version().to_owned()),
            ("manifest_hash", hex(&self.manifest_hash)),
        ]
    }
}

impl fmt::Debug for ExtensionIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ExtensionIdentity")
            .field(&self.identity_string())
            .finish()
    }
}

impl fmt::Display for ExtensionIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.identity_string())
    }
}

#[cfg(test)]
mod tests {
    use super::super::objfile::synth;
    use super::super::stamp::STAMP_DATA_SYMBOL;
    use super::*;

    const DIALOGUE: &[u8] = b"format_version = 1\nid        = \"dialogue\"\nname = \"Dialogue Trees\"\nversion   = \"1.4.2\"\n\n[[dependency]]\nid = \"ui_extras\"\nversion = \">=2.1, <3\"\n";

    #[test]
    fn layout_offsets_match_the_field_table() {
        let identity = ExtensionIdentity::new("dialogue", "1.4.2", [7; 32]);
        let bytes = identity.to_bytes();
        let mut end = 0;
        for (_, offset, len) in IDENTITY_FIELDS {
            assert_eq!(offset, end, "fields are contiguous");
            end = offset + len;
        }
        assert_eq!(end, IDENTITY_SIZE);
        assert_eq!(&bytes[0..8], b"REGIAEID");
        assert_eq!(&bytes[16..24], b"dialogue");
        assert_eq!(&bytes[64..69], b"1.4.2");
        assert_eq!(std::mem::offset_of!(ExtensionIdentity, id), 16);
        assert_eq!(std::mem::offset_of!(ExtensionIdentity, version), 64);
        assert_eq!(std::mem::offset_of!(ExtensionIdentity, manifest_hash), 128);
    }

    #[test]
    fn the_manifest_gives_the_identity_at_compile_time() {
        const IDENTITY: ExtensionIdentity = ExtensionIdentity::from_manifest(DIALOGUE);
        assert_eq!(IDENTITY.id(), "dialogue");
        assert_eq!(
            IDENTITY.version(),
            "1.4.2",
            "the dependency's version is below a table"
        );
        assert_eq!(IDENTITY.manifest_hash, manifest_hash(DIALOGUE));
        let string = IDENTITY.identity_string();
        assert!(string.starts_with("dialogue@1.4.2#"), "{string}");
        assert_eq!(string.len(), "dialogue@1.4.2#".len() + 16);
    }

    #[test]
    fn the_reader_takes_the_toml_subset_and_refuses_the_rest() {
        let id = |text: &str| top_level_string::<IDENTITY_ID_BYTES>(text.as_bytes(), b"id");
        let read = |text: &str| text_of(&id(text)).to_owned();
        assert_eq!(read("id = \"a_b\"\n"), "a_b");
        assert_eq!(read("  id='lit'  # note\n"), "lit");
        assert_eq!(read("\tid\t=\t\"tab\""), "tab", "blanks and no final newline");
        assert_eq!(read("# id = \"no\"\nid = \"yes\"\n"), "yes", "comment lines");
        assert_eq!(read("identity = \"no\"\nid = \"yes\"\n"), "yes", "a longer key");
        assert_eq!(read("[table]\nid = \"no\"\n"), "", "below a table");
        assert_eq!(read("id = \"a\\\"b\"\n"), "", "escapes are not read");
        assert_eq!(read("id = \"open\n\"\n"), "", "a broken line");
        assert_eq!(read("id = \"unclosed"), "", "no closing quote");
        assert_eq!(read("id = 3\n"), "", "not a string");
        assert_eq!(read("id \"x\"\n"), "", "no equals sign");
        assert_eq!(read(&format!("id = \"{}\"\n", "x".repeat(47))), "x".repeat(47));
        assert_eq!(read(&format!("id = \"{}\"\n", "x".repeat(48))), "", "too long");
        assert_eq!(read(""), "");
        assert_eq!(read("version = \"1.0.0\"\r\nid = \"crlf\"\r\n"), "crlf");
    }

    #[test]
    fn round_trip_and_damage() {
        let identity = ExtensionIdentity::from_manifest(DIALOGUE);
        let back = ExtensionIdentity::from_bytes(&identity.to_bytes()).expect("round trip");
        assert_eq!(back, identity);
        let mut bad = identity.to_bytes();
        bad[0] ^= 1;
        assert_eq!(
            ExtensionIdentity::from_bytes(&bad).map_err(|e| e.code()),
            Err("not_an_extension")
        );
        let mut newer = identity.to_bytes();
        newer[8] = 2;
        let error = ExtensionIdentity::from_bytes(&newer).expect_err("a newer layout");
        assert!(error.to_string().contains("version 2"), "{error}");
        assert_eq!(
            ExtensionIdentity::from_bytes(&identity.to_bytes()[..100]).map_err(|e| e.code()),
            Err("not_an_extension")
        );
    }

    #[test]
    fn verify_names_the_extension_and_binds_the_stamp() {
        let identity = ExtensionIdentity::from_manifest(DIALOGUE);
        let stamp = ExtensionStamp::for_build(1, 2, manifest_hash(DIALOGUE));
        assert_eq!(identity.verify("dialogue", &stamp), Ok(()));
        let other = identity.verify("cheats", &stamp).expect_err("another id");
        assert!(other.to_string().contains("dialogue@1.4.2#"), "{other}");
        let unstamped = ExtensionStamp::for_build(1, 2, [0; 32]);
        assert_eq!(
            identity.verify("dialogue", &unstamped).map_err(|e| e.code()),
            Err("not_an_extension")
        );
        let blank = ExtensionIdentity::from_manifest(b"[package]\nid = \"late\"\n");
        let error = blank.verify("late", &stamp).expect_err("no id");
        assert!(error.to_string().contains("id = \"late\""), "{error}");
    }

    #[test]
    fn the_record_is_read_from_the_exported_symbol_in_each_format() {
        let identity = ExtensionIdentity::from_manifest(DIALOGUE);
        let record = identity.to_bytes();
        let stamp = ExtensionStamp::for_build(1, 2, identity.manifest_hash).to_bytes();
        let exports: [(&str, &[u8]); 2] = [(STAMP_DATA_SYMBOL, &stamp), (IDENTITY_DATA_SYMBOL, &record)];
        for bytes in [
            synth::elf64(&exports, &[]),
            synth::pe64(&exports, &[]),
            synth::macho64(&exports, &[]),
        ] {
            assert_eq!(ExtensionIdentity::from_object_bytes(&bytes), Ok(identity));
        }
        // The stamp alone is no identity, and the identity's bytes under another name prove nothing.
        for bytes in [
            synth::elf64(&[(STAMP_DATA_SYMBOL, &stamp)], &[]),
            synth::elf64(&[("other_name", &record)], &[]),
            record.to_vec(),
        ] {
            let error = ExtensionIdentity::from_object_bytes(&bytes).expect_err("refused");
            assert_eq!(error.code(), "not_an_extension", "{error}");
        }
    }
}
