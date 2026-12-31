// SPDX-License-Identifier: MPL-2.0
//! Collision layers (specs/15 § 3): up to 32 named layers from `config/physics.ron` with a
//! symmetric collision matrix and a separate query matrix, mapped to rapier interaction groups.
//!
//! The file (format version 2, ADR-10531) names layers with a stable `id` each, then lists
//! **pairs** by name:
//!
//! ```ron
//! (
//!     format_version: 2,
//!     layers: [(id: 0, name: "default"), (id: 1, name: "player"), (id: 2, name: "trigger")],
//!     // symmetric: a pair collides in both directions; writing one direction is enough
//!     collides: [("default", "default"), ("player", "default"), ("player", "trigger")],
//!     // (query layer, seen layer): queries belonging to "player" can see these layers
//!     queries: [("player", "default"), ("player", "trigger")],
//! )
//! ```
//!
//! A layer's `id` is its bit in the collision masks and the number a collider stores
//! (`CollisionLayer::index`). Ids are stable: removing a layer leaves a gap and never renumbers
//! the others, so every other layer's colliders keep naming their layer. A file without
//! `format_version` is version 1 (`layers` is a list of names); it loads with each layer's id
//! equal to its old list index, which is the index every collider saved before stored, so no
//! scene, prefab or script needs rewriting.
//!
//! Colliders get interaction groups `{ memberships: 1 << id, filter: collision_row }` —
//! rapier's pairwise test `(a.m & b.f) && (b.m & a.f)` then implements the symmetric matrix
//! exactly. Queries get `{ memberships: ALL, filter: requested ∩ query_row }`: a query
//! belonging to layer `q` only sees the layers row `q` of the query matrix allows. A layer
//! that collides with nothing has an empty filter and is invisible to queries as well
//! (rapier tests the query's memberships against the collider's own filter).
//!
//! Provenance: pair-test semantics of rapier `InteractionGroups::test` (rapier3d public API,
//! Apache-2.0).

use rapier3d::geometry::{Group, InteractionGroups, InteractionTestMode};
use regia_ecs::prelude::*;
use thiserror::Error;

/// Bitmask pair controlling collision and query filtering across the 32 physics layers
/// (ADR-16908).
///
/// Two `LayerGroups` values interact when both accept each other under pairwise AND:
/// `(a.memberships & b.filter) != 0 && (b.memberships & a.filter) != 0`.
#[derive(Reflect, Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[reflect(Default)]
pub struct LayerGroups {
    /// Layer bits this collider or query belongs to.
    pub memberships: u32,
    /// Layer bits this collider or query can interact with.
    pub filter: u32,
}

impl Default for LayerGroups {
    fn default() -> Self {
        Self::ALL
    }
}

impl LayerGroups {
    /// Member of every layer and interacts with every layer.
    pub const ALL: Self = Self {
        memberships: u32::MAX,
        filter: u32::MAX,
    };

    /// Member of no layer and interacts with nothing.
    pub const NONE: Self = Self {
        memberships: 0,
        filter: 0,
    };

    /// Creates a [`LayerGroups`] pair from membership and filter bitmasks.
    #[must_use]
    pub const fn new(memberships: u32, filter: u32) -> Self {
        Self { memberships, filter }
    }

    /// Pairwise AND compatibility test: `true` when both memberships pass the other's filter.
    #[must_use]
    pub const fn test(self, other: Self) -> bool {
        (self.memberships & other.filter) != 0 && (other.memberships & self.filter) != 0
    }

    /// Converts to the internal backend interaction groups (crate-private).
    pub(crate) fn to_rapier(self) -> InteractionGroups {
        InteractionGroups::new(
            Group::from_bits_retain(self.memberships),
            Group::from_bits_retain(self.filter),
            InteractionTestMode::And,
        )
    }

    /// Converts from the internal backend interaction groups (crate-private).
    pub(crate) fn from_rapier(groups: InteractionGroups) -> Self {
        Self {
            memberships: groups.memberships.bits(),
            filter: groups.filter.bits(),
        }
    }
}

/// The maximum number of collision layers (one bitmask row of 32 bits); also the bound on a
/// layer id (ids are `0..MAX_LAYERS`).
pub const MAX_LAYERS: usize = 32;

/// The version of `config/physics.ron` this engine writes (v2: stable layer ids, ADR-10531).
/// Version 1 (no `format_version` field, `layers` a list of names) still loads.
pub const LAYER_FILE_FORMAT_VERSION: u32 = 2;

