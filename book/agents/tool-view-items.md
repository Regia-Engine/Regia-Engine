# Out-of-process add-on view items

Use `editor.tool_set_view { items }` from the launched tool token to replace the view.
Use `editor.tool_status { tool }` to read current control values, images and the log.
The complete kinds and field table are in [Editor tools](editor-tools.md#editortool_set_view).

```text
editor.tool_set_view {"items":[
  {"kind":"image","path":"assets/preview.png","width":160},
  {"kind":"text_input","id":"search","label":"Search","value":""},
  {"kind":"number_input","id":"size","label":"Size","value":2,"min":0,"max":10,"step":0.5},
  {"kind":"toggle","id":"enabled","label":"Enabled","value":false},
  {"kind":"choice","id":"preset","label":"Preset","options":["Draft","Final"],"value":"Draft"},
  {"kind":"row","cells":["Job 1","Ready"],"buttons":[{"id":"remove","label":"Remove","confirm":true}]}
]}
editor.tool_change {"tool":"example","item":"search","value":"needle"}
editor.tool_click {"tool":"example","item":"remove"}
editor.dialogs {}
editor.tool_confirm {"tool":"example","item":"remove","accept":true}
editor.tool_status {"tool":"example"}
editor.tool_poll {"timeout_ms":5000}
```

`editor.tool_change { tool, item, value }` needs the `tools` permission. It uses the panel's
validation and returns `{tool,item,queued}`. The tool receives
`{"kind":"change","item":"search","value":"needle"}`. A text field sends a string,
a number field sends a finite number, a toggle sends a boolean, and a choice sends
one of its option strings. A repeated value returns `queued:false`. Invalid values
answer `F0002`, stopped tools `tool_not_running`, and a full queue `tool_error`; a refusal
leaves the value intact. Number `step` sets drag speed; it does not quantize typed values.

`editor.tool_click { tool, item }` on a confirmed button returns `queued:false`,
`confirmation_required:true` and `dialog`. The editor asks before sending a click.
Read `editor.dialogs`, then use `editor.tool_confirm { tool, item, accept:true }` to accept
or `accept:false` to cancel. It returns `{tool,item,accept,answered:true}` and applies the
callback in the next frame. Both click and confirmation need `tools`, without requiring
`edit_scene`. This method refuses other extension dialogs (`dialog_not_found`). The generic
`editor.dialog_answer` keeps its `edit_scene` requirement and additionally checks `tools`
for a tool confirmation; scoped tools cannot gain `tools` through that route.
No is the default. Headless tool confirmations wait for an explicit answer. Replacing the
view or restarting/stopping the tool invalidates an older confirmation. Row buttons
follow the same path. Ordinary buttons still queue immediately.

Paths are relative to the project, or to the tool's manifest folder when no project is
open. An absolute path can select an image inside either allowed folder. Other tools'
folders are not allowed. Parent traversal, network/device paths and symlink escapes
are refused with `F0002` by `editor.tool_set_view`. Missing or unreadable images display
an unavailable message. The shared path guard is checked again by the worker; as with
other project reads, this is path confinement, not a sandbox against a concurrent writer
that can replace ancestor directories between checking and opening them.

Images decode off the UI thread using the existing image crate. The cache keys canonical
path, modification time and file size. The editor holds at most 32 cached thumbnails
and four pending jobs. Files are limited to 32 MiB and 4096 pixels per side; decoding
allows 128 MiB and thumbnails shrink to 1024 pixels per side. Width is optional
(default 256 logical points), positive and at most 4096; the view preserves aspect ratio.

The 256-item budget includes each row, its cells and its buttons, plus unknown items
before skipping. Each string is at most 4096 UTF-8 bytes (display text is cut at a
character boundary; overlong paths are refused). Button/control ids are unique, 1–64
bytes. Choices have 1–256 distinct options and a current value from that list. Unknown
kinds are skipped with one log line per distinct kind in each replacement view. A malformed
known kind still refuses the whole replacement. Sections, tabs and paging are not added;
tools can use ordinary buttons to replace a page.

The panel guards side effects by control and egui frame number; repeated UI passes and
idle frames do not resend text edits. UI state and agent changes share the same host.
