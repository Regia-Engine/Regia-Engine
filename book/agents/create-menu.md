# Create menu and viewport helpers

The editor's **Create** menu places one entity at the viewport's focus point (the orbit target),
selects it and pushes one undo step: **Shape ▸** a greybox primitive, or one of the placeable
actors **Player start**, **Trigger volume**, **Point light**, **Spot light**, **Directional light**,
**Camera**, **Reflection capture**, **Audio emitter**, **Rect light**, **Tube light**, **Decal**,
**Post-process volume**, **Spline**, **Nav link**, **Smart object**, **Water plane** and **Fog volume**. An agent does the same with `editor.create_entity`; both
paths call `regia_editor::shapes::create_kind`, so the menu and the method make the same entity.
Spec 19 § 2 and § 3, ADR-7468, ADR-7592, ADR-7741, ADR-12507.

## `editor.create_entity`

Params: `kind` (required), `translation` (`[x, y, z]`; default the focus point).

| `kind` | What it makes (named after the entry) |
|---|---|
| `player_start` | `regia_framework::player::PlayerStart`: the default spawn logic picks the first one. |
| `trigger_volume` | A sensor `regia_physics::Collider`: a 2 m box (`half_extents` 1) that raises collision events. |
| `point_light`, `spot_light` | The default `regia_render` light plus `LightLayers` (every layer, on the same undo step). A spot light is turned to point at the floor. The Inspector draws `mask` as the project's named render-layer grid. |
| `directional_light` | The default `regia_render` directional light. It has no layer mask. |
| `camera` | A default `regia_render::Camera`. |
| `reflection_capture` | A `regia_render::LocalCapture` with an id no other capture in the level uses (one past the largest, from 1) and a 4 m box (`half_extent` 2, the default 0.5 m blend margin); bake it with Tools ▸ Bake reflection captures ([Reflection captures](reflection-captures.md)). |
| `audio_emitter` | A default `regia_audio::AudioEmitter` (no sound yet: set `sound_name` or `cue_name` in the Inspector). |
| `rect_light`, `tube_light` | The default `regia_render::RectLight` / `TubeLight`; a rect light is turned to face the floor (it emits toward its local −Z), a tube light lies along its local X. |
| `decal` | A `regia_vfx::StaticDecal` naming the built-in `scorch` prefab (an empty name draws nothing); identity rotation projects it along world +Y onto the ground. |
| `post_process_volume` | A default `regia_render::PostVolume`: a 2 m box, priority 0, no overrides (add overrides in the Inspector). |
| `spline` | A `regia_scene::spline::Spline` of two points at local X −2 and +2 (an empty spline draws nothing and has no curve to edit); every other field is the default. |
| `nav_link` | A default `regia_nav::NavLinkAnchor`: lands 2 m ahead along local −Z, both ways, jump. Moving or turning the entity moves the link. |
| `smart_object` | A default `regia_ai::SmartObject` with no definition (name a `.smartobject.ron` in the Inspector; slots are child entities). |
| `water_plane` | A still `regia_terrain::water_body::WaterBody` plane, 10 x 10 m (`half_extent` 5), the default `WaterLook`, centered on the entity's translation. The shape is in world space: moving the entity afterwards does not move the water; edit the shape's `center` in the Inspector. |
| `fog_volume` | A default `regia_render::FogVolumeComponent`: a 4 m box (`half_extents` 2) of density 0.05 around the entity. The box follows the entity's translation and scale (axis-aligned: rotation is ignored); a sphere's radius takes the largest scale axis. |
| `river` | A water `regia_scene::spline::Spline` of three points 10 m apart along local X (4 m wide, 1.5 m deep, 1 m/s), and the river `WaterBody` the editor derives from it; the terrain under it is carved when the project allows terrain edits ([Water splines](water-splines.md)). |
| `lake` | A closed water spline of four points on a 10 m radius (2 m deep) and its outline `WaterBody`, its surface at the first point's height. |
| `ocean_edge` | A two-point water shoreline 20 m long and its one-sided sea `WaterBody` (water to the right of the point order, toward +Z by default; no carve). |
| `cuboid`, `sphere`, `capsule`, `cylinder`, `cone`, `conical_frustum`, `plane`, `torus`, `tetrahedron`, `ramp`, `prism` | The default primitive shape (Create ▸ Shape). |

