# Physics v2: state container, hit history, correction smoothing and world digest

Four ECS-free pieces in `regia_phys_core` (re-exported under `regia_detsim`) that a rollback or
lockstep game builds its tick on (ADR-14330):

| Module | What it is | Saved? | In `StateHash`? |
|---|---|---|---|
| `container` | One versioned buffer per tick holding the solver world, the game's own bytes and any other `DetState` | It *is* the save | Each part hashes its own live value |
| `history` | `HitHistory`: past hit-volume poses for lag-compensated shots, with `record`, `window_for` and `raycast` | Only if the game writes it into its container | Only if the game folds it in |
| `smoothing` | `CorrectionSmoother`: hides a rollback correction by bleeding the visual error off | Never | Never |
| `digest` | `DigestHook`: a game-written FNV-1a word over the world in entity order, for a per-system desync vector | Never | Never |

There is no new protocol method: these are host-owned library types with no runtime host state. The
agent surfaces are the error codes below, the fuzz targets `phys_state_container`, `phys_state_container_trusted`, `phys_hit_history` and
`phys_hit_history_payload` (listed by
`fuzz.targets`, run by `fuzz.run`) and the tests named at the end.

## The container

<!-- ignore-reason: regia_phys_core is not a dependency of the book snippet crate; the container module doctest runs the same calls -->
```rust,ignore
use regia_phys_core::container::{Container, ContainerHeader, ContainerWriter, GameBuffer};
use regia_phys_core::state::DetReadLimits;

// Once, at startup: buffers the game keeps and reuses every tick.
let mut tick_bytes = Vec::new();
let mut game = GameBuffer::new(*b"match\0\0\0", 1);

// Every tick.
game.write(|w| { w.u32(score); w.f32(clock); })?;
let mut c = ContainerWriter::begin(&mut tick_bytes, ContainerHeader { game_version: SIM_VERSION, tick });
c.state(&world);       // the `phyworld` v4 layout, framed, not copied into a second format
c.game_buffer(&game);
c.state(&hit_history); // only when hit results feed back into the simulation
c.finish()?;

// Rollback.
let open = Container::open(&tick_bytes, DetReadLimits::DEFAULT)?;
open.expect_game_version(SIM_VERSION)?;
let world: World = open.require()?;
open.game_buffer_into(&mut game)?;
```

- **Layout.** `RGSC` magic, container version `1`, the game's sim version, zero flags, the tick and
  a section count; then per section an 8-byte tag, a `u32` layout version and a `u32` length; then
  an 8-byte checksum over everything before it. Little-endian; floats are raw IEEE bits inside each
  payload (the `DetState` codec). At most 256 sections, each tag once.
- **Transactional replacement.** `ContainerWriter::begin` stages after the previous save and commits
  only when `finish` succeeds. A failed or abandoned writer keeps the last complete container.
  `GameBuffer::write` also keeps its previous bytes on error. Successful saves retain room for a
  second copy, so equally sized warm writes keep their pointer and capacity (ADR-14422).
  `Container::game_buffer_into` reuses its destination capacity.
- **Errors, never panics** (`DetStateError::code`): `bad_tag` (not a container), `bad_version`
  (another container version, or a section saved by another `STATE_VERSION`), `bad_hash` (damaged
  bytes), `truncated`, `length_limit` (more than 256 sections or over `max_bytes`),
  `trailing_bytes`, `bad_value` (non-zero flags, a duplicate tag, a missing required section).
  The writer reports the same codes from `finish`. `Container::open_trusted` skips only the checksum.
  The registered format hashes are `phys-state-container` v1 and `phys-hit-history` v1 (the latter
  is a `state::snapshot` frame around a history). They have no earlier version to migrate; snapshots
  belong to one simulation build and unknown versions are refused. After `require::<World>`, call
  `World::set_mode` with the host's local mode before stepping; execution mode is not saved.
- **Hashing.** The game's state hash folds each live value: `World::hash_into` (canonical floats),
  `GameBuffer::hash_into` (tag, version, bytes) and, when the game keeps it in its state,
  `HitHistory::hash_into`. The container bytes are a transport, not a hash input.

## Hit history

`HitHistory::new(HitHistorySettings { capacity_ticks, max_entities, max_parts_per_entity })` keeps the
last `capacity_ticks` frames. Each tick the game calls `record(tick, &[HitSample { id, pose, parts }])`
with the entities and the hit volumes it wants rewound (`HitVolume::Sphere`, `Capsule` along local Y,
`Box`; each `HitPart` has a local offset and a game `tag`). Recording a tick at or before the newest
one drops it and every later frame first, so a rollback that re-simulates ticks 100..112 rewrites
exactly those frames.

