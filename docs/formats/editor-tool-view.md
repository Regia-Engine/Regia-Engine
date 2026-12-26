# Editor tool view wire format (ADR-15397)

Transient JSON over the existing agent protocol: `editor.tool_set_view {items}` installs
a view; `editor.tool_status {tool}` reads its accepted items and current control values.
This is not a saved content file or a tool-manifest field. The protocol major version and
frozen content format hashes are unchanged; no project migrator is needed.

The complete wire table and validation are in [the agent guide](../../book/agents/editor-tools.md#editortool_set_view).
R4 adds image, text_input, number_input, toggle, choice and row, plus button.confirm.
Control events are `{"kind":"change","item":id,"value":string|number|boolean}`; button
events remain `{"kind":"click","item":id}`. Unknown item kinds are removed before
storing a view and logged once per distinct kind per replacement. Known invalid items
refuse the replacement atomically. Item limits count unknown items, rows, cells and buttons.

Image paths remain as supplied on the wire. The host resolves them under the project or
the launched tool's manifest folder; decoded thumbnail keys use canonical path, mtime and
file size. No image pixels or cache entries are serialized in the view. Confirmation replies
from `editor.tool_click` add optional `confirmation_required` and `dialog` fields; a confirmed
button returns `queued:false` until its editor dialog is accepted.

`editor.tool_confirm {tool,item,accept}` (boolean `accept`) answers only a tool confirmation
and returns `{tool,item,accept,answered:true}`. It needs `tools`, without `edit_scene`. The
generic `editor.dialog_answer` retains `edit_scene` and also checks `tools` on these dialogs.
