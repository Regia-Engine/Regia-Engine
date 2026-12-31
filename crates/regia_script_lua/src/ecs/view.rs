// SPDX-License-Identifier: MPL-2.0
//! The ECS world as several mods read it at once (ADR-16075). [`EcsModWorld::view`](crate::ModWorld::view)
//! hands it out only with the plugin's lookup index present and up to date.

use regia_core::math::Vec3;
use regia_scene::Transform;
use regia_scene::components::Name;
use regia_scene::entity_data::EntityMetadata;

use super::{EcsModWorld, LuaSpawned, ScriptLookups, metadata_value};
use crate::components::{LuaComponent, LuaValue};
use crate::value::ScriptValue;
use crate::world::ModWorldView;

impl EcsModWorld<'_> {
    fn lookups(&self) -> Option<&ScriptLookups> {
        self.world.get_resource::<ScriptLookups>()
    }
}

impl ModWorldView for EcsModWorld<'_> {
    fn find_except(&self, name: &str, except: &[u64]) -> Option<u64> {
        self.lookups()?
            .names
            .get(name)?
            .values()
            .copied()
            .find(|bits| !except.contains(bits) && self.name_matches(*bits, name))
    }

    fn find_scanned(&self) -> u64 {
        1
    }

    fn alive(&self, entity: u64) -> bool {
        self.entity(entity).is_some()
    }

    fn name(&self, entity: u64) -> Option<String> {
        let entity = self.entity(entity)?;
        self.world.get::<Name>(entity).map(|n| n.as_str().to_owned())
    }

    fn position(&self, entity: u64) -> Option<Vec3> {
        let entity = self.entity(entity)?;
        self.world.get::<Transform>(entity).map(|t| t.translation)
    }

    fn owned(&self, owner: &str) -> Vec<u64> {
        let Some(lookups) = self.lookups() else {
            return Vec::new();
        };
        let mut owned: Vec<u64> = lookups
            .spawned_of
            .iter()
            .filter(|(_, id)| *id == owner)
            .map(|(bits, _)| *bits)
            .collect();
        owned.sort_unstable();
        owned
    }

    fn owned_count(&self, owner: &str) -> usize {
        self.lookups().map_or(0, |lookups| lookups.owned_of(owner))
    }

    fn owns(&self, owner: &str, entity: u64) -> bool {
        self.entity(entity)
            .and_then(|entity| self.world.get::<LuaSpawned>(entity))
            .is_some_and(|spawned| spawned.mod_id == owner)
    }

    fn component(&self, entity: u64) -> Option<LuaComponent> {
        let entity = self.entity(entity)?;
        self.world.get::<LuaComponent>(entity).cloned()
    }

    fn component_prop(&self, entity: u64, decl: &str, key: &str) -> Option<ScriptValue> {
        let entity = self.entity(entity)?;
        let component = self.world.get::<LuaComponent>(entity)?;
        if component.decl != decl {
            return None;
        }
        component.props.get(key).map(LuaValue::to_script)
    }

    fn has_component(&self, entity: u64, decl: &str) -> bool {
        self.entity(entity)
            .and_then(|entity| self.world.get::<LuaComponent>(entity))
            .is_some_and(|component| component.decl == decl)
    }

    fn entities_with(&self, decl: &str) -> Vec<u64> {
        self.lookups()
            .map(|lookups| lookups.with_decl(decl))
            .unwrap_or_default()
    }

    fn metadata(&self, entity: u64, key: &str) -> Option<ScriptValue> {
        let entity = self.entity(entity)?;
        self.world
            .get::<EntityMetadata>(entity)?
            .get(key)
            .map(metadata_value)
    }

    fn metadata_keys(&self, entity: u64) -> Vec<String> {
        self.entity(entity)
            .and_then(|entity| self.world.get::<EntityMetadata>(entity))
            .map(|metadata| metadata.keys().map(str::to_owned).collect())
            .unwrap_or_default()
    }
}
