// SPDX-License-Identifier: MPL-2.0
//! Build and schema checks at the handshake, and the typed refusal a game shows its player
//! (ADR-16185).
//!
//! The version stamp ([`crate::version_probe`]) says which versions a peer runs. The **version
//! extension** ([`VersionExtension`]) adds what a hotfix changes without touching the version
//! text: a hash of the game's build id and a hash of the replicated schema (the registered message,
//! replication and prediction types in name order, `regia_net::runtime::protocol_hash`). It rides
//! directly after the stamp, in the `ConnectRequest` padding and after a stamped `protocol_mismatch`
//! `Deny`:
//!
//! ```text
//! RGVX | ext_version u8 (1) | refusal u8 (0 = none) | schema_hash u64 | build_hash u64   (22 bytes)
//! ```
//!
//! A build that reads stamps but predates the extension stops reading after the stamp and ignores
//! it; a server sends the extension only to a client whose request carried one, so a build that
//! predates it never sees bytes it cannot parse. A server refuses a mismatch with a typed
//! [`RefusalReason`] in the extension of its deny; the deny byte stays `protocol_mismatch` (sent
//! before keys) or `build_mismatch` (sealed), both of which every build decodes.
//!
//! A later extension version appends fields: a reader takes the version 1 fields of any version and
//! ignores the rest.

use serde::{Deserialize, Serialize};

use crate::version_probe::{MismatchSide, VersionStamp};
use crate::wire::{WireError, WireReader, WireWriter, fnv1a_64};

/// Marks a version extension directly after a version stamp.
pub const EXTENSION_MAGIC: [u8; 4] = *b"RGVX";
/// The extension layout this build writes.
pub const EXTENSION_VERSION: u8 = 1;
/// Bytes of an encoded version 1 extension, marker included.
pub const EXTENSION_BYTES: usize = 4 + 1 + 1 + 8 + 8;

/// Why a server refused a client, typed so a game can show "update your game".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// The client runs an older version than the server: the player updates the game.
    OldClient,
    /// The client runs a newer version than the server: the host updates its server.
    NewClient,
    /// Same version, different replicated types (messages, components, predicted state).
    SchemaMismatch,
    /// Different game builds the server does not list as compatible, or builds that cannot be
    /// ordered.
    BuildMismatch,
}

impl RefusalReason {
    /// Lowercase code for logs and the agent protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OldClient => "old_client",
            Self::NewClient => "new_client",
            Self::SchemaMismatch => "schema_mismatch",
            Self::BuildMismatch => "build_mismatch",
        }
    }

    /// What the player should do, in a few words.
    pub fn advice(self) -> &'static str {
        match self {
            Self::OldClient => "update your game",
            Self::NewClient => "the server runs an older build; wait for the host to update",
            Self::SchemaMismatch | Self::BuildMismatch => "install the same build as the server",
        }
    }

    /// The reason for a version refusal's side, from the client's point of view.
    pub fn from_side(side: MismatchSide) -> Self {
        match side {
            MismatchSide::ClientOlder => Self::OldClient,
            MismatchSide::ServerOlder => Self::NewClient,
            MismatchSide::ContentDiffers | MismatchSide::Unordered => Self::BuildMismatch,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::OldClient => 1,
            Self::NewClient => 2,
            Self::SchemaMismatch => 3,
            Self::BuildMismatch => 4,
        }
    }

    /// `None` for 0 and for a byte a later build added: the deny byte still says why.
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::OldClient),
            2 => Some(Self::NewClient),
            3 => Some(Self::SchemaMismatch),
            4 => Some(Self::BuildMismatch),
            _ => None,
        }
    }
}

/// The build id hash the extension carries: FNV-1a 64 of the UTF-8 text, `0` for an empty id (a
/// game that does not check builds).
pub fn build_hash(build: &str) -> u64 {
    if build.is_empty() {
        0
    } else {
        fnv1a_64(build.as_bytes())
    }
}

/// The build and schema a peer runs, and on a deny the server's typed refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct VersionExtension {
    /// The replicated-schema hash (`0` = not declared, never compared).
    pub schema_hash: u64,
    /// [`build_hash`] of the game's build id (`0` = none).
    pub build_hash: u64,
    /// The server's refusal; `None` in a request.
    pub refusal: Option<RefusalReason>,
}

