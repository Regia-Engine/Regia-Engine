# Per-window 2D draw lists

One draw list is not copied onto every window (ADR-10470). `quick.draw2d_stats` still reports the unscoped list. There is no new agent method and no error code: a window with no submissions has an empty list.

## Submit for one window

`regia_render::draw2d_windows::submit_draw2d_for_window(lists, window, item)` appends `item` to that window's list. `draw2d_items_for_window(lists, window)` returns only that window's items, in submit order.

A `Draw2dWindowItem::Triangle` submitted for window A is absent from window B. Window B's own `Draw2dWindowItem::Primitive` is absent from A. `Triangle` records three corners (physical pixels, origin top-left, +Y down) and a straight-alpha colour. It is not a shader kind. `draw2d.wgsl` is unchanged.

`Draw2dWindowId::from_raw` builds an id for a test. `Draw2dWindowId::from_entity` uses the window entity's bits.

## A call that does not name a window

`submit_draw2d_unscoped(lists, item)` appends `item` to the unscoped list. `draw2d_items_for_window` does not return that item for any window, so the call does not broadcast. `draw2d_unscoped_items` returns the unscoped items. A caller that draws the primary window and also wants those items reads that list itself. This crate does not choose which window is primary.

The same split holds for the HUD list. `Draw2d::draw_for_window(window)` returns that window's `Draw2dList`. A push through `ResMut<Draw2d>` that does not call `draw_for_window` stays on the unscoped list. `Draw2dPlugin` clears and extracts each list every frame.

## What gets painted

`OverlayDraw::draw_for_window(window, ...)` is the per-window draw. The default ignores the window and calls `draw`. The draw2d overlay overrides it: it draws that window's handed-over list, or nothing when the window has no list. It does not draw another window's list, and it does not draw the unscoped list in that call.

`OverlayDraw::draw_for_window_with_target(window, is_primary, ...)` extends `draw_for_window` with the optional frame target texture (so layers such as the runtime UI's backdrop blur keep receiving the target) and the primary-window flag (ADR-13679). Its default delegates to `draw_for_window`. The window loop (`render_windows` in `crates/regia_render/src/surface.rs`), frame-generation present (`crates/regia_render/src/surface/frame_gen_present.rs`), and hidden/occluded offscreen window captures (`HiddenCapture` via `render_views_offscreen_for_window` and `clear_to_pixels_format_for_window`) call `record_overlay_for_window`, passing `Draw2dWindowId::from_entity(entity)` and `is_primary`.

`Draw2dPass` keeps an isolated `Draw2dLayer` per window. On the primary window it draws the unscoped list and then the primary window's per-window list; on secondary windows it draws only that window's per-window list (never the unscoped list or another window's list). Headless single-camera captures without a window entity (`FrameRenderer::render_offscreen_with_overlay`) continue to draw the unscoped list.

The dirty-tile composite still runs every frame (ADR-8514). The frame under the HUD is new every frame, and the composite reads the painted tile runs.

## What an agent reads

No new method. `quick.draw2d_stats` is the unscoped list, as on [quick draw 2D list](quick-draw2d.md). Per-window isolation is the unit tests `a_triangle_submitted_for_window_a_is_absent_from_window_b`, `a_submit_that_names_no_window_stays_off_every_window_list` (`regia_render` lib, filter `draw2d_windows`) and `draw2d_lists_for_two_windows_do_not_share_a_primitive` (`regia_quick` lib, filter `draw2d`).
