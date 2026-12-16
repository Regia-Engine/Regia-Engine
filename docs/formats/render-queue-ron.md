# `.render_queue.ron`: batch sequence render queue (v1)

Spec: `docs/specs/12-assets.md` § 4a (versioning). Code: `regia_agent::render_queue` (`RenderQueue`).
Example: [`render-queue.example.ron`](render-queue.example.ron).
Agent guide: `book/agents/render-queue.md`.

A `.render_queue.ron` document stores an ordered list of sequence render jobs that run one at a time
in the editor's **Render Queue** panel or headless through `regia render --queue <file>`.

## Versioning

`version` is a `u32` (current: `1`, format batch 4, ADR-14896). Version `0` is rejected with
`render_queue_invalid`; a version greater than `1` is rejected before body parse with
`render_queue_version`. `cargo xtask check-formats` tracks the schema under `render-queue`, and
`regia upgrade-project` lists `.render_queue.ron` files under `render-queue`.

## Fields

- `version: u32`: format version (`1`).
- `name: String`: display name of the queue (default `"queue"`).
- `entries: Vec<RenderQueueEntry>`: up to `256` ordered entries. Each entry contains:
  - `name: String`: label for the entry (falls back to the source stem when empty).
  - `enabled: bool`: whether the entry runs when executing the queue (default `true`).
  - `source: RenderQueueSource`:
    - `Sequence(path)`: project-relative `.seq.ron`.
    - `JobFile(path)`: project-relative `.render_job.ron`.
  - `level: Option<String>`: optional project-relative `.level.ron` or `.level.d` loaded by
    headless CLI runs.
  - `overrides: RenderQueueOverrides`: optional per-entry overrides (`out`, `path`, `format`,
    `start`, `end`, `width`, `height`, `fps`, and `bindings`).

## Validation and conflict rules

- All paths must stay inside the project root (no leading `/` or `..`).
- `format` must be one of `png`, `exr`, `raw`, `webm`, `ffv1`, `prores`, `dnxhr`.
- `width` and `height` must be in `1..=16384`; `fps` must be in `1..=1000`.
- When `end` is set, `end` must be strictly greater than `start` (default `0`).
- Before starting a queue run, enabled entries are checked for output folder + file pattern + format
  collisions; any conflict refuses the run before rendering begins.
