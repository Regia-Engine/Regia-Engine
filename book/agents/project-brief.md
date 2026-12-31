# Project brief

`brief.md` at the project root is a plain Markdown note about the game: what it is, how play ends, and what is out of scope. `regia new` and `editor.new_project` write one. The engine reads ATX headings (`#` through `######`) and does not interpret the body. Any other Markdown is fine. A project with no `brief.md` keeps working.

Suggested headings, one short line under each:

- Goal
- How the player wins
- How the player loses
- Controls
- Look and sound
- Platforms
- Limits (for example: no online play; 60 fps on Mobile Low)
- Not now

## Read it

`project.brief` takes no parameters. It returns `exists`, `path`, `bytes`, `revision`, `sections` (`heading`, `level`, `text`), `text`, `truncated`, and `hint`.

`revision` is the BLAKE3 of the file, as hex of the first 16 bytes. `text` is at most 64 KiB. Above that, `truncated` is true and `text` is a prefix cut on a character boundary. That is not an error. The revision still covers the whole file, up to a 32 MiB read.

A missing file returns `exists: false`, `revision: null`, and this `hint`:

> This project has no brief.md. Create one at the project root with the eight suggested headings, or press Create brief in the Agent panel.

`project.info` adds `brief: { exists, revision }`. A missing file is `exists: false` and `revision: null`. A file that is present but cannot be read is `exists: true` and `revision: null`, and `project.info` still succeeds.

The MCP resource `regia://project/brief` serves the same `text` as `text/markdown`. A missing brief serves empty text.

## Open and edit

`editor.brief_open` opens the file in the editor's text view. It returns the same object as `project.brief`, with the full text up to 1 MiB. The Agent panel shows **Create brief** when the file is missing and **Open brief** when it is there. Create brief writes the eight headings and does not replace a file that is already there.

Edits go through files: `review.propose` (always staged) or, in Act mode, the editor's text path. There is no separate write method.

## Hosted sessions

When `brief.md` is a regular file (not a symlink), the editor sets `REGIA_PROJECT_BRIEF` to its absolute path as it starts the child. Creating the file later does not change that variable.

A child that sends `{"kind":"accepts","kinds":["brief"]}` before any other output then receives `{"kind":"brief","revision":"…","text":"…"}` once, after the `mode` line. When the revision changes, the editor sends `brief_changed` at most once every 2 seconds. Text over 16 KiB is omitted and the line sets `truncated: true`; the child reads `project.brief`. A child that does not accept `brief` receives no brief line.

**New session for a task…** asks for a task title, starts the configured command, and sends that title as the first message after the brief. A long conversation loses early detail; one session per feature keeps each one short, and the brief carries what every session needs. The session list groups sessions by that title. A session with no title is listed under "No task title".

## Errors

| Code | When |
|---|---|
| `brief_unreadable` | `brief.md` exists but is not a regular UTF-8 file the caller can read (a directory, a symlink, invalid UTF-8, or over 32 MiB). `project.brief` and `editor.brief_open`. |
| `brief_too_large` | `editor.brief_open` only, when the file is over 1 MiB. `project.brief` truncates its `text` instead. |

A missing file is not one of these errors.

<!-- example-calls (ADR-12468) -->
## Example calls

```json
project.brief {}
editor.brief_open {}
```
