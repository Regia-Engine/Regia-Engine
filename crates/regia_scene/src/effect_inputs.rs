// SPDX-License-Identifier: MPL-2.0
//! Placed effect-input overrides saved with a level (scene format v16, ADR-15125).
//!
//! A level stores one [`LevelEffectInputs`] resource: a list of copies, each with its own
//! [`EffectInputOverrides`]. The same record can also sit on an entity as a component. Runtime
//! values are not stored. An orphan is a placed value whose input no longer matches the asset;
//! it is kept and not applied. A file with no resource and no component has no overrides.
//!
//! v15 files, and v16 files written before this record existed, load with none. The v15 → v16
//! step does not invent the resource (ADR-7724: the step is already the one move past the
//! released scene version, so this record folds into v16).

use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use crate::format::{SceneEntity, SceneFile, SceneFormatError};

/// Type path of [`LevelEffectInputs`] in a scene file's `resources`.
pub const LEVEL_EFFECT_INPUTS_PATH: &str = "regia_scene::effect_inputs::LevelEffectInputs";

/// Type path of [`EffectInputOverrides`] in a scene file's `components`.
pub const EFFECT_INPUT_OVERRIDES_PATH: &str = "regia_scene::effect_inputs::EffectInputOverrides";

/// Saved kind of one effect input. Matches the three kinds a `.vfx.ron` v9 input can store.
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SavedEffectInputKind {
    /// A scalar float.
    #[default]
    Float,
    /// Linear RGBA.
    Color,
    /// A scalar curve over normalized particle life.
    Curve,
}

/// One key of a saved curve input: time `t` in `[0, 1]`, value `v`.
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SavedEffectKey {
    /// Curve time in `[0, 1]`.
    pub t: f32,
    /// Value at `t`.
    pub v: f32,
}

/// One saved placed value. Missing numeric fields read as zero, and a missing curve reads as
/// no keys, so an older encoding of the same version still loads.
#[derive(Reflect, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SavedEffectInput {
    /// Input name.
    pub name: String,
    /// Which payload is live. The other payloads are zero.
    pub kind: SavedEffectInputKind,
    /// Float payload.
    pub number: f32,
    /// Color payload, linear RGBA.
    pub color: [f32; 4],
    /// Curve payload.
    pub curve: Vec<SavedEffectKey>,
}

/// Placed overrides of one copy. `applied` still matches an input. `orphans` are kept and not
/// applied. Both empty means the copy has no saved override.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[reflect(Component, Default)]
#[serde(deny_unknown_fields, default)]
pub struct EffectInputOverrides {
    /// Placed values that matched an input when they were saved.
    pub applied: Vec<SavedEffectInput>,
    /// Placed values whose input was removed or changed kind. Not applied.
    pub orphans: Vec<SavedEffectInput>,
}

impl EffectInputOverrides {
    /// No applied value and no orphan.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.applied.is_empty() && self.orphans.is_empty()
    }

    /// Reads the component off one scene entity (`None` when that entity has none).
    pub fn from_components(entity: &SceneEntity) -> Option<Result<Self, SceneFormatError>> {
        entity
            .components
            .get(EFFECT_INPUT_OVERRIDES_PATH)
            .map(|raw| ron::from_str::<Self>(raw.get_ron()).map_err(SceneFormatError::from))
    }
}

/// One placed copy in a level. `id` is stable for that copy. Two copies of one asset use two ids.
#[derive(Reflect, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PlacedEffectCopy {
    /// Stable id of this copy. The editor's open effect uses [`copy_id_for_asset`].
    pub id: u128,
    /// Project-relative effect path. Empty when the id alone identifies the copy.
    pub asset: String,
    /// Saved placed layer and placed orphans. Runtime values are not here.
    pub overrides: EffectInputOverrides,
}

/// Every placed effect-input copy in one level.
///
/// Omitted from the file when [`Self::is_empty`], so a level with no overrides saves as before.
#[derive(Resource, Reflect, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[reflect(Resource, Default)]
#[serde(deny_unknown_fields, default)]
pub struct LevelEffectInputs {
    /// Copies, sorted by [`PlacedEffectCopy::id`] when the editor writes them.
    pub copies: Vec<PlacedEffectCopy>,
}