/// A problem with `config/physics.ron`.
#[derive(Debug, Error)]
pub enum LayerConfigError {
    /// The file could not be read.
    #[error("physics layer config: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not valid RON for the layer schema.
    #[error("physics layer config: {0}")]
    Parse(#[from] ron::error::SpannedError),
    /// More than [`MAX_LAYERS`] layers.
    #[error("physics layer config: {0} layers (max {MAX_LAYERS})")]
    TooManyLayers(usize),
    /// A pair names a layer that is not in `layers`.
    #[error("physics layer config: unknown layer '{0}'")]
    UnknownLayer(String),
    /// The file's `format_version` is one this engine does not read (newer, or not a version).
    #[error(
        "physics layer config has version {0}, but this engine reads version {LAYER_FILE_FORMAT_VERSION} (and version 1, which has no format_version field)"
    )]
    UnsupportedVersion(u32),
    /// A layer id is not below [`MAX_LAYERS`] (it is a bit of a 32-bit mask).
    #[error("physics layer config: layer '{name}' has id {id} (ids are 0 to {})", MAX_LAYERS - 1)]
    LayerIdOutOfRange {
        /// The layer's name.
        name: String,
        /// Its id.
        id: u16,
    },
    /// Two layers share a name, making name-based pair and collider lookups ambiguous.
    #[error("physics layer config: duplicate layer name '{0}'")]
    DuplicateLayerName(String),
    /// Two layers share an id.
    #[error("physics layer config: layers '{first}' and '{second}' share id {id}")]
    DuplicateLayerId {
        /// The shared id.
        id: u16,
        /// The first layer with it.
        first: String,
        /// The second layer with it.
        second: String,
    },
}

/// The project-relative path of the layer config (`config/physics.ron`).
pub const LAYER_CONFIG_PATH: &str = "config/physics.ron";

/// One named layer of `config/physics.ron` (format version 2).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct LayerEntry {
    /// The stable id: the layer's bit in the collision masks and the number colliders store
    /// (`CollisionLayer::index`). Never reused for another layer while anything names it.
    pub id: u16,
    /// The name pairs and code refer to the layer by.
    pub name: String,
}

impl LayerEntry {
    /// A layer `name` with id `id`.
    pub fn new(id: u16, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
        }
    }

    /// Layers from names in list order, each with its list index as id: the version 1 to 2
    /// migration rule (the index a version 1 collider stores becomes the layer's id).
    pub fn from_names<S: Into<String>>(names: impl IntoIterator<Item = S>) -> Vec<Self> {
        names
            .into_iter()
            .enumerate()
            .map(|(i, name)| Self::new(u16::try_from(i).unwrap_or(u16::MAX), name))
            .collect()
    }
}

/// The parsed shape of `config/physics.ron` (always held at the current version; a version 1
/// file is migrated by [`LayerFile::parse`]).
#[derive(Debug, Clone, PartialEq)]
pub struct LayerFile {
    /// The named layers with their stable ids, in file order.
    pub layers: Vec<LayerEntry>,
    /// Pairs of layers that generate contacts/events. Symmetric; one direction suffices.
    pub collides: Vec<(String, String)>,
    /// `(query layer, seen layer)` pairs: the query matrix.
    pub queries: Vec<(String, String)>,
}

/// Reads an optional `format_version` without the RON `Some(..)` wrapper.
fn present_u32<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    <u32 as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// Only the version word of any version of the file (every other field is skipped).
#[derive(serde::Deserialize)]
struct VersionProbe {
    #[serde(default, deserialize_with = "present_u32")]
    format_version: Option<u32>,
}

/// Version 1 on disk: no version word (an explicit `format_version: 1` is read too), layers by
/// name, a layer's index its list position.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LayerFileV1 {
    /// Accepted so an explicit `format_version: 1` reads; the probe already dispatched on it.
    #[serde(rename = "format_version", default, deserialize_with = "present_u32")]
    _format_version: Option<u32>,
    layers: Vec<String>,
    collides: Vec<(String, String)>,
    queries: Vec<(String, String)>,
}

/// Version 2 on disk: the version word, then layers with stable ids.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct LayerFileV2 {
    format_version: u32,
    layers: Vec<LayerEntry>,
    collides: Vec<(String, String)>,
    queries: Vec<(String, String)>,
}

/// The format versions [`LayerFile::parse`] migrates from (`cargo xtask check-formats`).
#[must_use]
pub fn layer_file_migration_sources() -> Vec<u32> {
    vec![1]
}

/// The serde shape fingerprint of `config/physics.ron` (hashed by `cargo xtask check-formats`):
/// the field lists of the file and of a layer entry.
#[must_use]
pub fn layer_file_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    join_field_lists(&[
        serde_field_names::<LayerFileV2>(),
        serde_field_names::<LayerEntry>(),
    ])
}

