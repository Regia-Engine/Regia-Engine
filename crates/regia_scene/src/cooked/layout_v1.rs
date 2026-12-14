// SPDX-License-Identifier: MPL-2.0
//! Cooked scene version 1: the binary layout before prefab overrides carried a `via` path.
//!
//! postcard is positional, so a version 1 file cannot be read through the current types: its
//! `PrefabOverride` records end after `value`, where version 2 writes the `via` list. These mirror
//! types read the old layout and convert to the current one with an empty `via` (an override that
//! applies to every copy of its target, which is what version 1 meant).

use std::collections::BTreeMap;

use regia_core::id::Guid;
use serde::Deserialize;

use super::{CookedEntity, CookedParent, CookedScene, Payload};
use crate::format::{
    PrefabComponentAdd, PrefabComponentRemove, PrefabInstanceData, PrefabOverride, SceneAssetRef, SceneEntity,
};

/// A version 1 cooked scene.
#[derive(Deserialize)]
pub(super) struct SceneV1 {
    format_version: u32,
    strings: Vec<String>,
    entities: Vec<EntityV1>,
    resources: Vec<(u32, Payload)>,
}

#[derive(Deserialize)]
struct EntityV1 {
    guid: Guid,
    name: Option<u32>,
    parent: Option<CookedParent>,
    components: Vec<(u32, Payload)>,
    prefab: Option<InstanceV1>,
}

#[derive(Deserialize)]
struct InstanceV1 {
    prefab: SceneAssetRef,
    overrides: Vec<OverrideV1>,
    added_components: Vec<PrefabComponentAdd>,
    removed_components: Vec<PrefabComponentRemove>,
    #[serde(deserialize_with = "crate::format::bounded_children::deserialize_entities")]
    added_children: Vec<SceneEntityV1>,
    removed_children: Vec<Guid>,
}

#[derive(Deserialize)]
struct OverrideV1 {
    target: Guid,
    component: String,
    path: String,
    value: Box<ron::value::RawValue>,
}

#[derive(Deserialize)]
struct SceneEntityV1 {
    guid: Guid,
    name: Option<String>,
    parent: Option<Guid>,
    components: BTreeMap<String, Box<ron::value::RawValue>>,
    prefab_instance: Option<InstanceV1>,
}

impl SceneV1 {
    /// The scene in the current layout, keeping the version it was read at.
    pub(super) fn into_current(self) -> CookedScene {
        CookedScene {
            format_version: self.format_version,
            strings: self.strings,
            entities: self
                .entities
                .into_iter()
                .map(|entity| CookedEntity {
                    guid: entity.guid,
                    name: entity.name,
                    parent: entity.parent,
                    components: entity.components,
                    prefab: entity.prefab.map(InstanceV1::into_current),
                })
                .collect(),
            resources: self.resources,
        }
    }
}

impl InstanceV1 {
    fn into_current(self) -> PrefabInstanceData {
        PrefabInstanceData {
            prefab: self.prefab,
            overrides: self
                .overrides
                .into_iter()
                .map(|record| PrefabOverride {
                    target: record.target,
                    component: record.component,
                    path: record.path,
                    value: record.value,
                    via: Vec::new(),
                })
                .collect(),
            added_components: self.added_components,
            removed_components: self.removed_components,
            added_children: self
                .added_children
                .into_iter()
                .map(|child| SceneEntity {
                    guid: child.guid,
                    name: child.name,
                    parent: child.parent,
                    components: child.components,
                    prefab_instance: child.prefab_instance.map(InstanceV1::into_current),
                })
                .collect(),
            removed_children: self.removed_children,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::Serialize;

    use super::*;
    use crate::cooked::COOKED_SCENE_VERSION;

    /// One version 1 entity record: guid, name index, parent, components, prefab instance.
    type WriteEntityV1<'a> = (
        Guid,
        Option<u32>,
        Option<CookedParent>,
        Vec<(u32, Payload)>,
        Option<WriteInstanceV1<'a>>,
    );

    /// The version 1 record layout, written field by field as postcard stored it.
    #[derive(Serialize)]
    struct WriteV1<'a> {
        format_version: u32,
        strings: Vec<String>,
        entities: Vec<WriteEntityV1<'a>>,
        resources: Vec<(u32, Payload)>,
    }

    #[derive(Serialize)]
    struct WriteInstanceV1<'a> {
        prefab: String,
        overrides: Vec<(Guid, &'a str, &'a str, &'a ron::value::RawValue)>,
        added_components: Vec<PrefabComponentAdd>,
        removed_components: Vec<PrefabComponentRemove>,
        added_children: Vec<SceneEntity>,
        removed_children: Vec<Guid>,
    }

    #[test]
    fn a_version_1_override_reads_with_an_empty_via_and_writes_back_current() {
        let prefab = "44fe6f0a-1e42-4c11-8d5a-9b3c2f7e10d0";
        let value = ron::value::RawValue::from_ron("(intensity: 2.0)").expect("raw ron");
        let target = Guid::from_u128(7);
        let instance = |overrides| WriteInstanceV1 {
            prefab: prefab.to_owned(),
            overrides,
            added_components: Vec::new(),
            removed_components: Vec::new(),
            added_children: Vec::new(),
            removed_children: vec![Guid::from_u128(9)],
        };
        let file = WriteV1 {
            format_version: 1,
            strings: vec!["Lamp".to_owned()],
            entities: vec![
                (
                    Guid::from_u128(1),
                    Some(0),
                    None,
                    Vec::new(),
                    Some(instance(vec![
                        (target, "Light", ".intensity", value),
                        (target, "Light", ".", value),
                    ])),
                ),
                (
                    Guid::from_u128(2),
                    None,
                    Some(CookedParent::Index(0)),
                    Vec::new(),
                    None,
                ),
            ],
            resources: Vec::new(),
        };
        let bytes = postcard::to_allocvec(&file).expect("encode v1");

        let cooked = CookedScene::from_bytes(&bytes).expect("a version 1 file decodes");
        assert_eq!(cooked.format_version, COOKED_SCENE_VERSION);
        assert_eq!(cooked.entities.len(), 2);
        let read = cooked.entities[0].prefab.as_ref().expect("the instance survives");
        assert_eq!(read.prefab.to_string(), format!("asset:{prefab}"));
        assert_eq!(read.overrides.len(), 2);
        assert!(
            read.overrides
                .iter()
                .all(|record| record.via.is_empty() && record.target == target)
        );
        assert_eq!(read.overrides[1].path, ".");
        assert_eq!(read.removed_children, vec![Guid::from_u128(9)]);
        assert_eq!(cooked.entities[1].parent, Some(CookedParent::Index(0)));

        let again =
            CookedScene::from_bytes(&cooked.to_bytes().expect("encode current")).expect("decode current");
        assert_eq!(again, cooked);
    }
}
