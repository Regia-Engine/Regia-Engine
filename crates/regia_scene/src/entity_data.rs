// SPDX-License-Identifier: MPL-2.0
//! Per-entity data that travels with the entity in its level or prefab file.
//!
//! - [`EntityMetadata`]: free-form typed key and value entries a game or a tool attaches to an
//!   entity (a quest id, a spawn weight, a designer note). Scripts read them; nothing in the
//!   engine interprets them.
//! - [`EmbeddedAssets`]: asset documents stored inside the entity instead of in their own files.
//!   An asset field of the same entity points at one with an `embedded:<name>` value
//!   ([`EMBEDDED_PREFIX`]), so the copy is private to that entity and is saved with the level.
//!
//! Both are ordinary reflected components: a level that has neither loads and saves as before,
//! and the scene file stores them under `components` like any other component.

use regia_app::prelude::App;
use regia_core::math::Vec3;
use regia_ecs::prelude::*;

/// Longest metadata key, in bytes.
pub const METADATA_KEY_MAX: usize = 128;

/// Most entries one entity's [`EntityMetadata`] holds.
pub const METADATA_ENTRIES_MAX: usize = 256;

/// Longest text value of a metadata entry, in bytes.
pub const METADATA_TEXT_MAX: usize = 16 * 1024;

/// The prefix of an asset field value that names an [`EmbeddedAssets`] entry of the same entity.
pub const EMBEDDED_PREFIX: &str = "embedded:";

/// The type of a [`MetadataValue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MetadataType {
    /// `true` or `false`.
    Bool,
    /// A signed 64-bit integer.
    Int,
    /// A 64-bit float.
    Float,
    /// A string.
    Text,
    /// Three 32-bit floats.
    Vec3,
}

impl MetadataType {
    /// Every type, in menu order.
    pub const ALL: [Self; 5] = [Self::Bool, Self::Int, Self::Float, Self::Text, Self::Vec3];

    /// The lowercase name the agent and script APIs use (`bool`, `int`, `float`, `text`, `vec3`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Float => "float",
            Self::Text => "text",
            Self::Vec3 => "vec3",
        }
    }

    /// The type named `name` ([`Self::name`]).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|ty| ty.name() == name)
    }
}

/// One typed metadata value.
#[derive(Reflect, Clone, Debug, PartialEq)]
#[reflect(Default)]
pub enum MetadataValue {
    /// `true` or `false`.
    Bool(bool),
    /// A signed integer.
    Int(i64),
    /// A float.
    Float(f64),
    /// A string.
    Text(String),
    /// A 3-vector.
    Vec3(Vec3),
}

impl Default for MetadataValue {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl MetadataValue {
    /// The value's type.
    #[must_use]
    pub fn ty(&self) -> MetadataType {
        match self {
            Self::Bool(_) => MetadataType::Bool,
            Self::Int(_) => MetadataType::Int,
            Self::Float(_) => MetadataType::Float,
            Self::Text(_) => MetadataType::Text,
            Self::Vec3(_) => MetadataType::Vec3,
        }
    }

    /// The zero value of `ty` (`false`, `0`, `0.0`, empty text, the zero vector).
    #[must_use]
    pub fn default_of(ty: MetadataType) -> Self {
        match ty {
            MetadataType::Bool => Self::Bool(false),
            MetadataType::Int => Self::Int(0),
            MetadataType::Float => Self::Float(0.0),
            MetadataType::Text => Self::Text(String::new()),
            MetadataType::Vec3 => Self::Vec3(Vec3::ZERO),
        }
    }

