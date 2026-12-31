// SPDX-License-Identifier: MPL-2.0
//! `assets.media_list`, `assets.media_scan`, `assets.media_relink` and `assets.media_forget`
//! (ADR-16868, `book/agents/media-catalog.md`, guide topic `media-catalog`): the project's media
//! catalog `config/media_catalog.ron` of `regia_asset::media_catalog`.

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_asset::media_catalog::{
    MEDIA_CATALOG_PATH, Media, MediaCatalog, MediaCatalogError, MediaMatch, RelinkRequest, ScanReport,
    forget_media, relink_project, scan_project,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const LIST: &str = "assets.media_list";
const SCAN: &str = "assets.media_scan";
const RELINK: &str = "assets.media_relink";
const FORGET: &str = "assets.media_forget";

/// Media rows in one answer when `limit` is left out.
const DEFAULT_LIMIT: u64 = 200;

/// The most media rows in one answer.
const MAX_LIMIT: u64 = 10_000;

/// The most paths one list of a scan's answer holds; `counts` has the full numbers.
const MAX_SCAN_PATHS: usize = 200;

fn refused(method: &str, error: &MediaCatalogError) -> RpcError {
    let (rpc, hint) = match error {
        MediaCatalogError::Invalid(_) | MediaCatalogError::Read { .. } => (
            protocol::INVALID_PARAMS,
            "fix or delete config/media_catalog.ron (docs/formats/media-catalog-ron.md) and scan again",
        ),
        MediaCatalogError::Path { .. } | MediaCatalogError::OutsideAssets { .. } => (
            protocol::INVALID_PARAMS,
            "name a path under assets/ with no .., drive, device name or link that leaves the project; when \
             the call named none, the path is in config/media_catalog.ron",
        ),
        MediaCatalogError::Redirects(_) => (
            protocol::INVALID_PARAMS,
            "fix or delete assets/.redirects.ron (docs/formats/asset-redirects-ron.md); nothing was relinked",
        ),
        MediaCatalogError::Busy | MediaCatalogError::Stopped => {
            (protocol::RATE_LIMITED, "call again when the running scan is done")
        }
        MediaCatalogError::Unknown { .. } | MediaCatalogError::NotMissing { .. } => (
            protocol::INVALID_PARAMS,
            "take the path from assets.media_list, which lists the missing media",
        ),
        MediaCatalogError::Target { .. } => (
            protocol::INVALID_PARAMS,
            "give `path` (the missing file) and in `to` a file that assets.media_list { all: true } lists as present",
        ),
        MediaCatalogError::Write { .. } => (
            protocol::INTERNAL_ERROR,
            "check config/ and assets/ are writable and the disk has space",
        ),
    };
    let mut out = RpcError::new(rpc, error.code(), format!("{method}: {error}"), hint);
    if let (Some(reason), Some(Value::Object(data))) = (error.path_reason(), out.data.as_mut()) {
        data.insert("path_reason".into(), json!(reason));
    }
    out
}

fn candidates(matches: &[MediaMatch]) -> Vec<Value> {
    matches
        .iter()
        .map(|m| json!({ "path": m.path, "by": m.by.name() }))
        .collect()
}

fn row(path: &str, media: &Media, matches: &BTreeMap<String, Vec<MediaMatch>>) -> Value {
    let mut row = json!({
        "path": path,
        "key": media.key.to_hex().as_str(),
        "size": media.size,
        "missing": media.missing,
    });
    if media.missing {
        row["matches"] = candidates(matches.get(path).map_or(&[], Vec::as_slice)).into();
    }
    row
}

/// `assets.media_list { all?, limit? }`: the catalog as saved, missing media only unless `all`.
///
/// # Errors
/// - `F0002`: a parameter has the wrong type or `limit` is over [`MAX_LIMIT`].
/// - `media_catalog_invalid`, `media_catalog_unreadable`, `media_path_refused`: the catalog does
///   not load.
pub fn list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let all = crate::params::opt_bool(params, "all")?.unwrap_or(false);
    let limit = crate::params::opt_u64(params, "limit")?.unwrap_or(DEFAULT_LIMIT);
    if limit > MAX_LIMIT {
        return Err(RpcError::invalid_params(format!(
            "{LIST}: `limit` is at most {MAX_LIMIT}"
        )));
    }
    let root = crate::req_path::project_root(world);
    let catalog = MediaCatalog::load(&root).map_err(|e| refused(LIST, &e))?;
    let matches = catalog.matches();
    let missing = catalog.missing().count();
    let listed = if all { catalog.len() } else { missing };
    let media: Vec<Value> = catalog
        .iter()
        .filter(|(_, media)| all || media.missing)
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|(path, media)| row(path, media, &matches))
        .collect();
    Ok(json!({
        "file": MEDIA_CATALOG_PATH,
        "folders": catalog.folders().collect::<Vec<_>>(),
        "count": catalog.len(),
        "missing": missing,
        "truncated": media.len() < listed,
        "media": media,
    }))
}

