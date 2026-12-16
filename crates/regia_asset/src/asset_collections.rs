// SPDX-License-Identifier: MPL-2.0
//! Asset collections and Content Browser settings (`config/asset_collections.ron`, format
//! `asset-collections` v2; `docs/formats/asset-collections-ron.md`, ADR-7759, ADR-14936).
//!
//! A collection groups assets without moving files: a static collection is a named list of asset
//! ids (or project-relative paths for files with no `.meta`), a dynamic collection is a saved
//! Content Browser query. The same format holds favorite folders, folder colors and browser
//! settings. The project's shared file is `config/asset_collections.ron`; each user's personal
//! file has the same shape and lives in the project's user-local `.regia/asset_collections.ron`
//! (ignored by version control; ADR-7902).
//!
//! Version 2 nests collections: a collection may name a parent in the same file (at most
//! [`MAX_COLLECTION_DEPTH`] levels, no cycles), carry a theme color token shown on its members'
//! tiles, and say whether its view includes its descendants' members. A v1 file is a valid v2 file
//! of flat, uncolored collections; [`migrate_asset_collections`] rewrites its version.
//!
//! ```ron
//! (
//!     format_version: 2,
//!     collections: [
//!         (name: "Hero props", assets: ["7c9e6679-7425-40de-944b-e07fc1f90ae7", "assets/props/crate.glb"], color: Some("signal")),
//!         (name: "Crates", parent: Some("Hero props"), assets: ["assets/props/crate_small.glb"]),
//!         (name: "Needs review", query: Some("is:review type:mesh")),
//!     ],
//!     favorites: ["assets/props"],
//!     folder_colors: {"assets/props": "signal"},
//!     hide_empty_folders: false,
//! )
//! ```

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Current `asset-collections` format version.
pub const ASSET_COLLECTIONS_FORMAT_VERSION: u32 = 2;

/// Project-relative path of the shared collections file.
pub const SHARED_COLLECTIONS_PATH: &str = "config/asset_collections.ron";

/// Longest collection name accepted, in bytes.
pub const MAX_COLLECTION_NAME: usize = 128;

/// Deepest collection nesting accepted: a top-level collection is depth 1.
pub const MAX_COLLECTION_DEPTH: usize = 8;

/// Longest collection color token accepted, in bytes.
pub const MAX_COLOR_TOKEN: usize = 32;

/// One collection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetCollection {
    /// The name (unique in its file, compared ignoring case).
    pub name: String,
    /// A static collection's members: asset ids, or project-relative paths for files with no
    /// `.meta`. Empty for a dynamic collection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<String>,
    /// A dynamic collection's saved search (Content Browser query syntax); `None` for a static
    /// collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// The parent collection's name (same file, so same audience); `None` at the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Editor theme color token (`signal`, `warn`, ...) drawn on member tiles; `None` uncolored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Whether viewing this collection also shows its descendants' members (storage keeps only
    /// direct members either way).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub include_children: bool,
}

fn yes() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl Default for AssetCollection {
    fn default() -> Self {
        Self {
            name: String::new(),
            assets: Vec::new(),
            query: None,
            parent: None,
            color: None,
            include_children: true,
        }
    }
}

impl AssetCollection {
    /// Whether this is a saved query.
    #[must_use]
    pub fn is_dynamic(&self) -> bool {
        self.query.is_some()
    }
}

/// The collections file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetCollectionsFile {
    /// Must be [`ASSET_COLLECTIONS_FORMAT_VERSION`].
    pub format_version: u32,
    /// Collections in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collections: Vec<AssetCollection>,
    /// Favorite folders (project-relative, `assets/...`) in display order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub favorites: Vec<String>,
    /// Folder (project-relative) → editor theme color token name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folder_colors: BTreeMap<String, String>,
    /// Hide folders with no asset anywhere under them in the folder tree.
    #[serde(default)]
    pub hide_empty_folders: bool,
}

impl Default for AssetCollectionsFile {
    fn default() -> Self {
        Self {
            format_version: ASSET_COLLECTIONS_FORMAT_VERSION,
            collections: Vec::new(),
            favorites: Vec::new(),
            folder_colors: BTreeMap::new(),
            hide_empty_folders: false,
        }
    }
}