    /// This value converted to `ty`, keeping what carries over (a number to text and back, an
    /// integer to a float, a nonzero number to `true`); the zero value of `ty` otherwise.
    #[must_use]
    pub fn converted(&self, ty: MetadataType) -> Self {
        if self.ty() == ty {
            return self.clone();
        }
        let as_f64 = match self {
            Self::Bool(b) => Some(f64::from(u8::from(*b))),
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            Self::Text(t) => t.trim().parse::<f64>().ok(),
            Self::Vec3(_) => None,
        };
        match ty {
            MetadataType::Bool => Self::Bool(as_f64.is_some_and(|f| f != 0.0)),
            MetadataType::Int => Self::Int(as_f64.filter(|f| f.is_finite()).map_or(0, |f| f as i64)),
            MetadataType::Float => Self::Float(as_f64.unwrap_or(0.0)),
            MetadataType::Text => Self::Text(self.display()),
            MetadataType::Vec3 => Self::default_of(MetadataType::Vec3),
        }
    }

    /// A short readable form (`true`, `42`, `0.5`, the text itself, `1, 2, 3`).
    #[must_use]
    pub fn display(&self) -> String {
        match self {
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => f.to_string(),
            Self::Text(t) => t.clone(),
            Self::Vec3(v) => format!("{}, {}, {}", v.x, v.y, v.z),
        }
    }

    /// Why this value cannot be stored (a non-finite float or vector, an over-long text), or
    /// `None` when it can.
    #[must_use]
    pub fn invalid_reason(&self) -> Option<&'static str> {
        match self {
            Self::Float(f) if !f.is_finite() => Some("a float value must be finite"),
            Self::Vec3(v) if !v.is_finite() => Some("a vec3 value must be finite"),
            Self::Text(t) if t.len() > METADATA_TEXT_MAX => Some("a text value is at most 16 KiB"),
            _ => None,
        }
    }
}

/// One key and its value.
#[derive(Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Default)]
pub struct MetadataEntry {
    /// The key: unique within the entity, 1 to [`METADATA_KEY_MAX`] bytes, no control characters.
    pub key: String,
    /// The value.
    pub value: MetadataValue,
}

/// Free-form typed key and value entries on an entity, in the order they were added. Saved with
/// the level; readable from scripts (`entity:metadata(key)`) and the agent protocol.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct EntityMetadata {
    /// The entries, in insertion order; keys are unique.
    pub entries: Vec<MetadataEntry>,
}

/// Why a metadata key cannot be used, or `None` when it can.
#[must_use]
pub fn metadata_key_problem(key: &str) -> Option<&'static str> {
    if key.trim().is_empty() {
        Some("a metadata key is not empty")
    } else if key.len() > METADATA_KEY_MAX {
        Some("a metadata key is at most 128 bytes")
    } else if key.chars().any(char::is_control) {
        Some("a metadata key has no control characters")
    } else if key != key.trim() {
        Some("a metadata key has no leading or trailing spaces")
    } else {
        None
    }
}

impl EntityMetadata {
    /// The value of `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&MetadataValue> {
        self.entries.iter().find(|e| e.key == key).map(|e| &e.value)
    }

    /// The index of `key`.
    #[must_use]
    pub fn index_of(&self, key: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.key == key)
    }

    /// The keys, in order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.key.as_str())
    }

    /// Sets `key` to `value`: replaces an existing entry in place, else appends. Returns the
    /// previous value.
    pub fn set(&mut self, key: &str, value: MetadataValue) -> Option<MetadataValue> {
        match self.entries.iter_mut().find(|e| e.key == key) {
            Some(entry) => Some(std::mem::replace(&mut entry.value, value)),
            None => {
                self.entries.push(MetadataEntry {
                    key: key.to_owned(),
                    value,
                });
                None
            }
        }
    }

    /// Removes `key`; returns its value.
    pub fn remove(&mut self, key: &str) -> Option<MetadataValue> {
        let index = self.index_of(key)?;
        Some(self.entries.remove(index).value)
    }

    /// A key not in use: `base`, else `base_2`, `base_3`, …
    #[must_use]
    pub fn free_key(&self, base: &str) -> String {
        if self.get(base).is_none() {
            return base.to_owned();
        }
        (2..)
            .map(|n| format!("{base}_{n}"))
            .find(|candidate| self.get(candidate).is_none())
            .unwrap_or_default()
    }
}

