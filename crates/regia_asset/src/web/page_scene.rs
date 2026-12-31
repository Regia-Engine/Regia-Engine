// SPDX-License-Identifier: MPL-2.0
//! The scene index of a web page pack: `regia-web-scene.json`, `regia.web_scene/1` (registry name
//! `web-scene`, ADR-17446, `docs/formats/web-scene.md`).
//!
//! A page pack ships one cooked scene beside the game's wasm as chunk files a static host can serve.
//! This index names the scene, the chunk hashes of every shipped cooked file, and the byte range of
//! every asset in them. It holds nothing a page decides (origin, URL, build), so the same cooked
//! bytes give the same index; [`WebPageScene::to_plan`] adds those and gives the
//! [`WebContentPlan`] that [`super::WebAssetLoader`] installs.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::chunk_index::{WebChunkIndex, check_file_name};
use super::loader::{
    WEB_MAX_IN_FLIGHT_DEFAULT, WebAssetEntry, WebAssetRole, WebCellEntry, WebContentPlan, WebRangeMode,
};
use super::pak_bridge::{WebPakEntryInfo, WebPakIndex};
use super::{WEB_CHUNK_SIZE_DEFAULT, WebAssetError};
use crate::id::AssetId;
use crate::pak::pak_entry_hash;

/// The index's `schema` string.
pub const WEB_SCENE_SCHEMA: &str = "regia.web_scene/1";
/// Registry name of the format (`regia upgrade-project`, `cargo xtask check-formats`).
pub const WEB_SCENE_FORMAT: &str = "web-scene";
/// Current version of the index.
pub const WEB_SCENE_FORMAT_VERSION: u32 = 1;
/// File name of the index at the package root.
pub const WEB_SCENE_FILE: &str = "regia-web-scene.json";
/// File name of the package manifest that lists the index (`regia.web_package/1`).
pub const WEB_PACKAGE_MANIFEST_FILE: &str = "regia-web-package.json";
/// Folder of the chunk files in the package.
pub const WEB_SCENE_PACK_DIR: &str = "packs";
/// Asset type recorded for a cooked web geometry pack (`.vgpack`, ADR-15788). The index hashes and
/// chunks those files without reading them.
pub const WEB_SCENE_GEOMETRY_TYPE: &str = "webvg-pack";

/// Why a scene index could not be built or read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WebSceneError {
    /// The index was written by a newer engine (`web_scene_newer`).
    #[error("web_scene_newer: scene index v{found} is newer than this engine's v{supported}")]
    Newer {
        /// Version in the file.
        found: u32,
        /// Newest version this engine reads.
        supported: u32,
    },
    /// The scene to open is in none of its cooked files (`web_scene_missing`).
    #[error("web_scene_missing: {0} is in none of the cooked files")]
    Missing(String),
    /// Anything else that is not a valid index.
    #[error(transparent)]
    Invalid(#[from] WebAssetError),
}

impl WebSceneError {
    /// Stable code of the error.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Newer { .. } => "web_scene_newer",
            Self::Missing(_) => "web_scene_missing",
            Self::Invalid(error) => error.code(),
        }
    }
}

/// One asset of the scene: where its stored bytes are and what it is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSceneAsset {
    /// Shipped cooked file that holds the bytes ([`WebChunkIndex::file`]).
    pub pack: String,
    /// What the asset is for.
    pub role: WebAssetRole,
    /// Assets this one needs before it is usable (paths).
    pub deps: Vec<String>,
    /// Lower-detail asset shown when this one cannot be fetched (visual assets).
    pub low_variant: Option<String>,
    /// Id, path, type, byte range and compression, as the cooked file records them.
    pub entry: WebPakEntryInfo,
}

/// The scene index of a page pack. Fields a reader does not know are refused; a new field is a new
/// version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebPageScene {
    /// Always [`WEB_SCENE_SCHEMA`].
    pub schema: String,
    /// Always [`WEB_SCENE_FORMAT_VERSION`] for this engine.
    pub format_version: u32,
    /// Scene name: a plain file name.
    pub name: String,
    /// Path of the scene asset to open first. Its closure is part of the startup set.
    pub scene: String,
    /// How the chunks are shipped. The packager writes one file per chunk.
    pub range_mode: WebRangeMode,
    /// Chunk hashes of every shipped cooked file, sorted by file name.
    pub packs: Vec<WebChunkIndex>,
    /// Every asset, sorted by path.
    pub assets: Vec<WebSceneAsset>,
    /// Paths that load before the scene is shown, sorted. Contains `scene`.
    pub startup: Vec<String>,
    /// Streamed cells.
    pub cells: Vec<WebCellEntry>,
}

