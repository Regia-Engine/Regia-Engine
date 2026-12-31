// SPDX-License-Identifier: MPL-2.0
//! The world one mod sees while it ticks in parallel with others (ADR-16075): reads come from a shared
//! view of the world as it was when the group of parallel mods started, writes go to a buffer. The mod
//! reads its own buffered writes back; no other mod sees them. [`TickWrites::apply`] replays the buffer
//! on the real world, one mod after the other in id order.

use std::collections::{BTreeMap, BTreeSet};

use regia_core::math::Vec3;

use crate::components::{LuaComponent, LuaValue};
use crate::value::ScriptValue;
use crate::world::{ModWorld, ModWorldView, PropValues};

/// The generation half of a handle to an entity spawned in a parallel tick that is still running. An ECS
/// slot would have to be reused 2^32 - 1 times to reach it.
const PENDING_GENERATION: u64 = 0xffff_ffff;

/// Bits no entity has: what a spawn the world refused leaves in the handle.
pub(crate) const NO_ENTITY: u64 = u64::MAX;

/// The placeholder bits of the `n`th entity a mod spawns in one parallel tick.
pub(crate) fn pending_bits(n: usize) -> u64 {
    (PENDING_GENERATION << 32) | (n as u64 & 0xffff_ffff)
}

/// Which spawn of the running tick `bits` stands for; `None` for a real entity.
pub(crate) fn pending_index(bits: u64) -> Option<usize> {
    (bits >> 32 == PENDING_GENERATION && bits != NO_ENTITY).then_some((bits & 0xffff_ffff) as usize)
}

/// The entity `bits` means once the writes are applied: `real[n]` for the `n`th spawn, itself otherwise.
fn settled(bits: u64, real: &[u64]) -> u64 {
    match pending_index(bits) {
        Some(n) => real.get(n).copied().unwrap_or(NO_ENTITY),
        None => bits,
    }
}

/// Replaces every placeholder in `value` by the entity it became.
pub(crate) fn settle_value(value: &mut ScriptValue, real: &[u64]) {
    match value {
        ScriptValue::Entity(bits) => *bits = settled(*bits, real),
        ScriptValue::List(items) => items.iter_mut().for_each(|v| settle_value(v, real)),
        ScriptValue::Map(map) => map.values_mut().for_each(|v| settle_value(v, real)),
        ScriptValue::Nil
        | ScriptValue::Bool(_)
        | ScriptValue::Number(_)
        | ScriptValue::String(_)
        | ScriptValue::Vec3(_) => {}
    }
}

/// One buffered write.
#[derive(Debug, Clone)]
enum Write {
    Position(u64, Vec3),
    Spawn(String, Vec3),
    Despawn(u64),
    Attach(u64, String, PropValues),
    Remove(u64, String),
    Props(u64, String, PropValues),
    Prop(u64, String, String, ScriptValue),
}

/// What the mod's own writes made of an entity's script component.
#[derive(Debug, Default)]
enum ComponentNow {
    /// As in the view.
    #[default]
    Unchanged,
    /// Removed, or the entity was spawned without one.
    Absent,
    /// Attached or edited.
    Present(LuaComponent),
}

/// An entity the mod wrote to in this tick.
#[derive(Debug, Default)]
struct Touched {
    dead: bool,
    position: Option<Vec3>,
    component: ComponentNow,
    /// The name of an entity this tick spawned.
    name: Option<String>,
}

/// The writes one mod made in one parallel tick, in call order.
#[derive(Debug, Default)]
pub(crate) struct TickWrites {
    writes: Vec<Write>,
}

impl TickWrites {
    /// Replays the writes on `world` as mod `owner`. Returns what each spawn became, in spawn order
    /// ([`NO_ENTITY`] where the world refused it). A write to an entity an earlier mod despawned does
    /// nothing, as in a serial tick.
    pub(crate) fn apply(self, world: &mut dyn ModWorld, owner: &str) -> Vec<u64> {
        let mut real = Vec::new();
        for write in self.writes {
            match write {
                Write::Position(entity, position) => {
                    world.set_position(settled(entity, &real), position);
                }
                Write::Spawn(name, position) => {
                    real.push(world.spawn(owner, &name, position).unwrap_or(NO_ENTITY));
                }
                Write::Despawn(entity) => {
                    world.despawn(owner, settled(entity, &real));
                }
                Write::Attach(entity, decl, mut initial) => {
                    initial.iter_mut().for_each(|(_, v)| settle_value(v, &real));
                    world.attach_component(settled(entity, &real), &decl, initial);
                }
                Write::Remove(entity, decl) => {
                    world.remove_component(settled(entity, &real), &decl);
                }
                Write::Props(entity, decl, mut props) => {
                    props.iter_mut().for_each(|(_, v)| settle_value(v, &real));
                    world.set_component_props(settled(entity, &real), &decl, props);
                }
                Write::Prop(entity, decl, key, mut value) => {
                    settle_value(&mut value, &real);
                    world.set_component_prop(settled(entity, &real), &decl, &key, value);
                }
            }
        }
        real
    }
}

