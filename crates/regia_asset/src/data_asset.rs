// SPDX-License-Identifier: MPL-2.0
//! Custom data assets: `#[derive(Asset)]` types stored as `.data.ron` files (`docs/specs/10-core.md`
//! § 2.4, `docs/specs/14-scene-and-framework.md` Part C, `docs/formats/data-ron.md`, ADR-7232).
//!
//! A game declares a reflected struct as a data asset with `#[derive(Asset)]` (from
//! `regia_macros`) and registers it with [`RegisterDataAssetExt::register_data_asset`], or with
//! `#[reflect(Asset)]` next to `#[derive(Reflect)]`. Either way the type's registration carries
//! [`ReflectAsset`] type data, which is how tools (the editor, the agent protocol, the cook) find
//! every data asset type and build a default value of one without knowing the Rust type.
//!
//! A `.data.ron` file names its type by path and holds the value as reflected RON:
//!
//! ```ron
//! DataAsset(
//!     format_version: 1,
//!     type: "my_game::WeaponStats",
//!     value: (
//!         damage: 12,
//!         range_m: 40.0,
//!     ),
//! )
//! ```
//!
//! Missing fields take the type's defaults and unknown fields are warnings (the reflected RON rules
//! of spec 10 § 2.3). The cook keeps the text (the cook does not know game types) in a cooked file
//! tagged [`DATA_ASSET_TYPE_PATH`]; [`DataAssets::load_path`] reads it through the
//! [`AssetServer`](crate::AssetServer) and decodes it with the app's type registry.
//!
//! The editor reads and writes the same envelope (ADR-7257). Files the editor wrote before that, an
//! unnamed record with `type_path` instead of `type` (ADR-7234, "v0" in this format's version line),
//! still load: [`DataAssetFile::parse`] and [`DataAssetFile::header`] read them through
//! [`upgrade_editor_envelope`], and `regia upgrade-project` rewrites them.
//!
//! Loaded data assets hot reload: when the live cooker re-cooks a loaded `.data.ron`,
//! [`data_asset_hot_reload_system`] decodes it again, replaces the value under the same id and
//! writes [`DataAssetReloaded`]. A file that no longer decodes keeps the previous value; the error
//! is in [`DataAssets::last_error`] and in [`crate::AssetWatchStatus`] (`assets.watch_status`).
//!
//! ```
//! use regia_app::prelude::*;
//! use regia_asset::data_asset::{Asset, DataAssetFile, ReflectAsset, RegisterDataAssetExt, data_asset_types};
//! use regia_ecs::reflect::TypePath;
//!
//! #[derive(Reflect, Default, Debug, PartialEq)]
//! #[reflect(Default)]
//! struct WeaponStats {
//!     damage: u32,
//!     range_m: f32,
//! }
//! impl Asset for WeaponStats {}
//!
//! let mut app = App::new();
//! app.register_data_asset::<WeaponStats>();
//! let registry = app.type_registry().read();
//! let path = WeaponStats::type_path();
//! assert!(data_asset_types(&registry).contains(&path));
//!
//! let text = format!("DataAsset(format_version: 1, type: \"{path}\", value: (damage: 12))");
//! let loaded = DataAssetFile::parse(&text, &registry).expect("loads");
//! let stats = loaded.value.downcast_ref::<WeaponStats>().expect("a WeaponStats");
//! assert_eq!(stats, &WeaponStats { damage: 12, range_m: 0.0 });
//!
//! // Written back canonically, it reads the same.
//! let again = DataAssetFile::to_ron(loaded.value.as_ref(), &registry).expect("writes");
//! let back = DataAssetFile::parse(&again, &registry).expect("loads again");
//! assert_eq!(back.value.downcast_ref::<WeaponStats>(), Some(stats));
//! # let _ = ReflectAsset::type_path;
//! ```

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_ecs::reflect::{
    CreateTypeData, FromReflect, GetTypeRegistration, PartialReflect, Reflect, TypePath, TypeRegistry,
};
use regia_ecs::serialize::ReflectCodec;
use serde::Deserialize;

use crate::id::AssetId;