impl LayerFile {
    /// Parses a config from RON text: version 2, or version 1 (no `format_version` field),
    /// migrated so each layer's id is its old list index. Any other version is refused with
    /// [`LayerConfigError::UnsupportedVersion`].
    pub fn parse(text: &str) -> Result<Self, LayerConfigError> {
        let probe: VersionProbe = ron::from_str(text)?;
        match probe.format_version {
            None | Some(1) => {
                let v1: LayerFileV1 = ron::from_str(text)?;
                Ok(Self::migrate_v1(v1.layers, v1.collides, v1.queries))
            }
            Some(LAYER_FILE_FORMAT_VERSION) => {
                let v2: LayerFileV2 = ron::from_str(text)?;
                Ok(Self {
                    layers: v2.layers,
                    collides: v2.collides,
                    queries: v2.queries,
                })
            }
            Some(other) => Err(LayerConfigError::UnsupportedVersion(other)),
        }
    }

    /// The version 1 to 2 migrator: each layer's id is its list index (the index colliders saved
    /// under version 1 store), pairs unchanged.
    #[must_use]
    pub fn migrate_v1(
        names: Vec<String>,
        collides: Vec<(String, String)>,
        queries: Vec<(String, String)>,
    ) -> Self {
        Self {
            layers: LayerEntry::from_names(names),
            collides,
            queries,
        }
    }

    /// Reads and parses `config/physics.ron` (or any path).
    pub fn load(path: &std::path::Path) -> Result<Self, LayerConfigError> {
        Self::parse(&std::fs::read_to_string(path)?)
    }

    /// The config as pretty RON at the current format version that [`Self::parse`] reads back to
    /// an equal value (the editor's layer matrix writes this; comments are not kept, ADR-7233).
    pub fn to_ron(&self) -> Result<String, ron::Error> {
        let wire = LayerFileV2 {
            format_version: LAYER_FILE_FORMAT_VERSION,
            layers: self.layers.clone(),
            collides: self.collides.clone(),
            queries: self.queries.clone(),
        };
        let mut text = ron::ser::to_string_pretty(&wire, regia_core::ron_pretty())?;
        text.push('\n');
        Ok(text)
    }

    /// The layer names in file order.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.layers.iter().map(|l| l.name.clone()).collect()
    }

    /// The id of the layer named `name` (the first one, should two share a name).
    #[must_use]
    pub fn id_of(&self, name: &str) -> Option<u16> {
        self.layers.iter().find(|l| l.name == name).map(|l| l.id)
    }

    /// The name of the layer with id `id`.
    #[must_use]
    pub fn name_of(&self, id: u16) -> Option<&str> {
        self.layers.iter().find(|l| l.id == id).map(|l| l.name.as_str())
    }

    /// The id a new layer gets: one past the highest id in use while that is below
    /// [`MAX_LAYERS`] (so a removed layer's id is not handed out again while higher ids are free),
    /// else the lowest id no layer has; `None` when all [`MAX_LAYERS`] ids are taken.
    #[must_use]
    pub fn next_free_id(&self) -> Option<u16> {
        let next = self
            .layers
            .iter()
            .map(|l| usize::from(l.id) + 1)
            .max()
            .unwrap_or(0);
        if next < MAX_LAYERS {
            return u16::try_from(next).ok();
        }
        (0..MAX_LAYERS)
            .filter_map(|id| u16::try_from(id).ok())
            .find(|id| self.layers.iter().all(|l| l.id != *id))
    }

    /// Removes the layer named `name` and every pair that names it, keeping every other layer's
    /// id (no renumbering, ADR-10531). Returns the removed entry, or `None` when no layer has the
    /// name. Whether anything still names the id is the caller's check (the editor refuses with
    /// `layer_in_use`).
    pub fn remove_layer(&mut self, name: &str) -> Option<LayerEntry> {
        let at = self.layers.iter().position(|l| l.name == name)?;
        let removed = self.layers.remove(at);
        self.collides.retain(|(a, b)| a != name && b != name);
        self.queries.retain(|(a, b)| a != name && b != name);
        Some(removed)
    }
}

impl Default for LayerFile {
    fn default() -> Self {
        Self {
            layers: vec![LayerEntry::new(0, "default")],
            collides: vec![("default".into(), "default".into())],
            queries: vec![("default".into(), "default".into())],
        }
    }
}

