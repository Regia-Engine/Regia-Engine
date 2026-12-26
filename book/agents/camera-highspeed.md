# High-speed camera: zoom, gimbal, shock-wave shake, glare and velocity clamp

Five composable engine capabilities for high-speed airborne and vehicle cameras (ADR-15937), extending the physical camera (`specs/30`) and camera framework (`specs/35`):

1. **Long optical zoom (`LensZoom`)**: multi-second focal-length transitions (`optical` logarithmic magnification rate or `linear`) with exposure consistency (`preserve`, `compensate_iso`, `lock_manual_ev`) and depth-of-field focus coupling (`parfocal`, `rack`, `track_target`, `hyperfocal`).
2. **High-speed motion blur (`MotionBlur`, `MotionBlurSettings`)**: separable 16-pixel `tile_max` and distance-gated `neighbor_max` reconstruction with per-pixel tile jitter and Riemann-invariant foreground scatter so 120–150 m/s fly-bys past near geometry blur cleanly with zero tile seams, clamped isotropically in output pixels via `max_blur_fraction` (`0.005..=0.25`, default `0.125`).
3. **Shock-wave shake profile (`ShockWaveProfile`, `ShockWaveEvent`)**: sharp double-exponential blast onset (`onset_s` ≈ 15 ms), unconstrained decaying multi-axis rotational tumble (`pitch`, `yaw`, `roll`), high-frequency structural rattle, directional kick bias, and deterministic fixed-step acoustic arrival delay.
4. **Flash lens effects & optical veiling glare (`LensEffects::FLASH`, `LensGlare`)**: multi-scale cubic B-spline veiling glare across the bright mip pyramid feeding both the direct glare halo and wide front-element dirt scatter, alongside ghosts and diffraction starburst.
5. **Stabilized gimbal (`CameraGimbal`, `CameraFullOrientation`)**: singularity-free quaternion gimbal solver with horizon lock (`locked`, `locked_with_bank`, `free`), carrier-local mechanical pan/tilt/roll limits with optional soft-stop cushion, exponential damping, motor slew-rate cap, and live telemetry. Automatically inserts `CameraFullOrientation` so camera roll and inverted carrier flips render accurately.

## Methods

### `camera.zoom`

Starts, updates, or stops a `LensZoom` on a camera (inserting `PhysicalCamera` and `LensZoom` if absent). Permission: `edit_scene`.