/// The `format_version` this build writes and the newest it reads.
pub const DATA_ASSET_FORMAT_VERSION: u32 = 1;

/// The cooked type path of a `.data.ron` file (its payload is the file's UTF-8 RON text).
pub const DATA_ASSET_TYPE_PATH: &str = "regia_asset::DataAsset";

/// The file name suffix of a data asset.
pub const DATA_ASSET_SUFFIX: &str = ".data.ron";

/// A custom data asset type. Implement it with `#[derive(Asset)]` (`regia_macros`); the bounds are
/// what [`ReflectAsset`] needs: a reflected, `Default`-constructible value with a stable type path.
pub trait Asset:
    Reflect + FromReflect + TypePath + GetTypeRegistration + Default + Send + Sync + 'static
{
}

/// Type data of a data asset type (`#[reflect(Asset)]`, or added by
/// [`RegisterDataAssetExt::register_data_asset`]).
#[derive(Clone, Copy)]
pub struct ReflectAsset {
    type_path: &'static str,
    default: fn() -> Box<dyn Reflect>,
    from_reflect: fn(&dyn PartialReflect) -> Option<Box<dyn Reflect>>,
}

impl std::fmt::Debug for ReflectAsset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReflectAsset")
            .field("type_path", &self.type_path)
            .finish()
    }
}

impl ReflectAsset {
    /// The type's full path (the `type` of its `.data.ron` files).
    #[must_use]
    pub fn type_path(&self) -> &'static str {
        self.type_path
    }

    /// A default value of the type (what "New data asset" starts from).
    #[must_use]
    pub fn default_value(&self) -> Box<dyn Reflect> {
        (self.default)()
    }

    /// Builds the concrete type from a (dynamic or concrete) reflected value.
    #[must_use]
    pub fn from_reflect(&self, value: &dyn PartialReflect) -> Option<Box<dyn Reflect>> {
        (self.from_reflect)(value)
    }
}

impl<T: Asset> CreateTypeData<T> for ReflectAsset {
    fn create_type_data(_input: ()) -> Self {
        Self {
            type_path: T::type_path(),
            default: || Box::new(T::default()),
            from_reflect: |value| {
                <T as FromReflect>::from_reflect(value).map(|v| Box::new(v) as Box<dyn Reflect>)
            },
        }
    }
}

/// Registers data asset types on an [`App`].
pub trait RegisterDataAssetExt {
    /// Registers `T` with the type registry and adds its [`ReflectAsset`] type data.
    fn register_data_asset<T: Asset>(&mut self) -> &mut Self;
}

impl RegisterDataAssetExt for App {
    fn register_data_asset<T: Asset>(&mut self) -> &mut Self {
        self.register_type::<T>();
        let registry = self.world().resource::<AppTypeRegistry>().clone();
        registry.write().register_type_data::<T, ReflectAsset>();
        self
    }
}

/// Every registered data asset type path, sorted.
#[must_use]
pub fn data_asset_types(registry: &TypeRegistry) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = registry
        .iter()
        .filter_map(|r| r.data::<ReflectAsset>().map(ReflectAsset::type_path))
        .collect();
    out.sort_unstable();
    out
}

/// Why a data asset did not load. [`Self::code`] is the agent protocol's error code.
#[derive(Debug, thiserror::Error)]
pub enum DataAssetError {
    /// The text is not a `DataAsset(...)` document.
    #[error("not a .data.ron document: {0}")]
    Parse(String),
    /// A `format_version` newer than this build reads.
    #[error("format_version {found} is newer than {supported}")]
    UnsupportedVersion {
        /// Version in the file.
        found: u32,
        /// Newest this build reads.
        supported: u32,
    },
    /// The `type` is not registered, or not as a data asset.
    #[error(
        "`{0}` is not a registered data asset type (register it with register_data_asset or #[reflect(Asset)])"
    )]
    UnknownType(String),
    /// The `value` does not decode as the type.
    #[error("value of `{type_path}`: {reason}")]
    Value {
        /// The type.
        type_path: String,
        /// The decoder's message.
        reason: String,
    },
    /// The value is not a data asset type, or could not be written.
    #[error("cannot write: {0}")]
    Write(String),
    /// The asset server could not provide the file.
    #[error("asset: {0}")]
    Asset(String),
}