/// [`ModWorld`] over a shared view plus one mod's own pending writes.
pub(crate) struct BufferedWorld<'v> {
    view: &'v dyn ModWorldView,
    owner: String,
    out: TickWrites,
    touched: BTreeMap<u64, Touched>,
    /// Live entities spawned in this tick, by name, in spawn order.
    spawned_names: BTreeMap<String, BTreeSet<u64>>,
    spawns: usize,
    live_spawns: usize,
    /// Entities of the view this mod despawned in this tick.
    despawned: Vec<u64>,
    scanned: u64,
}

impl<'v> BufferedWorld<'v> {
    pub(crate) fn new(view: &'v dyn ModWorldView, owner: &str) -> Self {
        Self {
            view,
            owner: owner.to_owned(),
            out: TickWrites::default(),
            touched: BTreeMap::new(),
            spawned_names: BTreeMap::new(),
            spawns: 0,
            live_spawns: 0,
            despawned: Vec::new(),
            scanned: 0,
        }
    }

    /// The buffered writes.
    pub(crate) fn into_writes(self) -> TickWrites {
        self.out
    }

    /// The component `entity` carries, the mod's own edits included.
    fn component(&self, entity: u64) -> Option<LuaComponent> {
        match self.touched.get(&entity) {
            Some(Touched { dead: true, .. }) => None,
            Some(Touched {
                component: ComponentNow::Present(component),
                ..
            }) => Some(component.clone()),
            Some(Touched {
                component: ComponentNow::Absent,
                ..
            }) => None,
            _ if pending_index(entity).is_some() => None,
            _ => self.view.component(entity),
        }
    }

    /// The editable copy of `entity`'s component `decl`, taken from the view at the first edit.
    fn edit_component(&mut self, entity: u64, decl: &str) -> Option<&mut LuaComponent> {
        let copied = matches!(
            self.touched.get(&entity),
            Some(Touched {
                dead: false,
                component: ComponentNow::Present(_),
                ..
            })
        );
        if !copied {
            let component = self.component(entity)?;
            self.touched.entry(entity).or_default().component = ComponentNow::Present(component);
        }
        match &mut self.touched.get_mut(&entity)?.component {
            ComponentNow::Present(component) if component.decl == decl => Some(component),
            _ => None,
        }
    }
}

