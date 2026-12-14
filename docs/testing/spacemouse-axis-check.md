# SpaceMouse physical axis-sign verification checklist

This checklist verifies the raw HID and `spacenavd` axis-sign tables against physical 3Dconnexion hardware (spec 29 § 2.1, § 3). Run it on Linux (both `spacenavd` and raw HID), Windows (raw HID), and macOS (raw HID).

## Axis tables under test

- Raw HID (`crates/regia_input/src/spacemouse/report.rs`, `DEVICE_AXIS_MAP`): `[(0, 1), (2, -1), (1, 1), (3, -1), (5, -1), (4, 1)]`
- Linux `spacenavd` (`crates/regia_input/src/spacemouse/backend.rs`, `DAEMON_AXIS_MAP`): `[(0, 1), (1, 1), (2, -1), (3, 1), (4, -1), (5, 1)]`

## Spec § 2.1 reference frame

Connect one SpaceMouse, open the editor (or run `regia agent call input.spacemouse_status '{}'`), and confirm each physical gesture produces the expected sign in `state.translation` / `state.rotation` and the expected viewport motion:

| Physical gesture | Spec axis & sign | Perspective orbit | Perspective fly | 2D / Ortho / Graph canvas |
|---|---|---|---|---|
| Push cap right | `translation[0] > 0` (+X) | Target pans right | Eye moves right | View pans right (content shifts left) |
| Lift cap up | `translation[1] > 0` (+Y) | Target pans up | Eye moves up | View pans up (content shifts down) |
| Push cap away | `translation[2] < 0` (-Z) | Zooms in (`distance` shrinks) | Eye moves forward | Zooms in about canvas center |
| Pull cap toward viewer | `translation[2] > 0` (+Z) | Zooms out (`distance` grows) | Eye moves backward | Zooms out about canvas center |
| Tilt cap away | `rotation[0] > 0` (+rx) | Pitch increases (eye rises) | Looks down about eye | Ignored in View2D |
| Twist cap CCW from above | `rotation[1] > 0` (+ry) | Yaw increases (CCW) | Turns left about eye | Scrubs timeline forward; ignored in View2D |
| Tilt cap left | `rotation[2] > 0` (+rz) | Ignored with horizon lock | Ignored with horizon lock | Ignored in View2D |

## Panes to verify

1. **Perspective viewport (Orbit & Fly):** hold RMB (or toggle fly via `editor.spacemouse_panes {"fly": true}`) and confirm translation moves at the effective camera speed (including distance scaling) and rotation keeps the eye fixed.
2. **Orthographic viewports (Top, Bottom, Front/2D, Back, Left, Right):** confirm pan scales with visible height, push-away zooms in, and rotation never tilts the orthographic view.
3. **UI Designer canvas:** confirm hover pans and center-zooms without modifying the UI document or undo stack.
4. **Node graphs (Material, Procedural, Logic, Animation):** hover both background and nodes, confirm pan and center-anchored zoom within 0.2..=2.0 without modifying the graph or undo stack.
5. **Gating checks:** confirm text-field focus, open popups, modal dialogs, disabled controls, and Object-tool mode leave all 2D canvases untouched.

## Recording results

If any axis sign on physical hardware disagrees with the table above, update the corresponding entry in `DEVICE_AXIS_MAP` (or `DAEMON_AXIS_MAP`) and re-run `cargo test -p regia_input --lib spacemouse`.