/// A cooked file given to [`WebPageScene::build`].
#[derive(Clone, Copy, Debug)]
pub enum WebSceneSource<'a> {
    /// An unchanged `.fpak`: every entry becomes an asset.
    Pak {
        /// File name in the package.
        file: &'a str,
        /// The bytes.
        bytes: &'a [u8],
    },
    /// One opaque cooked file (a `.vgpack`): the file is one visual asset.
    Geometry {
        /// File name in the package.
        file: &'a str,
        /// Path the game asks for it by.
        path: &'a str,
        /// The bytes.
        bytes: &'a [u8],
    },
}

impl WebPageScene {
    /// Indexes the cooked files of one scene.
    ///
    /// `startup` lists what loads before the scene is shown, besides the scene itself: an asset path,
    /// or a folder ending in `/` for everything under it.
    ///
    /// # Errors
    ///
    /// [`WebSceneError::Missing`] when no file holds `scene`; [`WebAssetError::PlanInvalid`]
    /// for an unreadable pak, a path in two files, a `startup` item that matches nothing, or an
    /// index that fails [`Self::validate`].
    pub fn build(
        name: &str,
        scene: &str,
        sources: &[WebSceneSource<'_>],
        startup: &[String],
    ) -> Result<Self, WebSceneError> {
        let mut packs = Vec::new();
        let mut assets: BTreeMap<String, WebSceneAsset> = BTreeMap::new();
        for source in sources {
            let (chunks, entries) = match *source {
                WebSceneSource::Pak { file, bytes } => {
                    let index = WebPakIndex::from_pak_bytes(file, bytes, WEB_CHUNK_SIZE_DEFAULT)?;
                    (index.chunks, index.entries)
                }
                WebSceneSource::Geometry { file, path, bytes } => {
                    let entry = WebPakEntryInfo {
                        id: AssetId::sub_asset(AssetId::NIL, path),
                        path: path.to_owned(),
                        type_path: WEB_SCENE_GEOMETRY_TYPE.to_owned(),
                        offset: 0,
                        compressed_size: bytes.len() as u64,
                        uncompressed_size: bytes.len() as u64,
                        compressed: false,
                        entry_hash: pak_entry_hash(bytes),
                    };
                    (
                        WebChunkIndex::build(file, bytes, WEB_CHUNK_SIZE_DEFAULT)?,
                        vec![entry],
                    )
                }
            };
            for entry in entries {
                let asset = WebSceneAsset {
                    pack: chunks.file.clone(),
                    role: web_asset_role(&entry.path, &entry.type_path),
                    deps: Vec::new(),
                    low_variant: None,
                    entry,
                };
                if let Some(first) = assets.insert(asset.entry.path.clone(), asset) {
                    return Err(invalid(format!(
                        "asset {} is in both {} and {}",
                        first.entry.path, first.pack, chunks.file
                    ))
                    .into());
                }
            }
            packs.push(chunks);
        }
        packs.sort_by(|a, b| a.file.cmp(&b.file));
        let Some(root) = assets.get_mut(scene) else {
            return Err(WebSceneError::Missing(scene.to_owned()));
        };
        root.role = WebAssetRole::Gameplay;
        let mut first = BTreeSet::from([scene.to_owned()]);
        for item in startup {
            let matched: Vec<&String> = assets
                .keys()
                .filter(|p| *p == item || (item.ends_with('/') && p.starts_with(item.as_str())))
                .collect();
            if matched.is_empty() {
                return Err(invalid(format!("startup item {item} matches no asset")).into());
            }
            first.extend(matched.into_iter().cloned());
        }
        let index = Self {
            schema: WEB_SCENE_SCHEMA.to_owned(),
            format_version: WEB_SCENE_FORMAT_VERSION,
            name: name.to_owned(),
            scene: scene.to_owned(),
            range_mode: WebRangeMode::ChunkFiles,
            packs,
            assets: assets.into_values().collect(),
            startup: first.into_iter().collect(),
            cells: Vec::new(),
        };
        index.validate()?;
        Ok(index)
    }

    /// Reads an index. The version is checked before the full parse, so a newer file is refused as
    /// newer and not as malformed. The result passed [`Self::validate`].
    ///
    /// # Errors
    ///
    /// [`WebSceneError::Newer`] for a newer version, [`WebAssetError::PlanInvalid`] for
    /// anything else that is not a valid index.
    pub fn parse(text: &str) -> Result<Self, WebSceneError> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| invalid(format!("{WEB_SCENE_FILE}: {e}")))?;
        match web_scene_value_version(&value).map_err(invalid)? {
            None => return Err(invalid(format!("schema is not {WEB_SCENE_SCHEMA}")).into()),
            Some(found) if found > WEB_SCENE_FORMAT_VERSION => {
                return Err(WebSceneError::Newer {
                    found,
                    supported: WEB_SCENE_FORMAT_VERSION,
                });
            }
            Some(WEB_SCENE_FORMAT_VERSION) => {}
            Some(found) => return Err(invalid(format!("version {found} was never released")).into()),
        }
        let index: Self =
            serde_json::from_value(value).map_err(|e| invalid(format!("{WEB_SCENE_FILE}: {e}")))?;
        index.validate()?;
        Ok(index)
    }

    /// Reads the index of a published package together with its manifest
    /// ([`WEB_PACKAGE_MANIFEST_FILE`]) and returns the build id with it. The manifest records the
    /// index's hash, so two files of different deployments are refused.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] for a file that is no package manifest or one that does not
    /// record this index, and what [`Self::parse`] refuses.
    pub fn parse_published(manifest: &[u8], index: &[u8]) -> Result<(String, Self), WebSceneError> {
        #[derive(Deserialize)]
        struct Manifest {
            schema: String,
            build_id: String,
            files: Vec<File>,
        }
        #[derive(Deserialize)]
        struct File {
            path: String,
            blake3: String,
        }
        let manifest: Manifest = serde_json::from_slice(manifest)
            .map_err(|e| invalid(format!("{WEB_PACKAGE_MANIFEST_FILE}: {e}")))?;
        if manifest.schema != "regia.web_package/1" {
            return Err(invalid(format!(
                "{WEB_PACKAGE_MANIFEST_FILE}: schema {:?} is not regia.web_package/1",
                manifest.schema
            ))
            .into());
        }
        let recorded = manifest.files.iter().find(|f| f.path == WEB_SCENE_FILE);
        if recorded.is_none_or(|f| f.blake3 != blake3::hash(index).to_hex().as_str()) {
            return Err(invalid(format!(
                "{WEB_SCENE_FILE} is not the file {WEB_PACKAGE_MANIFEST_FILE} records"
            ))
            .into());
        }
        let text =
            std::str::from_utf8(index).map_err(|_| invalid(format!("{WEB_SCENE_FILE} is not UTF-8")))?;
        Ok((manifest.build_id, Self::parse(text)?))
    }

    /// The file's text: pretty JSON with a trailing LF, field order fixed by the types.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] when serialization fails.
    pub fn to_json(&self) -> Result<String, WebAssetError> {
        let mut text = serde_json::to_string_pretty(self).map_err(|e| invalid(e.to_string()))?;
        text.push('\n');
        Ok(text)
    }

    /// Checks the index: schema and version, names, ranges, references, sorting, and that the
    /// scene is part of the startup set.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] naming the first problem.
    pub fn validate(&self) -> Result<(), WebAssetError> {
        if self.schema != WEB_SCENE_SCHEMA || self.format_version != WEB_SCENE_FORMAT_VERSION {
            return Err(invalid(format!(
                "schema {:?} v{} is not {WEB_SCENE_SCHEMA} v{WEB_SCENE_FORMAT_VERSION}",
                self.schema, self.format_version
            )));
        }
        check_file_name(&self.name)?;
        if !self.packs.is_sorted_by(|a, b| a.file < b.file) {
            return Err(invalid("packs are not sorted by file name".to_owned()));
        }
        if !self.assets.is_sorted_by(|a, b| a.entry.path < b.entry.path) {
            return Err(invalid("assets are not sorted by path".to_owned()));
        }
        if !self.startup.is_sorted_by(|a, b| a < b) {
            return Err(invalid("startup is not sorted".to_owned()));
        }
        if !self.startup.contains(&self.scene) {
            return Err(invalid(format!("scene {} is not in startup", self.scene)));
        }
        // The loader's own checks (ranges, references, startup bytes), with stand-in page values.
        self.to_plan("page", "https://page.invalid", "page", 1, "/packs")?;
        Ok(())
    }

    /// The loader plan for one page: `origin` is the page's serialized origin, `base_url` the
    /// same-origin path of the package's `packs` folder, `build` the package manifest's build id and
    /// `generation` a number that grows with every published package.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] when a page value or the index fails
    /// [`WebContentPlan::validate`].
    pub fn to_plan(
        &self,
        game_id: &str,
        origin: &str,
        build: &str,
        generation: u64,
        base_url: &str,
    ) -> Result<WebContentPlan, WebAssetError> {
        let plan = WebContentPlan {
            game_id: game_id.to_owned(),
            origin: origin.to_owned(),
            build: build.to_owned(),
            generation,
            base_url: base_url.to_owned(),
            range_mode: self.range_mode,
            max_in_flight: WEB_MAX_IN_FLIGHT_DEFAULT,
            packs: self.packs.clone(),
            assets: self.assets.iter().map(WebSceneAsset::to_asset_entry).collect(),
            startup: self.startup.clone(),
            cells: self.cells.clone(),
        };
        plan.validate()?;
        Ok(plan)
    }

    /// The asset at `path`.
    #[must_use]
    pub fn asset(&self, path: &str) -> Option<&WebSceneAsset> {
        self.assets
            .binary_search_by(|a| a.entry.path.as_str().cmp(path))
            .ok()
            .map(|i| &self.assets[i])
    }

    /// File names of the chunks the startup closure needs (`<file>.c<i>`), as the loader fetches
    /// them. Everything else streams later.
    #[must_use]
    pub fn startup_chunk_files(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&str> = self.startup.iter().map(String::as_str).collect();
        while let Some(path) = stack.pop() {
            if !seen.insert(path) {
                continue;
            }
            let Some(asset) = self.asset(path) else { continue };
            stack.extend(asset.deps.iter().map(String::as_str));
            let Some(pack) = self.packs.iter().find(|p| p.file == asset.pack) else {
                continue;
            };
            let end = asset.entry.offset.saturating_add(asset.entry.compressed_size);
            for i in pack
                .chunks_covering(&(asset.entry.offset..end))
                .into_iter()
                .flatten()
            {
                out.insert(pack.chunk_file_name(i));
            }
        }
        out
    }
}

