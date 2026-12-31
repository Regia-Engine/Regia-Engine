# 147 — Volumetric flight navigation (sparse voxel octree)

Status: proposed (ADR-17305). Plan item: `docs/versions.md` Order group 5, W6-NAV ("voxel navigation for flying
agents"). Crates: `regia_nav_det` (`flight`), `regia_nav` (`flight`, `det_view::DetFlightView`), `regia_agent`
(`nav_flight`).

Public sources (all re-implemented in original Rust, cited in `docs/provenance.md`): Brewer (*Game AI Pro 3*, Ch. 21,
2017) for Morton/sparse voxel octree 3D flight navigation with 4×4×4 bitmask leaves and 6-direction neighbor links;
Akenine-Möller (*JGT* 2001) for conservative 3D triangle-AABB separating-axis overlap; Nash, Koenig & Tovey (AAAI-10)
for Lazy Theta* any-angle 3D search; Amanatides & Woo (Eurographics '87) for 3D DDA voxel traversal; van den Berg et
al. (ISRR 2011) for 3D ORCA reciprocal collision avoidance.

## 1. Purpose

Ground navmeshes represent walkable 2.5D surfaces. Flying agents (drones, birds, aerial craft) need full 3D volumetric
navigation across caverns, overhangs, vertical shafts, skyscrapers, skybridges, and open sky, with smooth any-angle
trajectories, altitude/no-fly rules, 3D local collision avoidance for hundreds of simultaneous flyers, and clean
take-off/landing hand-offs onto the existing ground navmesh.

## 2. Volumetric representation (`regia_nav_det::flight`)

- **Same collision input as navmesh**: accepts `&[[Vec3; 3]]` (quantized to integer millimeters via
  `regia_nav_det::layers::mm` for the deterministic core) and builds at load without introducing a cooked disk format
  (ADR-17305).
- **Tiled sparse voxel octree (SVO)**:
  - Cubic tiles of edge length `tile_voxels ∈ {8, 16, 32, 64}` fine voxels at `voxel_size_mm ∈ 100..=10_000`.
  - Fine leaf level (`size_log2 == 2`) stores a 4×4×4 occupancy bitmask in a single `u64` (`1` = occupied, `0` = free).
  - Top-down triangle filtering culls triangles against each octant's radius-inflated AABB; empty sky tiles collapse
    to a single root `NodeKind::Free` node with zero leaf bricks.
  - Bottom-up collapse merges uniform all-free or all-occupied 8-child groups back into one node.
- **Conservative per-agent radius inflation**: exact `i128` separating-axis triangle-AABB overlap against each voxel
  expanded by `agent_radius_mm`. Any point inside a free voxel is mathematically guaranteed at distance `>= agent_radius`
  from every triangle.
- **Solid interiors**: detect closed edge-connected collision surfaces before binning triangles.
  Test their interiors independently by exact integer ray parity. Open or non-manifold surfaces
  retain triangle overlap only. For a standalone tile or a region rebuild, supply complete shells
  for solids intersecting the updated area, including shapes with no face inside the tile.
- **6-direction neighbor links**: every octree node precomputes `[-X, +X, -Y, +Y, -Z, +Z]` `NodeLink { tile, node }`
  pointers to equal-size or coarser nodes across octree levels and across tile borders.
- **Incremental rebuild and streaming**:
  - `rebuild_tile` / `rebuild_region` re-voxelizes only tiles overlapping a dirty world box expanded by
    `agent_radius_mm` and relinks only the rebuilt tiles and their up-to-6 face-adjacent neighbor tiles.
  - `FlightTileCache::load_cell` / `unload_cell` mirrors `NavTileCache` / `NavStreamPlugin` cell ownership.
    Loading a loaded cell again replaces its tile list and unloads tiles that no cell names any more. A refused load
    changes nothing.
- **Bounded memory**: `FlightBuildParams::max_memory_bytes` (default 64 MiB) is checked before committing any build
  or incremental tile rebuild, returning `FlightBuildError::MemoryBudgetExceeded` if exceeded; live usage is reported
  via `memory_bytes()`.

## 3. Query (`regia_nav_det::flight::query`, `regia_nav::flight`)

- **Any-angle 3D Lazy Theta\*** with integer-millimeter Euclidean distances (`u128::isqrt`), canonical `(f, h,
  (gx, gy, gz, size_log2))` tie-breaking, and shared face-portal fallback across coarse-to-fine node transitions so
  giant open-sky nodes connect losslessly into narrow cavern entrances.
  For costs that penalize tight spaces, rank the open list by `g + h + floor(h/5)` with an
  extra `min(h, tile_size_mm * min_permille)` below a four-voxel brick (ADR-17345). Uniform
  cost uses `g + h`. The weighted order favors progress through open nodes and can return a
  longer route. Reported costs still use exact segment traversal.
  A node whose optimistic straight line is blocked is set aside. When the open list runs dry the search
  offers those nodes to their neighbors once more before it answers `NoPath`.
- **Start/goal snapping**: expanding Chebyshev-shell voxel search up to `snap_radius_mm` finds the nearest free,
  constraint-valid voxel with deterministic `(dist_sq, (gx, gy, gz))` tie-breaking. Prefer the voxel
  center for clearance. If the center is outside the radius or excluded by a constraint, try the
  closest millimeter point in the voxel. Reject a suspended search if its octree changes.
- **Constraints**:
  - Altitude band (`min_altitude_mm`, `max_altitude_mm` ceiling).
  - Dynamic `NoFlyVolume::{Box, Cylinder, Sphere}` inflated by `agent_radius_mm`.
  - Coarse `Free` nodes straddling an altitude limit or no-fly surface are virtually subdivided on demand during search
    without mutating the octree.
- **Node-size cost**: `FlightCostParams::size_cost_permille` weights travel cost by octree node size (default `1400`
  permille for tight 1³ voxels down to `1000` permille for 32³–64³ open sky), making open sky cheaper while keeping
  the Euclidean heuristic `dist_mm * min_permille` strictly admissible.
- **Exact supercover hierarchical 3D DDA and clearance-preserving smoothing**:
  - Jumps coarse `Free` nodes in one step and checks every tied corner voxel on diagonal exits.
  - Cost-preserving 3D string pulling plus bounded corner smoothing accept replacements only when exact supercover
    3D DDA passes, guaranteeing zero clipping of occupied voxels at the agent radius.
- **Time slicing**:
  - `FlightPathJob::step(&octree, budget_expansions)` resumes identically to one-shot `find_path` bit for bit.
  - `FlightQueryQueue::tick(&cache, total_budget, slice_per_job)` schedules 200+ concurrent flyers round-robin with
    pooled `FlightScratch` buffers under a strict per-frame expansion budget.

## 4. Steering, 3D ORCA, and navmesh hand-off (`regia_nav::flight`)

- **3D ORCA (`orca3d`)**: full 3D reciprocal half-space velocity-obstacle solver (`linear_program_1d` / `2d` / `3d` +
  `linear_program_4d` least-violating infeasible fallback) with static altitude and 6-axis octree voxel wall planes.
- **Flying crowd (`FlightCrowd`)**: flat zero-allocation 3D spatial hash grid (`SpatialGrid3d`), deterministic id-order
  stepping, profiling spans (`nav_flight_crowd_step`, `nav_flight_query_queue_tick`), and zero steady-state per-frame
  heap allocations.
- **Surface ↔ volume hand-off (`handoff`, `FlightCrowd`)**:
  - `FlightHandoffLink` and `generate_flight_handoffs` bridge walkable `NavMesh` polygons to clear hover points in
    `FlightTileCache`.
  - `FlightCrowd::takeoff_from_crowd`, `request_landing`, and `step_with_ground` (and `FlightNavPlugin` in
    `FixedUpdate` ordered after `NavCrowdStep`) transition agents cleanly between `NavCrowd` and `FlightCrowd`.
  - A flyer the ground crowd cannot take (it is full, or the navmesh is missing) keeps `Landing` on the surface and is
    offered again every step. `FlightCrowd::step` without a ground crowd ends a landing as `Landed` with no ground agent.
  - The way between the surface and its hover point must be clear: `takeoff_from_crowd` and `request_landing` return
    `HandoffFailed` otherwise, and a flyer whose way closes later holds its position until it is clear again. Occupied
    voxels that reach the surface without a gap are the ground itself and do not block.

## 5. Determinism and lockstep view

- `regia_nav_det::flight` sits inside the lockstep closure (`det-scan` + `crates/regia_nav_det/clippy.toml`): pure
  integer voxel/millimeter arithmetic, zero `HashMap` iteration, fixed canonical iteration order, `FLIGHT_NAV_BITS_VERSION = 2` (ADR-17345).
- `FlightTileCache::build_parallel` produces bit-identical `content_digest()` and `FlightPath::digest()` across
  `1..N` worker threads and across `x86_64` and `aarch64`.
- `regia_nav::det_view::DetFlightView` exposes a read-only published `FlightOctree` resource mirroring `DetFlowView`.

## 6. Format decision

Build at load from collision geometry rather than cooking a binary SVO file to disk (ADR-17305). No new format family
or migrator is added; lockstep handshakes verify `FLIGHT_NAV_BITS_VERSION` and `FlightOctree::content_digest()`.

## 7. Agent protocol

- `nav.flight_build` — full or incremental region build (`triangles` / `boxes`, `region`, `threads`, `publish_det`).
- `nav.flight_path` — any-angle 3D path query with altitude band, `no_fly`, `budget_per_step`, and `det` view mode.
- `nav.flight_status` — octree metrics, memory usage, revision, digest, crowd, queue, and `DetFlightView` summary.
- Guide page: `book/agents/navigation-flight.md`.