impl DataAssetError {
    /// The stable error code (`data_asset_parse`, `data_asset_version`, `data_asset_unknown_type`,
    /// `data_asset_value`, `data_asset_write`, `data_asset_load`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "data_asset_parse",
            Self::UnsupportedVersion { .. } => "data_asset_version",
            Self::UnknownType(_) => "data_asset_unknown_type",
            Self::Value { .. } => "data_asset_value",
            Self::Write(_) => "data_asset_write",
            Self::Asset(_) => "data_asset_load",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename = "DataAsset")]
struct RawFile {
    format_version: u32,
    #[serde(rename = "type")]
    type_path: String,
    value: Box<ron::value::RawValue>,
}

/// The envelope the editor wrote before the formats were unified (ADR-7234; v0 of this format,
/// ADR-7257): an unnamed record with `type_path`, its own `format_version: 1`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditorEnvelope {
    format_version: u32,
    type_path: String,
    value: Box<ron::value::RawValue>,
}

/// The `format_version` the editor's pre-unification envelope (ADR-7234) wrote in its own field.
const EDITOR_ENVELOPE_VERSION: u32 = 1;

/// The serde field-list fingerprint of `.data.ron` (hashed by `cargo xtask check-formats`): the
/// document's own fields. The value's fields are the game type's, not part of the format.
#[must_use]
pub fn data_asset_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[regia_core::schema::serde_field_names::<RawFile>()])
}

/// The versions `.data.ron` migrates from: v0, the editor's pre-unification envelope (ADR-7257).
#[must_use]
pub fn data_asset_migration_sources() -> Vec<u32> {
    vec![0]
}

/// The version of `.data.ron` text in this format's version line: `0` for the editor's
/// pre-unification envelope (ADR-7234), else the file's `format_version`.
///
/// # Errors
///
/// [`DataAssetError::Parse`] when the text is neither envelope.
pub fn data_asset_version(text: &str) -> Result<u32, DataAssetError> {
    match ron::from_str::<RawFile>(text) {
        Ok(raw) => Ok(raw.format_version),
        Err(err) => match ron::from_str::<EditorEnvelope>(text) {
            Ok(_) => Ok(0),
            Err(_) => Err(DataAssetError::Parse(err.to_string())),
        },
    }
}

/// Rewrites a `.data.ron` in the editor's pre-unification envelope (ADR-7234: an unnamed record
/// with `type_path`) as the current `DataAsset(format_version, type, value)` envelope, keeping the
/// value's text as written. `Ok(None)` when the text is already the current envelope.
///
/// The value is not decoded (no type registry): a short type name stays as written, and
/// [`DataAssetFile::parse`] resolves it against the registry when the migrated text is read.
///
/// # Errors
///
/// [`DataAssetError::Parse`] when the text is neither envelope, [`DataAssetError::UnsupportedVersion`]
/// when an editor envelope carries a `format_version` other than 1.
pub fn upgrade_editor_envelope(text: &str) -> Result<Option<String>, DataAssetError> {
    let current = match ron::from_str::<RawFile>(text) {
        Ok(_) => return Ok(None),
        Err(err) => err,
    };
    let Ok(old) = ron::from_str::<EditorEnvelope>(text) else {
        return Err(DataAssetError::Parse(current.to_string()));
    };
    if old.format_version != EDITOR_ENVELOPE_VERSION {
        return Err(DataAssetError::UnsupportedVersion {
            found: old.format_version,
            supported: EDITOR_ENVELOPE_VERSION,
        });
    }
    if old.type_path.trim().is_empty() {
        return Err(DataAssetError::Parse("`type_path` is empty".into()));
    }
    let quoted = ron::to_string(&old.type_path).map_err(|e| DataAssetError::Parse(e.to_string()))?;
    // The editor indented the value one level under `value:` already; keep its lines as they are.
    let value = old.value.get_ron().trim().replace("\r\n", "\n");
    Ok(Some(format!(
        "DataAsset(\n    format_version: {DATA_ASSET_FORMAT_VERSION},\n    type: {quoted},\n    value: {value},\n)\n"
    )))
}

