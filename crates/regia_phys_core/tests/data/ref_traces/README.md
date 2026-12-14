# Box3D reference traces

Bit-exact state traces recorded from the Box3D C library (MIT, Copyright (c) 2025 Erin Catto),
upstream commit `c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3`, float build (no
`BOX3D_DOUBLE_PRECISION`). `tests/ref_trace.rs` reads them and compares the port step by step.
The traces are oracle data: they are never edited and the comparisons are never loosened. A
scene that disagrees is ignored with its first differing field and reported.

The driver that wrote them (C source, build and run scripts, every compiler flag) lives outside
this repository; see "Provenance" below.

## Sets

| Directory | Upstream build | Port configuration |
|---|---|---|
| `set1_overflow/` | `src/constraint_graph.c` line 24 changed to `#define B3_FORCE_OVERFLOW 1`: every contact goes through the scalar overflow solver | `WorldDef::force_overflow = true` |
| `set2_default/` | unmodified upstream (graph colouring, wide SIMD contact solver) | default `WorldDef` |

## Recording conditions

- `b3DefaultWorldDef()` with `workerCount = 1`; `b3World_Step(world, 1.0f / 60.0f, 4)`.
- FTZ/DAZ set before the first step (x86_64 MXCSR `|= 0x8040`; aarch64 FPCR.FZ, bit 24).
- Every file is identical, word for word, across all of these builds (`cmp`):
  - x86_64 gcc 14.2: scalar (`BOX3D_DISABLE_SIMD`), SSE2 at SIMD width 4, SSE2 at width 8 (AVX2);
  - aarch64 NDK r27 clang 18 (static, run under qemu-aarch64 10.0): scalar and NEON;
  - each of the above with FTZ/DAZ off.
- Flags: `-O3 -DNDEBUG -std=gnu17 -ffp-contract=off -DBOX3D_VALIDATE` (upstream CMake, Release).

## Trace file format (`<scene>.bin`)

All words are little-endian 32-bit; floats are stored as their IEEE-754 bit patterns.

Header, 16 bytes:

| Word | Meaning |
|---|---|
| 0 | magic: `0x31525452` ("RTR1", full records) or `0x31425452` ("RTB1", contact records omitted) |
| 1 | format version, 1 |
| 2 | number of live bodies after scene creation |
| 3 | number of step records that follow |

Step records are written before the first step (step 0), after steps 1 to 10, after every 10th
step, and after the step on which a scene's completion check returns true. Each record:

1. `step`, `bodyCount`, `contactCount`.
2. `bodyCount` bodies, in body-array (creation) order, skipping free slots, 14 words each:
   body index, position x y z, rotation v.x v.y v.z s, linear velocity x y z,
   angular velocity x y z.
3. Unless the magic is "RTB1": `contactCount` contacts in upstream contact-array order,
   skipping free slots. Each: contact id, shape id A, shape id B, contact flags,
   manifold count, then per manifold: point count, normal x y z, then per point:
   anchor A x y z, anchor B x y z, separation, normal impulse.

Contact flags are upstream's `b3ContactFlags` (`src/contact.h`); bit 0 is `b3_contactTouchingFlag`.

## Scenes

Common: static ground (where present) and all shapes use density 1000, friction 0.6, otherwise
`b3DefaultShapeDef()`; dynamic bodies use `b3DefaultBodyDef()` with `type = b3_dynamicBody`,
identity rotation, zero velocity. Body 0 is the static ground. Each body has one shape, so a
shape id equals its body index. Float expressions are evaluated in f32 with no contraction, in
the order written.

- `spheres` (a): static body at the origin with a sphere of radius 5 centred on it. Then for
  `i = 0..10`: a dynamic body at `(-2 + 0.45*i, 6 + 1.2*i, 0.3*(i % 3) - 0.3)` with a sphere
  of radius 0.5 centred on it. 600 steps.