/// The runtime collision-layer table (specs/15 § 3): names plus the collision and query
/// matrices as bitmask rows, all indexed by layer id.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct PhysicsLayers {
    /// Layer names indexed by layer id (the bit index, `CollisionLayer::index`). An id no layer
    /// has (a removed layer's gap, ADR-10531) holds an empty string; the list ends at the highest
    /// id in use.
    pub names: Vec<String>,
    /// `collision_rows[i]` — the layers layer `i` collides with (symmetric matrix).
    pub collision_rows: [u32; MAX_LAYERS],
    /// `query_rows[i]` — the layers queries belonging to layer `i` can see.
    pub query_rows: [u32; MAX_LAYERS],
}

impl Default for PhysicsLayers {
    fn default() -> Self {
        // One "default" layer that collides with and is visible to itself. Rows past the
        // layer list are unused (and read as "collides with nothing" if referenced).
        let mut collision_rows = [0u32; MAX_LAYERS];
        let mut query_rows = [0u32; MAX_LAYERS];
        collision_rows[0] = 1;
        query_rows[0] = 1;
        Self {
            names: vec!["default".into()],
            collision_rows,
            query_rows,
        }
    }
}

impl PhysicsLayers {
    /// Builds the layer table from a parsed config, symmetrizing the collision matrix. Each
    /// layer's row and bit is its id. Duplicate ids or names and out-of-range ids are refused.
    pub fn from_file(file: &LayerFile) -> Result<Self, LayerConfigError> {
        if file.layers.len() > MAX_LAYERS {
            return Err(LayerConfigError::TooManyLayers(file.layers.len()));
        }
        let mut names: Vec<String> = Vec::new();
        let mut owner: [Option<&str>; MAX_LAYERS] = [None; MAX_LAYERS];
        for layer in &file.layers {
            let slot = usize::from(layer.id);
            if slot >= MAX_LAYERS {
                return Err(LayerConfigError::LayerIdOutOfRange {
                    name: layer.name.clone(),
                    id: layer.id,
                });
            }
            if let Some(first) = owner[slot] {
                return Err(LayerConfigError::DuplicateLayerId {
                    id: layer.id,
                    first: first.to_owned(),
                    second: layer.name.clone(),
                });
            }
            if owner.contains(&Some(layer.name.as_str())) {
                return Err(LayerConfigError::DuplicateLayerName(layer.name.clone()));
            }
            owner[slot] = Some(&layer.name);
            if names.len() <= slot {
                names.resize(slot + 1, String::new());
            }
            names[slot].clone_from(&layer.name);
        }
        let index_of = |name: &str| -> Result<u16, LayerConfigError> {
            file.id_of(name)
                .ok_or_else(|| LayerConfigError::UnknownLayer(name.to_owned()))
        };
        let mut collision_rows = [0u32; MAX_LAYERS];
        let mut query_rows = [0u32; MAX_LAYERS];
        for (a, b) in &file.collides {
            let (ia, ib) = (index_of(a)?, index_of(b)?);
            // Symmetric: one direction in the file enables both.
            collision_rows[usize::from(ia)] |= 1 << ib;
            collision_rows[usize::from(ib)] |= 1 << ia;
        }
        for (from, seen) in &file.queries {
            let (i, j) = (index_of(from)?, index_of(seen)?);
            query_rows[usize::from(i)] |= 1 << j;
        }
        Ok(Self {
            names,
            collision_rows,
            query_rows,
        })
    }

    /// The id (bit index) of a named layer, if present.
    pub fn index_of(&self, name: &str) -> Option<u16> {
        if name.is_empty() {
            return None;
        }
        self.names
            .iter()
            .position(|n| n == name)
            .and_then(|i| u16::try_from(i).ok())
    }

    /// The name of the layer with id `index`; `None` for an id no layer has.
    pub fn name_of(&self, index: u16) -> Option<&str> {
        self.names
            .get(usize::from(index))
            .map(String::as_str)
            .filter(|n| !n.is_empty())
    }

    /// The query row of layer `index`; an index past the table sees nothing.
    fn query_row(&self, index: u16) -> u32 {
        self.query_rows.get(index as usize).copied().unwrap_or(0)
    }

    /// Interaction groups for a collider on `layer`: implements the collision matrix.
    #[must_use]
    pub fn interaction_groups(&self, layer: &crate::components::CollisionLayer) -> LayerGroups {
        // An index past the table has no row: it is a member of nothing and collides with nothing.
        let (member, filter) = match self.collision_rows.get(layer.index as usize) {
            Some(&row) => (1u32 << layer.index, row),
            None => (0, 0),
        };
        LayerGroups::new(member, filter)
    }

