# Import robustness: truncated files and unedited saves (agents)

Three behaviors that make imports safe to repeat and safe on damaged input (ADR-16008). None of them adds an
import method. They change what the existing inspect methods, the cook and `editor.set_import_settings` do. The
[splines page](splines.md#clamped-b-splines) covers the clamped B-spline evaluator from the same work.

## Truncated files

A mesh file cut short, for example by an interrupted download or copy, imports the part that was read whole before
the cut. This applies to the three formats where a partial mesh is still useful:

| Format | What is kept | Refused when |
|---|---|---|
| OBJ | Every statement before the last line, when the last line has no line break and its `v`, `vt`, `vn` or `f` statement does not parse | No mesh is left (`obj_truncated`) |
| PLY | The whole faces before a cut among the faces; the whole mesh when the cut is in an element after the faces | The cut is in the vertices or no whole face came first (`ply_truncated`); a cut in the header is `ply_parse` |
| STL binary | `floor((length - 84) / 50)` whole triangles | No whole triangle (`stl_truncated`); a file longer than its count is `stl_parse` |
| STL text | The complete facets before a cut-off last line, a cut inside a facet, or a missing `endsolid` | No complete facet (`stl_truncated`) |

A kept import sets `truncated: true` in the inspect result and the cook report, and `warnings` holds exactly one entry
for the cut. Any other warnings, such as a missing texture, are listed as usual. Check `truncated` rather than parsing
the warning text:

```json
{"method": "editor.obj_inspect", "params": {"text": "v 0 0 0\nv 1 0 0\nv 1 1 0\nf 1 2 3\nv 0 1"}}
```

The reply has `triangles: 1`, `truncated: true` and one warning: "the file ends mid-statement at line 5
(truncated?); that line was dropped and the statements before it were imported".

The same file without its last line imports with `truncated: false` and no warning. A cut that leaves a file that
still parses, such as an OBJ cut exactly at a line break, cannot be told apart from a complete file. A malformed line
anywhere before the end is still `obj_parse`, `ply_parse` or `stl_parse`.

glTF/GLB, FBX, USD, PSD, the texture formats and audio fail on a truncated file as before, with their usual parse or
`*_truncated` code (for example `dds_truncated`). Their containers declare lengths and offsets that a cut breaks, and a
partial image or clip is not a useful asset.

Error codes are on [FBX and OBJ import](fbx-import.md#editorobj_inspect) and
[PLY, STL and PSD import](mesh-image-import.md#error-codes).

## Unedited saves

Import never writes the source file. The only file it writes beside the source is the `.meta` sidecar, which holds
the asset id and the importer settings. Saving settings that did not change keeps that sidecar exactly as read:

- `editor.set_import_settings` with settings equal to the saved ones leaves the `.meta` bytes unchanged. Equal means
  both absent, or both parse to the same settings object, so `"(max_size: Some(64))"` and `"(max_size:Some(64))"`
  are the same.
- An **Apply** in the [Import settings panel](import-settings.md), or `editor.import_settings_apply`, with no edits
  does the same.
- A hand-edited sidecar keeps its comments and field order until a real change.

A real change writes the whole sidecar in the canonical layout: pretty RON with the settings in the importer's own
spelling. The canonical layout is a fixed point. Reading a canonical sidecar and writing it again gives the same
bytes, so repeated saves do not churn version control. The cook writes a `.meta` only when it is missing or when the
cooked sub-assets change.

To check from an agent:

1. Read the `.meta` bytes.
2. Call `editor.set_import_settings` with the settings from `editor.import_settings_state`'s `saved`.
3. Read the bytes again. They are equal.

## Tests

- `cargo test -p regia_asset_pipeline --test truncated_imports` cuts each format at many offsets and checks that each
  cut imports its whole part with one warning or fails with the `*_truncated` code.
- `cargo test -p regia_editor --lib an_apply_without_edits_keeps_the_meta_exactly_as_read` checks the unedited Apply.
- `cargo test -p regia_scene --test bspline_ends --test spline_ends` checks the spline ends.