/// The header of a `.data.ron` file, read without the type registry (what the cook checks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataAssetHeader {
    /// `format_version` of the file.
    pub format_version: u32,
    /// The value's type path.
    pub type_path: String,
}

/// A decoded `.data.ron` file.
#[derive(Debug)]
pub struct DataAssetFile {
    /// The value's type path.
    pub type_path: String,
    /// The value, as the concrete registered type.
    pub value: Box<dyn Reflect>,
    /// Decoder warnings (unknown fields; a note when the file came through the migrator).
    pub warnings: Vec<String>,
    /// The text was in the editor's pre-unification envelope (ADR-7234) and was read through
    /// [`upgrade_editor_envelope`]; writing it back ([`Self::to_ron`]) gives the current envelope.
    pub migrated: bool,
}

impl DataAssetFile {
    /// Reads the header (version and type) of `.data.ron` text; checks the value is RON but not its
    /// type, so it needs no registry.
    ///
    /// # Errors
    ///
    /// [`DataAssetError::Parse`] or [`DataAssetError::UnsupportedVersion`].
    pub fn header(text: &str) -> Result<DataAssetHeader, DataAssetError> {
        let (raw, _) = Self::raw(text)?;
        if raw.type_path.trim().is_empty() {
            return Err(DataAssetError::Parse("`type` is empty".into()));
        }
        Ok(DataAssetHeader {
            format_version: raw.format_version,
            type_path: raw.type_path,
        })
    }

    /// The current envelope of `text`, and whether it came through [`upgrade_editor_envelope`].
    fn raw(text: &str) -> Result<(RawFile, bool), DataAssetError> {
        let (raw, migrated) = match upgrade_editor_envelope(text)? {
            None => (ron::from_str::<RawFile>(text), false),
            Some(upgraded) => (ron::from_str::<RawFile>(&upgraded), true),
        };
        let raw = raw.map_err(|e| DataAssetError::Parse(e.to_string()))?;
        if raw.format_version > DATA_ASSET_FORMAT_VERSION {
            return Err(DataAssetError::UnsupportedVersion {
                found: raw.format_version,
                supported: DATA_ASSET_FORMAT_VERSION,
            });
        }
        Ok((raw, migrated))
    }

    /// Decodes `.data.ron` text with `registry`. Text in the editor's pre-unification envelope
    /// (ADR-7234) is read through [`upgrade_editor_envelope`]; for those files only, a short type
    /// name (which that editor accepted) is resolved among the registered data asset types.
    ///
    /// # Errors
    ///
    /// Any [`DataAssetError`] but `Write` and `Asset`.
    pub fn parse(text: &str, registry: &TypeRegistry) -> Result<Self, DataAssetError> {
        let (raw, migrated) = Self::raw(text)?;
        let registration = registry
            .get_with_type_path(&raw.type_path)
            .or_else(|| {
                migrated
                    .then(|| registry.get_with_short_type_path(&raw.type_path))
                    .flatten()
            })
            .filter(|r| r.data::<ReflectAsset>().is_some())
            .ok_or_else(|| DataAssetError::UnknownType(raw.type_path.clone()))?;
        let type_path = registration.type_info().type_path().to_owned();
        let mut codec = ReflectCodec::new(registry);
        let value = codec
            .from_ron_typed(raw.value.get_ron(), registration)
            .map_err(|e| DataAssetError::Value {
                type_path: type_path.clone(),
                reason: e.to_string(),
            })?;
        let mut warnings = codec.take_warnings();
        if migrated {
            warnings.push(
                "editor-shape envelope (ADR-7234) read through the migrator; `regia upgrade-project` rewrites it"
                    .to_owned(),
            );
        }
        Ok(Self {
            type_path,
            value,
            warnings,
            migrated,
        })
    }

    /// The text of `text` in the current envelope: itself, or the editor's pre-unification envelope
    /// rewritten by [`upgrade_editor_envelope`] (what the cook stores).
    ///
    /// # Errors
    ///
    /// As [`Self::header`].
    pub fn current_text(text: &str) -> Result<String, DataAssetError> {
        Self::header(text)?;
        Ok(upgrade_editor_envelope(text)?.unwrap_or_else(|| text.to_owned()))
    }

