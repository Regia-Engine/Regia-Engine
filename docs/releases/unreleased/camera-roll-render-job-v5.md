# Regia Engine v0.9: camera roll in the picture, render jobs with a camera and an exposure

## New

- `.render_job.ron` v5 (ADR-17263, proposed): `camera` names the level camera to render from, `exposure_ev` fixes the
  exposure of the run, and `setup` lists agent-protocol calls to make before the job starts. `regia editor --headless
  --render-job` and `render.out_job` take all three. New error codes: `render_job_no_camera`, `render_job_setup_failed`. Older jobs load unchanged; `regia upgrade-project` re-saves them at v5.
- `regia_render::view_math::camera_view_up` and `level_look_rotation`, `ExtractedFrame::view_up`,
  `ExtractedFrame::is_renderable_by` and `FrameRenderer::set_next_view_up`.
- `regia_render::CameraRollDriven`, the runtime marker of a camera the framework poses, and `camera_draws_roll`.

## Fixed

- A camera's roll reaches the picture (ADR-17485, proposed): `camera.set_path` `roll`, the `roll` track and rotation keys of
  a `.shots.ron`, in the game, `render.out_start` and `--render-job`. Such views were drawn with +Y up. Camera rigs,
  shakes, blends and photo mode show their roll too. A camera rolled by its own `Transform` still draws level unless it
  has `CameraFullOrientation` (ADR-15937).
- A level with terrain and a light and no mesh renders offscreen (ADR-17264, proposed). The path-shot host exited 3
  with `nothing to capture offscreen`.
- `render.set_exposure_settings` and `render.get_exposure_settings` work in the editor, headless included. They answered
  that the app has no `RenderSettings`.

## Upgrade

- Rust: `ExtractedCamera`, `LayerCamera`, `VfxCamera`, `LightView`, `MarkView` and `OverlayView` have a new field `up`
  (`[0.0, 1.0, 0.0]` for a level camera), `planar_reflection::main_view_projection` takes the up vector as its third
  argument, and `RenderJob` has `camera`, `exposure_ev` and `setup`. Struct literals must name the new fields.
- `render.out_job`: the plan and the run report gain `camera`, `exposure_ev` and `setup_calls`. Clients that refuse
  unknown fields must allow them.
- A camera aimed with `Quat::from_rotation_arc(-Vec3::Z, forward)` has a roll that was invisible before. Use
  `regia_render::view_math::level_look_rotation(forward)`.
- Camera shake, walk bob and photo mode show their roll.

## Known issues

- The path tracer (`render.reference`) renders with +Y up.
