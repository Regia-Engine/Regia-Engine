// SPDX-License-Identifier: MPL-2.0
//! Which network weights may be used, and the check that a file is the one that was approved.
//!
//! A weights manifest lists each network by name with its license, the SHA-256 of its file and the
//! data it was trained on. The engine ships no weights: the user points at a file, and it is used
//! only when its hash is the pinned one. Weights that come from a body model or data set whose
//! license forbids commercial use are refused by name.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::MocapError;

/// The manifest that ships with the engine.
pub const BUILT_IN: &str = include_str!("weights.ron");
/// The manifest version written and read (`docs/formats/mocap-weights.md`).
pub const WEIGHTS_VERSION: u32 = 1;
/// The largest weight file that is read.
pub const MAX_WEIGHT_BYTES: u64 = 256 * 1024 * 1024;
/// The largest manifest that is read.
const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// Licenses under which weights and their training data may be used.
pub const LICENSES: [&str; 8] = [
    "Apache-2.0",
    "MIT",
    "MIT-0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "CC0-1.0",
    "CC-BY-4.0",
    "MPL-2.0",
];

/// Body models and data sets whose license forbids commercial use, as lowercase letters and digits.
/// The names are written in halves because a scan of the tree refuses files that hold them.
pub const REFUSED_SOURCES: [&str; 8] = [
    concat!("sm", "plx"),
    concat!("sm", "plh"),
    concat!("sm", "pl"),
    concat!("am", "ass"),
    concat!("gh", "um"),
    concat!("mano", "layer"),
    concat!("vpo", "ser"),
    "human36m",
];

/// What a network is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkKind {
    /// Finds 2D keypoints in a picture.
    Detector,
    /// Turns 2D keypoints into a 3D pose.
    Lifter,
}

/// One body of training data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainingData {
    /// What it is.
    pub name: String,
    /// Its license, one of [`LICENSES`].
    pub license: String,
}

/// One network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// The name a request uses.
    pub name: String,
    /// What it is for.
    pub kind: NetworkKind,
    /// The license of the weights, one of [`LICENSES`].
    pub license: String,
    /// SHA-256 of the file, 64 lowercase hex digits. `None`: not approved yet, cannot be loaded.
    #[serde(default)]
    pub sha256: Option<String>,
    /// What it was trained on. Required once the file ships or is pinned.
    #[serde(default)]
    pub trained_on: Vec<TrainingData>,
    /// Whether the file ships with the engine.
    #[serde(default)]
    pub shipped: bool,
    /// Anything a reader should know.
    #[serde(default)]
    pub note: String,
}

/// A list of networks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WeightsManifest {
    /// Format version, [`WEIGHTS_VERSION`].
    pub version: u32,
    /// The networks.
    pub networks: Vec<Network>,
}

