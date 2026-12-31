// SPDX-License-Identifier: MPL-2.0
//! The error type of the crate.

use std::io;

/// The result of an archive operation.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why an archive could not be written or read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The underlying stream failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// An object or attribute name is empty, contains `/`, or is reserved by the format.
    #[error("invalid name {name:?}: {reason}")]
    InvalidName {
        /// The rejected name.
        name: String,
        /// Which rule it breaks.
        reason: &'static str,
    },
    /// Two siblings share a name.
    #[error("the name {name:?} is already used by a sibling")]
    DuplicateName {
        /// The repeated name.
        name: String,
    },
    /// A metadata key or value contains `;` or `=`, which the format uses as separators.
    #[error("metadata text {text:?} contains a separator (';' or '=')")]
    InvalidMetaData {
        /// The rejected key or value.
        text: String,
    },
    /// A time sampling has a time or a period that is not usable.
    #[error("invalid time sampling: {0}")]
    InvalidTimeSampling(&'static str),
    /// A sample contradicts itself, for example vertex counts that do not add up to the positions.
    #[error("invalid sample of {object}: {reason}")]
    InvalidSample {
        /// The path of the object.
        object: String,
        /// What is wrong with the sample.
        reason: String,
    },
    /// A later sample has other optional arrays, scopes or operations than the first sample of its object.
    #[error("sample of {object} changes the layout of `{property}` set by the first sample")]
    LayoutChanged {
        /// The path of the object.
        object: String,
        /// The property whose layout changed.
        property: String,
    },
    /// A handle does not belong to this archive, or names an object of another kind.
    #[error("the object handle does not name {expected} in this archive")]
    WrongObject {
        /// The kind of object the call needs.
        expected: &'static str,
    },
    /// The hierarchy is nested deeper than readers accept.
    #[error("objects are nested deeper than {limit} levels")]
    TooDeep {
        /// The deepest level allowed.
        limit: usize,
    },
    /// A count or length does not fit its field in the file.
    #[error("{what} is too large for the file format")]
    TooLarge {
        /// The value that does not fit.
        what: &'static str,
    },
    /// An earlier write failed, so the file cannot be completed.
    #[error("an earlier write to this archive failed")]
    Poisoned,
    /// The stream does not start with an Ogawa header.
    #[error("not an Ogawa archive")]
    NotOgawa,
    /// The archive has a format version this crate does not know.
    #[error("unsupported archive version {0}")]
    UnsupportedVersion(i64),
    /// The writer of the archive never finished it.
    #[error("the archive was not finished by its writer")]
    Incomplete,
    /// The archive contradicts itself or points outside the file.
    #[error("corrupt archive: {0}")]
    Corrupt(&'static str),
    /// The archive holds more than [`ReadLimits`](crate::ReadLimits) allows.
    #[error("the archive exceeds the limit of {limit} {what}")]
    LimitExceeded {
        /// What was counted.
        what: &'static str,
        /// The configured limit.
        limit: usize,
    },
    /// An object lacks a property its schema requires.
    #[error("{object} has no `{property}` property")]
    MissingProperty {
        /// The path of the object.
        object: String,
        /// The missing property.
        property: &'static str,
    },
    /// A property holds another type than its schema defines.
    #[error("`{property}` of {object} has an unsupported type")]
    WrongType {
        /// The path of the object.
        object: String,
        /// The property.
        property: String,
    },
    /// The requested sample does not exist.
    #[error("{object} has {count} samples; sample {index} does not exist")]
    NoSuchSample {
        /// The path of the object.
        object: String,
        /// The requested sample.
        index: u32,
        /// How many samples the object has.
        count: u32,
    },
}