- `stack` (b): static body at `(0, -1, 0)` with a box hull of half extents `(20, 1, 20)`
  (`b3MakeBoxHull`). Then for `i = 0..20`: dynamic body at `(0, 0.5 + 1*i, 0)` with a box hull
  of half extents `(0.5, 0.5, 0.5)`. 600 steps.
- `pyramid` (c): the same ground. `h = 0.5`, `shift = 1*h`, base count 10; for `i = 0..10`,
  `y = (2*i + 1)*shift`; for `j = i..10`, `x = (i + 1)*shift + 2*(j - i)*shift - h*10`; a
  dynamic body at `(x, y, 0)` with a box hull of half extents `(h, h, h)`. 55 boxes, 600 steps.
- `pile` (d): the same ground. For `i = 0..100`: dynamic body at
  `(1.5*(i % 5) - 3, 2 + 1.5*(i / 20), 1.5*((i / 5) % 4) - 2.25)` (integer division) with,
  by `i % 3`: 0 a sphere of radius 0.5 at the body origin; 1 a capsule from `(-0.4, 0, 0)` to
  `(0.4, 0, 0)` with radius 0.3; 2 a box hull of half extents `(0.4, 0.4, 0.4)`. 600 steps.
- (e) upstream's `shared/` scenes, built by upstream's own functions and stepped with
  upstream's own loop and completion check (step limit in brackets):
  `ragdoll` = `CreateFallingRagdolls` (500), `wavepile` = `CreateWavePile` (500),
  `queryspawn` = `CreateQuerySpawn` (1000), `meshdrop` = `CreateMeshDrop(world, origin)` (400),
  `hinges` = `CreateFallingHinges` (1000). `meshdrop` is "RTB1": its triangle manifolds put the
  full trace over 2 MB.

Completion results (`sleepStep` and `hash` as upstream's determinism tests compute them):

| Scene | Set 1 (overflow) | Set 2 (default) | Upstream float pin |
|---|---|---|---|
| ragdoll | 433 / 0x171D5735 | 306 / 0xACFD7F3B | 306 / 0xACFD7F3B |
| wavepile | 315 / 0x01FF434B | 300 / 0x3155DA54 | 300 / 0x3155DA54 |
| queryspawn | 242 / 0xAE535573, hits 59, query hash 0xE3271F3D | 242 / 0xF3AD9BA6, hits 59, query hash 0xE3271F3D | 242 / 0xF3AD9BA6 |
| meshdrop | 215 / 0x53DAA476 | 221 / 0xD1421FCF | 221 / 0xD1421FCF |
| hinges | 371 / 0x21A136A0 | 248 / 0xF4CAB37C | 248 / 0xF4CAB37C |

## Math and hash dumps (`math/`)

- `atan2.bin`: header `0x32415452` ("RTA2"), version 1, sample count 10000, words per sample 3;
  then per sample `y`, `x`, `b3Atan2(y, x)`.
- `cossin.bin`: header `0x53435452` ("RTCS"), version 1, 10000, 3; then per sample `angle`,
  `b3ComputeCosSin(angle).cosine`, `.sine`.
- `ragdoll_hash.bin` (set 2) and `ragdoll_hash_overflow.bin` (set 1): header `0x48535452`
  ("RTSH"), version 1, transform count 96, hash; then 96 transforms of 7 words
  (position x y z, rotation v.x v.y v.z s) in the order `UpdateFallingRagdolls` hashes them
  at its sleep step. The hash is `b3Hash` chained from `B3_HASH_INIT` (5381) over each 28-byte
  `b3WorldTransform`.

The math dumps are identical in both sets and with FTZ/DAZ off.

## Provenance

The driver is a C program kept outside this repository with its build and run scripts and a
build record. It links upstream's static `box3d` and `shared` libraries, built by upstream's own
CMake, and reads the body and contact arrays through upstream's internal headers. Box3D is MIT
licensed; the traces are generated data, not upstream source.