impl VersionExtension {
    /// An extension for a request: no refusal.
    pub fn new(schema_hash: u64, build: &str) -> Self {
        Self {
            schema_hash,
            build_hash: build_hash(build),
            refusal: None,
        }
    }

    /// Appends the extension with its [`EXTENSION_MAGIC`] marker ([`EXTENSION_BYTES`]).
    pub fn encode_tagged(&self, w: &mut WireWriter) {
        w.raw(&EXTENSION_MAGIC);
        w.u8(EXTENSION_VERSION);
        w.u8(self.refusal.map_or(0, RefusalReason::to_u8));
        w.u64(self.schema_hash);
        w.u64(self.build_hash);
    }

    /// Reads a tagged extension at the start of `bytes`; bytes after it are ignored. `Ok(None)`
    /// when no marker is there; an error when the marker is there but the fields are cut or the
    /// version is 0.
    pub fn from_tagged(bytes: &[u8]) -> Result<Option<Self>, WireError> {
        let Some(rest) = bytes.strip_prefix(&EXTENSION_MAGIC[..]) else {
            return Ok(None);
        };
        let mut r = WireReader::new(rest);
        if r.u8()? == 0 {
            return Err(WireError::Invalid("version extension version"));
        }
        let refusal = RefusalReason::from_u8(r.u8()?);
        Ok(Some(Self {
            refusal,
            schema_hash: r.u64()?,
            build_hash: r.u64()?,
        }))
    }

    /// Whether both sides declared a schema and the two differ.
    pub fn schema_differs(&self, other: &Self) -> bool {
        self.schema_hash != 0 && other.schema_hash != 0 && self.schema_hash != other.schema_hash
    }
}

/// Reads a version stamp and the extension after it from `bytes` (a request's padding, or what
/// follows a deny's detail). A malformed extension counts as none: the stamp alone still names the
/// versions.
pub fn stamp_and_extension(
    bytes: &[u8],
) -> Result<Option<(VersionStamp, Option<VersionExtension>)>, WireError> {
    let Some(stamp) = VersionStamp::from_tagged(bytes)? else {
        return Ok(None);
    };
    let ext = bytes
        .get(stamp.encoded_len()..)
        .and_then(|rest| VersionExtension::from_tagged(rest).ok().flatten());
    Ok(Some((stamp, ext)))
}

/// The typed refusal for a client the server refuses at the version check. Versions come first
/// (an older client is told to update even when its schema also differs), then the schema; builds
/// that are the same version with the same schema, or that cannot be ordered, differ in build.
pub fn classify(
    client: &VersionStamp,
    client_ext: &VersionExtension,
    server: &VersionStamp,
    server_ext: &VersionExtension,
) -> RefusalReason {
    match MismatchSide::between(Some(client), Some(server)) {
        MismatchSide::ClientOlder => RefusalReason::OldClient,
        MismatchSide::ServerOlder => RefusalReason::NewClient,
        MismatchSide::ContentDiffers | MismatchSide::Unordered if client_ext.schema_differs(server_ext) => {
            RefusalReason::SchemaMismatch
        }
        MismatchSide::ContentDiffers | MismatchSide::Unordered => RefusalReason::BuildMismatch,
    }
}