impl WebSceneAsset {
    fn to_asset_entry(&self) -> WebAssetEntry {
        self.entry
            .to_asset_entry(&self.pack, self.role, self.deps.clone(), self.low_variant.clone())
    }
}

/// What an asset is for, from its path and cooked type. An asset this does not recognize is gameplay
/// data, the role a cell waits for.
#[must_use]
pub fn web_asset_role(path: &str, type_path: &str) -> WebAssetRole {
    let ty = type_path.to_ascii_lowercase();
    if ty == WEB_SCENE_GEOMETRY_TYPE {
        return WebAssetRole::Visual;
    }
    if ty.contains("collision") || ty.contains("collider") {
        return WebAssetRole::Collision;
    }
    // A sub-asset (`tree.glb#Mesh0`) has its file's role.
    let file = path.split('#').next().unwrap_or(path);
    let name = file.rsplit('/').next().unwrap_or(file).to_ascii_lowercase();
    match name.rsplit_once('.').map(|(_, ext)| ext) {
        Some("wav" | "ogg" | "mp3" | "flac" | "opus") => WebAssetRole::Audio,
        Some("ttf" | "otf" | "ftl") => WebAssetRole::Ui,
        Some("png" | "jpg" | "jpeg" | "tga" | "exr" | "hdr" | "ktx2" | "glb" | "gltf" | "fmlt") => {
            WebAssetRole::Visual
        }
        _ if name.ends_with(".ui.ron") => WebAssetRole::Ui,
        _ if name.ends_with(".mat.ron") || name.ends_with(".material.ron") => WebAssetRole::Visual,
        _ => WebAssetRole::Gameplay,
    }
}

