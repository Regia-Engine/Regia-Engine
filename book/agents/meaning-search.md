# Meaning search

ADR-13135, ADR-13623. Code: `regia_editor::meaning_search`, and the meaning provider of `regia_editor::universal_search`.

Meaning search finds assets by what you describe in words. `a huge rock` finds `props/boulder_large.glb` and
`props/smallPebble02.glb` even though neither name contains "rock"; `something to light a room` finds
`props/oil_lantern.glb`. Assets are ranked by how close their meaning is to the description, not by shared letters.

## Turning it on

Meaning search is **off by default**. Turn it on in Preferences (Search: **Meaning search**) or with

```json
{"method": "editor.prefs_set", "params": {"values": {"search.meaning.enabled": true}}}
```

| Preference | Kind | Default | Effect |
|---|---|---|---|
| `search.meaning.enabled` | bool | false | the meaning provider takes part in universal search, and `editor.meaning_search` answers |
| `search.meaning.provider` | choice `local`, `command` | `local` | what turns descriptions and asset names into meaning; only the owner sets it (`editor.prefs_set` refuses it with `pref_owner_only`) |
| `search.meaning.command` | text | empty | the program the `command` provider runs, with its arguments; only the owner sets it |

The `local` provider runs inside the editor and sends nothing anywhere: no network, no other process. It reads asset
paths and authored tags from the Content Browser's index and no file contents.

While meaning search is off, the **Meaning** group of universal search (shown by `d:`) has a **Turn on in
Preferences** button: it opens Preferences with `search.meaning` in the search field. It changes no preference itself
and adds nothing to the undo history; Tab reaches it like any other button and Enter or Space presses it.

## The command provider

With `search.meaning.provider` set to `command`, the vectors come from a program the owner names in
`search.meaning.command`, for example a local embedding model behind a small script. Nothing runs and nothing is sent
until the maintainers set both preferences; what the program does with its input (stay on the machine or call a service)
is the owner's choice. The command line is split at whitespace; double quotes keep an argument with spaces together
(`"/opt/my embedder/run" --model small`).

The editor starts the program once per request on a worker thread, never in a frame. Each request is one JSON object on
the program's standard input:

```json
{"protocol": "regia.meaning/1", "kind": "assets", "texts": ["props/boulder_large.glb (mesh) biome=desert", "…"]}
```

- `kind` is `query` (one text: the description) or `assets` (at most 32 texts, `meaning_search::BATCH`).
- An asset's text is its project-relative path, its asset type in parentheses, then its authored tags as `key=value`
  (`meaning_search::asset_text`).

The program writes one JSON object to its standard output and exits with status 0:

```json
{"vectors": [[0.12, -0.5, 0.33], [0.9, 0.01, -0.2]]}
```

One vector per text, in the same order, every vector the same length (1 to 4096 values), every value a finite number.
The editor normalizes the vectors and ranks by cosine like the local provider. Standard error is ignored. An answer
larger than 64 MiB, a program that does not answer within 60 seconds (it is stopped), a non-zero exit, or an answer
that breaks these rules fails the search with `meaning_provider_failed`; the next search asks the program again.

The model id is `command-` and 16 hex digits of a hash of the command line, so a new command refills the cache. The
worker asks for the query's vector first, then for every asset whose vector is not cached, in index order. Universal
search shows "Computing meaning: N of M assets" in the group while it works and fills the group in when the vectors
are ready; `editor.meaning_search` reports the same with `status` and `progress`, or waits with `wait: true`.

The program receives English text: the concept table and stop words of the local provider are English, and asset
texts are paths and tags as written. Other languages are not handled yet.

## How the local provider ranks

Each description and each asset path becomes a sparse vector of weighted features, and the score is the cosine of the
two vectors (0 to 1):

- **Words.** Text is split at separators, at lower-to-upper case turns (`smallPebble` → `small`, `pebble`) and at
  digits; one-letter words, numbers and common stop words (`a`, `the`, `to`, `something`, …) are dropped, and plurals
  are folded (`rocks` → `rock`, `boxes` → `box`). An asset's file name counts fully, its folders at half weight and
  extra suffixes (`.level.ron`) at less; its asset type (`mesh`, `texture`, `audio`, `level`, …) is a word too.
- **Concepts.** A built-in table maps words to about forty concepts (`boulder`, `pebble`, `stone` and `rock` share
  *rock*; `huge`, `large` and `giant` share *large*; `lantern`, `lamp` and `light` share *light*). Shared concepts are
  what lets a description match a name that has none of its words.
- **Spelling.** Character trigrams of each word, at a quarter weight, so near spellings (`lantrn`, `lanterne`) keep
  part of their weight.