/// Why a collections file could not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionsError(pub String);

impl std::fmt::Display for CollectionsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CollectionsError {}

/// Why `color` is not a valid color token (`None` when it is): 1 to [`MAX_COLOR_TOKEN`] bytes of
/// lowercase ASCII letters, digits, `-` and `_`.
#[must_use]
pub fn color_token_problem(color: &str) -> Option<&'static str> {
    if color.is_empty() {
        Some("is empty")
    } else if color.len() > MAX_COLOR_TOKEN {
        Some("is too long")
    } else if !color
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        Some("is not a theme color token")
    } else {
        None
    }
}

/// Why `name` is not a valid collection name (`None` when it is): not blank, at most
/// [`MAX_COLLECTION_NAME`] bytes, no control characters.
#[must_use]
pub fn collection_name_problem(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        Some("is empty")
    } else if name.len() > MAX_COLLECTION_NAME {
        Some("is too long")
    } else if name.chars().any(char::is_control) {
        Some("contains a control character")
    } else {
        None
    }
}

impl AssetCollectionsFile {
    /// Parses a collections file: the version must be current, names valid and unique (ignoring
    /// case), a collection either static or dynamic, not both, and parents form a tree at most
    /// [`MAX_COLLECTION_DEPTH`] deep.
    ///
    /// # Errors
    ///
    /// [`CollectionsError`] naming the problem.
    pub fn from_ron(text: &str) -> Result<Self, CollectionsError> {
        let version = regia_core::version::peek_ron_version(text).map_err(CollectionsError)?;
        if version != ASSET_COLLECTIONS_FORMAT_VERSION {
            return Err(CollectionsError(format!(
                "format_version {version} is not supported (expected {ASSET_COLLECTIONS_FORMAT_VERSION})"
            )));
        }
        let file: Self = ron::from_str(text).map_err(|e| CollectionsError(e.to_string()))?;
        file.validate()?;
        Ok(file)
    }

    /// Parses a collections file of any version [`migrate_asset_collections`] upgrades, in memory
    /// (the text on disk is not rewritten).
    ///
    /// # Errors
    ///
    /// [`CollectionsError`] naming the problem.
    pub fn load(text: &str) -> Result<Self, CollectionsError> {
        Self::from_ron(&migrate_asset_collections(text)?)
    }

    /// Checks names and kinds (see [`Self::from_ron`]).
    ///
    /// # Errors
    ///
    /// [`CollectionsError`] naming the first problem.
    pub fn validate(&self) -> Result<(), CollectionsError> {
        let mut seen = std::collections::BTreeSet::new();
        for (i, collection) in self.collections.iter().enumerate() {
            if let Some(problem) = collection_name_problem(&collection.name) {
                return Err(CollectionsError(format!(
                    "collection {i}: the name {:?} {problem}",
                    collection.name
                )));
            }
            if !seen.insert(collection.name.trim().to_lowercase()) {
                return Err(CollectionsError(format!(
                    "collection {i}: the name {:?} is used twice",
                    collection.name
                )));
            }
            if collection.query.is_some() && !collection.assets.is_empty() {
                return Err(CollectionsError(format!(
                    "collection {:?} has both a query and assets: a collection is a saved query or a list",
                    collection.name
                )));
            }
            if let Some(problem) = collection.color.as_deref().and_then(color_token_problem) {
                return Err(CollectionsError(format!(
                    "collection {:?}: the color {problem}",
                    collection.name
                )));
            }
        }
        for collection in &self.collections {
            if let Some(parent) = &collection.parent
                && self.find(parent).is_none()
            {
                return Err(CollectionsError(format!(
                    "collection {:?}: the parent {parent:?} is not in this file",
                    collection.name
                )));
            }
            self.depth(&collection.name)?;
        }
        Ok(())
    }

    /// How deep the collection named `name` sits (a top-level collection is 1).
    ///
    /// # Errors
    ///
    /// [`CollectionsError`] when its parents loop or go deeper than [`MAX_COLLECTION_DEPTH`].
    pub fn depth(&self, name: &str) -> Result<usize, CollectionsError> {
        let mut depth = 1;
        let mut at = self.find(name).and_then(|c| c.parent.clone());
        while let Some(parent) = at {
            depth += 1;
            if key(&parent) == key(name) || depth > self.collections.len() {
                return Err(CollectionsError(format!(
                    "collection {name:?}: its parents form a cycle"
                )));
            }
            if depth > MAX_COLLECTION_DEPTH {
                return Err(CollectionsError(format!(
                    "collection {name:?} is nested deeper than {MAX_COLLECTION_DEPTH} levels"
                )));
            }
            at = self.find(&parent).and_then(|c| c.parent.clone());
        }
        Ok(depth)
    }

