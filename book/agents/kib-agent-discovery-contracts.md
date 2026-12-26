# Agent discovery contracts

How an agent learns the method list, reads a guide, receives an image, and authenticates to the
MCP HTTP endpoint.

## Combined method reference

`cargo xtask manual` writes `book/reference/agent-methods.md` from
`regia_agent::schema::METHODS` and `regia_agent::schema::RELEASE_HOST_METHODS`. The four editor
release methods are in that second table, not in `schema::METHODS`, and the page lists each one
once:

| Method | Guide | Example params | Error code |
|---|---|---|---|
| `release.verify` | [Release verify and diff](release-verify-diff.md) | `{"dir":"release"}` | `release_dir` |
| `release.diff` | [Release verify and diff](release-verify-diff.md) | `{"new":"new","old":"old"}` | `release_input` |
| `release.sign_status` | [Release signing](release-sign.md) | `{"dir":"release"}` | `release_dir` |
| `release.upload_dry_run` | [Release signing](release-sign.md) | `{"config":"host.toml","dir":"release"}` | `release_dir` |

Each is permission `read` and does not mutate. The page's contract row also shows cost `light`.
The example cell is the compact JSON of the contract example. `serde_json` sorts object keys, so
`release.diff` prints `new` before `old` and `release.upload_dry_run` prints `config` before `dir`.
`agent.schema` still returns only the runtime table.

The method table has a Lifecycle column: `stable`, `experimental` or `deprecated`.

## Lifecycle flags

`regia_agent::schema::method_lifecycle` reads `METHOD_LIFECYCLE`. Every method's schema JSON
includes both booleans. A name with no row is stable, so both are `false`.

```json
{ "deprecated": false, "experimental": false }
```

Two probe names are not protocol methods. Calling either is `unknown_method`:

| Name | Flag |
|---|---|
| `agent.lifecycle_probe` | `experimental` |
| `agent.lifecycle_retired` | `deprecated` |

The API reference viewer uses the same flag as the entry badge (`experimental` or `deprecated`).
A stable method has no badge. Reflected types, fields and variants keep their own
`EditorStatus` badges.

## Parse errors and the guide topic

`sequence.player` with `action: "load"` and a `seq_ron` or `shots_ron` value that is not a
sequence or a shot list answers `bad_sequence` or `bad_shots`. The hint names the guide topic
and the MCP tool:

```text
read agent.guide topic `sequence_player` (MCP tool `guide`)
```

Read it with `agent.guide` topic `sequence_player`, the MCP tool `guide`, or the resource
`regia://guide/sequence_player`. The topic text is the same parameter guide. A refused parse
does not spawn a player.

## MCP image content

The protocol JSON for an image tool still carries the PNG as base64 (`png_base64`, or
`diff_png_base64` for `compare_images`). On the MCP wire the answer is an image content block
and a text caption, not that JSON:

```json
{"type":"image","data":"<base64 PNG>","mimeType":"image/png"}
```

```json
{"type":"text","text":"Screenshot: 1x1"}
```

This applies to the tools `screenshot`, `capture_sequence`, `contact_sheet` and
`compare_images`, and to `call_tool` when `arguments.name` is one of those tools. The tool name
`call_tool` itself has no PNG field. `png_key_of_tool("call_tool")` is empty.

Captions:

| Tool | Text |
|---|---|
| `screenshot` | `Screenshot: <width>x<height>` |
| `capture_sequence` | `Sequence strip: <frames> frames, <width>x<height>` |
| `contact_sheet` | `Contact sheet: <angles> views, <width>x<height>` |
| `compare_images` | `SSIM <ssim>, max channel diff <n> (difference image; <width>x<height>)` |

A known non-image tool, including an editor host tool such as `save_level` whose result is
ordinary JSON, stays a text block of that JSON. An unknown `call_tool` name is refused only
when the result carries a PNG field, so a successful editor call is not turned into an error.

## HTTP authorization

The MCP HTTP endpoint accepts an `Authorization` scheme of `Bearer` in any ASCII case
(`Bearer`, `bearer`, `BEARER`, `BeArEr`). Whitespace between the scheme and the token is
ignored. The token is compared exactly, in constant time. Another scheme (`Basic`, `Token`,
`Digest`), a wrong token, an empty token, or a second `Authorization` header is `401`
`unauthorized`. The challenge header stays `WWW-Authenticate: Bearer`.

## Error codes

| Code | When |
|---|---|
| `bad_sequence` | `sequence.player` load: `seq_ron` or `sequence` is not a sequence |
| `bad_shots` | `sequence.player` load: `shots_ron` or `shots` is not a shot list |
| `unknown_method` | `call_tool` has no `arguments.name`, or the name is unknown and the result carries a PNG field |
| `retired_method` | the `call_tool` target is deprecated and the result is an image or carries a PNG field |
| `bad_image` | an image tool's image field is not base64 of its type (PNG signature `89 50 4E 47 0D 0A 1A 0A`, JPEG `FF D8 FF`) |
| `unauthorized` | the MCP HTTP `Authorization` scheme or token was refused |

## Known issues

KIF-0088, KIF-1947, KIF-2162, KIF-2491 and KIM-008 are closed by the contracts on this page.
No shipping method is marked experimental or deprecated. The two lifecycle probe names are fixtures.