- **Tags.** The values of an asset's authored tags (`config/asset_tags.ron`; the automatic `ext` and `folder` tags
  repeat the path and are left out) add their words at file-name weight (1.0), so a crate tagged `look = "mossy boulder"` matches
  `a huge rock`. Tags come from the content index's facts, which a worker reads; until they are read, assets are
  described by their paths alone and the search refreshes once they arrive.

Hits need a cosine of at least 0.12 (`meaning_search::MIN_SIMILARITY`); `score` is the cosine × 1000, rounded.
Ties are ordered by path, so the same query over the same index always gives the same order.

Vectors of assets are cached for the session (`MeaningCache`, at most 200 000 entries), by path, or by path and a hash
of the authored tags when the asset has any, so a tag change makes a new vector; a change of provider model empties
the cache. In universal search, an asset with no cached vector costs 4 of the frame's 2048
steps ([Bounded work](universal-search.md#bounded-work)) and a cached one costs 1.

## In universal search

With meaning search on, **Search everything** (Ctrl+T) shows a **Meaning** group: the query's plain words (prefix and
filter tokens removed) ranked against the asset index. The prefix `d:` limits the search to it (`d: a calm song`). A
query with filter tokens (`type:`, `ext:`, `-word`, …) leaves the group out. Rows preview and commit like asset rows.
While meaning search is off the group is left out, and `d:` alone shows the group with the note "meaning search is
off". `editor.search { providers: ["meaning"] }` reaches the same group.

Changing the meaning search preferences refreshes an already open search on its next frame. Turning it off stops
further embeddings and clears its results; an explicit `d:` query then shows the off-state note.

## `editor.meaning_search`

`editor.meaning_search { query, limit?, explain?, wait? }` ranks the open project's assets against `query` and returns

```text
{ query, terms, provider, model, assets, matches, computed, cached, min_similarity, status,
  progress: { done, total }, facts, note,
  hits: [{ index, path, name, type, score, similarity, shared?: { terms, concepts } }] }
```

- `terms`: the query's words after splitting, stop words and plural folding.
- `provider`, `model`: the provider in use (`local` or `command`) and its model id (`local-1`, or `command-` and a
  hash of the command line).
- `assets`: how many assets were compared; `matches`: how many reached `min_similarity` (the hits are the best
  `limit` of them); `computed`: vectors computed by this call (the rest came from the cache); `cached`: cache size after
  the call.
- `status`: `"done"`, or `"computing"` while the command provider's worker is still making vectors (the hits then
  cover only the assets it has finished); `progress`: assets whose vectors are made, of all assets.
- `facts`: `"ready"` when assets were described with their tags, `"reading"` while the index's worker reads them
  (ask again, or pass `wait: true`), `"none"` when there is no index.
- `wait: true` blocks until the tags are read and the command provider's worker is done (at most 30 seconds), so one
  call returns the full ranking. Default false.
- `note`: `"no asset index (open a project)"` when there is no asset index, else null.
- `explain: true` adds `shared` to each hit: the words and the concepts it has in common with the query.

`limit` is 1 to 200 (default 20). Read-only; permission `read`.

```json
{"method": "editor.meaning_search", "params": {"query": "a huge rock", "limit": 5, "explain": true}}
```

Over the ten-asset index of the module's tests (abridged; floating-point values rounded for readability):

```json
{"query": "a huge rock", "terms": ["huge", "rock"], "provider": "local", "model": "local-1", "assets": 10,
 "matches": 3, "computed": 10, "cached": 10, "min_similarity": 0.12, "status": "done",
 "progress": {"done": 10, "total": 10}, "facts": "ready", "note": null,
 "hits": [{"index": 0, "path": "props/boulder_large.glb", "name": "boulder_large.glb", "type": "mesh",
           "score": 313, "similarity": 0.312833, "shared": {"terms": [], "concepts": ["large", "rock"]}}, "…"]}
```

## Errors

| Code | Meaning |
|---|---|
| `meaning_search_off` | `search.meaning.enabled` is off; the hint is the `editor.prefs_set` call that turns it on |
| `meaning_provider_unavailable` | `search.meaning.provider` names a provider this editor cannot run, or it is `command` and `search.meaning.command` is empty |
| `meaning_provider_failed` | the command provider's program failed: it could not start, exited non-zero, timed out, or answered something other than one valid vector per text; the message says which |
| `bad_query` | `query` is missing, not a string, longer than 1024 bytes, or has no words left after stop words |
| `bad_limit` | `limit` is not a whole number from 1 to 200 |
| `bad_explain` | `explain` is not true or false |
| `bad_wait` | `wait` is not true or false |

See also [universal search](universal-search.md) and [editor preferences](editor-preferences.md).
