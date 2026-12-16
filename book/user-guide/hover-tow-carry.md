# Hover tow and carry

A hover hull can grapple another hover hull and hold it at a fixed offset, and it can carry cargo
that is not itself a collider. The grapple runs on the lockstep hover seam after each seam tick.
The towed hull keeps its own collision with the world. Cargo follows the carrier and stays where
it was when you release it, or when the carrier is marked dead.

This is a sibling of the hover seam, not a change to the seam's saved version. A seam with no tow
book hashes the same as before.

## Grapple

Build the seam, then a tow book, then attach. The mass limit is the heaviest target the tug will
take. A target of equal mass is allowed. A heavier target is refused and the link is not stored.

```rust,wrap
# use regia_detsim::hover::host::{FleetHull, HoverBody, HoverHullGeometry, HoverHullShape, HoverSeam};
# use regia_detsim::hover::HoverParams;
# use regia_phys_core::det_math::Mode;
# use regia_phys_core::seam::{SeamParams, StandIn};
# use regia_phys_core::world::WorldDef;
# let hull = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.5);
# let geometry = HoverHullGeometry::from_boxes(&[("body", [0.0, 0.0, 0.0], [1.5, 0.4, 2.0])])?;
# let tug_shape = HoverHullShape {
#     geometry: geometry.clone(),
#     mass_kg: 1800.0,
#     stand_in: StandIn::Kinematic,
# };
# let target_shape = HoverHullShape {
#     geometry,
#     mass_kg: 900.0,
#     stand_in: StandIn::Kinematic,
# };
# let world = WorldDef {
#     mode: Mode::Strict,
#     gravity: Vec3::ZERO,
#     enable_sleep: false,
#     ..WorldDef::default()
# };
# let mut seam = HoverSeam::new(vec![(hull, tug_shape), (hull, target_shape)], world, SeamParams::default())?;
# seam.push_hull(HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL), 0)?;
# seam.push_hull(HoverBody::at_rest([0.0, 0.0, -12.0], 0.0, &HoverParams::DEFAULT_HULL), 1)?;
# let tug_slot = 0u32;
# let target_slot = 1u32;
use regia_detsim::hover::host::HoverTowCarry;
use regia_phys_core::hover::GrappleParams;
use regia_phys_core::linalg::Vec3;

let mut book = HoverTowCarry::new();
book.attach_tow(
    &seam,
    GrappleParams::rigid(Vec3::new(0.0, 0.0, -8.0), 5_000.0),
    tug_slot,
    target_slot,
)?;
```

Each tick: `seam.step_all(...)`, then `book.apply(&mut seam, &floor)`. The offset is in the tug's
local frame. With `tug_drives` (the `rigid` default) only the target is pulled, and its velocity
matches the tug at the grappled point. Set `tug_drives` to false when both hulls should share the
correction by inverse mass.

`break_distance_m` of `0` leaves the distance break off. A positive limit breaks the link only
when the anchor error is strictly longer than that limit.

`detach_tow(tug, target)` drops the link and leaves both hulls on the pose and velocity the last
apply wrote.

## Cargo

```rust,wrap
# use regia_detsim::hover::host::{FleetHull, HoverBody, HoverHullShape, HoverSeam, HoverTowCarry};
# use regia_detsim::hover::HoverParams;
# use regia_phys_core::det_math::Mode;
# use regia_phys_core::linalg::Vec3;
# use regia_phys_core::seam::SeamParams;
# use regia_phys_core::world::WorldDef;
# let hull = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.5);
# let shape = HoverHullShape::from_fleet_hull(&hull, &regia_detsim::hover::host::HullCollider::DEFAULT);
# let world = WorldDef {
#     mode: Mode::Strict,
#     gravity: Vec3::ZERO,
#     enable_sleep: false,
#     ..WorldDef::default()
# };
# let mut seam = HoverSeam::new(vec![(hull, shape)], world, SeamParams::default())?;
# seam.push_hull(
#     HoverBody::at_rest([0.0, 0.0, 0.0], 0.0, &HoverParams::DEFAULT_HULL),
#     0,
# )?;
# let mut book = HoverTowCarry::new();
# let carrier_slot = 0u32;
let id = book.attach_carry(&seam, carrier_slot, Vec3::new(0.0, 0.25, -3.0), 0.2)?;
# let _ = id;
```

While the row is attached, `apply` writes its world pose from the carrier. `detach_carry(id)` and
`kill_hull(carrier_slot)` stop that follow and keep the last pose and velocity. Cargo does not
collide.

## What you get back

`inspect` returns the links, cargo rows (including released ones), dead flags, and the events
since the last `clear_events`. Event kinds are attach, detach, and break. Break reasons are the
mass gate, a distance limit, a dead carrier, and a dead target.

The agent probes are `detsim.hover_tow_attach`, `detsim.hover_tow_detach`, and
`detsim.hover_tow_state`. Parameters, error codes, and examples are on
[Hover tow and carry](../agents/hover-tow-carry.md).
