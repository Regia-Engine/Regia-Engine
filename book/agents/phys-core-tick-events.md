# Physics core tick event stream

`regia_phys_core::event::TickEvents` is one list per tick of every contact event the physics core
and the lockstep disc pass report: begin touch, end touch, hit, sensor begin, sensor end, joint
threshold and controller contact. The host owns the pipelines and the stream; there is no live
protocol method for it. An agent checks it through the headless tests below or through the host's
own logs (`EventKind::name` gives each kind a stable name).

## Building a tick's stream

<!-- ignore-reason: needs a host's stepped World, contact scratch, volume tracker and disc scene; crates/regia_phys_core/tests/contact_events.rs and crates/regia_detsim/tests/contact_events.rs run these calls -->
```rust,ignore
events.begin_tick(tick);
events.push_world(&world, shape_entity);                    // solver world, after World::step
events.push_collide(scratch.records(), &mut touch, &params); // hookable contact step
events.push_volumes(tracker.events(), unpack_entity);        // trigger volumes
regia_detsim::contact::push_rams(&mut events, &rams, &bodies, map); // disc rams
events.dispatch(&mut hook);                                   // sorted, then one call per event
```

## Order

Events sort by `(kind, lower entity id, higher entity id, feature id, source)`, then by the
record's float bits, then by `(record.a, record.b)`, so a sensor event and its sensor/visitor mirror
also keep a fixed order. The order depends only on which events were pushed: the same at every worker count,
for any push order, and in Strict and Fast. Contact kinds name the lower id as `record.a` and point
`record.normal` from `a` to `b`; sensor kinds keep the sensor in `record.a`.

## Closing speed and impulse

`record.closing_speed` is the normal approach speed before the solve of the step the event belongs
to. The solver world samples it from the step-start velocities, and only for pairs where either
shape has `enable_hit_events`; other solver-world pairs report 0. The hookable step uses
`max((v_a - v_b)·n_ab, 0)` from the velocities when it began; disc rams use the speed before the disc
impulse. `record.normal_impulse` is the step's total normal impulse for the pair. A 2 m drop reports
`sqrt(2 g h)` within 2 %, while the body's velocity after the solve is near zero: read the event, not
the velocity, for landing damage.

## Frames: several steps per frame

Every `TickEvent` carries `step`: the tick it belongs to (for the solver world's own list, the
world's `step_count` after the step, so the first step is 1). The stream's hash does not fold it; it
folds the tick once.

A host that runs several steps per rendered frame turns on the world's frame list with
`World::set_frame_events(Some(map))` (`map` is the `EntityMap` that `push_world` takes). Each
`World::step` then appends that step's sorted events, so `World::frame_events()` is in step order and,
within a step, in the order above. Nothing is merged: a pair that begins, ends and begins again during
one frame appears three times, each with its own `step`. The host reads the list once per frame and
calls `World::clear_frame_events()`; the list keeps its capacity, so a warm frame allocates nothing.
The list is local output like the stream: it is not saved or hashed, a restore keeps the setting and
empties the list, and `set_frame_events(None)` turns it off and clears it.

<!-- ignore-reason: needs a populated solver World; crates/regia_phys_core/tests/frame_event_order.rs runs these calls -->
```rust,ignore
world.set_frame_events(Some(shape_entity));
for _ in 0..steps_this_frame {
    world.step(dt);
}
for event in world.frame_events() {
    gameplay.on_contact(event.step, event.kind, &event.record);
}
world.clear_frame_events();
```

## Save and restore

The stream is output and is not saved. Save the solver world (it keeps the end events queued between
steps; its readable buffers come back empty), each `TouchTracker` (`DetState`) and each
`VolumeTracker`. Restoring all of them from one tick gives the same streams afterwards.

## Checks

```sh
cargo test -p regia_phys_core --test contact_events -- --nocapture
cargo test -p regia_phys_core --lib event::stream
cargo test -p regia_phys_core --test frame_event_order -- --nocapture
cargo test -p regia_detsim --test contact_events
```

`strict_and_fast_give_the_same_stream` prints a `PLATFORM LEGS: contact_events_pile_stream_300` line
that platform runs compare.
`pile_frame_events_strict_pin` prints `PLATFORM LEGS: frame_event_order_pile_600`: the hash of a
600-step pile's frame list (kind, step, ids, point and normal bits), the same in Strict and Fast.
