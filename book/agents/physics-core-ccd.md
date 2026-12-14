# Physics v2 core: continuous collision checks

The host-owned `regia_phys_core::World` exposes `continuous_hit_events`,
`continuous_sensor_hits`, `last_continuous_stats` and `had_time_of_impact`. This correction changes
those existing Rust observations. It adds no JSON-RPC method. The shipping
[`physics.time_of_impact`](physics-time-of-impact.md) method still queries the current facade;
it does not observe a separately constructed core World. Facade integration remains spec 142 § 9.

Events sort by ascending step fraction, then body and child ids. A compound shape id is its stored
child index; another shape uses zero. Convex children retain their translation and rotation.
Static mesh and height-field targets use front-facing triangle TOI with BVH/grid traversal.
Moving mesh and height-field shapes are skipped. A sensor never stops a body: the first eight real
strict crossings per moving child in candidate order fit the buffer, then the final solid fraction
filters them and the returned slice is sorted. This is not earliest-eight selection.

Run these host-side checks to observe the core contract:

```sh
cargo test -p regia_phys_core --test ccd_geometry
cargo test -p regia_phys_core --test ccd_acceptance
cargo test -p regia_phys_core --lib sensor_overflow_keeps_first_eight_real_strict_crossings
```

The geometry suite covers inverted body-id/time order, 500 m/s convex projectiles against triangle
meshes and height fields, compound child ids/transforms, unsupported moving triangle sources, pair
filters and pre-solve vetoes. The acceptance suite checks Strict/Fast equality, reversed fast-body
processing, snapshot resume and the existing locked goldens. The equal-mass head-on case keeps
the non-approach direction check, speed bounded by `contact_speed + 1e-4 m/s`, equal-and-opposite
momentum and final total kinetic energy at most 1% of initial energy.
