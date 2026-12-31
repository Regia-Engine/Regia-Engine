// SPDX-License-Identifier: MIT-0
//! Desktop backend and test sink forwarder for Regia Companion (ADR-16863).
//!
//! Used by desktop development runs and headless integration tests: delivers verified bundles and
//! their `regia-bundle/1` manifests into a sink directory (simulating Android `IMPORT_BUNDLE` or
//! iOS `.regiabundle` delivery) and records every hand-off for assertions.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regia_handoff::{BundleManifest, REGIABUNDLE_EXTENSION, write_regiabundle};

use super::{BundleForwarder, ForwardOutcome, ForwardRequest};
use crate::error::CompanionError;

pub(super) fn default_data_dir() -> Result<PathBuf, CompanionError> {
    if let Some(user) = regia::platform::paths::user_dir() {
        let dir = user.join("regia-companion");
        fs::create_dir_all(&dir)?;
        return Ok(dir);
    }
    let fallback = std::env::temp_dir().join("regia-companion");
    fs::create_dir_all(&fallback)?;
    Ok(fallback)
}

/// Record of one bundle delivered into [`DesktopSinkForwarder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveredBundle {
    /// Target package id resolved from the manifest.
    pub target_package: String,
    /// Destination path of the delivered bundle payload in the sink directory.
    pub delivered_path: PathBuf,
    /// Destination path of the delivered `.regiabundle` container in the sink directory.
    pub container_path: PathBuf,
    /// Destination path of the delivered manifest JSON in the sink directory.
    pub manifest_path: PathBuf,
    /// Verified manifest delivered alongside the payload.
    pub manifest: BundleManifest,
}

/// Desktop test-sink [`BundleForwarder`].
///
/// Copies the verified payload, manifest JSON, and a packed `.regiabundle` container into
/// `sink_dir`. When `auto_confirm` is `false`, returns [`ForwardOutcome::AwaitingConfirmation`] so
/// callers and tests can verify that the staged bundle stays on disk until the game confirms
/// import; when `auto_confirm` is `true`, returns [`ForwardOutcome::Confirmed`] immediately.
pub struct DesktopSinkForwarder {
    sink_dir: Option<PathBuf>,
    auto_confirm: bool,
    delivered: Arc<Mutex<Vec<DeliveredBundle>>>,
}

impl DesktopSinkForwarder {
    /// Creates a desktop forwarder writing into `sink_dir` (or `<staging_dir>/../sink` when
    /// `None`).
    #[must_use]
    pub fn new(sink_dir: Option<PathBuf>, auto_confirm: bool) -> Self {
        Self {
            sink_dir,
            auto_confirm,
            delivered: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Shared handle to the list of bundles delivered to this sink (for integration tests).
    #[must_use]
    pub fn delivered_handle(&self) -> Arc<Mutex<Vec<DeliveredBundle>>> {
        Arc::clone(&self.delivered)
    }

    fn resolve_sink(&self, staging_dir: &Path) -> PathBuf {
        match &self.sink_dir {
            Some(dir) => dir.clone(),
            None => staging_dir.parent().unwrap_or(staging_dir).join("desktop-sink"),
        }
    }
}

impl BundleForwarder for DesktopSinkForwarder {
    fn action_label(&self) -> &'static str {
        "Deliver to Game"
    }

    fn start(&mut self, req: &ForwardRequest) -> Result<ForwardOutcome, CompanionError> {
        if req.target_package.trim().is_empty() {
            return Err(CompanionError::TargetPackageMissing);
        }
        let sink = self.resolve_sink(&req.staging_dir);
        fs::create_dir_all(&sink)?;
        let delivered_path = sink.join(&req.manifest.name);
        fs::copy(&req.bundle_path, &delivered_path)?;

        let manifest_json = req.manifest.to_json()?;
        let manifest_path = sink.join(format!("{}.manifest.json", req.manifest.name));
        fs::write(&manifest_path, manifest_json.as_bytes())?;

        let container_path = sink.join(format!("{}.{REGIABUNDLE_EXTENSION}", req.manifest.name));
        write_regiabundle(&req.manifest, &req.bundle_path, &container_path)?;

        let record = DeliveredBundle {
            target_package: req.target_package.clone(),
            delivered_path: delivered_path.clone(),
            container_path: container_path.clone(),
            manifest_path,
            manifest: req.manifest.clone(),
        };
        self.delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(record);

        let detail = format!(
            "Delivered {} to {} ({})",
            req.manifest.name,
            req.target_package,
            delivered_path.display()
        );
        if self.auto_confirm {
            Ok(ForwardOutcome::Confirmed { detail })
        } else {
            Ok(ForwardOutcome::AwaitingConfirmation {
                detail,
                container_path: None,
            })
        }
    }

    fn poll(&mut self) -> Option<ForwardOutcome> {
        None
    }

    fn reset(&mut self) {}
}
