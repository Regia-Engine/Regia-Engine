# First-person weapon feel kit

Regia ships a ready-made, game-agnostic first-person weapon feel kit in `regia_framework::fps_kit`
and `regia_animation::fps_layer` (ADR-16614). It builds directly on `CameraMode::FirstPerson`,
`WalkBob` / `WalkBobState`, the `ViewModel` overlay pass (ADR-16445), two-bone IK, and
`MontagePlayer` without introducing a separate animation system.

## What it provides

1. **Weapon sway (`WeaponSwayParams`, `WeaponSwayState`)**
   - *Look sway*: lags behind mouse/stick angular velocity through exact closed-form critically
     damped springs (`CriticallyDampedSpring`), clamped to prevent fast flicks from pushing the
     weapon off screen.
   - *Move sway*: strafe roll/shift plus figure-8 walk sway coupled directly to the camera's
     `WalkBobState` gait phase (or manual `gait_phase` / `move_speed` inputs).
   - *Idle breathing*: subtle periodic vertical/lateral/pitch motion evaluated from elapsed time.
   - *Frame-rate independent*: stepping at 30, 60, or 144 Hz matches within `< 1.5e-3` m/rad.

2. **Data-driven deterministic recoil (`RecoilPattern`, `FpsWeaponRecoil`)**
   - Authored as a version 1 `.recoil.ron` asset listing per-shot pitch/yaw kicks, symmetric
     jitter half-ranges, visual kick impulses, recovery delay in fixed ticks, and recovery rate.
   - *Aim kick*: runs strictly in `FixedUpdate` using a seeded `regia_core::math::Rng` (PCG32).
     Zero frame-time dependence makes it deterministic given seed and inputs so it can feed
     predicted or lockstep netcode.
   - *Counter-recoil recovery*: opposing player aim input consumes the accumulated recoil pool
     before auto-recovery runs, so pulling down to compensate never causes recovery to drag your
     reticle below the target.
   - *Visual kick*: separate spring-recovered backward/upward translation and pitch/roll kick
     applied to the view model and additive animation layer.

3. **Aim-down-sights (`AdsParams`, `AdsState`)**
   - Define `sight_socket` in weapon-local space and `eye_relief_m` in camera space.
     `ads_align_weapon_pose` solves `T_ads = Translate(0, 0, -eye_relief_m) * T_sight^-1` so the
     sight aligns with the camera center (`< 0.5 px` projection error at `ads_alpha == 1.0`).
   - Blends both world camera FOV (`Camera.fov_y`) and view-model overlay FOV
     (`ViewModelSettings.fov_y`), scales sway and recoil down, and exposes
     `FpsWeaponState::effective_look_delta` for look sensitivity scaling.
   - Linear progress passed through `smoothstep` guarantees continuous mid-blend interruption and
     reversal without jumps.

4. **Hands-on-weapon IK and montage hooks (`FpsWeaponAnimLayer`, `FpsWeaponMontages`)**
   - Attach `FpsWeaponAnimLayer` to a first-person arms rig alongside `Animator` and `SkinnedMesh`
     to compose procedural sway + visual recoil onto a weapon root joint and pin left/right hands
     to `left_hand_socket` / `right_hand_socket` via two-bone IK inside `apply_animation`.
   - Attach `FpsWeaponMontages` with optional `fire`, `reload`, and `equip` `Arc<Montage>` assets
     to trigger playback on the rig's existing `MontagePlayer`.

## Quick setup

1. Add `FpsWeaponPlugin` alongside `CameraPlugin` and `AnimationPlugin`.
2. Spawn a first-person camera entity with `Camera`, `CameraRig` (`CameraMode::FirstPerson`), and
   optional `WalkBob`.
3. Spawn a weapon entity with `ViewModel`, `FpsWeaponRig { camera, hip_pose, sight_socket, .. }`,
   `FpsWeaponRecoil::with_pattern_and_seed(pattern, seed)`, `FpsWeaponInput`, `FpsWeaponState`,
   and optional `FpsWeaponMontages`.
4. Each frame, write mouse/stick deltas (scaled by `state.effective_look_delta`), movement axes,
   `aiming` (right mouse / left trigger), and `pending_shots` onto `FpsWeaponInput`.

## Sample

Run the playable range sample in `samples/fps_kit`:

```bash
cargo run -p fps_kit
```

Controls: `WASD` move, mouse move look, `Left Mouse` / `Space` fire, `Right Mouse` / `Left Trigger`
ADS, `R` reload montage, `E` equip montage, `Esc` release/quit.

For agent-protocol automation (`fps_kit.state`, `fps_kit.set_params`, `fps_kit.action`), see
[First-person weapon feel kit (agents)](../agents/fps-kit.md).