    /// Canonical `.data.ron` text of `value` (a registered data asset type), LF newlines.
    ///
    /// # Errors
    ///
    /// [`DataAssetError::Write`] when the type is not a registered data asset type or does not
    /// serialize.
    pub fn to_ron(value: &dyn PartialReflect, registry: &TypeRegistry) -> Result<String, DataAssetError> {
        let type_path = value
            .get_represented_type_info()
            .map(|info| info.type_path())
            .ok_or_else(|| DataAssetError::Write("the value has no type info".into()))?;
        let is_asset = registry
            .get_with_type_path(type_path)
            .is_some_and(|r| r.data::<ReflectAsset>().is_some());
        if !is_asset {
            return Err(DataAssetError::Write(format!(
                "`{type_path}` is not a registered data asset type"
            )));
        }
        let body = ReflectCodec::new(registry)
            .to_ron_typed(value)
            .map_err(|e| DataAssetError::Write(e.to_string()))?;
        let body = body.replace("\r\n", "\n");
        let mut value_text = String::new();
        for (n, line) in body.trim_end().lines().enumerate() {
            if n > 0 {
                value_text.push_str("\n    ");
            }
            value_text.push_str(line);
        }
        let quoted = ron::to_string(type_path).map_err(|e| DataAssetError::Write(e.to_string()))?;
        Ok(format!(
            "DataAsset(\n    format_version: {DATA_ASSET_FORMAT_VERSION},\n    type: {quoted},\n    value: {value_text},\n)\n"
        ))
    }
}

/// One loaded data asset.
#[derive(Debug)]
pub struct LoadedDataAsset {
    /// Its asset path (as loaded), if it came from a path.
    pub path: Option<String>,
    /// The value's type path.
    pub type_path: String,
    /// The value.
    pub value: Box<dyn Reflect>,
}

/// Loaded data assets by id (`DataAssets::load_path`, [`DataAssets::insert`]).
///
/// An id is a stable handle: a hot reload ([`data_asset_hot_reload_system`]) replaces the value
/// under the same id, so [`Self::get`] returns the new value to every holder of the id.
#[derive(Resource, Debug, Default)]
pub struct DataAssets {
    assets: BTreeMap<AssetId, LoadedDataAsset>,
    generations: BTreeMap<AssetId, u64>,
    errors: BTreeMap<AssetId, String>,
}

/// A loaded data asset was decoded again after its file changed (hot reload). Holders of `id` read
/// the new value from [`DataAssets`]; systems that cached something built from it rebuild.
#[derive(Message, Clone, Debug, PartialEq, Eq)]
pub struct DataAssetReloaded {
    /// The asset.
    pub id: AssetId,
    /// Its asset path, when it was loaded from one.
    pub path: Option<String>,
    /// The value's type path after the reload.
    pub type_path: String,
    /// [`DataAssets::generation`] after the reload.
    pub generation: u64,
}

impl DataAssets {
    /// Adds or replaces the asset `id`.
    pub fn insert(&mut self, id: AssetId, asset: LoadedDataAsset) {
        self.assets.insert(id, asset);
    }

    /// Loads (or reloads) the `.data.ron` at `path` through `server` and decodes it with
    /// `registry`. Returns its id. The id is marked for hot reload
    /// ([`crate::AssetServer::track_external`]).
    ///
    /// # Errors
    ///
    /// [`DataAssetError::Asset`] when the server has no such cooked asset or it is not a data
    /// asset; the decode errors of [`DataAssetFile::parse`].
    pub fn load_path(
        &mut self,
        server: &mut crate::AssetServer,
        path: &str,
        registry: &TypeRegistry,
    ) -> Result<AssetId, DataAssetError> {
        let id = server
            .id_for_path(path)
            .ok_or_else(|| DataAssetError::Asset(format!("{path}: not in the asset manifest")))?;
        let file = read_cooked_data_asset(server, id, path, registry)?;
        server.track_external(id);
        self.errors.remove(&id);
        self.insert(
            id,
            LoadedDataAsset {
                path: Some(path.to_owned()),
                type_path: file.type_path,
                value: file.value,
            },
        );
        Ok(id)
    }

