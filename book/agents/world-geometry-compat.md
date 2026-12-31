# World geometry, Stage A: tunnel layouts, meshes and the floor query

`regia_world_geom` is the GPU-free, ECS-free crate a lockstep sim links for its world geometry: the floor
under a body, the ceiling over it, the push out of a wall and the rock between two points (spec 121,
ADR-8019). It has two stages. **Stage A** (this page, ADR-8050) is `regia_world_geom::compat`:
compatibility queries with fixed arithmetic order for existing lockstep checksums.
**Stage B** (the native core: cooked integer-millimetre triangles, the lattice
ground, blockers and ground edits) is available behind the `stage_b` feature; see
[Native world geometry queries](world-geometry-queries.md) (spec 121 § 12).

## What Stage A gives a host

| Module | Items | Use |
|---|---|---|
| `compat::layout` | `TunnelLayout`, `Passage`, `PassageKind`, `Opening`, `Junction`, `CrawlwayVolume`, `SampledLayout`, `MouthHole`; `TunnelLayout::sample`, `mesh`, `export_json`, `bake_check`; `SampledLayout::mesh`, `triangles`, `mouth_holes` | Describe passages as splines (x, floor y, z in metres), sample them every 5 m, and mesh floors, walls, ceilings, lips and mouths |
| `compat::mesh` | `TunnelCollisionMesh` (`new`, `welded`, `with_layer`, `support_floors`, `floors_at`, `sample_floor_at`, `ceiling_above`, `segment_blocker`, `is_portal_at`, ...), `MeshLayers`, `clamp_altitude_under_ceiling`, `separate_disc_from_walls`, `separate_disc_from_walls_band`, `TunnelNavOverlay` | The triangle mesh with its 16 m XZ index and its support floors (trim left out, welded to the ground); the ceiling clamp; the disc wall push; the deck-aware nav overlay |
| `compat::surface` | `column`, `Column` (`spans`, `span_at`, `highest_mesh_span`), `Span`, `surface_under`, `ceiling_over`, `BODY_REACH_M`, `MAX_SPANS`, `WELD_M`, `TRIM_M`, `TRIM_WIDTH_M` | The one "what is under me, what is over me" query: the free spans of a column, bottom up, and the span a point is in |
| `compat::ground` | `query_ground`, `sample_floor_with_tunnels`, `SampleFloorTunnels`, `GroundSupport`, `STEP_BOUND_MM`, `step_ok`, `HoleMask` | The query as one call (`column(..).span_at(y)`), and the floor a placed body gets: a tunnel floor with room for the hull, else the heightfield |
| `compat::state` | `TunnelsState<N = ()>` (`support`, `body_support`, `move_floor`, `place_floor`, `nearest_floor`, `confine`, `confine_passage`, `underground`, `below_ground_at`, `rock_between`, `rock_hidden`, `rock_hidden_lit`, `separate_from_walls`, `clamp_altitude`, `next_waypoint`, `depth_at`, the camera's `camera_floor`, `mesh_spans`, `camera_clip`), `TunnelNavBake`, `NoNavBake`, `sample_place_floor`, `nav_floor_y`, `floor_with_skylight_prop`, `hull_fits_passage`, `passage_hold_xz`, `validate_hull_size`, `HullSizeErrorKind` | The sim's tunnel arm: the flag, every body's floor and lid, the walls that confine it, the passage-mouth hold for a hull too wide for the passage, the rock between two points, the nav overlay; the host's navmesh plugs in through `TunnelNavBake` |
| `compat::hover_ground` | `sample_move_floor`, `ground_hover_hull`, `ground_hover_hull_held`, `PassageHold`, `ground_tilt_under`, `ground_tilt_at`, `ground_tilt`, `HoverGroundBody`, `GroundDelta`, `NoGroundDelta`, `TiltParams`, `LEDGE_M`, `HULL_WALL_M` | The hover-hull ground rules (wall rule, ledge rule, ground tilt), one implementation for host and client, and the same step with the passage-mouth hold; the host's body, crater book and tilt tuning come in through the three seams |
| `compat::sense` | `hear_range_m`, `satellite_shows`, `can_salvage`, `InsideStructure`, `may_build_inside`, `UNDERGROUND_HEAR_MULT` | Who hears, sees and takes what underground |
| `compat::sampler`, `compat::terrain_patch` | `HeightGrid`, `TerrainSampler` (`shaft_at`), `FloorSample`, `FloorSurface`, `TerrainPatch` | The heightfield the query reads (5 m cells, `i / n` index: the Stage A convention) |
| `compat::pack` | `parse_tunnels`, `load_tunnels_file`, `load_tunnels`, `TunnelsFile`, `tunnel_mouth_issues`, `MouthCheckMap`, `baked_holes` | The baked tunnel file (`partner-tunnels/1`), the runtime loader and the mouth checks |

## The T3 rules in plain words

- **One column per XZ.** The terrain and every mesh layer go into one list of free spans, bottom up. A span is
  a floor and the lowest lid over it (none under the sky). A mesh floor with no lid under the ground cuts the
  ground (an open cut: the trench floor is the ground there). Ground that lies inside a lidded span is carved
  space: it is lifted onto the lid, and a skylight shaft patch leaves no ground in that column at all.
- **`span_at(y)`.** A point is in the span with the highest floor at or under it. A point above that span's lid
  is in rock, and the nearer face wins: the lid (ties go to the lower span) or the next floor up. With no floor
  under it, the lowest floor over it answers, so the host's wall and ledge rules see a rising floor.
- **The waist reach.** A body asks at its waist, `BODY_REACH_M` (0.9 m) over its origin
  (`TunnelsState::body_support`, `move_floor`). A floor that rises over the waist in one tick is a wall. A shell or
  a camera asks at its own height (`TunnelsState::support`).
- **Ground wins a tie.** Two floors at one height are one surface; of a mesh floor and the ground at the same
  height, the ground stands (a welded lip and the terrain are one surface).
- **The lid gap.** A lid counts as over a floor only when it is more than 0.05 m above it.
- **Built once at load.** A narrow floor strip (under 2 m across) lying within 0.5 m of another floor is trim (a
  threshold sill) and carries nothing; a floor vertex up to 0.15 m proud of the ground is welded onto it
  (`TunnelCollisionMesh::welded`). The drawn triangles are not changed.
- **No history.** The answer is a pure function of the point: no last floor, no sticky surface, no step band.
- **Craters only on the ground.** `sample_move_floor` adds the host's `GroundDelta` on a heightfield floor and
  never on a mesh floor.

Removed at T3 (each with an Upgrade line in the release notes): `sample_floor_ext`,
`TerrainSampler::skylight_height_at`, `SUPPORT_RISE_M`, `PORTAL_HYSTERESIS_M`, `DECK_SNAP_M`, the
`SampleFloorTunnels::previous` field, the `sticky` argument of `sample_floor_with_tunnels` and every
`previous` / `prev_floor` argument.

## Arming a map's tunnels

A host keeps its own layout registry. `load_tunnels` uses the baked file under
`<root>/assets_regia/maps/<map>/tunnels.json` when it is present, parses and a terrain is given, and the
host's spline layout otherwise. Both paths build the same mesh bit for bit when the file is the current
export:

```rust
use regia_nav_det::navmesh::{MeshAgent, PolyKind};
use regia_nav_det::tunnel_bake::{NavTunnelsState, TunnelNavMeshBake};
use regia_world_geom::compat::layout::{LAYOUT_VERSION, SAMPLE_STEP_M, Passage, PassageKind, TunnelLayout};
use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};

fn main() {
let terrain = TerrainSampler::new(HeightGrid::square(4, vec![0; 16]).expect("grid"), 64.0)
    .with_zero_counts(0);
let layout = TunnelLayout {
    map_id: "sample".into(), version: LAYOUT_VERSION, sample_step_m: SAMPLE_STEP_M,
    passages: vec![Passage {
        id: "corridor".into(), kind: PassageKind::Tube, width_m: 8.0, ceiling_m: 4.0,
        points: vec![[-8.0, -8.0, 0.0], [8.0, -8.0, 0.0]],
    }],
    openings: vec![], junctions: vec![], crawlways: vec![],
};
let tunnels =
    NavTunnelsState::for_layout_with_nav(layout, Some(&terrain), &TunnelNavMeshBake::default());
let navmesh = tunnels.navmesh.as_deref().expect("a terrain gives a navmesh");
assert!(navmesh.has_tunnels());
// A hull route: the hover agent, a tunnel metre at 75 % of a ground metre.
let hull = MeshAgent::hover(2.5);
if let Some(plan) = navmesh.find_path_scaled([-6.0, -8.0, 0.0], [6.0, -8.0, 0.0], &hull, 75) {
    let underground = plan.polys.iter().any(|p| navmesh.poly_kind(*p) == Some(PolyKind::Tunnel));
    println!("{} waypoints, underground {underground}", plan.waypoints.len());
}
}
```

A file that is truncated, carries `NaN` or `Infinity`, names another format or lacks its sampled block is
logged (`tracing`) and ignored, and the spline layout arms the map instead. So is a file that would make the mesher
misbehave (ADR-8166, review rev-b L6): a number that is not finite or is over `MAX_TUNNEL_NUMBER` (1e6) in
magnitude (a JSON number past the `f32` range narrows to an infinity), a position more than
`MAX_TUNNEL_HALF_EXTENT_M` (8192 m) from the map origin on any axis, a width or height outside
`0..=MAX_PASSAGE_SIZE_M` (256 m), a side normal that is not a unit vector, a `covered`, `wall_left` or
`wall_right` list whose length is not the passage's segment count, or counts over `MAX_TUNNEL_SAMPLES`,
`MAX_TUNNEL_CONTROL_POINTS`, `MAX_TUNNEL_ITEMS` and `MAX_TUNNEL_TRIANGLES`. Before these bounds one far
coordinate made the collision mesh ask for exabytes and abort the process.

## Tunnel navigation: arming `TunnelsState<NavMesh>`

`TunnelsState<N>` carries a navmesh beside the collision mesh. The world-geometry crate never bakes it: a
host passes a `TunnelNavBake` to the `*_with_nav` constructors (`for_layout_with_nav`, `from_layout_with_nav`,
`from_baked_with_nav`), and the plain constructors leave `navmesh` at `None` (`TunnelsState<()>`, the form a
headless server without the nav crate links). The crate edge is one way: `regia_nav` depends on
`regia_world_geom`, never the reverse.

`regia_nav::det::tunnel_bake::TunnelNavMeshBake` is that bake for the deterministic navmesh
(`regia_nav::det::navmesh::NavMesh`; spec 121 § 4.2, ADR-8215). From the sampled layout it makes one corridor
per passage (tube, gallery and ramp: the sample floor points, half the width, the ceiling), and from the
terrain a ground raster (`navmesh_ground`): one cell per terrain sample at the base height, walkable where the
central-difference slope is at or under `hover_cliff` (default 0.78, the grid's hover class). The baked mouth
patches are not read: the mesh walks the ramp corridors through the open cut, so the ground the ramp tops link
to stays flat. With no terrain there is no navmesh. `NavTunnelsState` names the armed type:

Use the independently authored layout and terrain in the example above. No fixture registry is
required to arm it with `TunnelNavMeshBake`.

The bake is a pure function of the sampled layout and terrain. Arming a host's baked layout and
its authored splines must produce the same navmesh bytes and `bake_id`. To avoid baking at match
load time (KI-WD-028, ADR-16508), cook `<root>/assets_regia/maps/<map_id>/tunnels.detnav`
(`TUNNEL_NAVMESH_FILE`, `tunnel_navmesh_path`) with `TunnelNavMeshBake::cook_to_dir` (or
`cook_bytes`), and arm `NavTunnelsState` with `CookedTunnelNavBake::from_dir(root, map_id, fallback)`
(or `from_bytes`): it verifies the `.detnav` bytes against `TunnelNavMeshBake::expected_bake_id`
without running `NavMesh::bake`. A missing, invalid or drifted file bakes at load time (default) or
gives no navmesh in strict mode (`with_fallback(false)`). `CookedTunnelNavBake::resolve` also says
whether the cooked file was used, and `TunnelNavMeshBake::load_cooked_verified` returns the reason
for a refusal as `CookedTunnelNavError::{NoTerrain, InvalidBytes, BakeIdMismatch}`. The same
module implements the grid's `GridGround` for `TerrainSampler`, so a host builds the deterministic grid and the
tunnel layer (`regia_nav::det::layer::TunnelLayer::build`) from the terrain it arms the tunnels with; see
[Deterministic navigation grid](det-grid.md) and [Deterministic navigation mesh](det-navmesh.md). The tunnel
plans of both (64 `plan_layered`, 64 navmesh plans for hulls and pilots on the tunnel test world) are pinned by
the golden `crates/regia_nav/goldens/tunnel_plans.detgold`.

## Determinism

Runtime calls use `f32` `+ - * /` in a fixed order. The queries call
`regia_detsim::math` (libm 0.2.16) for `sqrt` and for the trig of the mouth-hole test, and
`regia_detsim::float::{det_min, det_max, det_clamp}` for every float `min`, `max` and `clamp`.
The crate is on the `cargo xtask det-scan` lockstep closure (see
[Lockstep math and the determinism scan](lockstep-math.md)) with the full lockstep `clippy.toml`, and no module
waives it. Zero `det-scan` pins remain: `tunnel_mouth_issues` counts duplicate IDs in a `BTreeMap`
and emits `unique_id` issues in deterministic ascending `object_id` order (KI-WD-028, ADR-16566).

`regia_world_geom::QUERY_BITS_VERSION` (now `2`: the T3 query, ADR-8167) names the bits of the mesher, the hole list and the queries. A
lockstep handshake sends it beside the map's content so a peer on an older Regia patch is refused rather than
desyncing; any change that moves a query bit bumps it (spec 121 § 14 rule 2).

Hosts maintain cross-architecture hashes for their own layouts, terrain, mesh and nav overlays,
mouth-hole lists and query tables. The public engine supplies no private map or reference-vector corpus.

The compatibility `atan2` sites canonicalize signed-zero inputs to `+0` and return a canonical NaN.
Ground tilt and mouth-hole yaw apply those steps around `regia_detsim::math::atan2_libm` (the bare
libm `atan2f`). They do not call `regia_detsim::math::atan2`: since
`MATH_BITS_VERSION` 1 that is the correctly rounded `atan2` (ADR-8876), which differs from `atan2f` by one ulp on some
inputs, and the compatibility queries preserve their existing bits.

## Host layouts

Hosts construct `TunnelLayout` values from their own content. The public engine does not ship a
map registry or private fixture corpus. Use a small independently authored layout when testing an importer.

## The on-foot grid (`compat::onfoot`)

A walker does not use the hull's disc. `compat::onfoot` supplies deterministic on-foot collision:

- **The grid.** A sparse XZ grid of 0.75 m cells (`CELL_M`), keyed in a `BTreeMap` so every peer visits cells in
  the same order. A cell holds an optional walkable top and up to four disjoint vertical wall spans
  (`MAX_WALL_SPANS`), sorted, joined when they overlap or leave a gap of 0.10 m or less (`SPAN_JOIN_M`). Keeping
  spans apart is what lets a walker cross a tube seam whose hidden slab end sits under the floor and whose roof
  facet is 13 m overhead. A cell blocks a walker only when one of its spans stands in the body band (above one
  step, below the head; a lip under 0.30 m thick and no higher than a step plus 0.35 m is stepped over).
- **The span cap is watched.** A fifth disjoint span merges the closest pair (the walls stay closed).
  `PilotCell::add_wall` returns `true` and `PilotGrid::span_cap_hits` counts it (also
  across `merge_grid`), and the loader logs the total. A high count means a lining is ribbed finer than the cap.
  `PilotGrid::wall_span_cap` is that cap for `stamp_wall` (default `MAX_WALL_SPANS`). `add_wall_capped` and
  `stamp_wall_capped` take an explicit cap, clamped to `1..=MAX_WALL_SPANS`. Shipping stamps leave the default.
  The field is not behind `stage_b`. A test may set it to 1 before stamping (see Compatibility checks).
- **Stamping.** `stamp_triangle` keeps upward faces (normal y >= 0.55) as floors and steep faces (|normal y| < 0.45,
  at least 5 cm tall) as walls; a canyon-sized floor triangle (over 96 m) is the heightfield and is skipped.
- **The T3 rule: 0.30 m.** On a map with mesh layers, a drawn floor within 0.30 m (`FLOOR_MATCH_M`) of the sim
  floor nearest it (the heightfield or any tunnel floor at that XZ) is dropped, so a walker stands on the one
  surface the sim answers there instead of a 0.75 m staircase of the drawn lining floor.
- **Doors.** A mesh named like a door leaf (`door`, `socket`, `moving`) is not stamped; its slab carves a mouth
  through the wall spans (merged with a nested inner panel), and the jambs stay.
- **Moving.** `slide_move` samples the step every 0.2 m and bisects to the first blocked point, then pushes out of
  a piece the walker started inside. `resolve_feet` slides, then stands the feet on the tunnel floor, a grid top
  or a box top within one step up or 0.55 m down. `pilot_floor_y` is the floor a walker stands on: the grid deck,
  the skylight rubble prop (`compat::state::floor_with_skylight_prop`), the host's building floors and its box
  tops within one step.
- **A hull's box.** `push_out_of_hull_box(feet_xz, center, yaw, half, radius)` stops a walker capsule off a
  large hull's box in the hull's own frame (`half[0]` across, `half[1]` nose to tail), a whole stand-off
  `radius + PILOT_SKIN_M` off the nearest face or corner. A disc around a hull much longer than wide would hold
  the walker far out past its flanks. See [Passage-mouth hold and hull-box push-out](#passage-mouth-hold-and-hull-box-push-out).

The game data is the host's (spec 121 § 4.2):

| Seam | What the host gives |
|---|---|
| `OnFootParams` | capsule radius, walker height, door width, building rim radius; all supplied by the host |
| `OnFootSolids` | `pilot_solids()` (the world and building grids), its standing buildings (art key, centre, yaw), its loose boxes (a `force_block` box is never a floor), its fixed stage boxes, and its rock push |
| `building_key(stem, variant)` | the art key; a host with a second art set per stem passes `variant: true` |
| `door_local(socket, params)` | the host's door socket for the art, or `None` for the notch on the building rim |
| `mesh::GltfGridSource` | the glTF text and buffer ranges of each set piece and building (`GltfFile` from disk, `GltfMemory` from memory); load time only, no query reads a file |
| `mesh::load(params, set_pieces, buildings, terrain, tunnels)` | the host lists the set-piece sources (`gltfs_in` and `usable_gltf` help with its directory walk) and its `(key, source)` buildings |

Every float `min`, `max` and `clamp` goes through `regia_detsim::float::det_*` and every `sqrt`, `sin` and `cos`
through `regia_detsim::math`. Hosts pin the stamped grid, `resolve_feet`, `slide_move` and `pilot_floor_y`
against their own independently authored walk inputs.

## Passage-mouth hold and hull-box push-out

Two rules a host opts into (ADR-14255, ADR-14351). Both take the hull's size from the host: the engine has no
default for it (the tests use a widest passage of 22 m and hull radii of 3.9, 25.5 and 33 m as fixture values).

**The hold.** A hover hull wider than the widest passage of the host's maps must not enter a tunnel. Confined
like a hull that fits, its disc was clamped to 6 m and its centre pushed into the rock.

| Item | What it does |
|---|---|
| `compat::state::hull_fits_passage(radius, passage_max_m)` | `true` when the hull's diameter (`radius * 2.0`) is no wider than the passage. |
| `compat::state::passage_hold_xz(radius, passage_max_m, on_passage_floor, pos_xz, last_xz)` | `None` when the hull fits or stands on open ground. Otherwise `Some` of the position to hold: the last plan position, or the current one on a first tick (`last_xz: None`), so the hull is never dragged further in. |
| `TunnelsState::confine_passage(terrain, pos, floor_y, radius, passage_max_m)` | `TunnelsState::confine` with a passage size: `None` for a hull that does not fit (unconfined; the caller holds it with `passage_hold_xz`), otherwise exactly what `confine` returns. |
| `compat::hover_ground::ground_hover_hull_held(entity, last_pos, terrain, tunnels, ruins, tilt, hold)` | The ground step with the hold. With `hold: Some(PassageHold { radius_m, passage_max_m })`, between the wall rule and the ledge rule, a hull that does not fit and stands over a tunnel floor goes back to `last_pos` in plan, loses its horizontal speed and is grounded on the floor there. `hold: None` runs the plain step. Bodies on foot and a world with the tunnels off are never held. |

**The input contract.** A size that is not a usable length is treated as a hull too wide for every passage,
so it is never dragged into a tunnel, and a hull box that is not usable never pushes a walker.

| Rule | Broken | `HullSizeErrorKind::code()` |
|---|---|---|
| The radius, the widest passage, and for the box every centre component, the yaw and both half extents are finite | a NaN or an infinity | `not_finite` |
| The hull radius is positive | zero or negative | `radius_not_positive` |
| A half extent, or the widest passage, is non-negative (a passage of width 0 admits no hull) | negative | `negative_size` |

In the tick functions the contract is a clamp: `hull_fits_passage` is `false`, `passage_hold_xz` holds,
`confine_passage` returns `None`, and `push_out_of_hull_box` returns the feet as they are (a non-finite
component of the feet is replaced by the hull centre's, then by zero). `push_out_of_hull_box` also returns the
feet when its arithmetic leaves the `f32` range, so its result is always finite. To name the broken rule a host
calls `compat::state::validate_hull_size(radius, passage_max_m)` or
`compat::onfoot::validate_hull_box(center, yaw, half, radius)` when a hull's size or shape is loaded, never
per tick: `Ok(())`, or the first kind broken in the order of the table above. The contract stands on the new
entry points only: `confine` and `ground_hover_hull` read their arguments as they always did.

**The push-out at any distance.** The push is the offset from the box's closest point, taken to the whole
stand-off however small the offset is: a capsule 2^-22 m off a unit box's face (radius 0.5) ends at 1.54 m from
the box's centre line, past the face widened by the radius (1.5 m). An offset of exactly zero, or one whose
squared length underflows to zero, leaves through the nearest face (`+X` or `+Z` on a centre line), as feet
inside the box do. Feet already clear of the box come back unchanged.

**The old routes run their own code.** `confine` is the body it had before the passage fit and `confine_passage`
is one fit test in front of that call; `ground_hover_hull` is the body it had before the hold and
`ground_hover_hull_held` is that body with the hold block inserted. Neither old route holds an `Option` of the
new rules, so its output cannot move: `stage_a_bit_table_is_pinned_on_every_arch` pins it. A test reads the two
source files and fails when an old route names a new rule, or when the held step minus its hold block is not
the old step.

For nonzero subnormal squared offsets, the hull-box helper first scales the offset by its
largest absolute component before measuring its length (ADR-14466). This preserves a full
stand-off without moving capsules that are already clear. A squared offset that rounds to zero
still uses the nearest-face fallback. The exact f32 operation order is documented on
`push_out_of_hull_box`.

Checks (`cargo test -p regia_world_geom --test passage_hold`):

- `passage_sizes_outside_the_contract_never_fit`, `validate_hull_size_names_the_first_broken_rule_in_order`,
  `validate_hull_box_names_the_first_broken_rule_in_order`: the contract and its codes.
- `push_out_of_hull_box_takes_a_capsule_a_hair_off_a_face_to_the_whole_stand_off`,
  `push_out_of_hull_box_clears_face_corner_and_unmeasurable_points`,
  `push_out_of_hull_box_clears_the_faces_and_corners_of_a_turned_hull`: the exact inputs above, every face,
  corners, turned hulls and an offset too small to measure.
- `push_out_of_hull_box_clears_nonzero_subnormal_squared_offsets`: signed face clearance,
  unchanged tiny capsules already clear, and radial corner pushes.
- `function_body_stops_at_the_methods_closing_brace`: the source test isolates each method.
- `push_out_of_hull_box_leaves_every_capsule_clear_of_the_box`: 100 000 seeded capsules against an `f64`
  clearance oracle that shares no code with the push.
- `push_out_of_hull_box_is_finite_for_every_bit_pattern`,
  `push_out_of_hull_box_refuses_invalid_inputs_and_never_makes_a_nan`: no NaN or infinity comes out.
- `the_old_routes_run_their_own_code`, `a_hull_that_fits_takes_the_unheld_step_bit_for_bit`,
  `ground_hover_hull_without_a_hold_is_unchanged`, `confine_keeps_its_radius_clamp`.
- `passage_hold_stops_a_too_wide_hull_at_the_mouth`, `confine_passage_leaves_a_too_wide_hull_unconfined_and_confines_one_that_fits`,
  and the seeded comparisons against reference copies of the arithmetic (100 000 inputs each).

## Compatibility checks

Test both the authored layout and its serialized import on the same host terrain. Compare cooked
bytes, query results and per-tick state hashes using fixed inputs. Keep historical test inputs
unchanged when evolving the loader. Game content and its checks remain in the host repository.

## Agent protocol

The compatibility layer holds no engine or ECS state and has no stateful runtime RPC. Native geometry
commands are described in [Native world geometry queries](world-geometry-queries.md). An agent checks
the compatibility library and its deterministic closure with:

```text
cargo test -p regia_world_geom
cargo xtask det-scan --json
```

## Errors

`parse_tunnels` returns a `String` naming the field (`tunnels.json format ...`, `tunnels.json missing
sampled`, `non-finite number (NaN)`, `truncated JSON`, `tunnels.json sampled.passages[0].samples[3].p: ... m is
outside the map`, `tunnels.json sampled.passages[0].covered has 9 entries for 10 segments`). `tunnel_mouth_issues` returns `MapIssue` rows with
the check names `tunnel_mouth`, `inside_map`, `on_heightfield` and `unique_id`.

`validate_hull_size` and `validate_hull_box` return `HullSizeErrorKind`; no agent method returns it. Its
`code()` is `not_finite` (a NaN or infinite radius, widest passage, box centre component, yaw or half extent),
`radius_not_positive` (a zero or negative hull radius) or `negative_size` (a negative half extent or widest
passage).