impl LevelEffectInputs {
    /// No copies.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.copies.is_empty()
    }

    /// The editor's copy of `asset`, if one was saved.
    #[must_use]
    pub fn editor_copy(&self, asset: &str) -> Option<&PlacedEffectCopy> {
        let id = copy_id_for_asset(asset);
        self.copies.iter().find(|copy| copy.id == id)
    }

    /// Replaces the editor's copy of `asset`. An empty override list removes that copy and
    /// leaves every other id alone.
    pub fn upsert_editor_copy(&mut self, asset: &str, overrides: EffectInputOverrides) {
        let id = copy_id_for_asset(asset);
        self.copies.retain(|copy| copy.id != id);
        if !overrides.is_empty() {
            self.copies.push(PlacedEffectCopy {
                id,
                asset: asset.to_owned(),
                overrides,
            });
        }
        self.copies.sort_by_key(|copy| copy.id);
    }

    /// Reads the copy list from a scene file (`None` when the level stores none).
    pub fn from_scene(scene: &SceneFile) -> Option<Result<Self, SceneFormatError>> {
        scene
            .resources
            .get(LEVEL_EFFECT_INPUTS_PATH)
            .map(|raw| ron::from_str::<Self>(raw.get_ron()).map_err(SceneFormatError::from))
    }

    /// Writes the copy list into a scene file, or removes the entry when it is empty, so a
    /// level with no overrides saves as before.
    ///
    /// # Errors
    ///
    /// When the list does not serialize.
    pub fn write_to(&self, scene: &mut SceneFile) -> Result<(), SceneFormatError> {
        if self.copies.is_empty() {
            scene.resources.remove(LEVEL_EFFECT_INPUTS_PATH);
            return Ok(());
        }
        let text = ron::to_string(self)?;
        let raw = ron::value::RawValue::from_ron(&text)?;
        scene
            .resources
            .insert(LEVEL_EFFECT_INPUTS_PATH.to_owned(), raw.to_owned());
        Ok(())
    }
}