impl ModWorld for BufferedWorld<'_> {
    fn find(&mut self, name: &str) -> Option<u64> {
        self.find_except(name, &[])
    }

    /// The view's answer first, then the entities this tick spawned: their final index is not known yet.
    fn find_except(&mut self, name: &str, except: &[u64]) -> Option<u64> {
        self.scanned += self.view.find_scanned();
        let found = if self.despawned.is_empty() {
            self.view.find_except(name, except)
        } else {
            let skip: Vec<u64> = self.despawned.iter().chain(except).copied().collect();
            self.view.find_except(name, &skip)
        };
        found.or_else(|| {
            let spawned = self.spawned_names.get(name)?;
            spawned.iter().copied().find(|bits| !except.contains(bits))
        })
    }

    fn take_scanned(&mut self) -> u64 {
        std::mem::take(&mut self.scanned)
    }

    fn find_cost(&mut self) -> u64 {
        self.view.find_cost()
    }

    fn alive(&mut self, entity: u64) -> bool {
        match self.touched.get(&entity) {
            Some(touched) => !touched.dead,
            None => pending_index(entity).is_none() && self.view.alive(entity),
        }
    }

    fn name(&mut self, entity: u64) -> Option<String> {
        match self.touched.get(&entity) {
            Some(touched) if touched.dead || touched.name.is_some() => {
                touched.name.clone().filter(|_| !touched.dead)
            }
            _ => self.view.name(entity),
        }
    }

    fn position(&mut self, entity: u64) -> Option<Vec3> {
        match self.touched.get(&entity) {
            Some(Touched { dead: true, .. }) => None,
            Some(Touched {
                position: Some(position),
                ..
            }) => Some(*position),
            _ => self.view.position(entity),
        }
    }

    fn set_position(&mut self, entity: u64, position: Vec3) -> bool {
        if self.position(entity).is_none() {
            return false;
        }
        self.touched.entry(entity).or_default().position = Some(position);
        self.out.writes.push(Write::Position(entity, position));
        true
    }

    fn spawn(&mut self, _owner: &str, name: &str, position: Vec3) -> Option<u64> {
        let bits = pending_bits(self.spawns);
        self.spawns += 1;
        self.live_spawns += 1;
        self.touched.insert(
            bits,
            Touched {
                position: Some(position),
                component: ComponentNow::Absent,
                name: Some(name.to_owned()),
                ..Touched::default()
            },
        );
        self.spawned_names
            .entry(name.to_owned())
            .or_default()
            .insert(bits);
        self.out.writes.push(Write::Spawn(name.to_owned(), position));
        Some(bits)
    }

    fn despawn(&mut self, owner: &str, entity: u64) -> bool {
        if !self.alive(entity) {
            return false;
        }
        if pending_index(entity).is_some() {
            self.live_spawns -= 1;
            if let Some(name) = self.touched.get(&entity).and_then(|t| t.name.as_ref())
                && let Some(same) = self.spawned_names.get_mut(name)
            {
                same.remove(&entity);
            }
        } else if self.view.owns(owner, entity) {
            self.despawned.push(entity);
        } else {
            return false;
        }
        self.touched.entry(entity).or_default().dead = true;
        self.out.writes.push(Write::Despawn(entity));
        true
    }

    fn owned(&mut self, owner: &str) -> Vec<u64> {
        let mut owned = self.view.owned(owner);
        owned.retain(|bits| !self.despawned.contains(bits));
        if owner == self.owner {
            owned.extend(self.spawned_names.values().flatten());
            owned.sort_unstable();
        }
        owned
    }

    fn owned_count(&mut self, owner: &str) -> usize {
        let before = self.view.owned_count(owner);
        if owner == self.owner {
            before.saturating_sub(self.despawned.len()) + self.live_spawns
        } else {
            before
        }
    }

    fn has_component(&mut self, entity: u64, decl: &str) -> bool {
        match self.touched.get(&entity) {
            Some(touched) if touched.dead => false,
            Some(Touched {
                component: ComponentNow::Present(component),
                ..
            }) => component.decl == decl,
            Some(Touched {
                component: ComponentNow::Absent,
                ..
            }) => false,
            _ => pending_index(entity).is_none() && self.view.has_component(entity, decl),
        }
    }

    fn attach_component(&mut self, entity: u64, decl: &str, initial: PropValues) -> bool {
        if !self.alive(entity) || self.component(entity).is_some() {
            return false;
        }
        let mut component = LuaComponent {
            decl: decl.to_owned(),
            props: BTreeMap::new(),
        };
        component.set_values(initial.clone());
        self.touched.entry(entity).or_default().component = ComponentNow::Present(component);
        self.out
            .writes
            .push(Write::Attach(entity, decl.to_owned(), initial));
        true
    }

    fn remove_component(&mut self, entity: u64, decl: &str) -> bool {
        if !self.has_component(entity, decl) {
            return false;
        }
        self.touched.entry(entity).or_default().component = ComponentNow::Absent;
        self.out.writes.push(Write::Remove(entity, decl.to_owned()));
        true
    }

    fn component_props(&mut self, entity: u64, decl: &str) -> Option<PropValues> {
        let component = self.component(entity)?;
        (component.decl == decl).then(|| component.values())
    }

    fn component_prop(&mut self, entity: u64, decl: &str, key: &str) -> Option<ScriptValue> {
        match self.touched.get(&entity) {
            Some(touched) if touched.dead => None,
            Some(Touched {
                component: ComponentNow::Present(component),
                ..
            }) => {
                let value = component.props.get(key).filter(|_| component.decl == decl)?;
                Some(value.to_script())
            }
            Some(Touched {
                component: ComponentNow::Absent,
                ..
            }) => None,
            _ if pending_index(entity).is_some() => None,
            _ => self.view.component_prop(entity, decl, key),
        }
    }

    fn set_component_props(&mut self, entity: u64, decl: &str, props: PropValues) -> bool {
        let Some(component) = self.edit_component(entity, decl) else {
            return false;
        };
        component.set_values(props.clone());
        self.out.writes.push(Write::Props(entity, decl.to_owned(), props));
        true
    }

    fn set_component_prop(&mut self, entity: u64, decl: &str, key: &str, value: ScriptValue) -> bool {
        let Some(component) = self.edit_component(entity, decl) else {
            return false;
        };
        component
            .props
            .insert(key.to_owned(), LuaValue::from_script(&value));
        self.out
            .writes
            .push(Write::Prop(entity, decl.to_owned(), key.to_owned(), value));
        true
    }

    fn entities_with(&mut self, decl: &str) -> Vec<u64> {
        let mut found: BTreeSet<u64> = self.view.entities_with(decl).into_iter().collect();
        let touched: Vec<u64> = self.touched.keys().copied().collect();
        for entity in touched {
            if self.has_component(entity, decl) {
                found.insert(entity);
            } else {
                found.remove(&entity);
            }
        }
        found.into_iter().collect()
    }

    fn component_cost(&mut self) -> u64 {
        self.view.component_cost()
    }

    fn metadata(&mut self, entity: u64, key: &str) -> Option<ScriptValue> {
        if self.alive(entity) && pending_index(entity).is_none() {
            self.view.metadata(entity, key)
        } else {
            None
        }
    }

    fn metadata_keys(&mut self, entity: u64) -> Vec<String> {
        if self.alive(entity) && pending_index(entity).is_none() {
            self.view.metadata_keys(entity)
        } else {
            Vec::new()
        }
    }
}
