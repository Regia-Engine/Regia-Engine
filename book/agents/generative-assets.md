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
   `{prompt, model, seed}` to that tool through `editor.tool_call`, with a
   120-second timeout. Prompt limit is 4096 bytes. There is one outstanding
   request or staged image at a time; the seed defaults to 0. The editor does
   not promise the external model is deterministic for a seed.
3. `editor.generative_asset {}` reads `idle`, `pending`, `staged` or `failed`.
   A staged result reports width, height, canonical PNG bytes, BLAKE3 digest,
   license label, model and seed. It does not return or persist the prompt.
   Windowed and headless editor loops poll provider replies without waiting.
4. Inspect the PNG in Tools → Generative assets and review its rights. Then
   `{"action":"accept","name":"stone","confirm":true}` publishes
   `assets/generated/stone/stone.png` and its sidecar as a new directory.
   Acceptance also checks the `assets` permission. Existing content is retained.
   Normal content discovery/cook imports the new source. Provenance records
   provider/model/seed/license and prompt digest with reviewer `pending`;
   generation acceptance does not approve it for shipping provenance policy.
5. `{"action":"discard"}` drops the request/reviewed bytes. It does not stop
   a provider's external service job or delete the tool's own staging files.
   A late reply is ignored. A project change drops configuration and the stage.

The tool must return exactly `{"path":".regia/generative/result.png","license":"CC0-1.0"}`.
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

`cargo test -p regia_editor --lib generative` drives a deferred test provider
through the normal dispatcher, reviews and publishes its PNG, checks provenance,
and checks cancellation, project changes, path/output errors and existing files.
`cargo test -p regia_editor --test parity_nice_b generative` checks discoverability
and the opt-in default. No real service, key, GPU or golden is needed.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.generative_asset
```
