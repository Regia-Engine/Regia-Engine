# First-person weapon feel kit

The first-person weapon feel kit (`regia_framework::fps_kit` and `regia_animation::fps_layer`,
ADR-16614) ties together Regia's first-person camera, stride-matched walk bob, `ViewModel`
overlay pass, two-bone IK, and `MontagePlayer` into an engine-side, game-agnostic weapon feel
stack:

- **Weapon sway** (`WeaponSwayParams`, `WeaponSwayState`): look lag behind mouse/stick turns via
  exact closed-form critically damped springs (clamped), strafe tilt and lateral shift, walk sway
  tied to `WalkBobState` gait phase, and idle breathing. Frame-rate independent across 30, 60, and
  144 Hz.
- **Deterministic recoil** (`RecoilPattern`, `FpsWeaponRecoil`, `RecoilAimState`,
  `RecoilVisualState`): `.recoil.ron` (v1) data patterns with per-shot pitch/yaw kick and seeded
  PCG32 jitter (`regia_core::math::Rng`). Aim kick runs on fixed simulation ticks (`FixedUpdate`,
  zero frame-time dependence), cancels cleanly against player counter-recoil without overshoot on
  recovery, and pairs with a spring-recovered visual view-model kick on the additive layer.
- **Aim-down-sights (ADS)** (`AdsParams`, `AdsState`): aligns a weapon-local `sight_socket` to
  `(0, 0, -eye_relief_m)` on the camera forward axis (`< 0.5 px` screen-center error at alpha 1),
  blends world FOV and view-model FOV, scales sway, recoil, and input sensitivity, and interrupts
  and reverses cleanly mid-blend.
- **Glue, hand IK, and montage hooks** (`FpsWeaponRig`, `FpsWeaponPlugin`, `FpsWeaponAnimLayer`,
  `FpsWeaponMontages`): drives the `ViewModel` entity transform, pushes additive offsets and
  two-bone hand IK targets onto weapon grip sockets in `apply_animation`, and dispatches fire,
  reload, and equip montages through the existing `MontagePlayer`.

## `fps_kit.state`

Permission: `read`. Read-only. Tool name: `fps_kit_state`.

Reads live sway offsets, deterministic aim recoil accumulator and seed, visual kick, ADS blend
progress and active FOVs/sensitivity, camera-space weapon transform, montage trigger state, and
current kit parameters.

| Field | Type | Required | Meaning |
|---|---|---|---|
| `entity` | integer | no | Target `FpsWeaponRig` entity id. Omit to inspect the first rig in the world. |