    /// The direct children of the collection named `name` (ignoring case), in file order.
    #[must_use]
    pub fn children(&self, name: &str) -> Vec<&AssetCollection> {
        let name = key(name);
        self.collections
            .iter()
            .filter(|c| c.parent.as_deref().is_some_and(|p| key(p) == name))
            .collect()
    }

    /// The collection named `name` and every descendant, parents before children (a cycle in an
    /// unvalidated file stops at the first repeat).
    #[must_use]
    pub fn subtree(&self, name: &str) -> Vec<&AssetCollection> {
        let mut out: Vec<&AssetCollection> = self.find(name).into_iter().collect();
        let mut at = 0;
        while at < out.len() {
            let parent = out[at].name.clone();
            for child in self.children(&parent) {
                if !out.iter().any(|seen| key(&seen.name) == key(&child.name)) {
                    out.push(child);
                }
            }
            at += 1;
        }
        out
    }

    /// The RON text of this file (pretty, deterministic).
    ///
    /// # Errors
    ///
    /// [`CollectionsError`] when serialization fails.
    pub fn to_ron_string(&self) -> Result<String, CollectionsError> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty().struct_names(false))
            .map_err(|e| CollectionsError(e.to_string()))
    }

    /// The collection named `name` (ignoring case).
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&AssetCollection> {
        let name = key(name);
        self.collections.iter().find(|c| key(&c.name) == name)
    }

    /// The collection named `name` (ignoring case), mutable.
    pub fn find_mut(&mut self, name: &str) -> Option<&mut AssetCollection> {
        let name = key(name);
        self.collections.iter_mut().find(|c| key(&c.name) == name)
    }
}

/// The comparison key of a collection name: trimmed, lowercase.
fn key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// The serde shape of `asset_collections.ron` for `cargo xtask check-formats`
/// (`docs/formats/asset-collections-ron.md`, ADR-7759).
#[must_use]
pub fn asset_collections_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<AssetCollectionsFile>(),
        regia_core::schema::serde_field_names::<AssetCollection>(),
    ])
}

/// Versions [`migrate_asset_collections`] upgrades from.
#[must_use]
pub fn asset_collections_migration_sources() -> Vec<u32> {
    vec![1]
}

