# Whole-body and live retargeting

## New

- **Whole-body retarget solver.** Set a retarget map's solver to `WholeBody` and the hips and all mapped joints are
  solved together: hands and feet reach the source's places, scaled to the target, and joints stay in their range. It
  is ported from NVIDIA's SOMA Retargeter (Apache-2.0).
- **Planted feet.** `foot_plant` holds each foot where it lands and eases it back after it lifts. Clips without foot
  marks, such as BVH files, get their contacts from the height and speed of the feet.
- **Live retargeting.** `LiveRetargeter` takes one captured pose per frame and gives the target's pose. It lags by one
  frame with planted feet and by none without, and keeps going when the tracker loses joints. Agents use
  `anim.retarget_live_start`, `anim.retarget_live_push` and `anim.retarget_live_stop`.
- **Solver comparison.** `anim.retarget_check`, `editor.retarget_preview` and `editor.bvh_inspect` report foot slide,
  joints past their range and hand reach error for both solvers on the same clip.
- The Retarget panel has a **Solver** list, a **Hold planted feet** checkbox and a **Compare solvers** button.

## Changed

- `.retarget.ron` files are now format version 3, with the optional fields `solver` and `foot_plant`. Older files load
  as before.

## Fixed

- Nothing.

## Upgrade

- Existing maps keep their output: the default solver is the one they used.
- `regia upgrade-project` rewrites version 1 and 2 maps at version 3. Earlier engine releases do not read version 3.
- `RetargetOptions` and `RetargetSetup` have two new public fields, `solver` and `foot_plant`. Code that builds them
  field by field needs `..Default::default()`.

## Known issues

- Live retargeting does not solve `Contacts` IK goals, because they need the whole clip. Planted feet cover the legs.
- The whole-body solver covers the body. Fingers and faces keep the pose transfer.
