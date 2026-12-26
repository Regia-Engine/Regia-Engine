// SPDX-License-Identifier: MPL-2.0
//! Reading, checking and writing authored RON formats that carry a `format_version`.
//!
//! An [`AuthoredFormat`] names one format family: its version, its size cap and its three stable error codes.
//! [`AuthoredFormat::read`] refuses an oversized text and an unknown version before the typed parse, so a file
//! from a newer engine reports its version and not a parse error. The `check_*` helpers report the field
//! path of the value they refuse. The crowd formats (`docs/formats/crowds.md`) are built on this module.

use std::fmt::Display;

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// Longest name in an authored crowd file, in UTF-8 bytes.
pub const MAX_AUTHORED_NAME: usize = 64;

/// One authored RON format family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthoredFormat {
    /// The registry name (`docs/formats/format-hashes.ron`).
    pub name: &'static str,
    /// The version this build reads and writes.
    pub version: u32,
    /// The largest text accepted, in bytes.
    pub max_bytes: usize,
    /// The error code for an unknown `format_version`.
    pub version_code: &'static str,
    /// The error code for a syntax error, an unknown field or a wrong type.
    pub parse_code: &'static str,
    /// The error code for a value that parses but is not allowed.
    pub invalid_code: &'static str,
}

/// Why an authored file was refused.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AuthoredError {
    /// `format_version` is not the version this build reads.
    #[error("{code}: unsupported version {found} (this build reads version {supported})")]
    Version {
        /// The stable error code.
        code: &'static str,
        /// The version in the file.
        found: u32,
        /// The version this build reads.
        supported: u32,
    },
    /// The text is not RON of the format's shape.
    #[error("{code}: {message}")]
    Parse {
        /// The stable error code.
        code: &'static str,
        /// The parser's message, with the position when it has one.
        message: String,
    },
    /// A value is out of range, missing or inconsistent with another one.
    #[error("{code}: {path}: {message}")]
    Invalid {
        /// The stable error code.
        code: &'static str,
        /// The field path, such as `rules[2].when`.
        path: String,
        /// What is wrong with the value.
        message: String,
    },
}

impl AuthoredError {
    /// The stable lowercase error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Version { code, .. } | Self::Parse { code, .. } | Self::Invalid { code, .. } => code,
        }
    }
}

impl AuthoredFormat {
    /// Parses `text` after checking its size and its version. The value is not validated.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] for an oversized text, [`AuthoredError::Version`] for an unknown version and
    /// [`AuthoredError::Parse`] for everything the parser refuses.
    pub fn read<T: DeserializeOwned>(&self, text: &str) -> Result<T, AuthoredError> {
        self.check_version(text)?;
        ron::from_str(text).map_err(|e| self.parse_error(e))
    }

    /// Checks the size and the version of `text` without reading the body.
    ///
    /// # Errors
    /// As [`Self::read`], for the size, the version field and the version.
    pub fn check_version(&self, text: &str) -> Result<(), AuthoredError> {
        self.check_size(text)?;
        let found = regia_core::version::peek_ron_version(text).map_err(|e| self.parse_error(e))?;
        self.check_version_number(found)
    }

    /// Checks the version of a value built in memory.
    ///
    /// # Errors
    /// [`AuthoredError::Version`] when `found` is not [`Self::version`].
    pub fn check_version_number(&self, found: u32) -> Result<(), AuthoredError> {
        if found == self.version {
            return Ok(());
        }
        Err(AuthoredError::Version {
            code: self.version_code,
            found,
            supported: self.version,
        })
    }

    /// The canonical text of `value`: every field in declaration order, `\n` line endings, one final newline.
    /// The caller validates `value` first.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] when the value cannot be written or its text is larger than a reader accepts.
    pub fn write<T: Serialize>(&self, value: &T) -> Result<String, AuthoredError> {
        let mut text = ron::ser::to_string_pretty(value, regia_core::ron_pretty())
            .map_err(|e| self.invalid("(file)", e))?;
        text.push('\n');
        self.check_size(&text)?;
        Ok(text)
    }

    fn check_size(&self, text: &str) -> Result<(), AuthoredError> {
        if text.len() > self.max_bytes {
            return Err(self.invalid(
                "(file)",
                format!("{} bytes, at most {}", text.len(), self.max_bytes),
            ));
        }
        Ok(())
    }

    fn parse_error(&self, message: impl Display) -> AuthoredError {
        AuthoredError::Parse {
            code: self.parse_code,
            message: message.to_string(),
        }
    }

    /// An [`AuthoredError::Invalid`] for the value at `path`.
    pub fn invalid(&self, path: impl Into<String>, message: impl Display) -> AuthoredError {
        AuthoredError::Invalid {
            code: self.invalid_code,
            path: path.into(),
            message: message.to_string(),
        }
    }

    /// Checks that `value` is finite.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] at `path`.
    pub fn check_finite(&self, path: &str, value: f32) -> Result<(), AuthoredError> {
        if value.is_finite() {
            return Ok(());
        }
        Err(self.invalid(path, format!("{value} is not a finite number")))
    }

    /// Checks that `value` is finite and inside `lo..=hi`.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] at `path`.
    pub fn check_range(&self, path: &str, value: f32, lo: f32, hi: f32) -> Result<(), AuthoredError> {
        self.check_finite(path, value)?;
        if value < lo || value > hi {
            return Err(self.invalid(path, format!("{value} is outside [{lo}, {hi}]")));
        }
        Ok(())
    }

