// SPDX-License-Identifier: MPL-2.0
//! Pinned digests of the files that builds and tests take from outside the repository.
//!
//! `pins/native-pins.sha256` lists a SHA-256 per file in the `sha256sum` format. A caller checks each file
//! against it before using the file: `cargo xtask fetch-test-assets` for the sample models, and the build
//! script of `regia_dlss` for the vendor library it links.
//!
//! The list itself is checked against a sigstore bundle and a trust root that are compiled in
//! ([`PinnedSigner`]), so no network is needed. The compiled signer is [`SIGNER`]; while it is `None` the
//! digests are still enforced and [`Pins::trust`] reports [`ListTrust::Unsigned`].

mod list;
mod sigstore;

#[cfg(test)]
mod tests;

pub use list::PinList;
pub use sigstore::PinnedSigner;

/// The committed digest list.
pub const PIN_LIST: &str = include_str!("../pins/native-pins.sha256");

/// Who must have signed [`PIN_LIST`]. `None` until the owner signs the list: the steps are in
/// `docs/specs/21-tooling-and-packaging.md` § 9.
pub const SIGNER: Option<PinnedSigner<'static>> = None;

/// Why a file or the list was refused.
#[derive(Debug, thiserror::Error)]
pub enum PinError {
    /// The digest list does not parse.
    #[error("the digest list is not valid at line {line}: {why}")]
    ListInvalid {
        /// 1-based line of the list.
        line: usize,
        /// What is wrong with it.
        why: &'static str,
    },
    /// The list names no digest for this file.
    #[error("{name} has no pinned digest in crates/regia_pins/pins/native-pins.sha256")]
    NotListed {
        /// The file's name in the list.
        name: String,
    },
    /// The file's content is not a pinned one.
    #[error("{name} does not match its pinned digest: expected sha256 {expected}, got {got}")]
    Mismatch {
        /// The file's name in the list.
        name: String,
        /// The accepted digests, joined with " or ".
        expected: String,
        /// The digest of the file on disk.
        got: String,
    },
    /// The file could not be read.
    #[error("cannot read {path}: {source}")]
    Read {
        /// The file.
        path: String,
        /// The IO error.
        source: std::io::Error,
    },
    /// A signer is pinned but the list has no signature.
    #[error("the digest list has no sigstore signature, and one is required")]
    SignatureMissing,
    /// The pinned trust root cannot be used.
    #[error("the pinned sigstore trust root is not usable: {0}")]
    TrustRoot(String),
    /// The signature does not prove that the pinned signer signed this list.
    #[error("the digest list's sigstore signature is not valid: {0}")]
    Signature(String),
}

/// How far the digest list itself is proven.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListTrust {
    /// The pinned signer's signature over the list was checked.
    Signed,
    /// No signer is pinned, so only the repository vouches for the list.
    Unsigned,
}

/// A digest list that passed its signature check, or that has no pinned signer.
#[derive(Debug)]
pub struct Pins {
    list: PinList,
    trust: ListTrust,
}

impl Pins {
    /// Checks and parses the committed list with the compiled signer.
    ///
    /// # Errors
    /// Any [`PinError`] of the signature check or the list parser.
    pub fn committed() -> Result<Self, PinError> {
        Self::open(PIN_LIST, SIGNER.as_ref())
    }

    /// Checks `list` against `signer` when there is one, then parses it. The signature comes first: an
    /// unproven list is never read.
    ///
    /// # Errors
    /// Any [`PinError`] of the signature check or the list parser.
    pub fn open(list: &str, signer: Option<&PinnedSigner<'_>>) -> Result<Self, PinError> {
        let trust = match signer {
            Some(signer) => {
                signer.verify(list.as_bytes())?;
                ListTrust::Signed
            }
            None => ListTrust::Unsigned,
        };
        Ok(Self {
            list: PinList::parse(list)?,
            trust,
        })
    }

    /// The digest list.
    #[must_use]
    pub fn list(&self) -> &PinList {
        &self.list
    }

    /// Whether the list's signature was checked.
    #[must_use]
    pub fn trust(&self) -> ListTrust {
        self.trust
    }
}
