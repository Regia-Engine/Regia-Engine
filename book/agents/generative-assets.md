# Model-driven texture creation

The editor calls a model provider you configure. It ships no model, provider SDK,
account or credentials. Set up and launch a trusted external editor tool using
[Editor tools](editor-tools.md). The tool handles its provider authentication
outside the project. Do not put provider keys in manifests, prompts or commits.
The first slice generates static PNG textures; mesh/audio creation is not built.

`editor.generative_asset` requires `tools` and supports these actions:

1. `{"action":"configure","tool":"my-provider","method":"texture.generate","model":"my-model"}`.
   The three strings are 1–128 printable bytes. Unknown fields (including key
   fields) are refused. Configuration lives only in this editor/project session.
   `{"action":"configure","clear":true}` removes it.
2. `{"action":"start","prompt":"A rough stone surface","seed":17}` sends
   `{prompt, model, seed}` to that tool through `editor.tool_call`, with
   `timeout_ms` 600000 (the tool-call maximum). Prompt limit is 4096 bytes.
   A reply that is exactly `{"pending":"<job>"}` stays in the provider phase
   (`status.job` is that id). A later tick polls `editor.tool_call` with
   `params` `{"job":"<job>"}` on the same tool and method, or `editor.tool_reply`
   delivers the later `{path, license}`. There is no fixed 120 second deadline.
   A pending object with any other field, or a job id that is not one token of
   1–128 bytes (`A-Z`, `a-z`, digits, `_`, `.`, `:`, `-`, and no `..`), is
   `generative_bad_output` and is not staged. There is one outstanding request
   or staged image at a time; the seed defaults to 0. The editor does not
   promise the external model is deterministic for a seed.
3. `editor.generative_asset {}` reads `idle`, `pending`, `staged` or `failed`,
   plus `phase` (`idle`, `provider`, `validating`, `staged`, `failed`),
   optional validation `progress` (`0.0`–`1.0`), `window_open`,
   `history_count`, and `job` while a provider job is outstanding. A staged result reports width, height, bounded preview
   dimensions (`preview_width`, `preview_height`, at most 512 pixels per side),
   canonical PNG bytes, BLAKE3 digest, license label, model and seed. It does
   not return or persist the prompt. Windowed and headless editor loops poll
   provider replies and background PNG validation without blocking.
4. Inspect the PNG in Tools → Generative assets (also reachable via the Command
   Palette command `window.generative_assets` or
   `{"action":"open"}` / `{"action":"close"}`) and review its rights. Then
   `{"action":"accept","name":"stone","confirm":true}` publishes
   `assets/generated/stone/stone.png` and its sidecar as a new directory,
   pushes one command onto the global undo stack, invalidates the Content
   Browser index, emits `EditorEvent::AssetImported` and posts a Notification
   Center notice. `editor.undo` removes the published PNG and sidecar
   (preserving unrelated files in the folder) and emits
   `EditorEvent::AssetDeleted`; `editor.redo` restores the exact bytes and
   `AssetId`. Acceptance also checks the `assets` permission. Existing content
   is retained. Normal content discovery/cook imports the new source.
   Provenance records provider/model/seed/license and prompt digest with
   reviewer `pending`; generation acceptance does not approve it for shipping
   provenance policy.
5. `{"action":"discard"}` drops the request, cancels any in-flight validation
   worker, and clears reviewed bytes. It does not stop a provider's external
   service job or delete the tool's own staging files. A late reply is ignored.
   A project change drops configuration, the stage and in-session history.
6. `{"action":"history"}` returns up to 64 in-session generation outcomes
   (`accepted`, `discarded`, `failed`) with prompt digests and never prompt
   text. `{"action":"providers"}` lists discovered external tools from the
   Tools host that declare callable methods, with their running status. Session
   and view actions stay off the global undo stack.
7. `{"action":"reveal","seq":3}` selects the asset that history entry 3 published
   in the Content Browser and returns `{"revealed":"assets/generated/stone/stone.png","seq":3}`.
   Only accepted entries of the current session can be revealed; any other `seq`
   fails with `generative_not_found`. Reveal is view state and never touches the
   undo stack.