    /// Checks that `value` is finite and greater than zero.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] at `path`.
    pub fn check_positive(&self, path: &str, value: f32) -> Result<(), AuthoredError> {
        self.check_finite(path, value)?;
        if value <= 0.0 {
            return Err(self.invalid(path, format!("{value} must be greater than 0")));
        }
        Ok(())
    }

    /// Checks that `count` is inside `lo..=hi`.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] at `path`.
    pub fn check_count(&self, path: &str, count: usize, lo: usize, hi: usize) -> Result<(), AuthoredError> {
        if count < lo || count > hi {
            return Err(self.invalid(path, format!("{count} is outside {lo}..={hi}")));
        }
        Ok(())
    }

    /// Checks that `name` is not empty and at most [`MAX_AUTHORED_NAME`] bytes long.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] at `path`.
    pub fn check_name(&self, path: &str, name: &str) -> Result<(), AuthoredError> {
        if name.is_empty() {
            return Err(self.invalid(path, "must not be empty"));
        }
        self.check_label(path, name)
    }

    /// Checks that an optional label is at most [`MAX_AUTHORED_NAME`] bytes long. It may be empty.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] at `path`.
    pub fn check_label(&self, path: &str, label: &str) -> Result<(), AuthoredError> {
        if label.len() > MAX_AUTHORED_NAME {
            return Err(self.invalid(
                path,
                format!("{} bytes, at most {MAX_AUTHORED_NAME}", label.len()),
            ));
        }
        Ok(())
    }

    /// Checks that every name of `names` is a valid name and appears once. `path_of` gives the path of one entry.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] at the first refused entry.
    pub fn check_unique_names<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        path_of: impl Fn(usize) -> String,
    ) -> Result<(), AuthoredError> {
        let mut seen = std::collections::BTreeSet::new();
        for (index, name) in names.into_iter().enumerate() {
            self.check_name(&path_of(index), name)?;
            if !seen.insert(name) {
                return Err(self.invalid(path_of(index), format!("duplicate name {name:?}")));
            }
        }
        Ok(())
    }

    /// Checks that `file` is a project-relative path with `/` separators, ending in `suffix`.
    ///
    /// # Errors
    /// [`AuthoredError::Invalid`] at `path`.
    pub fn check_project_path(&self, path: &str, file: &str, suffix: &str) -> Result<(), AuthoredError> {
        regia_core::project_path::check_relative(file)
            .map_err(|e| self.invalid(path, format!("{file:?}: {e}")))?;
        if file.contains('\\') {
            return Err(self.invalid(path, format!("{file:?}: use `/` between folders")));
        }
        if !file.ends_with(suffix) {
            return Err(self.invalid(path, format!("{file:?} must end in {suffix}")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMAT: AuthoredFormat = AuthoredFormat {
        name: "sample",
        version: 1,
        max_bytes: 64,
        version_code: "sample_version",
        parse_code: "sample_parse",
        invalid_code: "sample_invalid",
    };

    #[derive(Debug, PartialEq, Serialize, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Sample {
        format_version: u32,
        value: f32,
    }

    fn read(text: &str) -> Result<Sample, &'static str> {
        FORMAT.read(text).map_err(|e| e.code())
    }

    #[test]
    fn version_is_checked_before_the_body() {
        assert_eq!(
            read("(format_version: 2, other: Shape(1))"),
            Err("sample_version")
        );
        assert_eq!(read("(format_version: 1, other: 3)"), Err("sample_parse"));
        assert_eq!(read("(value: 1.0)"), Err("sample_parse"));
        assert_eq!(read(""), Err("sample_parse"));
        assert_eq!(read(&" ".repeat(65)), Err("sample_invalid"));
    }

    #[test]
    fn written_text_reads_back_and_writes_the_same_bytes() {
        let value = Sample {
            format_version: 1,
            value: 0.1,
        };
        let text = FORMAT.write(&value).expect("writes");
        assert_eq!(text, "(\n    format_version: 1,\n    value: 0.1,\n)\n");
        let back: Sample = FORMAT.read(&text).expect("reads");
        assert_eq!(back, value);
        assert_eq!(FORMAT.write(&back).expect("writes"), text);
    }

    #[test]
    fn helpers_refuse_what_they_name() {
        assert!(FORMAT.check_finite("a", f32::NAN).is_err());
        assert!(FORMAT.check_range("a", 1.5, 0.0, 1.0).is_err());
        assert!(FORMAT.check_range("a", 1.0, 0.0, 1.0).is_ok());
        assert!(FORMAT.check_positive("a", 0.0).is_err());
        assert!(FORMAT.check_name("a", "").is_err());
        assert!(FORMAT.check_name("a", &"x".repeat(65)).is_err());
        assert!(FORMAT.check_label("a", "").is_ok());
        let error = FORMAT
            .check_unique_names(["a", "b", "a"], |i| format!("items[{i}].name"))
            .expect_err("a repeats");
        assert_eq!(
            error.to_string(),
            "sample_invalid: items[2].name: duplicate name \"a\""
        );
        for bad in ["", "/a.x", "../a.x", "a\\b.x", "C:/a.x", "a.y"] {
            assert!(FORMAT.check_project_path("p", bad, ".x").is_err(), "{bad}");
        }
        assert!(FORMAT.check_project_path("p", "ai/a.x", ".x").is_ok());
    }
}