/// Whether a server whose required build is `required` admits a client of build `client`: an empty
/// requirement admits any build, and `compatible` lists further builds admitted as they are (a
/// hotfix that changes neither the wire nor the replicated schema).
pub fn build_admitted(required: &str, compatible: &[String], client: &str) -> bool {
    required.is_empty() || required == client || compatible.iter().any(|b| b == client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_bytes_are_pinned() {
        let ext = VersionExtension {
            schema_hash: 0x1122_3344_5566_7788,
            build_hash: 0x0102_0304_0506_0708,
            refusal: Some(RefusalReason::SchemaMismatch),
        };
        let mut w = WireWriter::with_capacity(EXTENSION_BYTES);
        ext.encode_tagged(&mut w);
        let bytes = w.finish();
        assert_eq!(bytes.len(), EXTENSION_BYTES);
        assert_eq!(
            bytes,
            [
                b'R', b'G', b'V', b'X', 1, 3, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 8, 7, 6, 5, 4,
                3, 2, 1
            ]
        );
        assert_eq!(VersionExtension::from_tagged(&bytes), Ok(Some(ext)));
    }

    #[test]
    fn a_later_extension_version_reads_its_first_fields_and_an_unknown_refusal_reads_as_none() {
        let mut bytes = EXTENSION_MAGIC.to_vec();
        bytes.extend_from_slice(&[2, 200]);
        bytes.extend_from_slice(&5u64.to_le_bytes());
        bytes.extend_from_slice(&6u64.to_le_bytes());
        bytes.extend_from_slice(&[9, 9, 9]);
        let ext = VersionExtension::from_tagged(&bytes)
            .expect("reads")
            .expect("present");
        assert_eq!(ext.refusal, None);
        assert_eq!((ext.schema_hash, ext.build_hash), (5, 6));
    }

    #[test]
    fn no_marker_is_none_and_a_cut_extension_is_an_error() {
        assert_eq!(VersionExtension::from_tagged(&[0; 30]), Ok(None));
        assert_eq!(VersionExtension::from_tagged(&[]), Ok(None));
        assert!(VersionExtension::from_tagged(&EXTENSION_MAGIC).is_err());
        assert!(VersionExtension::from_tagged(b"RGVX\x00").is_err());
    }

    #[test]
    fn the_extension_follows_the_stamp_and_a_stamp_alone_has_none() {
        let stamp = VersionStamp::new(7, "1.4.2", 3, 9);
        let ext = VersionExtension::new(42, "1.4.2+hotfix1");
        let mut w = WireWriter::with_capacity(96);
        stamp.encode_tagged(&mut w);
        ext.encode_tagged(&mut w);
        let mut bytes = w.finish();
        bytes.resize(200, 0);
        assert_eq!(stamp_and_extension(&bytes), Ok(Some((stamp.clone(), Some(ext)))));

        let mut w = WireWriter::with_capacity(96);
        stamp.encode_tagged(&mut w);
        let mut bytes = w.finish();
        bytes.resize(200, 0);
        assert_eq!(stamp_and_extension(&bytes), Ok(Some((stamp, None))));
        assert_eq!(stamp_and_extension(&[0; 64]), Ok(None));
    }

    #[test]
    fn classify_puts_versions_before_schema_before_build() {
        let old = VersionStamp::new(7, "1.2.0", 3, 1);
        let new = VersionStamp::new(7, "1.3.0", 3, 2);
        let a = VersionExtension::new(10, "a");
        let b = VersionExtension::new(11, "b");
        assert_eq!(classify(&old, &a, &new, &b), RefusalReason::OldClient);
        assert_eq!(classify(&new, &a, &old, &b), RefusalReason::NewClient);
        let same_a = VersionStamp::new(7, "1.3.0", 3, 1);
        assert_eq!(classify(&same_a, &a, &new, &b), RefusalReason::SchemaMismatch);
        let same_schema = VersionExtension::new(10, "b");
        assert_eq!(
            classify(&same_a, &a, &new, &same_schema),
            RefusalReason::BuildMismatch
        );
        // An undeclared schema is never a schema mismatch.
        assert_eq!(
            classify(&same_a, &VersionExtension::new(0, "a"), &new, &b),
            RefusalReason::BuildMismatch
        );
    }

    #[test]
    fn the_allow_list_admits_listed_builds_only() {
        let compatible = vec!["1.4.1".to_owned()];
        assert!(build_admitted("", &compatible, "anything"));
        assert!(build_admitted("1.4.2", &compatible, "1.4.2"));
        assert!(build_admitted("1.4.2", &compatible, "1.4.1"));
        assert!(!build_admitted("1.4.2", &compatible, "1.4.0"));
        assert!(!build_admitted("1.4.2", &[], "1.4.1"));
    }

    #[test]
    fn build_hash_of_nothing_is_zero() {
        assert_eq!(build_hash(""), 0);
        assert_ne!(build_hash("1.0"), build_hash("1.1"));
    }

    #[test]
    fn codes_are_stable() {
        for (r, code) in [
            (RefusalReason::OldClient, "old_client"),
            (RefusalReason::NewClient, "new_client"),
            (RefusalReason::SchemaMismatch, "schema_mismatch"),
            (RefusalReason::BuildMismatch, "build_mismatch"),
        ] {
            assert_eq!(r.as_str(), code);
            assert_eq!(RefusalReason::from_u8(r.to_u8()), Some(r));
            assert_eq!(
                serde_json::to_value(r).expect("serializes"),
                serde_json::json!(code)
            );
        }
    }
}