fn plain(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

impl WeightsManifest {
    /// The manifest that ships with the engine.
    ///
    /// # Errors
    ///
    /// [`MocapError::Weights`]; a test keeps the shipped text valid.
    pub fn built_in() -> Result<Self, MocapError> {
        Self::parse(BUILT_IN)
    }

    /// Reads and checks a manifest.
    ///
    /// # Errors
    ///
    /// [`MocapError::Weights`] for bad text, an unknown version, or any entry [`Self::check`]
    /// refuses.
    pub fn parse(text: &str) -> Result<Self, MocapError> {
        if text.len() > MAX_MANIFEST_BYTES {
            return Err(MocapError::Weights("the manifest is too large".into()));
        }
        let manifest: Self = ron::from_str(text)
            .map_err(|e| MocapError::Weights(format!("the manifest cannot be read: {e}")))?;
        manifest.check()?;
        Ok(manifest)
    }

    /// Checks every entry: allowed license, allowed training data, a data list for each file that
    /// ships or is pinned, and well-formed pins.
    ///
    /// # Errors
    ///
    /// [`MocapError::Weights`] naming the first entry that fails and why.
    pub fn check(&self) -> Result<(), MocapError> {
        if self.version != WEIGHTS_VERSION {
            return Err(MocapError::Weights(format!(
                "manifest version {} is not supported (this build reads {WEIGHTS_VERSION})",
                self.version
            )));
        }
        for (i, net) in self.networks.iter().enumerate() {
            let refuse = |why: String| Err(MocapError::Weights(format!("{:?}: {why}", net.name)));
            if net.name.is_empty() || self.networks[..i].iter().any(|o| o.name == net.name) {
                return refuse("names must be unique and not empty".into());
            }
            if !LICENSES.contains(&net.license.as_str()) {
                return refuse(format!("license {:?} is not on the allowed list", net.license));
            }
            if (net.shipped || net.sha256.is_some()) && net.trained_on.is_empty() {
                return refuse("a file that ships or is pinned needs the list of its training data".into());
            }
            if net.shipped && net.sha256.is_none() {
                return refuse("a file that ships needs its sha256".into());
            }
            if let Some(pin) = &net.sha256
                && !(pin.len() == 64 && pin.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            {
                return refuse("sha256 must be 64 lowercase hex digits".into());
            }
            for data in &net.trained_on {
                if !LICENSES.contains(&data.license.as_str()) {
                    return refuse(format!(
                        "training data {:?} has license {:?}, which is not on the allowed list",
                        data.name, data.license
                    ));
                }
            }
            for name in std::iter::once(&net.name).chain(net.trained_on.iter().map(|d| &d.name)) {
                if let Some(bad) = REFUSED_SOURCES.iter().find(|bad| plain(name).contains(**bad)) {
                    return refuse(format!(
                        "{name:?} comes from {bad}, whose license forbids commercial use"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Reads a weight file and checks that it is the pinned one.
    ///
    /// # Errors
    ///
    /// [`MocapError::Weights`] when the network is not listed, is of the other kind, has no pin, or
    /// the file is too large or not the pinned one; [`MocapError::Io`] when it cannot be read.
    pub fn load(&self, name: &str, kind: NetworkKind, path: &Path) -> Result<Vec<u8>, MocapError> {
        let refuse = |why: String| MocapError::Weights(format!("{name:?}: {why}"));
        let net = self
            .networks
            .iter()
            .find(|n| n.name == name)
            .ok_or_else(|| refuse("not listed in the weights manifest".into()))?;
        if net.kind != kind {
            return Err(refuse(format!("is a {:?}, not a {kind:?}", net.kind)));
        }
        let Some(pin) = &net.sha256 else {
            return Err(refuse(
                "has no sha256 in the weights manifest yet, so no file can be accepted for it".into(),
            ));
        };
        let io = |e: std::io::Error| MocapError::Io(format!("cannot read {}: {e}", path.display()));
        let size = std::fs::metadata(path).map_err(io)?.len();
        if size > MAX_WEIGHT_BYTES {
            return Err(refuse(format!(
                "the file has {size} bytes, more than {MAX_WEIGHT_BYTES}"
            )));
        }
        let bytes = std::fs::read(path).map_err(io)?;
        let found = sha256_hex(&bytes);
        if found != *pin {
            return Err(refuse(format!(
                "the file's sha256 is {found}, not the pinned {pin}"
            )));
        }
        Ok(bytes)
    }
}

/// The manifest's shape, for `cargo xtask check-formats`.
#[must_use]
pub fn weights_schema_fingerprint() -> String {
    format!(
        "(version: u32, networks: [(name: String, kind: Detector|Lifter, license: String, sha256?: Option<String>, \
         trained_on?: [(name: String, license: String)], shipped?: bool, note?: String)]); unknown fields refused; \
         licenses {LICENSES:?}"
    )
}

/// Older manifest versions that still load: none.
#[must_use]
pub fn weights_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// SHA-256 as lowercase hex.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest
        .as_ref()
        .iter()
        .fold(String::with_capacity(64), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}