    /// Interaction groups for a query: `memberships = u32::MAX` (a query is not a collider), the
    /// filter is the requested layer mask intersected with the query matrix row of `from`.
    #[must_use]
    pub fn query_groups(
        &self,
        from: Option<&crate::components::CollisionLayer>,
        requested_mask: Option<u32>,
    ) -> LayerGroups {
        let mask = match (from, requested_mask) {
            (Some(layer), Some(mask)) => mask & self.query_row(layer.index),
            (Some(layer), None) => self.query_row(layer.index),
            (None, mask) => mask.unwrap_or(u32::MAX),
        };
        LayerGroups::new(u32::MAX, mask)
    }

    /// Crate-private conversion of [`Self::interaction_groups`] for backend calls.
    pub(crate) fn rapier_interaction_groups(
        &self,
        layer: &crate::components::CollisionLayer,
    ) -> InteractionGroups {
        self.interaction_groups(layer).to_rapier()
    }

    /// Crate-private conversion of [`Self::query_groups`] for backend calls.
    pub(crate) fn rapier_query_groups(
        &self,
        from: Option<&crate::components::CollisionLayer>,
        requested_mask: Option<u32>,
    ) -> InteractionGroups {
        self.query_groups(from, requested_mask).to_rapier()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::CollisionLayer;

    #[test]
    fn a_layer_index_past_the_table_collides_and_queries_with_nothing() {
        let layers = PhysicsLayers::default();
        for index in [32u16, 64, 1000] {
            let layer = CollisionLayer::new(index);
            let groups = layers.interaction_groups(&layer);
            assert_eq!(groups.memberships, 0, "index {index}");
            assert_eq!(groups.filter, 0, "index {index}");
            assert_eq!(layers.query_groups(Some(&layer), None).filter, 0);
            assert_eq!(layers.query_groups(Some(&layer), Some(u32::MAX)).filter, 0);
        }
        let default = layers.interaction_groups(&CollisionLayer::new(0));
        assert_eq!((default.memberships, default.filter), (1, 1));
    }

    #[test]
    fn default_is_one_self_colliding_layer() {
        let layers = PhysicsLayers::default();
        assert_eq!(layers.names, vec!["default"]);
        assert_eq!(layers.collision_rows[0], 1);
        assert_eq!(layers.query_rows[0], 1);
    }

    #[test]
    fn parse_and_build_from_ron() {
        let file = LayerFile::parse(
            r#"( layers: ["world", "player", "trigger"],
                 collides: [("world", "world"), ("player", "world"), ("trigger", "player")],
                 queries: [("player", "world"), ("player", "trigger")] )"#,
        )
        .expect("parses");
        let layers = PhysicsLayers::from_file(&file).expect("builds");
        assert_eq!(layers.names.len(), 3);
        assert_eq!(layers.index_of("player"), Some(1));
        // world ↔ world, world ↔ player (symmetrized from ("player", "world"))
        assert_eq!(layers.collision_rows[0], 0b011);
        // player ↔ world, player ↔ trigger (symmetrized from ("trigger", "player"))
        assert_eq!(layers.collision_rows[1], 0b101);
        // trigger ↔ player
        assert_eq!(layers.collision_rows[2], 0b010);
    }

    #[test]
    fn to_ron_round_trips() {
        let file = LayerFile {
            layers: LayerEntry::from_names(["world", "pla\"yer"]),
            collides: vec![("world".into(), "pla\"yer".into())],
            queries: vec![("pla\"yer".into(), "world".into())],
        };
        let text = file.to_ron().expect("serializes");
        assert_eq!(LayerFile::parse(&text).expect("parses back"), file);
    }

    #[test]
    fn collision_matrix_symmetrizes() {
        let file = LayerFile {
            layers: LayerEntry::from_names(["a", "b"]),
            collides: vec![("a".into(), "b".into())], // only one direction written
            queries: vec![],
        };
        let layers = PhysicsLayers::from_file(&file).expect("builds");
        assert_eq!(layers.collision_rows[0], 0b10);
        assert_eq!(layers.collision_rows[1], 0b01);
    }

    #[test]
    fn unknown_layer_in_pairs_is_an_error() {
        let file = LayerFile {
            layers: LayerEntry::from_names(["a"]),
            collides: vec![("a".into(), "ghost".into())],
            queries: vec![],
        };
        let err = match PhysicsLayers::from_file(&file) {
            Err(error) => error,
            Ok(layers) => panic!("expected an error, built {layers:?}"),
        };
        assert!(err.to_string().contains("ghost"), "{err}");
    }