8. `{"action":"quote","prompt":"A rough stone surface","seed":17}` asks the
   configured provider for an estimate before `start`. The tool call is
   `{quote: true, prompt, model, seed}` with a 30-second timeout. It does not
   start generation and it does not change what `start` sends. `start` still
   sends exactly `{prompt, model, seed}` with a 120-second timeout. Status then
   carries optional `estimate`: `{amount, currency, note?, text}`. `text` reads
   `The provider estimates 0.042 USD.` when the provider returned that amount.
   A provider that returns exactly `{path, license}` has no estimate; the quote
   succeeds, no estimate is stored, and `start` works as before. A tool error
   or an `estimate` that is not a decimal amount plus a 3-letter currency is
   `generative_quote_failed`. Providers without a `quote` action are unchanged:
   call `start` directly.

## The Generative assets window

The window mirrors the actions above, so a person and an agent see the same state:

- **Discovered provider** lists every tool in `.regia/tools/` with a callable
  method, as `title — method (running|stopped)`. Picking a row fills the provider
  tool and method fields; press **Configure** to apply them with the model. A
  stopped tool shows **Open Tools panel**, which selects that tool in the Tools
  panel (`editor.tool_panel {"tool":"my-provider"}`).
- **Review** shows the provider, method, model, seed, pixel size, PNG bytes,
  license label and the first 16 characters of the digest. **Copy digest** copies
  the full digest. **1:1 pixels** shows one image pixel per physical screen pixel
  in a scroll area instead of the fitted preview.
- **Accept as new asset** stays disabled until the asset name is set and **I
  reviewed this image and its rights** is checked. The check resets whenever a
  new image is staged. Agents give the same confirmation with `confirm:true`.
- Errors show a localized recovery line (the right column of the table below)
  and the machine code, for example `Error: generative_provider_failed`.
- **History** lists outcomes newest first; only visible rows are drawn.
  Accepted rows have **Reveal in Content Browser**, the same as the `reveal`
  action.

Every control is reachable with Tab, has an accessible name, follows the theme
colors and scales with `ui_scale`. Picker, review check, 1:1 view, digest copy
and reveal are view state; only **Accept as new asset** adds an undo entry.

For `start`, the tool must return exactly `{"path":".regia/generative/result.png","license":"CC0-1.0"}`.
A `quote` call may instead return `{"estimate":{"amount":"0.042","currency":"USD"}}`.
It writes that file before replying. The path must be a project-relative regular
PNG under `.regia/generative/`, with no symbolic links. License is a provider
label of 1–256 printable bytes, not an engine certification. PNG limit: 16 MiB,
4096 pixels per side, no animation. The editor validates and re-encodes it as
RGBA8 PNG. The review stage holds immutable bytes, so a provider file change
cannot replace the image you accepted. Publication retains the prompt digest,
not prompt text. API keys and model weights never enter generated assets.

Errors and recovery:

| Code | Recovery |
|---|---|
| `generative_bad_params` | Correct field types, action, string lengths, prompt or portable name. |
| `generative_no_provider` | Configure and launch a model-provider tool. |
| `generative_no_project` | Open a project before starting. |
| `generative_busy` | Accept or discard the current request/stage first. |
| `generative_provider_failed` | Inspect the external tool; no provider error text or secret is echoed. |
| `generative_bad_output` | Provider must return a valid bounded static PNG and license only. |
| `generative_bad_path` | Keep regular files and destinations inside the project, without symlinks. |
| `generative_confirmation_required` | Review, then explicitly set `confirm:true`. |
| `generative_not_staged` | Wait for a stage, or start a new request after project change/discard. |
| `generative_exists` | Pick a new asset name. |
| `generative_io` | Check project write access; staged bytes remain available for retry. |
| `generative_not_found` | Reveal only accepted entries from the current session's history. |
| `generative_quote_failed` | The quote result had no usable estimate. Generation was not started. |

`cargo test -p regia_editor --lib generative` drives a deferred test provider
through the normal dispatcher, reviews and publishes its PNG, checks provenance,
and checks cancellation, project changes, path/output errors, preview downsampling,
history capping and existing files.
`cargo test -p regia_editor --test generative_assets` verifies global undo/redo,
`ContentIndex` invalidation, `EditorEvent` emission, `NotificationCenter` notices,
off-thread worker validation and cancellation, bounded preview dimensions, session
history, provider discovery, and Tools menu / Command Palette / agent window open.
The same target drives the window headlessly at `ui_scale` 1.0, 1.5 and 2.0: every
state has named, unclipped, Tab-reachable controls; the picker, review gate, digest
copy and reveal stay off the undo stack; and error recovery text is localized in
English and German.
`cargo test -p regia_editor --test parity_nice_b generative` checks discoverability
and the opt-in default. No real service, key, GPU or golden is needed.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.generative_asset
```