/// One embedded asset document: the name an `embedded:<name>` field value uses and the
/// document's text (the same text its file would hold).
#[derive(Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Default)]
pub struct EmbeddedAsset {
    /// The name, unique within the entity; it keeps the asset's compound extension
    /// (`rock.material.ron`) so a reader knows the document's kind.
    pub name: String,
    /// The document text.
    pub text: String,
}

/// Asset documents stored inside this entity (see the module docs).
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct EmbeddedAssets {
    /// The documents; names are unique.
    pub assets: Vec<EmbeddedAsset>,
}

impl EmbeddedAssets {
    /// The text of the document named `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.assets
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.text.as_str())
    }

    /// The text an asset field `value` names, when it is an `embedded:` value this component
    /// holds.
    #[must_use]
    pub fn resolve(&self, value: &str) -> Option<&str> {
        self.get(embedded_name(value)?)
    }

    /// A free document name for a copy of `file` (a file name or path; only its last segment is
    /// used): the name itself, else `<stem>_2.<extensions>`, `<stem>_3.<extensions>`, …
    #[must_use]
    pub fn free_name(&self, file: &str) -> String {
        let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
        if self.get(file).is_none() {
            return file.to_owned();
        }
        let (stem, extensions) = match file.find('.') {
            Some(0) | None => (file, ""),
            Some(dot) => file.split_at(dot),
        };
        (2..)
            .map(|n| format!("{stem}_{n}{extensions}"))
            .find(|candidate| self.get(candidate).is_none())
            .unwrap_or_default()
    }
}

/// The embedded document name of an asset field value (`embedded:rock.material.ron` →
/// `rock.material.ron`), or `None` for any other value.
#[must_use]
pub fn embedded_name(value: &str) -> Option<&str> {
    value
        .trim()
        .strip_prefix(EMBEDDED_PREFIX)
        .filter(|name| !name.is_empty())
}

/// Whether an asset field value names an embedded document.
#[must_use]
pub fn is_embedded(value: &str) -> bool {
    embedded_name(value).is_some()
}

/// The text the asset field `value` of `entity` names when it is an `embedded:` value the
/// entity's [`EmbeddedAssets`] holds.
#[must_use]
pub fn embedded_text<'w>(world: &'w World, entity: Entity, value: &str) -> Option<&'w str> {
    world.get::<EmbeddedAssets>(entity)?.resolve(value)
}

