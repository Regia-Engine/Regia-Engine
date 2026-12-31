# Capsule occlusion

A character standing in probe light or under an overcast sky should darken the ground and walls
around it. The probe GI does not see characters, the screen-space AO only sees what is on screen
and near, and the contact shadows only cover the sun, so without help a character looks pasted on.
Capsule occlusion closes that gap (ADR-11270).

Each character carries a small set of **body capsules**
(`regia_scene::character_capsules::CharacterCapsules`): 13 for a humanoid, posed from its skeleton
every frame by `regia_animation::capsule_rig::CapsuleRig` (pelvis, torso, head, upper arms,
forearms, thighs, shins, feet). The forward passes multiply the indirect light at every pixel near
a character (sky ambient, image light, probe GI, the baked volume, the reflections through the
specular occlusion, and a lightmap receiver's baked diffuse) by the share of the cosine-weighted
hemisphere the capsules leave open. Several capsules combine as a product. Where the screen-space
AO also runs, the pixel takes the **minimum** of the two, not the product: both see the same body,
and a product would darken it twice. The sun is untouched (the cascades and contact shadows cover
it).

The diffuse term applies capsule visibility after the material multi-bounce AO fit: a body
proxy carries geometry, so the receiver albedo cannot supply its bounce light. The result
takes the minimum with the screen-AO estimate after that fit. Lightmap receivers apply
capsule visibility once to their baked diffuse.

It runs on every tier, the Mobile lite forward path included
(`RenderProfile::capsule_occlusion`, on in every preset). A frame without characters is
byte-identical to a frame without the feature. The exception is the trimmed forward shader that
Adreno GPUs get (`FORWARD_TRIM`, ADR-10754): it has no capsule occlusion, so that shader stays
small enough to link on Adreno 643 (ADR-12291). There the visibility is 1, as in a frame without
characters.

## Giving a character capsules

```rust,wrap
# use regia::prelude::*;
# use regia_animation::Skeleton;
use regia_animation::capsule_rig::CapsuleRig;
# let mut commands: Commands = todo!();
# let skeleton: Skeleton = todo!();
# let rig_entity: Entity = todo!();

// On the rig entity (the one with SkinnedMesh / JointGlobals):
if let Some(rig) = CapsuleRig::humanoid(&skeleton) {
    commands.entity(rig_entity).insert(rig);
}
```

`pose_character_capsules` then writes `CharacterCapsules` after transform propagation each frame.
A host that poses its own bodies (ragdolls, physics characters) can write `CharacterCapsules`
itself instead. The foliage contact work reads the same component.

## Toggle, tune, inspect

```json
{"method": "render.capsule_occlusion"}
```

returns `{ enabled, preset, characters_in_world, capsules_in_world, max_characters, max_capsules,
draw_capsules, pass, pass_ms, renderer }`:

| Field | Meaning |
|---|---|
| `enabled` | The profile's column (`RenderProfile::capsule_occlusion`) |
| `preset` | The preset row's column (`true` in every preset), `null` without a preset |
| `characters_in_world`, `capsules_in_world` | Entities with non-empty `CharacterCapsules` and their capsules |
| `max_characters`, `max_capsules` | What one frame uploads at most (16, 256) |
| `draw_capsules` | Capsule wireframes on (`CapsuleGizmos`) |
| `pass`, `pass_ms` | `"forward"` and `null`: evaluated inside the forward pass; its GPU time is part of that pass |
| `renderer` | `{ enabled, strength, max_distance, debug_view, characters_set, characters, capsules, characters_dropped, frames }` or `null` without a renderer |

```json
{"method": "render.set_capsule_occlusion", "params": {"mode": "off"}}
{"method": "render.set_capsule_occlusion", "params": {"mode": "on", "strength": 0.8, "max_distance": 25}}
{"method": "render.set_capsule_occlusion", "params": {"debug_view": true, "draw_capsules": true}}
```

Every field is optional; at least one is required. `mode` sets the profile's column (the preset
stays the same, so systems that choose their tier by preset do not move). `strength` (0..1) scales
the blocked light; `max_distance` (meters) leaves out characters farther from the eye;
`debug_view` makes the forward passes draw the capsule visibility as gray (white = open);
`draw_capsules` draws every character's capsules as gizmo lines. Returns `{ before, after, note }`.
Errors: `F0002` (invalid params) for a bad field or none at all; `F0003` (not found) without
`RenderSettings`, or without a renderer when a tuning field is given. Rejected requests leave
the settings unchanged.

A/B a look change: `seeing.screenshot` → `on.png`; `render.set_capsule_occlusion {"mode": "off"}`,
`play.step`, `seeing.screenshot` → `off.png`; `seeing.compare_images`. Look for a soft dark pool
under the feet and a darkening of walls a character leans on. A dark halo far from any body, or a
character darkening itself, is a bug.

## How it is computed

A capsule seen from a receiver is a cylinder band plus two half-sphere caps. The band is
integrated over the angle the segment subtends from the receiver (8 steps); at each step the
cylinder's cross-section is a latitude band whose cosine-weighted measure has a closed form,
clipped at the receiver's horizon. Each cap is half of the sphere's exact form factor (partial
visibility across the horizon included). The result is never below the nearest sphere's factor.
Against a numerically integrated hemisphere it is within 0.02
(`cargo test -p regia_render --lib capsule_occlusion_matches_closed_form`).

A capsule's occlusion is full out to 4 radii from its segment and fades to none at 6. The frame
uploads the 16 characters nearest the eye (none past `max_distance`, 40 m by default), at most
256 capsules; a pixel tests each character's bounding sphere before its capsules.

## Checks

- `cargo test -p regia_render --lib capsule_occlusion` (closed form, packing, preset mask, WGSL copies).
- `cargo test -p regia_render --test capsule_occlusion` (lavapipe: the foot disc darkens by at least
  15 %, a disc 3 m away by at most 0.5 %, both forward paths and an active probe field; the
  switch off is byte-identical, and direct sunlight is byte-identical with the switch on or off).
- `cargo test -p regia_animation --lib capsule_rig` (`capsule_set_follows_pose`: capsule ends within
  1 mm of their bones across 30 animation steps).
- `cargo test -p regia_agent_render --lib capsule_occlusion` (including protocol dispatch and rejected-request atomicity).
- `cargo test -p regia_pt --test capsule_occlusion_reference -- --nocapture` (unchanged 20% darkening tolerance).
- `cargo test -p regia_render --test capsule_occlusion capsule_occlusion_forward_timing -- --ignored --nocapture`
  (manual GPU timestamp A/B, ten characters at 1440p; no timing budget assertion).

## Not yet

The soft directional term along the probe light's dominant direction, the terrain's shared color
pass, occluders on non-character entities (vehicles, props) and the Mobile budget tuning are later
phases.
