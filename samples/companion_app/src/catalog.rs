// SPDX-License-Identifier: MIT-0
//! Local game catalog derived strictly from verified `regia-bundle/1` manifests (ADR-16863).
//!
//! Stores each game's display name, icon SHA-256 hash, and platform package ids locally in the
//! companion's private data directory. Nothing is ever uploaded.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use regia_handoff::{BundleManifest, PlatformPackages};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use crate::error::CompanionError;
use crate::icons::IconId;

/// Schema version of the companion's local `games.json` catalog file.
pub const CATALOG_SCHEMA: &str = "regia-companion-games/1";

/// One game discovered from a verified `regia-bundle/1` manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameEntry {
    /// Stable game identifier (`BundleManifest::game_id`).
    pub game_id: String,
    /// Human-readable name (`BundleManifest::game_display_name`).
    pub display_name: String,
    /// Lowercase 64-character hex SHA-256 of the game's icon asset (defaults to the bundled
    /// default game badge icon hash until a game-specific icon is supplied).
    pub icon_hash: String,
    /// Primary target package id resolved for the active OS.
    pub package_id: String,
    /// All per-platform package ids recorded from the manifest.
    pub packages: PlatformPackages,
    /// File name of the most recent verified bundle for this game.
    pub last_bundle_name: String,
    /// Byte length of the most recent verified bundle.
    pub last_bundle_size: u64,
    /// Unix timestamp (seconds) of the last completed or verified bundle for this game.
    pub last_handoff_unix: u64,
    /// Total number of bundles verified for this game.
    pub handoff_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CatalogFile {
    schema: String,
    games: Vec<GameEntry>,
}

/// Persistent, local-only list of Regia games seen by the companion app.
#[derive(Debug, Clone)]
pub struct GameCatalog {
    path: PathBuf,
    games: Vec<GameEntry>,
}

impl GameCatalog {
    /// Loads `games.json` from `data_dir` if present, or starts empty when absent or unreadable.
    pub fn load(data_dir: &Path) -> Result<Self, CompanionError> {
        fs::create_dir_all(data_dir)?;
        let path = data_dir.join("games.json");
        let games = match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<CatalogFile>(&text) {
                Ok(parsed) if parsed.schema == CATALOG_SCHEMA => parsed.games,
                Ok(_) | Err(_) => {
                    tracing::warn!(
                        target: "companion_app",
                        path = %path.display(),
                        "ignoring unreadable or unknown-schema games catalog"
                    );
                    Vec::new()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(CompanionError::Io(err)),
        };
        Ok(Self { path, games })
    }

    /// All recorded games, most recently used first.
    #[must_use]
    pub fn games(&self) -> &[GameEntry] {
        &self.games
    }

    /// Looks up one game by `game_id`.
    #[must_use]
    pub fn get(&self, game_id: &str) -> Option<&GameEntry> {
        self.games.iter().find(|g| g.game_id == game_id)
    }

    /// Inserts or updates a game entry from a verified [`BundleManifest`] and persists atomically.
    pub fn record_manifest(
        &mut self,
        manifest: &BundleManifest,
        fallback_package_id: &str,
        now_unix: u64,
    ) -> Result<GameEntry, CompanionError> {
        let package_id = resolve_target_package(&manifest.packages, fallback_package_id);
        let default_hash = default_game_icon_hash();
        let entry = if let Some(existing) = self.games.iter_mut().find(|g| g.game_id == manifest.game_id) {
            existing.display_name.clone_from(&manifest.game_display_name);
            if !package_id.is_empty() {
                existing.package_id.clone_from(&package_id);
            }
            existing.packages = manifest.packages.clone();
            existing.last_bundle_name.clone_from(&manifest.name);
            existing.last_bundle_size = manifest.size;
            existing.last_handoff_unix = now_unix;
            existing.handoff_count = existing.handoff_count.saturating_add(1);
            existing.clone()
        } else {
            let created = GameEntry {
                game_id: manifest.game_id.clone(),
                display_name: manifest.game_display_name.clone(),
                icon_hash: default_hash,
                package_id,
                packages: manifest.packages.clone(),
                last_bundle_name: manifest.name.clone(),
                last_bundle_size: manifest.size,
                last_handoff_unix: now_unix,
                handoff_count: 1,
            };
            self.games.push(created.clone());
            created
        };
        self.games.sort_by(|a, b| {
            b.last_handoff_unix
                .cmp(&a.last_handoff_unix)
                .then_with(|| a.display_name.cmp(&b.display_name))
        });
        self.save()?;
        Ok(entry)
    }

    /// Updates a game's stored `icon_hash` from raw icon bytes (SHA-256) and persists atomically.
    pub fn set_icon_bytes(&mut self, game_id: &str, icon_bytes: &[u8]) -> Result<String, CompanionError> {
        let hash = sha256_hex(icon_bytes);
        let Some(entry) = self.games.iter_mut().find(|g| g.game_id == game_id) else {
            return Err(CompanionError::BadParams(format!("unknown game_id {game_id:?}")));
        };
        entry.icon_hash.clone_from(&hash);
        self.save()?;
        Ok(hash)
    }

    /// Writes `games.json` atomically through a sibling `.tmp` file.
    pub fn save(&self) -> Result<(), CompanionError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = CatalogFile {
            schema: CATALOG_SCHEMA.to_owned(),
            games: self.games.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&payload)?;
        let tmp = self.path.with_extension("json.tmp");
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_data()?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

/// Selects the target package id for the active OS from `packages`, falling back to
/// `fallback_package_id` when the platform-specific slot is empty.
#[must_use]
pub fn resolve_target_package(packages: &PlatformPackages, fallback_package_id: &str) -> String {
    let preferred = if cfg!(target_os = "android") {
        packages.android.as_str()
    } else if cfg!(target_os = "ios") {
        packages.ios.as_str()
    } else if cfg!(target_os = "macos") {
        packages.macos.as_str()
    } else if cfg!(target_os = "windows") {
        packages.windows.as_str()
    } else {
        packages.linux.as_str()
    };
    if !preferred.trim().is_empty() {
        return preferred.trim().to_owned();
    }
    for candidate in [
        packages.android.as_str(),
        packages.ios.as_str(),
        packages.linux.as_str(),
        packages.windows.as_str(),
        packages.macos.as_str(),
        fallback_package_id,
    ] {
        if !candidate.trim().is_empty() {
            return candidate.trim().to_owned();
        }
    }
    String::new()
}

/// Lowercase hex SHA-256 of the bundled default game badge icon (`editor/project.svg`).
#[must_use]
pub fn default_game_icon_hash() -> String {
    sha256_hex(IconId::Project.svg().as_bytes())
}

/// Computes lowercase hex SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(bytes);
    let digest = ctx.finish();
    let mut hex = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}
