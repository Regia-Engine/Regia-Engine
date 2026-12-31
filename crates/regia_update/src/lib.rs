// SPDX-License-Identifier: MPL-2.0
//! Game self-update building blocks (ADR-14442, ADR-14791):
//!
//! - [`manifest`]: the signed update manifest (`docs/formats/update-manifest-v1.md`): the envelope check under a
//!   game's [`Trust`] (one or two Ed25519 keys and a signing context), the parsed fields, and
//!   [`decide`], which turns a manifest and the running build into one [`Decision`].
//! - [`archive`]: unpacking a downloaded `.tar.gz` or `.zip` into an empty folder. Every entry name, type, count and
//!   declared size is checked before the first file is written, under the Windows naming rules on every host.
//! - [`digest`]: SHA-256 of a downloaded archive, to compare with the manifest's.
//! - `sign` (feature `signing`): key generation, manifest text and envelope signing for release tools.
//! - [`fetch`]: the bounded manifest check on a thread of its own, release sources and the resumable, hash-checked
//!   artifact download, over the engine's HTTP client. `github` (feature `github`) reads GitHub releases;
//!   `test_server` (feature `test-support`) is a loopback server for tests.
//! - [`install`]: the install folder under an [`InstallLayout`]: staging, the journaled swap of top-level entries,
//!   probation, rollback with a remembered bad version, and [`mode`], which refuses self-update where a store, a
//!   package manager or a signed bundle owns the files.
//! - [`content_replace`]: transactional replacement of `Delivery::Install` chunks inside a package's `content/`
//!   folder with signature/rollback verification, active-reader locking, journaled swap rollback and crash recovery.
//! - [`server`]: the dedicated server's opt-in install at start ([`server::at_start`]).
//! - [`plugin`]: [`UpdatePlugin`] and the [`Updates`] resource, the non-blocking check inside a running game.
//! - [`sums`]: the signed `SHA256SUMS` of an engine or editor release (ADR-15344): the minisign signature is checked
//!   against pinned signers before any hash is trusted, then each file against its signed hash.
//! - [`replace`]: the atomic swap of named files (the `regia` and `regia-editor` executables) with the previous
//!   version kept for rollback, under each host's rule for running executables (Windows schedules a file in use).
//! - [`published`]: release files named after their own SHA-256 (ADR-16852): the signed list from a folder or a web
//!   address, and the refusal of any file or list entry whose name is another digest.
//! - [`generations`]: whole releases installed side by side, switched and rolled back with one atomic pointer file.
//!
//! Trusted keys, the signing context, the manifest location and every product string are parameters the game
//! sets; nothing here names a game.

pub mod archive;
mod crc32;
pub mod digest;
pub mod fetch;
#[cfg(feature = "github")]
pub mod github;
pub mod hex;
pub mod manifest;
mod platform;
#[cfg(any(test, feature = "signing"))]
pub mod sign;
#[cfg(feature = "test-support")]
pub mod test_server;

pub use archive::{ArchiveError, unpack};
pub use fetch::{CheckHandle, Checker, Credential, FetchError, Http, ReleaseSource, StaticUrl};
#[cfg(feature = "github")]
pub use github::GitHubReleases;
pub use manifest::{
    ArchiveKind, Artifact, DEFAULT_CONTEXT, Decision, Manifest, ManifestError, Trust, decide, platform_key,
    verify,
};

pub mod content_replace;
pub mod install;
pub mod plugin;
pub mod server;

pub use content_replace::{
    CONTENT_READER_LOCK_FILE, CONTENT_SWAP_JOURNAL_FILE, CONTENT_SWAP_JOURNAL_FORMAT, ContentReaderGuard,
    ContentReplaceError, InstallChunkReplaceOptions, InstallChunkReplaceReport, PublishedContent,
    SwapRecoveryReport, recover_install_chunk_swap, replace_install_chunks,
};
#[cfg(any(test, feature = "test-support"))]
pub use content_replace::{InstallChunkSwapHooks, replace_install_chunks_with_hooks};
pub use install::{Install, InstallError, InstallLayout, Journal, Mode, Phase, mode};
pub use plugin::{UpdatePlugin, UpdateSettings, Updates};
pub mod generations;
pub mod published;
pub mod replace;
pub mod sums;

pub use generations::{Generation, GenerationError, Generations, Installed};
pub use published::{PublishError, PublishedFile};
pub use replace::{Host, Outcome, ReplaceError, ReplaceFile, Replacer};
pub use sums::{SignedSums, Signer, SumsError};
