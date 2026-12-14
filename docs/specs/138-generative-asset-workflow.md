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
status as the agent. All actions are keyboard reachable. Project change drops
configuration and staged content; accepting into a different project is refused.
The editor pumps the provider reply off the call path in both windowed/headless
hosts, with a tracing span around potentially expensive PNG validation.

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
