# API Reference

Panel id: `api_reference`.

The **API Reference** tab documents the APIs you script and automate the editor with: every agent
method the editor answers, the components, resources and other types in its type registry (with their
fields and enum variants), and the Lua mod API. It is built from what is compiled into the editor, so it
works offline and always matches the editor you are running. Depth:
[API reference viewer (agents)](../../agents/api-reference.md).

## Open it

- Choose **Help ▸ API reference**.
- Press Ctrl+Shift+P and pick **API reference** (`help.api_reference`).
- In the Inspector, right-click a field's label (or focus it and press Shift+F10) and choose
  **API reference**. The tab opens on that field's page, or on its component's page when the field
  has no page of its own.

An agent opens it with `editor.api_reference {"open": true}`.

## Search

Type in the search box. Results come grouped by kind (**Agent methods**, **Components**,
**Resources**, **Types**, **Fields**, **Variants**, then the Lua functions, values, methods and hooks),
each group with its count. Pick a kind in **Kind** to search only that kind. An empty search lists
everything.

Every word you type must appear in the entry's name, or every word in one of its other names (an MCP
tool name, a full type path). Start with a dot to match the beginning of a name (`.spawn`), end with
`(` to match its end (`spawn(`), or both to match the whole name (`.spawn(`).

A large index is searched over a few frames; the line under the search box says how far it has got,
then how many results it found.

## Read a page

Click a result to open its page. The page shows:

- the name, the kind, and a **Deprecated** or **Experimental** badge when the item has one;
- **Member of** and a link to the type a field or variant belongs to;
- the signature, the summary and the details (parameters, result, permission and errors for an agent
  method; fields for a struct; variants for an enum);
- the **Example**, for agent methods (the JSON-RPC call) and the Lua API (a snippet), with a
  **Copy example** button that puts it on the clipboard;
- **Members**, links to the fields or variants of a type.

**Back** returns to the page you followed a link from.

## Find in the page

Type in **Find in page**. The label beside it counts the matches (**3 matches**, **1 of 3**,
**No matches**); the matches are highlighted and the current one has its own color. **Previous match**
and **Next match** (or Shift+Enter and Enter in the find box) step through them, wrapping at both ends.
Matching ignores case.

## Keyboard

| Key | Where | Does |
|---|---|---|
| Up, Down | search box | move the selected result |
| Enter | search box | open the selected result (the best match when none is selected) |
| Escape | search box | empty the search; when it is empty, close the tab |
| Ctrl+F | the tab | move to **Find in page** |
| Enter, Shift+Enter | find box | next, previous match |
| Escape | find box | empty the find text and go back to the search box |

The search box takes the keyboard focus when the tab opens. Tab moves through every control in order:
search box, **Kind**, the results, **Back**, **Find in page**, **Previous match**, **Next match**, the
page's links and **Copy example**.

Nothing in this tab changes your project: searching, opening pages and copying are not on the undo
stack.