    #[test]
    fn more_than_32_layers_is_an_error() {
        let file = LayerFile {
            layers: LayerEntry::from_names((0..33).map(|i| format!("l{i}"))),
            collides: vec![],
            queries: vec![],
        };
        let err = match PhysicsLayers::from_file(&file) {
            Err(error) => error,
            Ok(layers) => panic!("expected an error, built {layers:?}"),
        };
        assert!(err.to_string().contains("33"), "{err}");
    }

    #[test]
    fn interaction_groups_follow_the_matrix() {
        let file = LayerFile {
            layers: LayerEntry::from_names(["a", "b"]),
            collides: vec![("a".into(), "a".into())], // a collides with itself only
            queries: vec![],
        };
        let layers = PhysicsLayers::from_file(&file).expect("builds");
        let ga = layers.interaction_groups(&CollisionLayer::new(0));
        let gb = layers.interaction_groups(&CollisionLayer::new(1));
        // rapier pair test: (a.m & b.f) && (b.m & a.f)
        assert!(!ga.test(gb), "a and b do not collide");
        assert!(ga.test(ga), "a collides with itself");
        assert!(!gb.test(gb), "b collides with nothing");
    }

    #[test]
    fn query_groups_follow_the_query_matrix() {
        let file = LayerFile {
            layers: LayerEntry::from_names(["world", "player", "trigger"]),
            collides: vec![
                ("world".into(), "world".into()),
                ("player".into(), "world".into()),
                ("player".into(), "trigger".into()),
            ],
            queries: vec![("player".into(), "world".into())],
        };
        let layers = PhysicsLayers::from_file(&file).expect("builds");
        // A player query sees only "world" (not "trigger", not "player").
        let g = layers.query_groups(Some(&CollisionLayer::new(1)), None);
        let world = layers.interaction_groups(&CollisionLayer::new(0));
        let trigger = layers.interaction_groups(&CollisionLayer::new(2));
        assert!(g.test(world), "player query sees world");
        assert!(!g.test(trigger), "player query cannot see trigger");
        // Without a from-layer the query sees everything that collides with anything.
        let all = layers.query_groups(None, None);
        assert!(all.test(world));
    }

    #[test]
    fn layer_file_default_loads() {
        let layers = PhysicsLayers::from_file(&LayerFile::default()).expect("builds");
        assert_eq!(layers, PhysicsLayers::default());
    }