/// Registers the module's types.
pub(crate) fn register(app: &mut App) {
    app.register_type::<EntityMetadata>()
        .register_type::<MetadataEntry>()
        .register_type::<MetadataValue>()
        .register_type::<Vec<MetadataEntry>>()
        .register_type::<EmbeddedAssets>()
        .register_type::<EmbeddedAsset>()
        .register_type::<Vec<EmbeddedAsset>>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_sets_in_place_removes_and_finds_free_keys() {
        let mut meta = EntityMetadata::default();
        assert_eq!(meta.set("quest", MetadataValue::Int(3)), None);
        assert_eq!(meta.set("weight", MetadataValue::Float(0.5)), None);
        assert_eq!(
            meta.set("quest", MetadataValue::Int(4)),
            Some(MetadataValue::Int(3))
        );
        assert_eq!(meta.keys().collect::<Vec<_>>(), ["quest", "weight"]);
        assert_eq!(meta.free_key("quest"), "quest_2");
        assert_eq!(meta.remove("quest"), Some(MetadataValue::Int(4)));
        assert_eq!(meta.get("quest"), None);
        assert_eq!(meta.free_key("quest"), "quest");
    }

    #[test]
    fn metadata_values_convert_between_types() {
        assert_eq!(
            MetadataValue::Text("12".into()).converted(MetadataType::Int),
            MetadataValue::Int(12)
        );
        assert_eq!(
            MetadataValue::Int(2).converted(MetadataType::Text),
            MetadataValue::Text("2".into())
        );
        assert_eq!(
            MetadataValue::Int(2).converted(MetadataType::Bool),
            MetadataValue::Bool(true)
        );
        assert_eq!(
            MetadataValue::Float(f64::NAN).converted(MetadataType::Int),
            MetadataValue::Int(0)
        );
        assert!(MetadataValue::Float(f64::INFINITY).invalid_reason().is_some());
        for ty in MetadataType::ALL {
            assert_eq!(MetadataType::from_name(ty.name()), Some(ty));
            assert_eq!(MetadataValue::default_of(ty).ty(), ty);
        }
    }

    #[test]
    fn metadata_keys_are_checked() {
        assert!(metadata_key_problem("spawn_weight").is_none());
        assert!(metadata_key_problem("").is_some());
        assert!(metadata_key_problem(" a").is_some());
        assert!(metadata_key_problem("a\nb").is_some());
        assert!(metadata_key_problem(&"k".repeat(METADATA_KEY_MAX + 1)).is_some());
    }

    #[test]
    fn metadata_and_embedded_copies_round_trip_through_a_level_file() {
        use crate::spawn::{SnapshotFilter, SpawnOptions, snapshot_scene, spawn_scene};
        let mut meta = EntityMetadata::default();
        meta.set("boss", MetadataValue::Bool(true));
        meta.set("quest", MetadataValue::Int(-7));
        meta.set("weight", MetadataValue::Float(0.25));
        meta.set("note", MetadataValue::Text("drops \"key\"".into()));
        meta.set("spawn", MetadataValue::Vec3(Vec3::new(1.0, -2.0, 3.5)));
        let embedded = EmbeddedAssets {
            assets: vec![EmbeddedAsset {
                name: "rock.material.ron".into(),
                text: "(\n    base: (roughness: 0.5),\n)\n".into(),
            }],
        };
        let mut app = App::new();
        app.add_plugins(crate::ScenePlugin);
        app.world_mut().spawn((
            crate::components::EntityGuid::new_random(),
            crate::components::Name::new("Rock"),
            meta.clone(),
            embedded.clone(),
        ));
        let file = snapshot_scene(app.world_mut(), &SnapshotFilter::default()).expect("snapshot");
        let text = file.to_ron_string().expect("write");
        let file = crate::format::SceneFile::from_ron_str(&text).expect("parse");
        let mut loaded = App::new();
        loaded.add_plugins(crate::ScenePlugin);
        let spawned = spawn_scene(loaded.world_mut(), &file, &SpawnOptions::default()).expect("spawn");
        assert!(spawned.warnings.is_empty(), "{:?}", spawned.warnings);
        let root = spawned.roots[0];
        assert_eq!(loaded.world().get::<EntityMetadata>(root), Some(&meta));
        assert_eq!(loaded.world().get::<EmbeddedAssets>(root), Some(&embedded));
        let again = snapshot_scene(loaded.world_mut(), &SnapshotFilter::default())
            .expect("snapshot 2")
            .to_ron_string()
            .expect("write 2");
        assert_eq!(again, text, "the round trip is stable");
    }

    #[test]
    fn embedded_values_resolve_against_the_component() {
        let mut embedded = EmbeddedAssets::default();
        embedded.assets.push(EmbeddedAsset {
            name: "rock.material.ron".into(),
            text: "(x)".into(),
        });
        assert_eq!(embedded.resolve("embedded:rock.material.ron"), Some("(x)"));
        assert_eq!(embedded.resolve("assets/rock.material.ron"), None);
        assert_eq!(embedded.resolve("embedded:"), None);
        assert_eq!(
            embedded.free_name("assets/m/rock.material.ron"),
            "rock_2.material.ron"
        );
        assert_eq!(embedded.free_name("other.material.ron"), "other.material.ron");
        assert!(is_embedded(" embedded:a "));
        assert!(!is_embedded("builtin:cube"));
    }
}
