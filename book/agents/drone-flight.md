# Multirotor drone flight

Spawn, command, disturb and inspect playable multirotor drones (`regia_physics::multirotor` and
`regia_framework::drone`, ADR-15927). Add `regia_framework::drone::DronePlugin` after
`regia_physics::PhysicsPlugin`. Without a `PhysicsWorld`, or for an entity without a
`MultirotorController`, calls answer with `NOT_FOUND` (`F0003`) and a hint.

Axes follow the engine (`docs/02-architecture.md` § 3): right `+X`, up `+Y`, forward `-Z`, in
meters, kilograms, seconds and newtons. Angles are reported in degrees in JSON answers (radians in
code):

- **Positive pitch** raises the nose (`+X` rotation).
- **Positive roll** lowers the right wing (`-Z` rotation).
- **Positive yaw** turns the nose right (`-Y` rotation).

## Physical model and flight control

Each airframe carries 4 to 8 lift rotors (`quad_x` and `hex_x` presets, or custom rotor layouts) on
one dynamic rigid body coupled through the narrow `MultirotorBodySeam` trait (`read_body`,
`set_wrench`, `apply_impulse`), isolating flight dynamics from backend internals.

- **Per-rotor thrust, reaction torque and motor lag:** rotor thrust scales quadratically with RPM
  and ISA air density (`T_i = T_max * (rho / rho_0) * (rpm_i / max_rpm)^2`), producing an opposing
  yaw reaction torque `-spin_sign * torque_ratio_m * T_i` about body `+Y` (`Ccw => +1`, `Cw => -1`).
  Motor speed tracks commanded RPM through an asymmetric first-order lag (`spin_up_tau_s` and
  `spin_down_tau_s`) integrated with `regia_detsim::math::exp`.
- **Aerodynamic drag and rear boost thruster:** anisotropic quadratic airframe drag plus linear
  rotor-disk H-force drag and rotational damping oppose air-relative motion (`v - wind`). A rear
  jet boost thruster pushes along body `-Z` with its own spool lag (`360 N` on `quad_x`, `480 N` on
  `hex_x`), supporting fighter-style launches past `120 m/s`.
- **Control allocation:** a Moore-Penrose pseudoinverse `M^+ = M^T (M M^T)^-1` maps desired
  `(collective, tau_x, tau_y, tau_z)` onto per-rotor thrusts with priority desaturation (pitch and
  roll preserved ahead of collective shift and yaw).
- **Modes:** `stabilized` runs a cascaded SO(3) geometric attitude loop over a body-rate loop with
  Euler gyroscopic decoupling and optional altitude hold or velocity tracking; `acro` maps sticks
  directly to body angular rates and collective thrust.
- **Flip-and-burn:** triggering `flip_and_burn` executes a trapezoidal 180-degree pitch flip about
  local `+X` (under `1.5 s`), burns the rear boost thruster against prior travel with a small
  gravity-compensation tilt, and optionally rolls upright once decelerated.
- **Tumble and automatic recovery:** when `auto_recovery` is enabled and a large external impulse
  triggers a high-rate tumble (`>= tumble_rate_rad_s`) or upset tilt, the airframe tumbles briefly
  during the shock stall window (`tumble_stall_s`), then automatically detumbles, rights along the
  shortest SO(3) arc, arrests vertical speed and returns to level flight within `5 s`.
- **Exposed telemetry:** `MultirotorTelemetry` exposes per-rotor `rpm`, `normalized_rpm`,
  `thrust_n`, `load` (`0..=1`, aerodynamic drag torque plus spin-up effort for motor audio) and
  `reaction_torque_nm`, alongside world and body-local velocity, body rates, phase and recovery
  metrics.

## Playable camera, model toggle and input bindings

`DroneCameraController` pairs a drone entity with two views:

- `first_person`: a 3-axis stabilized nose gimbal (`DroneGimbal`) that holds horizon roll and
  commanded pitch steady during normal maneuvers while coupling smoothly into flip-and-burn and
  shock tumbles; `DroneVisualModel` is `Visibility::Hidden`.
- `third_person`: a trailing chase camera (`DroneChaseSettings`) centered on the drone;
  `DroneVisualModel` switches to `Visibility::Visible`, displaying the procedural airframe and
  RPM-driven spinning rotor blades (`DroneRotorVisual`).

### Authored model

The procedural airframe is the default. `regia_framework::drone::rig_model::attach_drone_rig` puts an
authored model in its place: nodes `rotor_0` to `rotor_{n-1}` turn in the order of
`MultirotorConfig::rotors`, the clips `folded` and `deployed` pose the arms
(`regia_framework::drone::rig::pose_drone_arms`), and `_LOD0`, `_LOD1` node names give levels of
detail. A wrong set of rotor nodes is an error that names the node, and the previous model stays.
[Contracts for sounds and models](film-contracts.md) has the node names, axes, clips and error codes.

`regia_framework::drone::drone_input_config()` binds both keyboard/mouse (`W/S/A/D` cyclic,
`Space/ControlLeft/Q/E` climb and yaw, `MouseDelta` look/gimbal pitch, `ShiftLeft` boost, `F`
flip-and-burn, `V` camera toggle, `M` mode toggle) and gamepad Mode-2 twin-stick controls (Right
stick cyclic, Left stick climb/yaw, Right Trigger boost, `North` flip-and-burn, `West` camera
toggle, `LeftShoulder` mode toggle).

## Spawn a drone

`drone.spawn { layout?, position?, rotation?, velocity?, mass?, boost_thrust?, with_camera?, view_mode?, bind_input? }`

