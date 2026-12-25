// SPDX-License-Identifier: MPL-2.0
//! Copies committed dials onto Bevy resources and components.
//!
//! [`apply_tunables`] locks [`SharedTune`], commits the queue, then calls each binding. A binding's
//! [`crate::Tunable::apply`] must not lock `SharedTune` again: the mutex is already held.
//! Per-entity overrides are not part of this copy. Every component of a type receives the same live
//! values.

use std::sync::{Arc, Mutex};

use bevy_ecs::component::Mutable;
use bevy_ecs::prelude::*;
use bevy_ecs::query::{QueryState, With};

use crate::set::TuneSet;
use crate::tunable::Tunable;

/// The set the world tunes. The game owns the `Arc` and can queue edits without a `World` borrow.
#[derive(Resource)]
pub struct SharedTune(
    /// Shared set. Poisoned locks recover with `into_inner` so a panic in a panel does not stick.
    pub Arc<Mutex<TuneSet>>,
);

/// Generation last copied onto resources and components.
///
/// `None` means no copy has run. The first [`apply_tunables`] always copies, including when a load
/// changed values before that call and `apply_pending` itself committed nothing.
#[derive(Resource)]
pub struct TuneApplied {
    /// Last generation copied. `None` until the first apply.
    pub generation: Option<u64>,
}

/// Function pointer stored for one resource or component type.
pub type TuneApplyFn = fn(&TuneSet, &mut World);

/// Bindings installed by [`TunePlugin`].
#[derive(Resource)]
pub struct TuneBindings {
    resources: Vec<TuneApplyFn>,
    components: Vec<TuneApplyFn>,
}

/// Builder for [`SharedTune`] plus the types it copies onto.
pub struct TunePlugin {
    tune: Arc<Mutex<TuneSet>>,
    resources: Vec<TuneApplyFn>,
    components: Vec<TuneApplyFn>,
}

impl TunePlugin {
    /// `tune` is inserted as [`SharedTune`].
    #[must_use]
    pub fn new(tune: Arc<Mutex<TuneSet>>) -> Self {
        Self {
            tune,
            resources: Vec::new(),
            components: Vec::new(),
        }
    }

    /// Copies onto the `T` resource when the generation changes. A missing resource is skipped.
    #[must_use]
    pub fn resource<T: Resource<Mutability = Mutable> + Tunable>(mut self) -> Self {
        self.resources.push(apply_resource::<T>);
        self
    }

    /// Copies onto every `T` component when the generation changes.
    #[must_use]
    pub fn component<T: Component<Mutability = Mutable> + Tunable>(mut self) -> Self {
        self.components.push(apply_component::<T>);
        self
    }

    /// Inserts the resources. A second install replaces them.
    pub fn install(self, world: &mut World) {
        world.insert_resource(SharedTune(self.tune));
        world.insert_resource(TuneBindings {
            resources: self.resources,
            components: self.components,
        });
        world.insert_resource(TuneApplied { generation: None });
    }
}

/// Commits queued edits, then copies live values when the generation is not the one last copied.
///
/// A world without [`SharedTune`] returns without doing anything. Call this from the game's fixed
/// update, once per tick, before the sim reads the resources.
pub fn apply_tunables(world: &mut World, tick: u64) {
    let Some(tune) = world
        .get_resource::<SharedTune>()
        .map(|shared| Arc::clone(&shared.0))
    else {
        return;
    };
    let (resources, components) = match world.get_resource::<TuneBindings>() {
        Some(bindings) => (bindings.resources.clone(), bindings.components.clone()),
        None => (Vec::new(), Vec::new()),
    };
    let mut guard = match tune.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.apply_pending(tick);
    let generation = guard.generation();
    let previous = world
        .get_resource::<TuneApplied>()
        .and_then(|applied| applied.generation);
    if previous == Some(generation) {
        return;
    }
    for apply in &resources {
        apply(&guard, world);
    }
    for apply in &components {
        apply(&guard, world);
    }
    if let Some(mut applied) = world.get_resource_mut::<TuneApplied>() {
        applied.generation = Some(generation);
    }
}

fn apply_resource<T: Resource<Mutability = Mutable> + Tunable>(set: &TuneSet, world: &mut World) {
    if let Some(mut item) = world.get_resource_mut::<T>() {
        item.apply(set);
    }
}

fn apply_component<T: Component<Mutability = Mutable> + Tunable>(set: &TuneSet, world: &mut World) {
    let entities: Vec<Entity> = {
        let mut query = QueryState::<Entity, With<T>>::new(world);
        query.iter(world).collect()
    };
    for entity in entities {
        if let Some(mut item) = world.get_mut::<T>(entity) {
            item.apply(set);
        }
    }
}

/// Inserts [`SharedTune`], empty [`TuneBindings`] and [`TuneApplied`] when they are missing.
///
/// An existing set is kept. [`TunePlugin::install`] replaces all three resources, so a second
/// pack would drop the game's set and the copies the first pack registered. Packs call this, then
/// [`bind_component`] or [`bind_resource`], to add one copy without that replacement.
pub fn ensure_shared(world: &mut World) {
    if world.get_resource::<SharedTune>().is_none() {
        world.insert_resource(SharedTune(Arc::new(Mutex::new(crate::TuneSet::new()))));
    }
    if world.get_resource::<TuneBindings>().is_none() {
        world.insert_resource(TuneBindings {
            resources: Vec::new(),
            components: Vec::new(),
        });
    }
    if world.get_resource::<TuneApplied>().is_none() {
        world.insert_resource(TuneApplied { generation: None });
    }
}

