// SPDX-License-Identifier: MPL-2.0
//! Pickups and inventories (spec 143 § 4.2).
//!
//! A [`KitInventory`] entity whose position (inflated by its [`crate::KitHitbox`]) is inside an
//! available [`KitPickup`]'s shape collects it: the inventory gains `amount` of `item`, the
//! collector gets `picked_up` (`event/other` = the pickup, `event/amount` = the count) and the
//! pickup gets `collected` (`event/other` = the collector). When several inventories reach a
//! pickup in the same step, the one with the lowest entity bits collects it. The pickup is then
//! unavailable; it comes back after `respawn_s` seconds when that is above zero, and stays taken
//! otherwise. Item counts are mirrored into the collector's blackboard as `items/<item>`
//! (condition `Compare("entity/items/<item>")`).

use std::collections::BTreeMap;

use regia_ecs::prelude::*;
use regia_scene::Transform;

use crate::KitHitbox;
use crate::shape::KitShape;

/// A collectible item (module docs).
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct KitPickup {
    /// The item name the inventory counts.
    pub item: String,
    /// How many of the item one pickup gives.
    pub amount: i64,
    /// Seconds until a taken pickup is available again (0: never).
    pub respawn_s: f32,
    /// The volume a collector must enter.
    pub shape: KitShape,
    /// Whether it can be collected now (written by the kit).
    pub available: bool,
    /// Seconds until it is available again (written by the kit).
    pub respawn_left: f32,
}

impl Default for KitPickup {
    fn default() -> Self {
        Self {
            item: "coin".to_string(),
            amount: 1,
            respawn_s: 0.0,
            shape: KitShape::Sphere { radius: 0.75 },
            available: true,
            respawn_left: 0.0,
        }
    }
}

impl KitPickup {
    /// A pickup giving `amount` of `item`.
    #[must_use]
    pub fn new(item: impl Into<String>, amount: i64) -> Self {
        Self {
            item: item.into(),
            amount,
            ..Self::default()
        }
    }
}

/// Item counts by name (module docs).
#[derive(Component, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct KitInventory {
    /// Item name to count; a count never goes below zero.
    pub items: BTreeMap<String, i64>,
}

impl KitInventory {
    /// How many of `item` the inventory holds.
    #[must_use]
    pub fn count(&self, item: &str) -> i64 {
        self.items.get(item).copied().unwrap_or(0)
    }
}

/// Reused buffers of [`kit_pickups`].
#[derive(Default)]
pub(crate) struct PickupScratch {
    pickups: Vec<Entity>,
    collectors: Vec<(Entity, regia_core::math::Vec3, f32)>,
    taken: Vec<(Entity, Entity)>,
}

/// Step system: respawns taken pickups and hands available ones to the inventories that reach them.
pub(crate) fn kit_pickups(
    world: &mut World,
    pickups: &mut QueryState<Entity, (With<KitPickup>, With<Transform>)>,
    collectors: &mut QueryState<(Entity, &Transform, Option<&KitHitbox>), With<KitInventory>>,
    mut work: Local<PickupScratch>,
) {
    let _span = tracing::trace_span!("kit.pickups").entered();
    if crate::game_flow::paused(world) {
        return;
    }
    let dt = crate::fixed_dt(world);
    let work = &mut *work;
    work.pickups.clear();
    work.pickups.extend(pickups.iter(world));
    work.pickups.sort_unstable_by_key(|e| e.to_bits());
    work.collectors.clear();
    work.collectors.extend(
        collectors
            .iter(world)
            .map(|(e, t, hb)| (e, t.translation, hb.map_or(0.0, |h| h.shape.bounding_radius()))),
    );
    work.collectors.sort_unstable_by_key(|c| c.0.to_bits());
    work.taken.clear();
    for &pickup in &work.pickups {
        let Some(mut p) = world.get_mut::<KitPickup>(pickup) else {
            continue;
        };
        if !p.available {
            if p.respawn_s > 0.0 {
                p.respawn_left -= dt;
                if p.respawn_left <= 0.0 {
                    p.respawn_left = 0.0;
                    p.available = true;
                }
            }
            continue;
        }
        let shape = p.shape;
        let Some(t) = world.get::<Transform>(pickup) else {
            continue;
        };
        let collector = work
            .collectors
            .iter()
            .find(|&&(c, pos, reach)| c != pickup && shape.contains(t.translation, t.rotation, pos, reach))
            .map(|c| c.0);
        if let Some(collector) = collector {
            work.taken.push((pickup, collector));
        }
    }
    for &(pickup, collector) in &work.taken {
        crate::api::collect(world, pickup, collector);
    }
}