/// The version of a `regia-web-scene.json` without a full parse (`regia upgrade-project`): `None`
/// when the JSON does not carry the schema marker.
///
/// # Errors
///
/// The bytes are not JSON, or the marker is there and the version is not.
pub fn web_scene_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| "not JSON".to_owned())?;
    web_scene_value_version(&value)
}

/// Every version of the format carries the marker `regia.web_scene/<n>`, so a newer file is still
/// known to be this format.
fn web_scene_value_version(value: &serde_json::Value) -> Result<Option<u32>, String> {
    let marked = value
        .get("schema")
        .and_then(serde_json::Value::as_str)
        .and_then(|s| s.strip_prefix("regia.web_scene/"))
        .is_some_and(|n| n.parse::<u32>().is_ok());
    if !marked {
        return Ok(None);
    }
    value
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .map(Some)
        .ok_or_else(|| "format_version missing".to_owned())
}

/// Serde field and variant lists of the index (`cargo xtask check-formats`), nested types included.
#[must_use]
pub fn web_scene_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names, serde_variant_names};
    join_field_lists(&[
        serde_field_names::<WebPageScene>(),
        serde_field_names::<WebChunkIndex>(),
        serde_field_names::<WebSceneAsset>(),
        serde_field_names::<WebPakEntryInfo>(),
        serde_field_names::<WebCellEntry>(),
        serde_variant_names::<WebAssetRole>(),
        serde_variant_names::<WebRangeMode>(),
    ])
}

/// Migration sources of the index: none, v1 is the first version.
#[must_use]
pub fn web_scene_migration_sources() -> Vec<u32> {
    Vec::new()
}

fn invalid(msg: String) -> WebAssetError {
    WebAssetError::PlanInvalid(msg)
}