Parameters:
- `entity` (number, optional): camera entity id; defaults to the active window camera.
- `from_mm` (number, optional): start focal length in mm (`4..=2000`; defaults to the camera's current focal length).
- `to_mm` (number, optional): target focal length in mm (`4..=2000`).
- `duration_s` (number, optional): zoom duration in seconds (`0..=600`).
- `curve` (string, optional): `optical` (default, logarithmic constant magnification rate) or `linear`.
- `easing` (string, optional): `smoothstep` (default), `smootherstep`, `linear`, or `ease_out`.
- `focus_mode` (string, optional): `parfocal` (default), `rack`, `track_target`, or `hyperfocal`.
- `focus_start_m` / `focus_target_m` (number, optional): rack focus distances in meters (`0.05..=10000`).
- `focus_entity` (number, optional): entity id for `track_target`.
- `focus_offset` (array, optional): `[x, y, z]` world offset in meters for `track_target`.
- `hyperfocal_coc_mm` (number, optional): permissible circle of confusion in mm for `hyperfocal` (`0.001..=1.0`, default `0.018`).
- `exposure_policy` (string, optional): `preserve` (default), `compensate_iso` (auto-adjusts ISO to hold ISO 2720 EV100 constant across variable-aperture ramps), or `lock_manual_ev`.
- `target_ev100` (number, optional): target EV100 (`-20..=30`); required for `lock_manual_ev`, optional override for `compensate_iso`.
- `aperture_ramp` (array or null, optional): `[start_f_stop, end_f_stop]` (`0.5..=64.0`); `null` clears.
- `dof_mode` (string, optional): `off`, `gaussian`, or `bokeh`.
- `min_focus_margin` (number, optional): minimum `focal_distance / focal_length` safety ratio (`1.05..=10.0`, default `1.2`).
- `hold_tracking` (boolean, optional): keep updating `track_target` / `hyperfocal` focus after the zoom completes (default `true`).
- `stop` (boolean, optional): `true` stops an active zoom ramp at the current focal length.

Example:
```json
{
  "method": "camera.zoom",
  "params": {
    "from_mm": 24.0,
    "to_mm": 300.0,
    "duration_s": 4.0,
    "curve": "optical",
    "easing": "smootherstep",
    "exposure_policy": "compensate_iso",
    "aperture_ramp": [2.8, 5.6],
    "dof_mode": "bokeh"
  }
}
```

### `camera.zoom_state`

Reads a camera's `LensZoom` state, active focal length, focus distance, EV100, and high-speed `max_blur_fraction`. Permission: `read`.

Parameters:
- `entity` (number, optional): camera entity id; defaults to the active window camera.

Example:
```json
{
  "method": "camera.zoom_state",
  "params": {}
}
```

### `camera.gimbal`

Reads a camera's `CameraGimbal` configuration and live `telemetry` (`local_yaw_deg`, `local_pitch_deg`, `local_roll_deg`, `world_roll_deg`, `yaw_limited`, `pitch_limited`, `roll_limited`, `slew_limited`). Permission: `read`.

Parameters:
- `entity` (number, optional): camera entity id; defaults to the active window camera.

Example:
```json
{
  "method": "camera.gimbal",
  "params": {}
}
```

### `camera.set_gimbal`

Attaches, updates, or removes a `CameraGimbal` on a camera (automatically inserting `CameraFullOrientation`). Permission: `edit_scene`.

Parameters:
- `entity` (number, optional): camera entity id; defaults to the active window camera.
- `carrier` (number or null, optional): carrier body entity id; `null` detaches.
- `mount_offset` (array, optional): `[x, y, z]` offset in carrier-local meters.
- `aim_mode` (string, optional): `world_angles`, `track_point`, `track_entity`, or `carrier_forward`.
- `yaw_deg` / `pitch_deg` (number, optional): angles or carrier-local offsets in degrees.
- `track_point` (array, optional): `[x, y, z]` world target for `track_point`.
- `track_entity` (number, optional): target entity id for `track_entity`.
- `track_offset` (array, optional): `[x, y, z]` world offset in meters for `track_entity`.
- `horizon_mode` (string, optional): `locked` (default), `locked_with_bank`, or `free`.
- `bank_follow` (number, optional): fraction `0..=1` of carrier bank followed in `locked_with_bank`.
- `max_bank_deg` (number, optional): maximum intentional world roll in degrees (`0..=180`).
- `yaw_limit_deg` (array or null, optional): `[min_deg, max_deg]` carrier-local pan stops (`-180..=180`), or `null` for continuous 360° slip-ring pan.
- `pitch_limit_deg` (array, optional): `[min_deg, max_deg]` carrier-local tilt stops (`-90..=90`).
- `roll_limit_deg` (array, optional): `[min_deg, max_deg]` carrier-local roll stops (`-180..=180`).
- `soft_stop_deg` (number, optional): smooth asymptotic cushion band inside mechanical stops (`0..=45`).
- `stabilization_speed` (number, optional): exponential stiffness in `1/s` (`0` = instant).
- `max_slew_rate_deg_s` (number or null, optional): motor slew-rate cap in deg/s (`0` or `null` = unlimited).
- `enabled` (boolean, optional): enable or disable gimbal stepping.
- `reset_smoothing` (boolean, optional): `true` snaps smoothing state on the next update.
- `remove` (boolean, optional): `true` removes `CameraGimbal` from the camera.

Example:
```json
{
  "method": "camera.set_gimbal",
  "params": {
    "aim_mode": "track_point",
    "track_point": [35.0, 40.0, -140.0],
    "horizon_mode": "locked",
    "pitch_limit_deg": [-80.0, 50.0],
    "roll_limit_deg": [-45.0, 45.0],
    "soft_stop_deg": 4.0,
    "stabilization_speed": 28.0,
    "max_slew_rate_deg_s": 720.0
  }
}
```

### `camera.shock_wave`

Emits a deterministic `ShockWaveEvent` (sharp blast onset, decaying multi-axis tumble, high-frequency structural rattle, fixed-step acoustic arrival delay) to every camera whose `ShakeSensor` listens to `channels`. Permission: `edit_scene`.

Parameters:
- `preset` (string, optional): `crater_blast` (default) or `sonic_boom`.
- `origin` (array, optional): `[x, y, z]` blast origin; omitted delivers immediately at full strength.
- `tumble_deg` (array, optional): `[pitch_deg, yaw_deg, roll_deg]` peak tumble amplitudes (`0..=720`).
- `tumble_freq_hz` (array, optional): `[pitch_hz, yaw_hz, roll_hz]` tumble frequencies (`0.05..=60`).
- `translation_m` (number, optional): peak translational jolt in meters (`0..=50`).
- `onset_s` (number, optional): sharp onset rise constant in seconds (`0.002..=2`).
- `tumble_decay_s` (number, optional): tumble decay constant in seconds (`0.05..=10`).
- `rattle_deg` / `rattle_freq_hz` / `rattle_decay_s` (number, optional): structural rattle overlay parameters.
- `directional_kick` (number, optional): blast-direction kick weight (`0..=1`).
- `reference_distance_m` (number, optional): full-strength distance in meters (`0.1..=100000`).
- `speed_m_s` (number, optional): shock-front speed in m/s (default `343`).
- `channels` (integer, optional): channel bitmask (default `1`; `0` refused).
- `falloff_radius_m` (number, optional): outer falloff radius in meters.
- `seed` (integer, optional): explicit deterministic seed (omitted draws from `ShakeField`).

Example:
```json
{
  "method": "camera.shock_wave",
  "params": {
    "preset": "crater_blast",
    "origin": [15.0, 0.0, -180.0],
    "speed_m_s": 343.0,
    "channels": 1,
    "seed": 2027
  }
}
```

### Related extensions on existing methods

- `render.set_physical_camera` / `render.get_physical_camera`: accept and report `max_blur_fraction` (`0.005..=0.25`, default `0.125`) via `MotionBlurSettings`.
- `render.set_lens_effects` / `render.lens_effects`: accept `glare_intensity` (`0..=4`) and `glare_falloff` (`0..=1`) and report `glare` (`LensGlare`).
- `camera.shake`: also accepts `preset: "shock_wave"` and `preset: "sonic_boom"`.

## Error codes and reasons

All methods return standard protocol error codes (`F0002` invalid params, `F0003` not found, `F0016` unsupported when `CameraPlugin` is absent). Parameter refusals set `data.reason` to one of:
- `camera_missing`: no active camera exists or the requested camera entity does not exist.
- `not_a_camera`: the entity does not carry a `Camera` component.
- `unknown_field`: an unrecognized parameter key was supplied.
- `invalid_value`: a parameter has the wrong type or lies outside its accepted range.
- `invalid_mode`: an enum string (`curve`, `easing`, `focus_mode`, `exposure_policy`, `dof_mode`, `aim_mode`, `horizon_mode`, `preset`) is not recognized.
- `missing_target`: `track_target`, `track_point`, or `track_entity` was requested without its required target parameter.
- `nothing_to_remove`: `remove: true` was requested on a camera without `CameraGimbal`.
- `shock_no_channels`: `channels` was `0` on `camera.shock_wave`.