`window_for(HitTime { tick, frac })` returns the poses at that time: `frac == 0` reads the tick's frame;
otherwise positions blend linearly and rotations by short-arc normalized lerp toward the next frame.
`raycast(time, ray, filter)` returns the nearest `HitResult { id, part, tag, distance, point, normal, bits }`;
equal distances go to the lower id, then the lower part. `bits` is 0 until `set_hit_bits(tick, &[(id, word)])`
writes a game-defined `u32` for entities already on that tick (unknown ids are ignored; a missing tick is
`missing_tick`). `raycast_bits` and `HitWindow::hit_bits` pass the word from the nearer tick (a fraction above
one half uses the later frame when the entity is in it; a tie, and an entity missing from the later frame, keep
the earlier word). `raycast` still filters by id and returns the same word on the hit. The words are 4 bytes per
recorded entry (`hit_bits_bytes`), server memory only: they are not written by `DetState` and not mixed into
`StateHash`. A loaded history reads them as 0.

| Error code | When |
|---|---|
| `bad_settings` | A setting is outside its range (capacity 2..=65536, entities 1..=1<<20, parts 1..=256) |
| `empty` | Nothing recorded |
| `bad_time` | A public `HitTime` has a fraction outside `[0, 1)` or a non-finite fraction |
| `too_old` / `in_future` | The time is before the oldest or after the newest frame |
| `missing_tick` | A gap in the recorded ticks |
| `duplicate_id` / `too_many` / `invalid_sample` | A bad `record` call; the history is left unchanged |

`HitPart::is_valid` checks sizes and transforms before recording. Coordinates and sizes must have
magnitude at most `1e9` meters; rotation squared length must differ from one by at most `1e-3`.
This bounds query arithmetic below overflow. `HitRay::new` normalizes any sufficiently long finite
direction, including one whose unscaled squared length overflows; its origin uses the same coordinate
bound. Queries return no hit for invalid rays constructed through public fields.

`regia_net::lagcomp::phys_history` converts the lag-compensation types: `hit_time(NetTickFrac)`,
`view_hit_time(f64)` (a `NetViewTick::tick`), `hit_time_at(NetTick)`, `hit_volume(HitShapeKind)`,
`hit_part(&HitShape, tag)` (root-attached shapes only), `hit_ray(&Ray, max_distance)`,
`scene_pose(&Transform)`, `entity_id(NetId)` and `net_id(u64)`.

## Correction smoothing

`CorrectionSmoother` is presentation only: it never reads or writes the simulation, so the state
hash is the same with it on or off. After a rollback the game calls
`correct(id, shown, corrected)` for each entity whose drawn pose changed; `advance(dt)` each frame;
`display(id, sim_pose)` when drawing.

| Setting (default) | Meaning |
|---|---|
| `snap_distance` (0.75 m) | A larger position error snaps instead of blending |
| `blend_seconds` (0.150 s) | How long a smoothed error takes to bleed off (linearly) |
| `snap_rotation_dot` (0.707) | A rotation error past about 90° snaps |
| `snap_budget` (30) per `budget_seconds` (60 s) | More snaps than this in the window sets `stats().over_budget`: a prediction bug, not a network condition |

`stats()` reports `active`, `total_smoothed`, `total_snaps`, `snaps_in_window` and `over_budget`.

## World digest

`DigestHook<C>` holds at most one game-registered writer (`register(|id, ctx, w| ...)`).
`DigestHook::<World>::digest_world(&world)` returns `None` (and does no work) when none is
registered; otherwise it walks body indices in ascending order, feeds each id (u64 by default, `DigestIds::U32` or `Omit` by setting) and lets the writer feed the fields
the game cares about through `DigestWriter` (`u32`, `f32`, `vec3`, `quat`, `transform`, ...). Floats
go in as canonical bits (`-0.0` as `0.0`, one NaN) unless the settings choose raw bits. The result is
plain 64-bit FNV-1a, so it drops into a `regia_detsim::hash::Systems` slot and rides the
`SystemRing` like any other system word. Regia keeps no field list and pins no golden on it.
`unordered_ids` and `id_too_wide` are its error codes (for `DigestHook::digest` over a game's own ids).

## Proof

- `cargo test -p regia_phys_core --test state_container`: round trip, fork-and-step bit identity for
  120 ticks, rollback replay, smoothing on and off giving the same hashes, hit queries after a
  container round trip, digest beside the state hash.
- `cargo test -p regia_phys_core --lib container:: history:: smoothing:: digest::`: layout pin, every
  flipped bit and every truncation refused, the 12-tick rollback with a hit query at each tick, the
  0.75 m snap edge and the 30-a-minute budget, FNV-1a vectors.
- `cargo test -p regia_detsim --test world_digest_systems`; `cargo test -p regia_net --lib phys_history`.
- `cargo test -p regia_agent --test fuzz_targets`: the fuzz target `phys_state_container`.
- Budgets: `cargo test --release -p regia_phys_core --test bench_state_container -- --ignored --nocapture --test-threads 1`
  (numbers in `docs/perf-log.md`).
