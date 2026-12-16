# 138 — Model-driven asset creation (P-372)

Status: first-slice contract, v1 (12-02 O-PARITY ruling).

This is an editor workflow calling a user-configured model provider. Regia ships
no model weights, service account, API key, hosted endpoint, provider SDK or new
network dependency. An external editor tool (spec 23 tool protocol) implements
a provider method and handles its own network authentication outside the project.
Its manifest, launch, scoped calls, timeout and cancellation use the existing
Tools host. The editor never asks for, persists or forwards provider credentials.
No provider-specific assumptions enter a content format.

First slice: generate one PNG texture into a review stage, inspect it, then
explicitly accept it as a new source asset. Mesh/audio/multimodal generation,
streaming, revisions to existing assets and provider catalogs are later slices.
A configured provider is `{tool, method, model}` in editor memory, not a project
file. The provider method receives `{prompt, model, seed}` through
`editor.tool_call` and answers `{path, license}`. `path` must name a regular PNG
under the project's `.regia/generative/` staging root. `license` is a bounded
provider-supplied label shown for review; Regia does not certify its meaning.
The tool is trusted native/out-of-process code with the trust limits of spec 57.
The user must review the provider and the rights of each output.

`editor.generative_asset` actions (tools permission):
- `configure`: require a nonempty tool id, method and model, each <=128 bytes;
  clear configuration with `clear:true`. Credentials/unknown fields are refused.
- `start`: require a nonblank prompt <=4096 bytes, optional u64 seed (default 0)
  and a configured provider. One request at a time. Dispatch the tool call with
  a 120-second timeout and return pending immediately. A project must be open.
- `status` (default): nonblocking poll of the deferred response. Report idle,
  pending, staged or failed; never return prompt text or credentials. On stage,
  include provider/model/seed, dimensions, byte count, content digest and license.
- `discard`: drop the pending reply or reviewed bytes. Provider work may finish
  externally; its later reply is ignored and its staging file is not deleted.
- `accept`: require `confirm:true`, assets permission, an unchanged project and a
  portable new `name`. Atomically publish a new folder
  `assets/generated/<name>/` containing `<name>.png` and its `.meta`; never replace
  an existing asset. On success normal import/cook discovery handles that source.

The editor caps staged PNG bytes at 16 MiB and dimensions at 4096 per side before
decode; reject animation, truncated/corrupt data, out-of-project paths, symlinks
and unrecognized result fields. Decode/re-encode to a canonical RGBA8 PNG so
unchecked ancillary data is not published. Staged bytes are an immutable in-memory
snapshot; modifying the provider file after review cannot alter accepted bytes.
Prompt text is not persisted. Provenance uses existing `.meta` fields: generator
`model-provider`, tool `generator`, model, seed, pending reviewer, and extension
keys for provider tool, method, license and prompt BLAKE3 (never prompt text).
No frozen format or dependency change and zero model-weight bytes in a package.
The release report records measured build size (or the exact measurement owed),
source size and model payload size separately, not an invented binary delta.

The Tools panel links to a Generative assets window with the same controls and
status as the agent, and `Tools ▸ Generative assets…` plus Command Palette
`window.generative_assets` open the same window. All actions are keyboard
reachable. Project change drops configuration, staged content and in-session
history; accepting into a different project is refused. The editor pumps the
provider reply off the call path in both windowed/headless hosts, with a tracing
span around PNG validation. Images larger than 128 pixels per side or 64 KiB
validate on a background worker thread with progress reporting and cancellation,
producing a bounded RGBA8 preview thumbnail (at most 512 pixels per side) so
UI rendering never decodes PNG bytes on the main thread.

Accepting a staged texture pushes one command onto the editor's single global
undo stack (`PublishGeneratedAsset`), invalidates the Content Browser index,
emits `EditorEvent::AssetImported` and posts a notice through the editor's
Notification Center. Undoing removes the published PNG and `.meta` (preserving
any unrelated files added to the folder), invalidates the Content Browser index
and emits `EditorEvent::AssetDeleted`; redoing atomically restores the exact
bytes and `AssetId`. Session-local actions (`configure`, `start`, `discard`,
`history`, `providers`, `open`, `close`) stay off the undo stack.

Additional `editor.generative_asset` actions (tools permission, read-only/view):
- `history`: returns bounded in-session attempts (cap 64; outcomes `accepted`,
  `discarded`, `failed`, with prompt digest and never prompt text).
- `providers`: lists valid discovered tools from the Tools host that declare
  callable methods, along with their running status.
- `open` / `close`: toggles the Generative assets window view state.
- `reveal` with `seq`: selects the published asset of an `accepted` history entry
  in the Content Browser (its folder opens and the asset is marked selected). A
  `seq` with no entry, or an entry that is not accepted, fails with
  `generative_not_found`. View state only; never on the undo stack.

Window (review UI). The window holds, top to bottom:
- Provider: a picker listing each discovered tool method as `title — method`
  with a running or stopped badge; choosing one fills the tool and method fields
  (the model field stays free text). The three fields stay editable by hand.
  When the chosen tool is discovered but not running, an `Open Tools panel`
  button selects it in the Tools panel (the `editor.tool_panel` method).
  `Configure` and `Clear provider` follow.
- Request: prompt, seed, `Generate texture`, the localized phase and the
  validation progress bar.
- Review (only while staged): dimensions and bytes; provider tool, method,
  model, seed and license; the first 16 digest characters with `Copy digest`
  (full digest to the clipboard); the preview with a `1:1 pixels` toggle (off:
  fit to at most 16 widget rows, clamped to 192–512 points; on: one preview
  pixel per physical screen pixel, inside a scroll area); the new asset name;
  an explicit `I reviewed this image and its rights` checkbox; and `Accept as
  new asset`, disabled until the box is checked and the name is nonblank. The
  checkbox clears whenever the staged digest changes, so a new result always
  needs a new review. Then `Discard request/result`.
- Errors: a failed phase or a refused action shows a localized recovery line
  for the error code (the same recovery the agent page tables), and the code.
- History: newest first, drawn with a row-virtualized scroll area. Each row
  shows the outcome badge, sequence number, model, seed and dimensions;
  accepted rows add `Reveal in Content Browser` (the `reveal` action).

Picker choice, zoom, review checkbox, copy and reveal are view state and never
touch the undo stack. Every control is named for assistive technology, reachable
with Tab, colored from theme tokens and laid out without clipped text at UI
scales 1.0, 1.5 and 2.0. Discovery is read once per frame from the Tools host's
cached scan; the history list draws only visible rows.

Acceptance: no provider is configured by default; malformed config and unknown
fields fail. A test provider handles a request through the ordinary deferred tool
method and returns a tiny PNG; stage, inspect, accept and parse provenance.
Corruption, excessive sizes, path escape, symlink, missing license, provider errors
and cancellation must publish nothing. Accept without confirmation, duplicate
name, or project change must preserve staged bytes and existing content. Repeated
accept must not duplicate an asset. No real credential, network model service,
GPU or golden image is needed for this first-slice acceptance.

Source: original composition of Regia's existing editor tool protocol, project
path policy, PNG source import and provenance/review rules. No outside algorithm
or model implementation is copied.
