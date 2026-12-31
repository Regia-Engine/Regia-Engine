// SPDX-License-Identifier: MPL-2.0
//! The digest list: `<sha256>  <name>` lines, the format `sha256sum` writes and reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;

use ring::digest::{Context, SHA256};

use crate::PinError;

/// Pinned digests by file name. One name may have several lines: each is an accepted version.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PinList {
    digests: BTreeMap<String, BTreeSet<String>>,
}

impl PinList {
    /// Parses the list. Blank lines and lines that start with `#` are skipped.
    ///
    /// # Errors
    /// [`PinError::ListInvalid`] for a line that is not 64 lowercase hex digits, two spaces and a relative
    /// name without `..`.
    pub fn parse(text: &str) -> Result<Self, PinError> {
        let mut digests: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (index, line) in text.lines().enumerate() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let invalid = |why| PinError::ListInvalid { line: index + 1, why };
            let (digest, name) = line
                .split_once("  ")
                .ok_or_else(|| invalid("expected a digest, two spaces and a name"))?;
            if digest.len() != 64 || !digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(invalid("the digest is not 64 lowercase hex digits"));
            }
            let relative = !name.is_empty()
                && !name.contains('\\')
                && name
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != "..");
            if !relative {
                return Err(invalid("the name is not a relative path"));
            }
            digests
                .entry(name.to_owned())
                .or_default()
                .insert(digest.to_owned());
        }
        Ok(Self { digests })
    }

    /// Whether the list has a digest for `name`.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.digests.contains_key(name)
    }

    /// Hashes the file at `path` and compares it with the digests pinned for `name`.
    ///
    /// # Errors
    /// [`PinError::NotListed`], [`PinError::Read`] or [`PinError::Mismatch`].
    pub fn check_file(&self, name: &str, path: &Path) -> Result<(), PinError> {
        let expected = self.digests.get(name).ok_or_else(|| PinError::NotListed {
            name: name.to_owned(),
        })?;
        let got = sha256_file(path).map_err(|source| PinError::Read {
            path: path.display().to_string(),
            source,
        })?;
        if expected.contains(&got) {
            return Ok(());
        }
        Err(PinError::Mismatch {
            name: name.to_owned(),
            expected: expected.iter().cloned().collect::<Vec<_>>().join(" or "),
            got,
        })
    }
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut context = Context::new(&SHA256);
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex(context.finish().as_ref()));
        }
        context.update(&buffer[..read]);
    }
}

/// Lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        // Writing to a String cannot fail.
        let _ = write!(out, "{byte:02x}");
        out
    })
}