/// Upgrades an `asset_collections.ron` text to the current version. v1 → v2 only adds optional
/// fields (`parent`, `color`, `include_children`), so a v1 file loads as flat, uncolored
/// collections and the step rewrites its version number, keeping comments and layout. A current
/// file comes back unchanged.
///
/// # Errors
///
/// [`CollectionsError`] when the text is not a collections file of a known version or the result
/// does not validate.
pub fn migrate_asset_collections(text: &str) -> Result<String, CollectionsError> {
    let version = regia_core::version::peek_ron_version(text).map_err(CollectionsError)?;
    if version == ASSET_COLLECTIONS_FORMAT_VERSION {
        AssetCollectionsFile::from_ron(text)?;
        return Ok(text.to_owned());
    }
    if version != 1 {
        return Err(CollectionsError(format!(
            "asset_collections.ron version {version} is not supported (this build reads versions 1 and {ASSET_COLLECTIONS_FORMAT_VERSION})"
        )));
    }
    let bumped =
        regia_core::version::rewrite_ron_version(text, "format_version", ASSET_COLLECTIONS_FORMAT_VERSION)
            .ok_or_else(|| CollectionsError("no root `format_version` number".to_owned()))?;
    AssetCollectionsFile::from_ron(&bumped)?;
    Ok(bumped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_example_round_trips() {
        let text = r#"(
            format_version: 2,
            collections: [
                (name: "Hero props", assets: ["7c9e6679-7425-40de-944b-e07fc1f90ae7", "assets/props/crate.glb"], color: Some("signal")),
                (name: "Crates", parent: Some("Hero props"), assets: ["assets/props/crate_small.glb"]),
                (name: "Needs review", query: Some("is:review type:mesh")),
            ],
            favorites: ["assets/props"],
            folder_colors: {"assets/props": "signal"},
            hide_empty_folders: false,
        )"#;
        let file = AssetCollectionsFile::from_ron(text).expect("parses");
        assert_eq!(file.collections.len(), 3);
        assert!(file.collections[2].is_dynamic());
        assert_eq!(file.find("hero PROPS").map(|c| c.assets.len()), Some(2));
        assert_eq!(file.children("hero props").len(), 1);
        assert_eq!(file.depth("crates"), Ok(2));
        let again = AssetCollectionsFile::from_ron(&file.to_ron_string().expect("ron")).expect("again");
        assert_eq!(again, file);
        let empty = AssetCollectionsFile::from_ron("(format_version: 2)").expect("minimal");
        assert_eq!(empty, AssetCollectionsFile::default());
    }

    #[test]
    fn bad_files_say_why() {
        for (text, needle) in [
            ("(format_version: 3)", "not supported"),
            ("(format_version: 1)", "not supported"),
            ("(format_version: 2, collections: [(name: \" \")])", "is empty"),
            (
                "(format_version: 2, collections: [(name: \"A\"), (name: \"a\")])",
                "used twice",
            ),
            (
                "(format_version: 2, collections: [(name: \"A\", assets: [\"x\"], query: Some(\"y\"))])",
                "both a query and assets",
            ),
            ("(format_version: 2, extra: 1)", "extra"),
            (
                "(format_version: 2, collections: [(name: \"A\", parent: Some(\"B\"))])",
                "not in this file",
            ),
            (
                "(format_version: 2, collections: [(name: \"A\", parent: Some(\"B\")), (name: \"B\", parent: Some(\"a\"))])",
                "cycle",
            ),
            (
                "(format_version: 2, collections: [(name: \"A\", parent: Some(\"A\"))])",
                "cycle",
            ),
            (
                "(format_version: 2, collections: [(name: \"A\", color: Some(\"Bright Red\"))])",
                "not a theme color token",
            ),
        ] {
            let err = AssetCollectionsFile::from_ron(text).expect_err(text);
            assert!(err.0.contains(needle), "{text}: {err}");
        }
    }

    #[test]
    fn nesting_stops_at_the_depth_limit() {
        let chain = |levels: usize| {
            let mut file = AssetCollectionsFile::default();
            for i in 0..levels {
                file.collections.push(AssetCollection {
                    name: format!("c{i}"),
                    parent: i.checked_sub(1).map(|p| format!("c{p}")),
                    ..AssetCollection::default()
                });
            }
            file
        };
        let deepest = chain(MAX_COLLECTION_DEPTH);
        assert_eq!(deepest.validate(), Ok(()));
        assert_eq!(deepest.subtree("c0").len(), MAX_COLLECTION_DEPTH);
        let err = chain(MAX_COLLECTION_DEPTH + 1).validate().expect_err("too deep");
        assert!(err.0.contains("deeper than"), "{err}");
    }

    #[test]
    fn a_flat_v1_file_migrates_to_flat_uncolored_collections() {
        let v1 = "// team collections\n(\n    format_version: 1,\n    collections: [(name: \"Hero props\", assets: [\"assets/a.glb\"])],\n)\n";
        let v2 = migrate_asset_collections(v1).expect("migrates");
        assert!(v2.starts_with("// team collections"), "{v2}");
        let file = AssetCollectionsFile::from_ron(&v2).expect("loads");
        assert_eq!(file.format_version, ASSET_COLLECTIONS_FORMAT_VERSION);
        let hero = file.find("hero props").expect("kept");
        assert_eq!(
            (
                hero.parent.as_deref(),
                hero.color.as_deref(),
                hero.include_children
            ),
            (None, None, true)
        );
        assert_eq!(migrate_asset_collections(&v2).expect("current"), v2);
        assert_eq!(AssetCollectionsFile::load(v1).expect("load"), file);
        assert!(migrate_asset_collections("(format_version: 9)").is_err());
        assert_eq!(asset_collections_migration_sources(), vec![1]);
    }
}