fn scanned(report: &ScanReport) -> Value {
    let first = |paths: &[String]| paths.iter().take(MAX_SCAN_PATHS).cloned().collect::<Vec<_>>();
    json!({
        "files": report.files,
        "counts": {
            "added": report.added.len(),
            "changed": report.changed.len(),
            "missing": report.missing.len(),
            "returned": report.returned.len(),
            "moved": report.moved.len(),
            "refused": report.refused.len(),
            "unreadable": report.unreadable.len(),
        },
        "added": first(&report.added),
        "changed": first(&report.changed),
        "missing": first(&report.missing),
        "returned": first(&report.returned),
        "moved": report.moved.iter().take(MAX_SCAN_PATHS)
            .map(|m| json!({ "from": m.from, "to": m.to })).collect::<Vec<_>>(),
        "refused": report.refused.iter().take(MAX_SCAN_PATHS)
            .map(|r| json!({ "path": r.path, "path_reason": r.reason })).collect::<Vec<_>>(),
        "unreadable": first(&report.unreadable),
    })
}

/// `assets.media_scan { folders? }`: brings the catalog up to date with the watched folders;
/// `folders` replaces them first.
///
/// # Errors
/// - `F0002`: `folders` is not an array of strings.
/// - `media_path_refused`: a folder, or a path in the catalog, fails the path rules.
/// - `media_catalog_invalid`, `media_catalog_unreadable`, `media_write_failed`,
///   `media_catalog_busy`.
pub fn scan(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let folders = crate::params::opt_array(params, "folders")?
        .map(|folders| {
            folders
                .iter()
                .map(|folder| folder.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| RpcError::wrong_type("folders", "an array of strings"))
        })
        .transpose()?;
    let root = crate::req_path::project_root(world);
    let (catalog, report) = scan_project(&root, folders.as_deref()).map_err(|e| refused(SCAN, &e))?;
    Ok(json!({
        "file": MEDIA_CATALOG_PATH,
        "folders": catalog.folders().collect::<Vec<_>>(),
        "count": catalog.len(),
        "missing": catalog.missing().count(),
        "scan": scanned(&report),
    }))
}

/// `assets.media_relink { path?, to?, dry_run? }`: scans, then relinks the missing media (or only
/// `path`, to the file `to` when given) and reloads the asset server's redirects.
///
/// # Errors
/// - `F0002`: a parameter has the wrong type.
/// - `media_unknown`, `media_not_missing`: `path` is not a missing file of the catalog.
/// - `media_target_unknown`: `to` is not a present file of the catalog, or came without `path`.
/// - `media_path_refused`, `media_catalog_invalid`, `media_catalog_unreadable`,
///   `redirects_invalid`, `media_write_failed`, `media_catalog_busy`.
pub fn relink(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let request = RelinkRequest {
        path: crate::params::opt_str(params, "path")?.map(str::to_string),
        to: crate::params::opt_str(params, "to")?.map(str::to_string),
        dry_run: crate::params::opt_bool(params, "dry_run")?.unwrap_or(false),
    };
    let root = crate::req_path::project_root(world);
    let result = relink_project(&root, &request);
    // Also after an error: a failure late in the call leaves new redirects on disk.
    if !request.dry_run
        && let Some(mut server) = world.get_resource_mut::<regia_asset::AssetServer>()
    {
        server.reload_redirects();
    }
    let (_, report) = result.map_err(|e| refused(RELINK, &e))?;
    let relinked: Vec<Value> = report
        .relinked
        .iter()
        .map(|m| json!({ "from": m.from, "to": m.to, "by": m.by.name(), "sidecar": m.sidecar.name() }))
        .collect();
    let ambiguous: Vec<Value> = report
        .ambiguous
        .iter()
        .map(|a| json!({ "path": a.path, "matches": candidates(&a.candidates) }))
        .collect();
    let rewritten: Vec<Value> = report
        .rewritten
        .iter()
        .map(|r| json!({ "file": r.file, "from": r.from, "to": r.to }))
        .collect();
    Ok(json!({
        "dry_run": request.dry_run,
        "relinked": relinked,
        "ambiguous": ambiguous,
        "unmatched": report.unmatched,
        "rewritten": rewritten,
        "scan": scanned(&report.scan),
    }))
}

/// `assets.media_forget { path }`: drops a missing file from the catalog.
///
/// # Errors
/// - `F0002`: `path` is missing or not a string.
/// - `media_unknown`, `media_not_missing`, `media_path_refused`, `media_catalog_invalid`,
///   `media_catalog_unreadable`, `media_write_failed`, `media_catalog_busy`.
pub fn forget(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = crate::params::opt_str(params, "path")?.ok_or_else(|| {
        RpcError::invalid_params(format!("{FORGET}: `path` (a missing media file) is required"))
    })?;
    let root = crate::req_path::project_root(world);
    let catalog = forget_media(&root, path).map_err(|e| refused(FORGET, &e))?;
    Ok(json!({
        "path": path,
        "count": catalog.len(),
        "missing": catalog.missing().count(),
    }))
}
