// SPDX-License-Identifier: MPL-2.0
//! LAN bundle handoff.
//!
//! A desktop game binds one TCP port, seals a player-owned bundle as fixed-size chunks, and shows
//! a QR code. A paired device reads that code and pulls the bundle over the LAN. The QR payload
//! is the only secret: chunks use ChaCha20-Poly1305, and the first request must carry an HMAC of
//! the same key. Nothing listens until [`BundleServer::start`].
//!
//! Specification: `docs/specs/146-companion-handoff.md`. Decision: ADR-16512.

#![warn(missing_docs)]

mod addrs;
mod bits;
mod container;
mod crypto;
mod embed;
mod error;
mod http;
mod import;
mod limit;
mod manifest;
mod mdns;
mod payload;
pub mod platform;
mod qr;
mod receiver;
mod server;

pub use container::{
    REGIABUNDLE_EXTENSION, REGIABUNDLE_MAGIC, REGIABUNDLE_UTTYPE, REGIABUNDLE_VERSION, import_regiabundle,
    inspect_regiabundle, regiabundle_migration_sources, regiabundle_schema_fingerprint, write_regiabundle,
};
pub use crypto::file_sha256;
pub use embed::EmbeddableReceiver;
pub use error::HandoffError;
pub use import::{
    EXTRA_MANIFEST, IMPORT_BUNDLE_ACTION, ImportRequest, import_bundle_async, import_bundle_stream,
    validate_import_manifest,
};
pub use manifest::{BUNDLE_SCHEMA, BundleManifest, DEFAULT_CHUNK_SIZE, PlatformPackages};
pub use payload::{DEFAULT_MANIFEST_PATH, PairingPayload, URI_PREFIX};
pub use platform::{
    InboxEntry, OutboundSendSnapshot, OutboundSendStatus, PendingImport, ScannerSnapshot, ScannerStatus,
    ShareSheetOutcome,
};
pub use qr::{QrImage, QrModules};
pub use receiver::{BundleReceiver, DEFAULT_RECONNECT_WINDOW, ReceiveEvent, ReceiveHandle, ReceiveRequest};
pub use server::{BundleOffer, BundleServer, PortChoice, ServeEvent, ServeHandle};

/// Idle time after the last successful response before a serve stops, when the caller does not
/// pick one. Ten minutes.
pub const DEFAULT_IDLE: std::time::Duration = std::time::Duration::from_secs(600);

/// Largest accepted chunk size, in bytes. Four mebibytes.
pub const MAX_CHUNK_SIZE: u32 = 4 * 1024 * 1024;

#[cfg(test)]
mod hardening_tests;
#[cfg(test)]
mod tests;