/// Stable id of the editor's one saved copy of `asset`.
///
/// FNV-1a 128-bit over the UTF-8 bytes, in order: start from the offset basis
/// `0x6c62272e07bb014262b821756295c58d`; for each byte, XOR it in, then multiply by the prime
/// `0x0000000001000000000000000000013B` with wrapping arithmetic. Two different paths produce
/// two ids. A second placed copy of the same asset uses its own id and is not this value.
#[must_use]
pub fn copy_id_for_asset(asset: &str) -> u128 {
    let mut hash = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d_u128;
    for byte in asset.as_bytes() {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013B);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::SCENE_FORMAT_VERSION;

    fn tint(name: &str, rgba: [f32; 4]) -> SavedEffectInput {
        SavedEffectInput {
            name: name.to_owned(),
            kind: SavedEffectInputKind::Color,
            number: 0.0,
            color: rgba,
            curve: Vec::new(),
        }
    }

    #[test]
    fn an_empty_list_is_left_out_of_the_scene_file() {
        let mut scene = SceneFile::default();
        LevelEffectInputs::default().write_to(&mut scene).expect("write");
        assert!(LevelEffectInputs::from_scene(&scene).is_none());
        assert!(!scene.resources.contains_key(LEVEL_EFFECT_INPUTS_PATH));
    }

    #[test]
    fn two_copies_round_trip_through_the_scene_file() {
        let mut level = LevelEffectInputs::default();
        level.copies.push(PlacedEffectCopy {
            id: 1,
            asset: "vfx/fountain.vfx.ron".into(),
            overrides: EffectInputOverrides {
                applied: vec![tint("tint", [1.0, 0.0, 0.0, 1.0])],
                orphans: Vec::new(),
            },
        });
        level.copies.push(PlacedEffectCopy {
            id: 2,
            asset: "vfx/fountain.vfx.ron".into(),
            overrides: EffectInputOverrides {
                applied: vec![tint("tint", [0.0, 0.0, 1.0, 1.0])],
                orphans: vec![SavedEffectInput {
                    name: "gone".into(),
                    kind: SavedEffectInputKind::Float,
                    number: 3.0,
                    color: [0.0; 4],
                    curve: Vec::new(),
                }],
            },
        });
        let mut scene = SceneFile::new();
        level.write_to(&mut scene).expect("write");
        let text = scene.to_ron_string().expect("save");
        let loaded = SceneFile::from_ron_str(&text).expect("reload");
        let back = LevelEffectInputs::from_scene(&loaded)
            .expect("present")
            .expect("parses");
        assert_eq!(back, level);
        assert_eq!(loaded.format_version, SCENE_FORMAT_VERSION);
    }

    #[test]
    fn a_v15_level_loads_with_no_overrides() {
        let file = SceneFile::from_ron_str("SceneFile(format_version: 15, entities: [], resources: {})")
            .expect("migrate");
        assert_eq!(file.format_version, SCENE_FORMAT_VERSION);
        assert!(LevelEffectInputs::from_scene(&file).is_none());
    }

    #[test]
    fn a_v16_file_without_the_record_loads_with_no_overrides() {
        let file = SceneFile::from_ron_str("SceneFile(format_version: 16, entities: [], resources: {})")
            .expect("load");
        assert!(LevelEffectInputs::from_scene(&file).is_none());
    }

    #[test]
    fn the_editor_copy_id_depends_only_on_the_asset_path() {
        assert_eq!(
            copy_id_for_asset("vfx/fountain.vfx.ron"),
            copy_id_for_asset("vfx/fountain.vfx.ron")
        );
        assert_ne!(
            copy_id_for_asset("vfx/fountain.vfx.ron"),
            copy_id_for_asset("vfx/other.vfx.ron")
        );
        let mut level = LevelEffectInputs::default();
        level.copies.push(PlacedEffectCopy {
            id: 7,
            asset: "vfx/fountain.vfx.ron".into(),
            overrides: EffectInputOverrides {
                applied: vec![tint("tint", [0.0, 1.0, 0.0, 1.0])],
                orphans: Vec::new(),
            },
        });
        level.upsert_editor_copy(
            "vfx/fountain.vfx.ron",
            EffectInputOverrides {
                applied: vec![tint("tint", [1.0, 0.0, 0.0, 1.0])],
                orphans: Vec::new(),
            },
        );
        assert_eq!(level.copies.len(), 2, "a hand-authored id is a different copy");
        assert_eq!(
            level
                .editor_copy("vfx/fountain.vfx.ron")
                .expect("editor copy")
                .overrides
                .applied[0]
                .color,
            [1.0, 0.0, 0.0, 1.0]
        );
        level.upsert_editor_copy("vfx/fountain.vfx.ron", EffectInputOverrides::default());
        assert_eq!(level.copies.len(), 1);
        assert_eq!(level.copies[0].id, 7);
    }

    /// The bytes `write_to` emits are what spawn decodes. A mismatch would drop the resource
    /// on load and the next save would omit it.
    #[test]
    fn serde_ron_spawns_as_the_level_resource() {
        let mut level = LevelEffectInputs::default();
        level.copies.push(PlacedEffectCopy {
            id: 1,
            asset: "vfx/fountain.vfx.ron".into(),
            overrides: EffectInputOverrides {
                applied: vec![tint("tint", [1.0, 0.0, 0.0, 1.0])],
                orphans: vec![SavedEffectInput {
                    name: "gone".into(),
                    kind: SavedEffectInputKind::Curve,
                    number: 0.0,
                    color: [0.0; 4],
                    curve: vec![SavedEffectKey { t: 0.25, v: 2.0 }],
                }],
            },
        });
        let mut scene = SceneFile::default();
        level.write_to(&mut scene).expect("write");
        let mut world = World::new();
        world.insert_resource(AppTypeRegistry::default());
        {
            let handle = world.resource::<AppTypeRegistry>().0.clone();
            let mut registry = handle.write();
            crate::components::register_primitives(&mut registry);
            registry.register::<[f32; 4]>();
            registry.register::<SavedEffectInputKind>();
            registry.register::<SavedEffectKey>();
            registry.register::<SavedEffectInput>();
            registry.register::<EffectInputOverrides>();
            registry.register::<PlacedEffectCopy>();
            registry.register::<LevelEffectInputs>();
            registry.register::<Vec<SavedEffectKey>>();
            registry.register::<Vec<SavedEffectInput>>();
            registry.register::<Vec<PlacedEffectCopy>>();
        }
        let spawned = crate::spawn::spawn_scene(&mut world, &scene, &crate::spawn::SpawnOptions::default())
            .expect("spawn");
        assert!(spawned.warnings.is_empty(), "{:?}", spawned.warnings);
        let loaded = world.get_resource::<LevelEffectInputs>().expect("resource");
        assert_eq!(*loaded, level);
    }

    #[test]
    fn the_checked_in_v16_fixture_has_two_copies_and_an_orphan() {
        let file = SceneFile::from_ron_str(include_str!(
            "../../regia_agent/tests/fixtures/format-corpus/scene/v16-effect-inputs.ron"
        ))
        .expect("fixture");
        assert_eq!(file.format_version, SCENE_FORMAT_VERSION);
        let level = LevelEffectInputs::from_scene(&file)
            .expect("resource")
            .expect("parses");
        assert_eq!(level.copies.len(), 2);
        assert_eq!(level.copies[0].id, 1);
        assert_eq!(level.copies[1].id, 2);
        assert_eq!(level.copies[0].overrides.applied[0].color, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(level.copies[1].overrides.applied[0].color, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(level.copies[1].overrides.orphans[0].name, "gone");
        assert_eq!(level.copies[1].overrides.orphans[0].number, 3.0);
        let entity = &file.entities[0];
        let component = EffectInputOverrides::from_components(entity)
            .expect("component")
            .expect("parses");
        assert_eq!(component.applied[0].color, [1.0, 0.0, 0.0, 1.0]);
        assert!(component.orphans.is_empty());
    }
}