/// Registers a component copy. A second registration of the same `T` is ignored.
pub fn bind_component<T>(world: &mut World)
where
    T: Component<Mutability = Mutable> + Tunable,
{
    ensure_shared(world);
    let apply: TuneApplyFn = apply_component::<T>;
    let Some(mut bindings) = world.get_resource_mut::<TuneBindings>() else {
        return;
    };
    // Same monomorphized copy: the list stores the function, so pointer identity is the match.
    if bindings
        .components
        .iter()
        .any(|existing| std::ptr::fn_addr_eq(*existing, apply))
    {
        return;
    }
    bindings.components.push(apply);
}

/// Registers a resource copy. A second registration of the same `T` is ignored.
pub fn bind_resource<T>(world: &mut World)
where
    T: Resource<Mutability = Mutable> + Tunable,
{
    ensure_shared(world);
    let apply: TuneApplyFn = apply_resource::<T>;
    let Some(mut bindings) = world.get_resource_mut::<TuneBindings>() else {
        return;
    };
    if bindings
        .resources
        .iter()
        .any(|existing| std::ptr::fn_addr_eq(*existing, apply))
    {
        return;
    }
    bindings.resources.push(apply);
}

/// Records the current generation as already copied.
///
/// The first [`apply_tunables`] copies whenever [`TuneApplied`] is empty, including when the live
/// values are still the seeded defaults. Arming after the seed makes that first call a no-op until
/// a later commit changes the generation, so authored components keep their numbers until a dial moves.
pub fn arm_current(world: &mut World) {
    let Some(shared) = world.get_resource::<SharedTune>() else {
        return;
    };
    let tune = Arc::clone(&shared.0);
    let generation = match tune.lock() {
        Ok(guard) => guard.generation(),
        Err(poisoned) => poisoned.into_inner().generation(),
    };
    if let Some(mut applied) = world.get_resource_mut::<TuneApplied>()
        && applied.generation.is_none()
    {
        applied.generation = Some(generation);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use bevy_ecs::prelude::{Resource, World};
    use regia_macros::Tunable;

    use super::*;
    use crate::{Tunable, TuneSet, TuneSource, TuneValue};

    fn zero_clock() -> u64 {
        0
    }

    fn lock(tune: &Arc<Mutex<TuneSet>>) -> std::sync::MutexGuard<'_, TuneSet> {
        match tune.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    #[derive(Resource, Tunable)]
    #[tune(group = "GUN", prefix = "weapon.sidearm")]
    struct Gun {
        #[tune(label = "Bullet speed", min = 50.0, max = 1500.0, step = 10.0, unit = "m/s")]
        speed: f32,
    }

    #[test]
    fn a_resource_updates_when_the_generation_changes() {
        let tune = Arc::new(Mutex::new(TuneSet::with_live_edit(true)));
        {
            let mut set = lock(&tune);
            set.set_clock(zero_clock);
            match (Gun { speed: 100.0 }).seed(&mut set) {
                Ok(()) => {}
                Err(err) => panic!("{err}"),
            }
        }
        let mut world = World::new();
        world.insert_resource(Gun { speed: 100.0 });
        TunePlugin::new(Arc::clone(&tune))
            .resource::<Gun>()
            .install(&mut world);
        apply_tunables(&mut world, 0);
        assert_eq!(world.resource::<Gun>().speed.to_bits(), 100.0f32.to_bits());
        {
            let mut set = lock(&tune);
            match set.set("weapon.sidearm.speed", TuneValue::F32(400.0), TuneSource::Panel) {
                Ok(()) => {}
                Err(err) => panic!("{err}"),
            }
        }
        assert_eq!(world.resource::<Gun>().speed.to_bits(), 100.0f32.to_bits());
        apply_tunables(&mut world, 1);
        assert_eq!(world.resource::<Gun>().speed.to_bits(), 400.0f32.to_bits());
    }

    #[test]
    fn a_load_before_the_next_apply_is_copied() {
        let tune = Arc::new(Mutex::new(TuneSet::with_live_edit(true)));
        {
            let mut set = lock(&tune);
            set.set_clock(zero_clock);
            match (Gun { speed: 100.0 }).seed(&mut set) {
                Ok(()) => {}
                Err(err) => panic!("{err}"),
            }
        }
        let mut world = World::new();
        world.insert_resource(Gun { speed: 100.0 });
        TunePlugin::new(Arc::clone(&tune))
            .resource::<Gun>()
            .install(&mut world);
        apply_tunables(&mut world, 0);
        let file = "(\n    format: \"regia-tune\",\n    version: 1,\n    dials: [\n        (id: \"weapon.sidearm.speed\", value: 200),\n    ],\n    presets: [\n    ],\n)\n";
        {
            let mut set = lock(&tune);
            match set.load_shipped_str(file) {
                Ok(()) => {}
                Err(err) => panic!("{err}"),
            }
        }
        assert_eq!(world.resource::<Gun>().speed.to_bits(), 100.0f32.to_bits());
        apply_tunables(&mut world, 1);
        assert_eq!(world.resource::<Gun>().speed.to_bits(), 200.0f32.to_bits());
    }
}