    /// Decodes the loaded asset `id` again from `server` (its file changed). On success the value
    /// under `id` is replaced, [`Self::generation`] moves and the new type path is returned; on an
    /// error the previous value stays and the error is kept in [`Self::last_error`].
    /// `Ok(None)` when `id` is not a loaded data asset.
    ///
    /// # Errors
    ///
    /// As [`Self::load_path`].
    pub fn reload(
        &mut self,
        server: &mut crate::AssetServer,
        id: AssetId,
        registry: &TypeRegistry,
    ) -> Result<Option<String>, DataAssetError> {
        let Some(loaded) = self.assets.get(&id) else {
            return Ok(None);
        };
        let label = loaded
            .path
            .clone()
            .or_else(|| server.path_for_id(id).map(str::to_owned))
            .unwrap_or_else(|| id.to_string());
        match read_cooked_data_asset(server, id, &label, registry) {
            Ok(file) => {
                if file.type_path != loaded.type_path {
                    tracing::warn!(
                        target: "regia_asset",
                        path = %label,
                        "data asset changed type from {} to {}",
                        loaded.type_path,
                        file.type_path
                    );
                }
                let type_path = file.type_path.clone();
                if let Some(slot) = self.assets.get_mut(&id) {
                    slot.type_path = file.type_path;
                    slot.value = file.value;
                }
                *self.generations.entry(id).or_insert(0) += 1;
                self.errors.remove(&id);
                Ok(Some(type_path))
            }
            Err(err) => {
                self.errors.insert(id, err.to_string());
                Err(err)
            }
        }
    }

    /// How many times `id` was replaced by a hot reload (0 after the first load).
    #[must_use]
    pub fn generation(&self, id: AssetId) -> u64 {
        self.generations.get(&id).copied().unwrap_or(0)
    }

    /// Why the last hot reload of `id` failed (the previous value is still loaded), if it did.
    /// Cleared by the next successful load or reload.
    #[must_use]
    pub fn last_error(&self, id: AssetId) -> Option<&str> {
        self.errors.get(&id).map(String::as_str)
    }

    /// The asset `id`, reflected.
    #[must_use]
    pub fn get_reflect(&self, id: AssetId) -> Option<&LoadedDataAsset> {
        self.assets.get(&id)
    }

    /// The asset `id` as `T`, if it is one.
    #[must_use]
    pub fn get<T: Asset>(&self, id: AssetId) -> Option<&T> {
        self.assets.get(&id)?.value.downcast_ref::<T>()
    }

    /// Every loaded asset, by id.
    pub fn iter(&self) -> impl Iterator<Item = (AssetId, &LoadedDataAsset)> {
        self.assets.iter().map(|(id, a)| (*id, a))
    }

    /// How many are loaded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.assets.len()
    }

    /// Whether none is loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.assets.is_empty()
    }
}

/// Reads and decodes the cooked data asset `id` (`label` names it in errors and logs).
fn read_cooked_data_asset(
    server: &mut crate::AssetServer,
    id: AssetId,
    label: &str,
    registry: &TypeRegistry,
) -> Result<DataAssetFile, DataAssetError> {
    let (bytes, _) = server
        .read_cooked(id)
        .map_err(|e| DataAssetError::Asset(format!("{label}: {e}")))?;
    let text = cooked_text(&bytes, DATA_ASSET_TYPE_PATH)
        .map_err(|e| DataAssetError::Asset(format!("{label}: {e}")))?;
    let file = DataAssetFile::parse(text, registry)?;
    for warning in &file.warnings {
        tracing::warn!(target: "regia_asset", path = label, "data asset: {warning}");
    }
    Ok(file)
}