    /// The checked-in example (`config/physics.ron`) parses and builds — guards it against
    /// drifting from the schema.
    #[test]
    fn repo_example_config_parses_and_builds() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/physics.ron");
        let text = std::fs::read_to_string(&path).expect("config/physics.ron reads");
        assert!(
            text.contains("format_version: 2"),
            "the example is at the current version"
        );
        let file = LayerFile::parse(&text).expect("config/physics.ron parses");
        let layers = PhysicsLayers::from_file(&file).expect("config/physics.ron builds");
        assert!(layers.names.len() >= 2);
        assert_eq!(layers.names[0], "world");
        // The matrix is symmetric: world ↔ player from one written direction.
        let world = layers.index_of("world").expect("world");
        let player = layers.index_of("player").expect("player");
        assert!(layers.collision_rows[world as usize] & (1 << player) != 0);
        assert!(layers.collision_rows[player as usize] & (1 << world) != 0);
        // Debris collides with the world only — not with itself or the player.
        let debris = layers.index_of("debris").expect("debris");
        assert_eq!(layers.collision_rows[debris as usize], 1 << world);
        // Player queries see world and trigger.
        let trigger = layers.index_of("trigger").expect("trigger");
        let row = layers.query_rows[player as usize];
        assert_eq!(row, (1 << world) | (1 << trigger));
    }

    /// A version 1 file (`layers` by name, three layers).
    const V1_TEXT: &str = r#"(
        layers: ["world", "player", "trigger"],
        collides: [("world", "world"), ("player", "world"), ("trigger", "player")],
        queries: [("player", "world"), ("player", "trigger")],
    )"#;

    #[test]
    fn a_v1_file_loads_with_each_id_equal_to_its_old_index() {
        let file = LayerFile::parse(V1_TEXT).expect("a version 1 file loads");
        let ids: Vec<(u16, &str)> = file.layers.iter().map(|l| (l.id, l.name.as_str())).collect();
        assert_eq!(ids, vec![(0, "world"), (1, "player"), (2, "trigger")]);
        let layers = PhysicsLayers::from_file(&file).expect("builds");
        // A collider saved before the migration stores the old index: it still names its layer,
        // with the same groups the version 1 table gave it.
        for (old_index, name) in [(0u16, "world"), (1, "player"), (2, "trigger")] {
            assert_eq!(layers.name_of(old_index), Some(name));
            assert_eq!(layers.index_of(name), Some(old_index));
        }
        assert_eq!(layers.collision_rows[0], 0b011);
        assert_eq!(layers.collision_rows[1], 0b101);
        assert_eq!(layers.collision_rows[2], 0b010);
        let player = layers.interaction_groups(&CollisionLayer::new(1));
        assert_eq!((player.memberships, player.filter), (0b010, 0b101));
        // An explicit version word of 1 is the same version.
        let explicit = format!("(format_version: 1, {}", V1_TEXT.trim_start_matches('('));
        assert_eq!(LayerFile::parse(&explicit).expect("explicit v1"), file);
    }

    #[test]
    fn a_migrated_file_writes_version_2_with_its_ids() {
        let file = LayerFile::parse(V1_TEXT).expect("v1");
        let text = file.to_ron().expect("serializes");
        assert!(text.contains("format_version: 2"), "{text}");
        assert!(text.contains("id: 2"), "{text}");
        assert!(text.contains("name: \"trigger\""), "{text}");
        assert_eq!(LayerFile::parse(&text).expect("v2 parses"), file);
        // Writing the read-back value again is byte-identical.
        assert_eq!(
            LayerFile::parse(&text).expect("v2").to_ron().expect("again"),
            text
        );
    }

    #[test]
    fn removing_a_middle_layer_keeps_every_other_layers_colliders() {
        let mut file = LayerFile::parse(
            r#"( layers: ["world", "props", "debris"],
                 collides: [("world", "world"), ("world", "props"), ("world", "debris"), ("props", "debris")],
                 queries: [("debris", "world"), ("props", "debris")] )"#,
        )
        .expect("v1");
        let before = PhysicsLayers::from_file(&file).expect("builds");
        // Colliders saved on the first and third layers store 0 and 2.
        let (first, third) = (CollisionLayer::new(0), CollisionLayer::new(2));
        let first_before = before.interaction_groups(&first);
        let third_before = before.interaction_groups(&third);
        assert!(first_before.test(third_before), "world and debris collide");

        let removed = file.remove_layer("props").expect("props exists");
        assert_eq!(removed, LayerEntry::new(1, "props"));
        // The file written after the removal keeps the other ids: no renumbering.
        let file = LayerFile::parse(&file.to_ron().expect("writes")).expect("reads back");
        let ids: Vec<(u16, &str)> = file.layers.iter().map(|l| (l.id, l.name.as_str())).collect();
        assert_eq!(ids, vec![(0, "world"), (2, "debris")]);
        assert!(
            !file
                .collides
                .iter()
                .chain(&file.queries)
                .any(|(a, b)| a == "props" || b == "props"),
            "the removed layer's pairs are gone"
        );

        let after = PhysicsLayers::from_file(&file).expect("builds with a gap");
        // The stored indices still resolve to the same layers ...
        assert_eq!(after.name_of(first.index), Some("world"));
        assert_eq!(after.name_of(third.index), Some("debris"));
        assert_eq!(after.index_of("debris"), Some(2));
        assert_eq!(after.name_of(1), None, "the gap names no layer");
        // ... with the same collision behavior between them.
        let (first_after, third_after) = (after.interaction_groups(&first), after.interaction_groups(&third));
        assert!(first_after.test(third_after), "world and debris still collide");
        assert!(first_after.test(first_after), "world still collides with world");
        assert!(!third_after.test(third_after), "debris still ignores debris");
        assert_eq!(third_after.memberships, third_before.memberships);
        // Only the removed layer's bit left the rows.
        assert_eq!(after.collision_rows[0], before.collision_rows[0] & !0b010);
        assert_eq!(after.collision_rows[2], before.collision_rows[2] & !0b010);
        let debris_query = after.query_groups(Some(&third), None);
        assert!(
            debris_query.test(first_after),
            "debris queries still see the world"
        );
        // A new layer takes a fresh id, not the removed one.
        assert_eq!(file.next_free_id(), Some(3));
    }

    #[test]
    fn a_version_word_other_than_1_or_2_is_refused() {
        for version in [3u32, 0, 99] {
            let text = format!(
                "(format_version: {version}, layers: [(id: 0, name: \"a\")], collides: [], queries: [])"
            );
            let err = match LayerFile::parse(&text) {
                Err(err) => err,
                Ok(file) => panic!("version {version} loaded: {file:?}"),
            };
            assert!(
                matches!(err, LayerConfigError::UnsupportedVersion(v) if v == version),
                "{err}"
            );
            assert!(err.to_string().contains(&format!("version {version}")), "{err}");
        }
        // Version 2 with version 1's shape (names, no ids) is a parse error, not a migration.
        assert!(matches!(
            LayerFile::parse(r#"(format_version: 2, layers: ["a"], collides: [], queries: [])"#),
            Err(LayerConfigError::Parse(_))
        ));
    }

    #[test]
    fn duplicate_and_out_of_range_ids_are_refused() {
        let file = |layers: Vec<LayerEntry>| LayerFile {
            layers,
            collides: vec![],
            queries: vec![],
        };
        let err = PhysicsLayers::from_file(&file(vec![LayerEntry::new(0, "a"), LayerEntry::new(0, "b")]))
            .expect_err("a shared id");
        assert!(
            matches!(err, LayerConfigError::DuplicateLayerId { id: 0, .. }),
            "{err}"
        );
        let err = PhysicsLayers::from_file(&file(vec![LayerEntry::new(32, "a")])).expect_err("id 32");
        assert!(
            matches!(err, LayerConfigError::LayerIdOutOfRange { id: 32, .. }),
            "{err}"
        );
        // Two entries with one name: pairs follow `LayerFile::id_of` (the first in file order,
        // id 5) while `PhysicsLayers::index_of` returns the lowest id (0), and `name_of` reports
        // "player" for both. A collider placed by name is not the layer the matrix was written for.
        let dup = LayerFile {
            layers: vec![LayerEntry::new(5, "player"), LayerEntry::new(0, "player")],
            collides: vec![("player".into(), "player".into())],
            queries: vec![],
        };
        let err = PhysicsLayers::from_file(&dup).expect_err(
            "two layers named player build, and the two name lookups disagree (id_of 5, index_of 0)",
        );
        assert!(err.to_string().contains("player"), "{err}");
        // The highest id is fine, with gaps below it.
        let top = PhysicsLayers::from_file(&file(vec![LayerEntry::new(31, "top")])).expect("id 31");
        assert_eq!(top.names.len(), 32);
        assert_eq!(top.index_of("top"), Some(31));
        assert_eq!(top.index_of(""), None, "a gap is not a layer named \"\"");
    }

    #[test]
    fn duplicate_names_are_refused_in_both_file_versions_without_pairs() {
        for text in [
            r#"(layers: ["player", "player"], collides: [], queries: [])"#,
            r#"(format_version: 2, layers: [(id: 5, name: "player"), (id: 0, name: "player")], collides: [], queries: [])"#,
        ] {
            let file = LayerFile::parse(text).expect("valid document shape");
            let err = PhysicsLayers::from_file(&file).expect_err("ambiguous name");
            assert!(
                matches!(err, LayerConfigError::DuplicateLayerName(ref name) if name == "player"),
                "{err}"
            );
        }
    }

    #[test]
    fn next_free_id_skips_removed_ids_until_the_top_is_full() {
        let mut file = LayerFile {
            layers: LayerEntry::from_names(["a", "b", "c"]),
            collides: vec![],
            queries: vec![],
        };
        file.remove_layer("b");
        assert_eq!(file.next_free_id(), Some(3));
        file.layers.push(LayerEntry::new(31, "top"));
        assert_eq!(
            file.next_free_id(),
            Some(1),
            "the top is taken: the lowest free id"
        );
        let full = LayerFile {
            layers: LayerEntry::from_names((0..32).map(|i| format!("l{i}"))),
            collides: vec![],
            queries: vec![],
        };
        assert_eq!(full.next_free_id(), None);
        assert_eq!(
            LayerFile {
                layers: vec![],
                ..full
            }
            .next_free_id(),
            Some(0)
        );
    }

    #[test]
    fn a_collider_on_a_removed_id_collides_with_nothing() {
        let mut file = LayerFile::parse(V1_TEXT).expect("v1");
        file.remove_layer("player");
        let layers = PhysicsLayers::from_file(&file).expect("builds");
        let orphan = layers.interaction_groups(&CollisionLayer::new(1));
        let world = layers.interaction_groups(&CollisionLayer::new(0));
        assert_eq!(orphan.filter, 0);
        assert!(!orphan.test(world) && !world.test(orphan));
        assert_eq!(layers.query_groups(Some(&CollisionLayer::new(1)), None).filter, 0);
    }

    /// The fingerprint `cargo xtask check-formats` hashes for `physics-layers` (its
    /// `format-hashes.ron` row is the BLAKE3 of this string): a shape change shows here first.
    #[test]
    fn the_schema_fingerprint_is_the_v2_shape() {
        assert_eq!(
            layer_file_schema_fingerprint(),
            "format_version,layers,collides,queries;id,name"
        );
        assert_eq!(layer_file_migration_sources(), vec![1]);
        assert_eq!(LAYER_FILE_FORMAT_VERSION, 2);
    }
}
