# Sprite sheet cutting

Cut a texture in the project into sprite images, either by a grid or by the islands of opaque
pixels, and make a frame animation from the chosen sprites (ADR-13237). Editor-only: runtime hosts
do not register this method. The cut writes existing formats only: PNG images, one `.atlas.ron`,
and, when an animation is requested, one `.spriteclip.data.ron`. No content format version changes.

In the editor, open a texture in the asset viewer and expand **Cut into sprites**. Pick **By grid**
(cell size, padding between cells, offset of the first cell; the cell count updates as you type) or
**By islands** (alpha threshold), leave **Make a frame animation** on to build the strip, type the
frames (`0-3, 8`; empty means every sprite; a descending range such as `6-4` plays backwards), and
press **Cut**. Tick **Save the pixel-art import preset** to also save the texture import preset
described below. Every control has an accessible name and is reached with Tab; Space or Enter
activates it.

## Contract

| Method | Parameters | Result |
|---|---|---|
| `editor.sprite_cut` | see below | `{atlas, sprites: [{name, image, rect}], animation, written, dry_run, preset, undo_depth}` |

| Parameter | Type | Meaning |
|---|---|---|
| `path` | string, required | Project-relative sheet image (PNG or any decodable image). No absolute path, no `..`. |
| `mode` | string | `grid` (default) or `islands`. |
| `cell` | `[width, height]` | Grid cell size in pixels. Required in grid mode. |
| `padding` | `[x, y]` | Gap between neighboring grid cells (default `[0, 0]`). |
| `offset` | `[x, y]` | Top-left corner of the first grid cell (default `[0, 0]`). |
| `alpha_threshold` | integer 0..=254 | Islands mode: a pixel with alpha at or below this is background (default 0). |
| `keep_empty` | boolean | Keep fully transparent grid cells (they are skipped by default). |
| `select` | array of integers | Sprite indexes that become the animation's frames, in frame order (default: every sprite). |
| `animation` | string | Animation name (default `<stem>_anim`; an empty string makes no animation). 1 to 64 bytes of ASCII letters, digits, `_` and `-`, not equal to a sprite name. |
| `fps` | number | Animation frames per second, above 0 and at most 240 (default 12). |
| `dry_run` | boolean | Answer the cut without writing anything (no undo entry, no preset). |
| `pixel_art` | boolean | Also save the `Pixel art` texture import preset. |

A wrong-typed parameter is refused with `invalid_params` naming it; it is never defaulted.

**Grid.** Cells are cut row by row, left to right. Only whole cells inside the sheet are cut. A
fully transparent cell is skipped unless `keep_empty` is true.

**Islands.** Each 8-connected group of pixels with alpha above the threshold becomes one sprite,
cut at its bounding box. Sprites are numbered in reading order: a box whose top is below every box
of the current row starts the next row, and each row runs left to right.

**Output.** For a sheet `assets/chars/hero.png` the cut writes:

- `assets/chars/hero_sprites/hero_<i>.png`, one image per sprite (`i` from 0);
- `assets/chars/hero_sprites/<animation>.png`, the frame strip: every frame on one row, left to
  right, each frame the size of the largest frame cell with smaller cells bottom-centered (the row
  layout `AnimatedSprite` plays from atlas page 0);
- `assets/chars/hero.sprites.atlas.ron`, an atlas source listing every sprite (`hero_<i>`) and the
  strip (`<animation>`), with image paths relative to the atlas;
- `assets/chars/hero.spriteclip.data.ron`, when an animation was requested: a sprite clip whose
  sheet is the strip, whose cells are frame `i` at column `i` of row 0, whose `duration_ms` is
  `1000 / fps` rounded into the legal range, and whose `fps` is the requested rate. A clip file
  that omits `fps` loads as `0`, which means playback uses each frame's `duration_ms`. No clip
  file is written when `animation` is empty.

`sprites[].rect` is `[x, y, width, height]` in the sheet. `animation` is null when no animation was
made, else `{name, image, frames, cells, frame_size, fps, row}`: `frames` is the frame count,
`cells` the sprite indexes in frame order, `frame_size` the `[width, height]` of one frame and
`row` 0. `written` lists every project-relative file written (empty on a dry run). `preset` is
`"Pixel art"` when the preset was saved, else null.

**Undo.** The whole cut is one entry on the editor's undo stack (`undo_depth` is its depth after
the cut). Undo restores every file the cut replaced, deletes every file it created and removes the
folders it created when they are empty; redo writes them again. The cut is a file edit, so it never
marks the level dirty. If a write fails part way, the files already written are rolled back and the
call fails with `sprite_cut_io`.

**Pixel-art preset.** `pixel_art: true` saves the texture import preset `Pixel art` with
`(usage: Some(color), compress: Some(false), stream: Some(false))`: color sampling, no block
compression (exact texels) and the whole mip chain resident. 2D sprites already draw with nearest
filtering from one mip level, so the preset needs no filter or mip key. Presets are project
settings: undo does not remove it.

```json
{"method":"editor.sprite_cut","params":{"path":"assets/hero.png","cell":[16,16]}}
{"method":"editor.sprite_cut","params":{"path":"assets/fx.png","mode":"islands","alpha_threshold":8,"select":[2,0,1],"animation":"burst","fps":24}}
{"method":"editor.sprite_cut","params":{"path":"assets/hero.png","cell":[16,16],"dry_run":true}}
```

## Error codes

Refusals are `invalid_params` with `data.reason` set to one of:

| Code | When |
|---|---|
| `sprite_cut_bad_path` | `path` is empty, absolute, contains `..`, or has no file name. |
| `sprite_cut_unreadable` | The sheet cannot be read or decoded. |
| `sprite_cut_too_large` | The sheet has more than 8192 × 8192 pixels, or a sprite is larger than an atlas page (16,382 px). |
| `sprite_cut_bad_mode` | `mode` is not `grid` or `islands`. |
| `sprite_cut_bad_grid` | Grid mode without `cell`, or a zero cell size. |
| `sprite_cut_no_cells` | No whole cell fits, every grid cell is transparent, or no pixel is above the alpha threshold. |
| `sprite_cut_too_many` | The cut makes more than 4096 sprites. |
| `sprite_cut_bad_selection` | `select` is empty or names a sprite index outside the cut. |
| `sprite_cut_bad_animation` | The animation name or `fps` is out of range, or the name equals a sprite name. |
| `sprite_cut_strip_too_wide` | The frame strip would be wider than an atlas page (16,382 px). |
| `sprite_cut_io` | A file could not be read or written; nothing is left half written. |

The preset step can also answer the import-preset errors of `editor.import_presets` (`book/agents/import-settings.md`).

## Verification

`cargo test -p regia_editor --lib sprite_cut`:
`cutting_a_4x4_sheet_makes_16_sprites_and_a_16_frame_animation_as_one_undo_step`,
`undo_restores_a_file_the_cut_replaced`, `grid_cells_honor_padding_offset_and_whole_cells`,
`islands_are_cut_in_reading_order`, `the_pixel_art_preset_is_saved_and_stays_after_undo`,
`a_dry_run_writes_nothing`, `bad_requests_are_refused_with_a_reason`,
`the_viewer_form_cuts_the_open_sheet`.
