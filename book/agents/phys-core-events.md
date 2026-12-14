# Physics core sensors and events

`regia_phys_core::World` is owned by its host. Its sensor and event buffers can be inspected directly
from Rust; this base has no live protocol method for that world. The `physics.*` methods on the
[physics page](physics.md) query the separate facade world. They do not inspect a host-owned core world.

Create a sensor with `ShapeDef::sensor(geometry)` and enable `enable_sensor_events` on each visitor.
After `World::step`, `sensor_events().begin` and `.end` report transitions;
`sensor_overlaps(sensor_body)` returns current visitors. A sensor created around a visitor reports a
begin on the next step, including a zero-duration step. Sensors do not apply collision response.
Overlap is discrete at the end of the step, so fast visitors can pass through a thin sensor entirely.
Sleeping visitors retain their overlap. Disabling a sensor or visitor drops overlaps on the next step;
destroying a sensor queues ends immediately for delivery after the next step.

For solid contacts, opt in with `enable_contact_events` and `enable_hit_events`. Either shape may
request contact events; both must request sensor events. Hit events require a positive normal impulse
and a pre-solve approach speed above `WorldDef::hit_event_threshold` (default 1 m/s).
`set_hit_events_enabled` takes effect at the next step, including on cached contacts.
`body_events().moved` includes integrated dynamic and kinematic bodies and marks the step they fell
asleep. Static and already-sleeping bodies have no move event. Teleporting a support wakes its touching
sleeping bodies so their contact state can update.

Sensor arrays sort by `(sensor_shape_id, visitor_shape_id)`; solid contact arrays sort by the
canonical pair of shape ids; move arrays sort by body id. The hit normal points from the lower shape
id toward the higher shape id. Event slices describe the completed step. Read them before the next
step; end events caused by mutations between steps are delivered after that next step.

`BodyId` addresses a reusable slot. Save the shape id supplied in an event and call
`World::is_shape_alive(shape_id)` before reading its body. `is_body_alive` only checks slot occupancy;
a replacement body can have the same `BodyId`. Shape ids belong to the originating world.
For predetermined slot layouts, `World::create_body_with_id(BodyId::from_index(index), &definition)`
reserves an unoccupied slot and makes intervening gaps available for later allocation. Invalid or
occupied or retired indices return `BodyError::IdInUse`; normal `create_body` reuses freed slots. Only pass a
constructed slot id to body accessors after creation and a liveness check. Snapshots retain the pool's
allocation order. A slot is retired after its shape generation is exhausted, preventing an old shape
id from becoming valid again through counter wrap. Retired slots stay unavailable after restore.

Snapshots preserve current overlaps and pending ends, so restoring inside a volume does not emit a
duplicate begin. Completed event arrays are transient and are not restored.

`VolumeTracker` provides enter/inside/exit queries for analytic boxes, spheres and below-plane
volumes against host-supplied body samples without creating solver bodies. Its events and inside lists
sort by volume and body id, and its snapshot retains pending exits.

Run these checks from an agent shell on a build host:

```sh
cargo test -p regia_phys_core --test sensors_events -- --nocapture
cargo test -p regia_phys_core --test sensors_events_rv2 -- --nocapture
```

The first command covers all 21 acceptance cases, including snapshot continuity, ordering across
creation order and Strict/Fast parity. Its `PLATFORM LEGS: strict_golden_sensors_and_events_600_steps`
line reports the pinned word `0xb3c804eb282031de`. The second checks runtime hit switches, teleport
wake, sparse slot allocation, sleeping-set removal and generation checks after destroy/reuse/restore.
A nonzero test exit is a failed check. No protocol error codes or new methods are introduced here.