### Example

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "fps_kit.state",
  "params": {}
}
```

Result keys: `entity`, `enabled`, `sway` (`translation`, `rotation_euler`), `recoil` (`aim_pitch`,
`aim_yaw`, `shot_index`, `total_shots`, `seed`, `visual_translation`, `visual_rotation_euler`),
`ads` (`aiming`, `raw_alpha`, `alpha`, `sensitivity_scale`, `world_fov_y`, `view_model_fov_y`),
`weapon_local` (`translation`, `rotation`), `montage` (`last_action`, `trigger_count`), and
`params`.

## `fps_kit.set_params`

Permission: `edit_scene`. Mutating. Tool name: `fps_kit_set_params`.

Validates every present field before mutating any field and returns `{ entity, before, after }`.

| Field | Type | Required | Rule |
|---|---|---|---|
| `entity` | integer | no | Target `FpsWeaponRig` entity id (defaults to the first rig). |
| `enabled` | boolean | no | Enable or disable FPS weapon kit updates. |
| `eye_relief_m` | number | no | Finite meters in `0.02..=2.0`. |
| `sway` | object | no | Partial `WeaponSwayParams` keys (`look_spring_hz`, `look_scale_x`, `look_scale_y`, `look_rot_pitch`, `look_rot_yaw`, `look_max_translation`, `look_max_rotation`, `strafe_spring_hz`, `strafe_tilt_rad`, `strafe_offset_x`, `walk_sway_x`, `walk_sway_y`, `walk_sway_roll`, `walk_reference_speed`, `walk_max_gain`, `breath_amplitude_y`, `breath_amplitude_x`, `breath_amplitude_pitch`, `breath_freq_hz`). |
| `ads` | object | no | Partial `AdsParams` keys (`ads_in_secs`, `ads_out_secs`, `hip_world_fov_y`, `ads_world_fov_y`, `hip_view_model_fov_y`, `ads_view_model_fov_y`, `sway_scale`, `recoil_scale`, `sensitivity_scale`). FOVs are radians strictly in `(0, pi)`. |
| `aiming` | boolean | no | Set `FpsWeaponInput.aiming`. |
| `recoil_seed` | integer | no | Unsigned 64-bit seed; reseeds PCG32 RNG and resets accumulated recoil. |
| `recoil_recovery_delay_ticks` | integer | no | Fixed ticks in `0..=600` before aim recovery starts. |
| `recoil_recovery_rate` | number | no | Finite radians/second in `0.0..=50.0`. |
| `recoil_pattern_ron` | string | no | Version 1 `.recoil.ron` document string. |

### Example

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "fps_kit.set_params",
  "params": {
    "eye_relief_m": 0.25,
    "ads": {
      "sway_scale": 0.2,
      "recoil_scale": 0.6
    },
    "recoil_seed": 42
  }
}
```

## `fps_kit.action`

Permission: `edit_scene`. Mutating. Tool name: `fps_kit_action`.

Drives weapon inputs and actions deterministically on an `FpsWeaponRig`.

| Field | Type | Required | Rule |
|---|---|---|---|
| `entity` | integer | no | Target `FpsWeaponRig` entity id (defaults to the first rig). |
| `aiming` | boolean | no | Set ADS aiming state (`true` aims down sights, `false` returns to hip). |
| `fire_shots` | integer | no | Queue `0..=1000` shots (one shot fires per `FixedUpdate` tick). |
| `reset_recoil` | boolean | no | Reset accumulated recoil and shot index before queueing actions. |
| `seed` | integer | no | Reseed the deterministic recoil RNG (implies recoil reset). |
| `look_delta` | array | no | `[yaw_rad, pitch_rad]` injected for sway and counter-recoil. |
| `move_local` | array | no | `[strafe_x, forward_y]` normalized local movement axes. |
| `montage` | string | no | Trigger a montage hook on the linked `MontagePlayer`: `"fire"`, `"reload"`, or `"equip"`. |

### Example

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "fps_kit.action",
  "params": {
    "aiming": true,
    "fire_shots": 5,
    "seed": 1337
  }
}
```

Result keys: `entity`, `queued_shots`, `aiming`, `recoil_aim_pitch`, `recoil_aim_yaw`, `ads_alpha`,
`montage_triggered`.

## Errors

| Code | When |
|---|---|
| `fps_kit_bad_param` | A parameter has the wrong type, is non-finite, is an unknown nested field, or lies outside its accepted range. |
| `fps_kit_bad_pattern` | `recoil_pattern_ron` failed RON parsing or `RecoilPattern` validation. |
| `fps_kit_no_rig` | No `FpsWeaponRig` entity exists in the world, or the requested `entity` lacks `FpsWeaponRig`. |
| `fps_kit_unknown_montage` | `montage` is not `"fire"`, `"reload"`, or `"equip"`. |

Each error carries a `hint`.

## Entity inspection and `play.expect`

`FpsWeaponRig`, `FpsWeaponInput`, `FpsWeaponState`, and `FpsWeaponRecoil` are reflected components
registered by `FpsWeaponPlugin`, so `scene.get_entity`, `play.wait_until`, and `play.expect` can
read `FpsWeaponState.ads_alpha`, `FpsWeaponState.recoil_aim_pitch`, `FpsWeaponState.recoil_total_shots`,
and `FpsWeaponState.sway_translation` directly.