/// Hot reload of loaded data assets (`docs/specs/12-assets.md` § 8, ADR-7257): for each
/// [`crate::AssetReloaded`] of an id in [`DataAssets`], decodes the re-cooked file, replaces the value
/// under the same id and writes [`DataAssetReloaded`]. A file that does not decode keeps the
/// previous value; the error goes to [`DataAssets::last_error`], the log and
/// [`crate::AssetWatchStatus`]. Runs in `PreUpdate` after the asset server's reload system.
pub fn data_asset_hot_reload_system(
    mut reloaded: MessageReader<crate::AssetReloaded>,
    server: Option<ResMut<crate::AssetServer>>,
    registry: Option<Res<AppTypeRegistry>>,
    assets: Option<ResMut<DataAssets>>,
    status: Option<ResMut<crate::AssetWatchStatus>>,
    mut out: MessageWriter<DataAssetReloaded>,
) {
    let (Some(mut server), Some(registry), Some(mut assets)) = (server, registry, assets) else {
        // Nothing to reload into: mark the messages read.
        reloaded.read().for_each(drop);
        return;
    };
    let ids: Vec<AssetId> = reloaded
        .read()
        .map(|r| r.id)
        .filter(|id| assets.get_reflect(*id).is_some())
        .collect();
    if ids.is_empty() {
        return;
    }
    let _span = tracing::info_span!(target: "regia_asset", "data_asset_hot_reload", n = ids.len()).entered();
    let registry = registry.read();
    let mut status = status;
    for id in ids {
        let path = assets.get_reflect(id).and_then(|a| a.path.clone());
        let label = path.clone().unwrap_or_else(|| id.to_string());
        match assets.reload(&mut server, id, &registry) {
            Ok(Some(type_path)) => {
                tracing::info!(target: "regia_asset", path = %label, "data asset reloaded");
                out.write(DataAssetReloaded {
                    id,
                    path,
                    type_path,
                    generation: assets.generation(id),
                });
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    target: "regia_asset",
                    path = %label,
                    code = err.code(),
                    "data asset reload failed; keeping the previous value: {err}"
                );
                if let Some(status) = status.as_mut() {
                    let kind = crate::live::SourceKind::of(std::path::Path::new(&label));
                    status.record(crate::live::WatchEntry {
                        path: label,
                        kind,
                        millis: 0,
                        outcome: crate::live::WatchOutcome::Error(format!("{}: {err}", err.code())),
                    });
                }
            }
        }
    }
}

/// The UTF-8 text payload of a cooked file whose type is `type_path` (a `.data.ron` or another
/// text-cooked kind such as `.netprofile.ron`).
///
/// # Errors
///
/// The wrapper does not decode, the type tag is another type, or the payload is not UTF-8.
pub fn cooked_text<'a>(cooked_file: &'a [u8], type_path: &str) -> Result<&'a str, crate::AssetLoadError> {
    let (header, payload) = crate::decode_cooked_file(cooked_file)?;
    let expected = regia_core::id::TypePathHash::of(type_path);
    if header.type_tag != expected {
        return Err(crate::AssetLoadError::TypeMismatch {
            id: header.asset_id,
            found: header.type_tag.get(),
            expected: expected.get(),
        });
    }
    std::str::from_utf8(payload)
        .map_err(|e| crate::AssetLoadError::Invalid(format!("payload is not UTF-8: {e}")))
}

/// Loads a `.data.ron` document into the registered data-asset type its `type` field names.
///
/// The returned [`DataAssetFile::type_path`] is the path the registration stores, which is
/// `TypePath::type_path` of the `Asset` type (`#[derive(Asset)]` is the marker that type implements).
pub struct DataAssetLoader;