Each new entity is named after its entry (`Audio emitter`, `Post-process volume`, ...), and the menu and the method
save the same level bytes (the new-entry rows of `shapes::tests`). `WaterBody` and `FogVolumeComponent` are reflected
scene components since scene format v16, so a saved level keeps both (ADR-12507).

Returns `{ entity, guid, kind, name, undo_depth }`. An unknown kind is refused with `data.reason`
`create_unknown_kind` (the message lists the kinds).

```json
{ "method": "editor.create_entity", "params": { "kind": "player_start", "translation": [0.0, 0.0, 4.0] } }
```

`translation` is the point where the entity draws, in the same space as a host root. When the active level is open beside the host at its one inline placement, the file stores the offset from that placement (ADR-10648). A later open of the level on its own, and the host's inline fill, put the entity back on that point.

`editor.actions { panel: "shell.create" }` lists the menu's actor entries (ids `create.<kind>`) with
`editor.create_entity` as their agent path. The Command Palette also exposes `create.water_plane`,
`create.fog_volume`, `create.river`, `create.lake` and `create.ocean_edge` (alongside the `create.<shape>`
commands), runnable through `editor.command { run }`.

Known limit: **Create prefab from selection** (the Outliner's row menu, [Create prefab](prefab-create.md)) gives the
members instance-derived guids. Component fields that hold an entity follow the members into the instance (ADR-8593),
but a reference *by guid* held in another file (a sequence binding that names a selected door, say) still names the
old guid after the prefab is made. Re-point such references by hand.

## Helpers in the viewport

With the **Icons** show flag (`editor.set_viewport { icons }`, on by default):

- A **player start** draws a flag icon and, on the floor, a 0.4 m circle at its feet with an arrow
  along its facing (local −Z flattened onto the floor), in lime (`overlays::ICON_PLAYER_START`). It
  keeps its proxy cube, so it can be picked in the viewport.
- A **trigger volume** (every sensor collider) draws its outline dashed in pink
  (`overlays::TRIGGER_VOLUME`). The **Colliders** overlay (`editor.set_viewport { colliders }`) draws
  sensors solid in its own color instead.

With the **Bounds** show flag (`editor.set_viewport { bounds }`, on by default) a selected
**reflection capture** draws its influence box in amber and its blend margin dashed in orange
([Reflection captures](reflection-captures.md)).

Game view hides them all, like every helper. `editor.capture_viewport` shows them in captures.

## Show ▸ Navigation

`editor.set_viewport { navigation: true }` (the **Show ▸ Navigation** toggle; off by default) draws
the baked navigation mesh (the world's `regia_nav::NavMesh`): every polygon's outline 5 cm above its
surface in blue (`overlays::NAVIGATION`) and every off-mesh link as an arrow in pink
(`overlays::NAVIGATION_LINK`), at most 50,000 segments. `editor.set_viewport` answers the flag as
`navigation`. With no baked mesh nothing draws.

Tests: `cargo test -p regia_editor --lib shapes overlays` (`create_entity_matches_every_menu_entry`,
`new_create_entries_save_the_same_bytes_by_menu_and_agent_and_load`, `every_actor_entry_is_a_registered_create_action`,
`trigger_volume_helper_is_the_sensor_outline_dashed`, `navigation_flag_draws_the_baked_floor`),
`cargo test -p regia_editor --test create_menu_helpers` and, on a Vulkan adapter (lavapipe),
`cargo test -p regia_editor --test create_helpers_capture` (`player_start_helper_shows_in_the_capture_and_not_in_the_control`,
`navigation_flag_changes_pixels_over_a_baked_floor`).

## Recently placed, favorites and quick create

The **Create** menu opens with two submenus (ADR-13268):

- **Recently placed**: the last 10 kinds and assets placed in the open project, newest first. Every placement adds
  to it: a Create entry, `editor.create_entity`, the command palette's `create.<kind>` rows, and a prefab, mesh or
  sound dropped from the Content panel. Choosing an entry places it again: a kind at the focus point, an asset
  along the editor camera's view ray, as a drop on the viewport's center would. The command palette ranks the
  Create rows of recently placed kinds first, newest first.
- **Favorites**: the kinds marked as favorites, in their order. Each row places its kind; ▲ and ▼ move it, ★ removes
  it; **Add favorite ▸** lists the Create kinds that are not favorites yet.

The Outliner's **Change kind ▸** menu (on a light, collider or camera row) lists its kinds as favorites first, then
the kinds changed to most recently (up to 8), then the rest. Each kind has a star that adds or removes it as a
favorite, and favorites have ▲ and ▼. Under the list, a description pane shows the hovered kind's description, read
from the doc comment of the component or variant that kind makes.

When the open level has no entity, the Outliner shows **Quick create** buttons: Directional light, Player start,
Plane, Cuboid, Point light and Camera, then the favorites that are Create kinds. Each button calls the same create as
the Create menu entry: one undo step, the new entity selected.

The lists live in `.regia/create_picks.ron` in the project folder. It is per-user view state, like the Outliner's
view file: not a content format, not on the undo stack, and a file that does not parse is left as it is (the
editor uses empty lists and does not overwrite it). With no project open the lists live for the session only.

### `editor.create_picks`

Params (at most one change per call; with none, the call only reads):

| Param | What it does |
|---|---|
| `favorite` (+ `on`, default `true`) | Adds a kind to the end of the favorites, or removes it with `on: false`. Any Create kind or Change kind kind. |
| `move` + `to` | Moves a favorite to index `to` of the favorites (an index past the end moves it to the end). |
| `place` | Places the recently placed entry at that index again (one undo step); it moves to the front of the list. |

Returns `{ placed, kind_changes, favorites, quick_create, changed, message? }`:

| Key | Value |
|---|---|
| `placed` | `[{ kind, label, description }]` or `[{ asset, label, description }]`, newest first. |
| `kind_changes` | `[{ kind, label, description }]`: the Change kind recents, newest first. |
| `favorites` | `[{ kind, label, description }]` in order. |
| `quick_create` | The kinds the empty Outliner offers. |
| `changed` | Whether the call changed a list or placed something. |
| `message` | With `place`: the status line. |

`description` is `null` for a kind or asset without one.

| `data.reason` | When |
|---|---|
| `create_picks_unknown_kind` | `favorite` names no Create or Change kind kind. |
| `create_picks_not_favorite` | `move` names a kind that is not a favorite. |
| `create_picks_favorites_full` | `favorite` would add a 25th favorite. |
| `create_picks_no_such_pick` | `place` is past the end of the recently placed list. |
| `create_picks_place_failed` | The create or drop failed (the message says why). |

A wrongly typed param, two changes in one call, or `move` without `to` is `invalid_params`.

```json
{ "method": "editor.create_picks", "params": { "favorite": "point_light" } }
```

```json
{ "method": "editor.create_picks", "params": { "place": 0 } }
```

Tests: `cargo test -p regia_editor --lib create_picks kind_picks` (`recently_placed_updates_on_placement_and_survives_a_restart`,
`favorites_reorder_and_persist`, `descriptions_come_from_the_kind_docs`, `change_kind_order_is_favorites_then_recents_then_the_rest`,
`palette_bonus_ranks_recently_placed_rows`, `agent_method_edits_favorites_and_places_again`),
`cargo test -p regia_editor --lib change_kind::tests::a_kind_change_is_a_recent_pick_kept_per_project`,
`cargo test -p regia_editor --lib command_palette::tests::recently_placed_create_rows_rank_first` and
`cargo test -p regia_editor --lib outliner::tests::empty_outliner_quick_create_spawns_through_create_kind_as_one_undo_step`.
