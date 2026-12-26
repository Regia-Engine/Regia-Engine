// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/format/metadata.rs
// (https://github.com/Algebraic-UG/alembic_rust). Copyright (c) 2026 Algebraic UG. Changed for Regia Engine.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
use std::collections::BTreeMap;

use crate::error::{Error, Result};

const PAIR_SEPARATOR: char = ';';
const ASSIGNMENT_SEPARATOR: char = '=';

/// Key and value texts attached to an archive, object or property.
///
/// Entries are sorted by key. Entries with an empty value are not written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaData {
    entries: BTreeMap<String, String>,
}

impl MetaData {
    /// Metadata without entries.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets `key` to `value`, replacing any previous value.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidMetaData`] if the key or the value contains `;` or `=`, the separators of the format.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) -> Result<()> {
        let (key, value) = (key.into(), value.into());
        for text in [&key, &value] {
            if text.contains([PAIR_SEPARATOR, ASSIGNMENT_SEPARATOR]) {
                return Err(Error::InvalidMetaData { text: text.clone() });
            }
        }
        self.entries.insert(key, value);
        Ok(())
    }

    /// The value of `key`, if it is set.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    /// All entries, sorted by key.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }

    /// Metadata from texts this crate defines, which hold no separators.
    pub(crate) fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        MetaData {
            entries: pairs
                .iter()
                .map(|&(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }
    }

    pub(crate) fn deserialize(serialized: &str) -> Self {
        MetaData {
            entries: serialized
                .split(PAIR_SEPARATOR)
                .filter_map(|pair| pair.split_once(ASSIGNMENT_SEPARATOR))
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }
    }

    pub(crate) fn serialize(&self) -> String {
        let mut serialized = String::new();
        for (key, value) in self.entries().filter(|(_, value)| !value.is_empty()) {
            if !serialized.is_empty() {
                serialized.push(PAIR_SEPARATOR);
            }
            serialized.push_str(key);
            serialized.push(ASSIGNMENT_SEPARATOR);
            serialized.push_str(value);
        }
        serialized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_sorted_and_skips_empty_values() {
        let metadata = MetaData::from_pairs(&[("schema", "S"), ("empty", ""), ("geoScope", "var")]);
        let serialized = metadata.serialize();
        assert_eq!(serialized, "geoScope=var;schema=S");
        let read = MetaData::deserialize(&serialized);
        assert_eq!(read.get("schema"), Some("S"));
        assert_eq!(read.get("empty"), None);
        assert_eq!(MetaData::new().serialize(), "");
    }

    #[test]
    fn rejects_separators() {
        let mut metadata = MetaData::new();
        assert!(metadata.set("a;b", "x").is_err());
        assert!(metadata.set("a", "x=y").is_err());
        assert!(metadata.get("a").is_none());
    }
}