```json
{ "layout": "quad_x", "position": [0, 50, 0], "with_camera": true, "view_mode": "first_person" }
→ { "entity": 4294967310, "camera_entity": 4294967316, "model_entity": 4294967311,
    "layout": "quad_x", "rotors": 4, "mass": 4.0, "hover_collective": 0.2725,
    "view_mode": "first_person", "model_visible": false }
```

## Command setpoints and camera toggle

`drone.command { entity, mode?, pitch?, roll?, yaw?, climb?, collective?, boost?, altitude_hold?, target_altitude?, clear_target_altitude?, target_heading_deg?, clear_target_heading?, target_velocity?, clear_target_velocity?, flip_and_burn?, cancel_flip?, auto_recovery?, camera_view?, gimbal_pitch_deg?, gimbal_yaw_deg?, wind? }`

Named fields update; omitted fields keep their current value. `camera_view` accepts
`"first_person"`, `"third_person"` or `"toggle"` and immediately synchronizes `DroneVisualModel`
visibility.

```json
{ "entity": 4294967310, "boost": 1.0, "target_altitude": 120.0, "camera_view": "third_person" }
→ { "entity": 4294967310, "command": { "mode": "stabilized", "boost": 1.0, ... },
    "view_mode": "third_person", "model_visible": true, "wind": [0, 0, 0] }
```

## Apply an external impulse

`drone.apply_impulse { entity, impulse?, torque_impulse? }` delivers a world-space linear
(`kg·m/s`) and/or angular (`kg·m²/s`) impulse through `MultirotorBodySeam`, useful for testing
shock waves and automatic tumble recovery.

```json
{ "entity": 4294967310, "impulse": [20, 15, 180], "torque_impulse": [2.8, 1.2, 2.2] }
→ { "entity": 4294967310, "applied": true, "impulse": [20, 15, 180],
    "torque_impulse": [2.8, 1.2, 2.2], "linear_velocity": [5, 3.75, 45],
    "angular_velocity": [35, 8.57, 27.5] }
```

## Read drone state

`drone.state { entity? }` lists every drone in deterministic entity order (or only `entity`),
including world and body velocities, attitude, phase, tumble rotations, recovery and flip durations,
per-rotor RPM/load/thrust/torque and camera view/model visibility.

```json
{ "entity": 4294967310 }
→ { "count": 1, "wind": [0, 0, 0], "sea_level_y": 0, "drones": [ {
      "entity": 4294967310, "layout": "quad_x", "mode": "stabilized", "phase": "normal",
      "position": [0, 50.0, 0], "rotation": [0, 0, 0, 1], "linear_velocity": [0, 0, 0],
      "body_velocity": [0, 0, 0], "angular_velocity": [0, 0, 0], "body_rates": [0, 0, 0],
      "speed": 0, "altitude": 50.0, "heading_deg": 0, "pitch_deg": 0, "roll_deg": 0,
      "boost_throttle": 0, "boost_thrust_n": 0, "tumble_rotations": 0, "recovering": false,
      "last_flip_duration_s": null, "last_recovery_duration_s": null, "steps": 60, "last_error": null,
      "rotors": [ { "index": 0, "position": [0.2687, 0.04, -0.2687], "spin": "ccw",
                    "rpm": 7308.1, "normalized_rpm": 0.522, "thrust_n": 9.81,
                    "load": 0.2725, "reaction_torque_nm": -0.314 }, ... ],
      "camera": { "entity": 4294967316, "view_mode": "third_person", "model_visible": true,
                  "position": [0, 50.9, 3.2], "rotation": [...],
                  "gimbal_pitch_deg": 0, "gimbal_yaw_deg": 0 } } ] }
```

## Errors

| Code | When |
|---|---|
| `F0003` | No `PhysicsWorld` resource, or the entity has no `MultirotorController`. |
| `drone_invalid_layout` | Unknown `layout` preset (use `quad_x` or `hex_x`). |
| `drone_invalid_mode` | Unknown `mode` (use `stabilized` or `acro`). |
| `drone_invalid_view` | Unknown `view_mode` or `camera_view` (`first_person`, `third_person`, or `toggle`). |
| `drone_invalid_config` | Out-of-range or non-finite mass, inertia, rotor or boost parameter. |
| `drone_invalid_pose` | Non-finite position/velocity or zero quaternion. |
| `drone_no_rotors` | Fewer than 4 lift rotors configured. |
| `drone_too_many_rotors` | More than 8 lift rotors configured. |
| `drone_singular_mixer` | Rotor positions and spin directions cannot independently allocate 4-DOF control. |
| `drone_chassis_missing` | The drone's dynamic rigid body is missing or no longer dynamic. |

## Determinism and demo

Every transcendental and quaternion angle construction in `regia_physics::multirotor` uses
`regia_detsim::math` (pinned pure-Rust `libm`), verified by
`multirotor_flight_path_calls_no_platform_libm`. `drive_multirotors` steps drones in deterministic
spawn order inside `FixedUpdate / PhysicsStep` before `step_physics`.

Run the interactive or headless demo with `cargo run -p regia --example drone_flight` (pass
`--headless` to execute the scripted hover, 120 m/s chase, flip-and-burn, shock tumble/recovery and
third-person toggle verification).

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
drone.spawn {"layout": "quad_x", "position": [0.0, 20.0, 0.0], "view_mode": "first_person", "with_camera": true}
drone.command {"boost": 0.5, "camera_view": "third_person", "entity": 4294967310, "mode": "stabilized"}
drone.apply_impulse {"entity": 4294967310, "impulse": [0.0, 10.0, 120.0], "torque_impulse": [2.0, 0.5, 1.5]}
drone.state {"entity": 4294967310}
```