impl DataAssetLoader {
    /// Decodes `text` with `registry`.
    ///
    /// # Errors
    ///
    /// The same errors as [`DataAssetFile::parse`].
    pub fn load(text: &str, registry: &TypeRegistry) -> Result<DataAssetFile, DataAssetError> {
        DataAssetFile::parse(text, registry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ecs::reflect::std_traits::ReflectDefault;

    #[derive(Reflect, Default, Debug, PartialEq)]
    #[reflect(Default)]
    struct Wave {
        count: u32,
        name: String,
    }
    impl Asset for Wave {}

    fn registry() -> TypeRegistry {
        let mut registry = TypeRegistry::default();
        registry.register::<Wave>();
        registry.register_type_data::<Wave, ReflectAsset>();
        registry
    }

    /// The editor's envelope before ADR-7257 (ADR-7234), as that editor wrote it.
    fn editor_envelope(type_path: &str) -> String {
        format!(
            "(\n    format_version: 1,\n    type_path: \"{type_path}\",\n    value: (\n        count: 3,\n        name: \"opening\",\n    ),\n)\n"
        )
    }

    #[test]
    fn an_editor_envelope_is_v0_and_migrates_to_the_current_envelope() {
        let path = Wave::type_path();
        let old = editor_envelope(path);
        assert_eq!(data_asset_version(&old).ok(), Some(0));
        let new = upgrade_editor_envelope(&old)
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("v0 migrates"));
        assert!(new.starts_with("DataAsset(\n    format_version: 1,\n"), "{new}");
        assert_eq!(data_asset_version(&new).ok(), Some(DATA_ASSET_FORMAT_VERSION));
        assert!(
            matches!(upgrade_editor_envelope(&new), Ok(None)),
            "the current envelope is left alone"
        );
        let registry = registry();
        for text in [&old, &new] {
            let file = DataAssetFile::parse(text, &registry).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(file.migrated, std::ptr::eq(text, &old));
            assert_eq!(
                file.value.downcast_ref::<Wave>(),
                Some(&Wave {
                    count: 3,
                    name: "opening".into()
                })
            );
        }
        let header = DataAssetFile::header(&old).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(header.type_path, path);
        assert_eq!(header.format_version, DATA_ASSET_FORMAT_VERSION);
        assert_eq!(
            DataAssetFile::current_text(&old).unwrap_or_else(|e| panic!("{e}")),
            new
        );
    }

    #[test]
    fn a_short_type_name_resolves_only_in_an_editor_envelope() {
        let registry = registry();
        let file =
            DataAssetFile::parse(&editor_envelope("Wave"), &registry).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(file.type_path, Wave::type_path());
        let current = "DataAsset(format_version: 1, type: \"Wave\", value: ())";
        assert_eq!(
            DataAssetFile::parse(current, &registry)
                .map(|_| ())
                .map_err(|e| e.code()),
            Err("data_asset_unknown_type")
        );
    }

    #[test]
    fn bad_editor_envelopes_are_refused_with_codes() {
        let code = |text: &str| upgrade_editor_envelope(text).map(|_| ()).map_err(|e| e.code());
        assert_eq!(
            code("(format_version: 2, type_path: \"x\", value: ())"),
            Err("data_asset_version")
        );
        assert_eq!(
            code("(format_version: 1, type_path: \" \", value: ())"),
            Err("data_asset_parse")
        );
        assert_eq!(
            code("(format_version: 1, type_path: \"x\", value: (), extra: 1)"),
            Err("data_asset_parse")
        );
        assert_eq!(code("not ron"), Err("data_asset_parse"));
        assert!(data_asset_version("not ron").is_err());
    }

    /// `DataAssetLoader::load` decodes a registered `Asset` type and returns its registered type
    /// path. The end-to-end `#[derive(Asset)]` test lives in
    /// `crates/regia_asset_pipeline/tests/data_assets_and_net_profiles.rs`.
    #[test]
    fn data_asset_loader_decodes_registered_asset() {
        #[derive(Reflect, Default, Debug, PartialEq)]
        #[reflect(Default)]
        struct WeaponStats {
            damage: u32,
        }
        impl Asset for WeaponStats {}

        let mut registry = TypeRegistry::default();
        registry.register::<WeaponStats>();
        registry.register_type_data::<WeaponStats, ReflectAsset>();
        let path = WeaponStats::type_path();
        assert_eq!(
            registry
                .get_with_type_path(path)
                .and_then(|registration| registration.data::<ReflectAsset>())
                .map(ReflectAsset::type_path),
            Some(path)
        );
        let text = format!("DataAsset(format_version: 1, type: \"{path}\", value: (damage: 7))");
        let loaded = DataAssetLoader::load(&text, &registry).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(loaded.type_path, path);
        assert_eq!(
            loaded.value.downcast_ref::<WeaponStats>(),
            Some(&WeaponStats { damage: 7 })
        );
    }
}
