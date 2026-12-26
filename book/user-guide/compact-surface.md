# Compact agent surface

A small-context model can drive a prototype scene through four tools: look, query, act and undo. The tools are `compact.look`, `compact.query`, `compact.act` and `compact.undo`.

The feature is off unless the `regia_agent` dependency enables `compact-surface`. The methods stay unregistered until the host calls `install_compact_surface`. They do not appear in `agent.hello`'s method list before that call.

The scene is a set of named boxes with integer centers and half extents. It is separate from the entities in the level. Spawning a box does not spawn an entity, and undoing a batch does not undo an editor change.

## What each tool is for

Look lists the boxes. If the host has stored four thumbnails, look also reports the width, height and byte length of one packed image (front and side on top, top and perspective below). It does not return the pixels.

Query answers a question: the act grammar, how the built-in methods split across the four tools, the card for one method, the minimum gap between two boxes, or the outline of a planar cut through the boxes.

Act applies one change or a batch. The verbs are `spawn`, `move` and `remove`. A batch either applies every act or restores the scene to the bytes from before the batch. A successful batch leaves a checkpoint.

Undo pops that checkpoint and puts the boxes back. The boxes match the checkpoint byte for byte.

## A local model

Query with `kind` set to `gbnf` returns a grammar of one act. A runtime that constrains output to a grammar (llama.cpp or an sglang grammar) can load that text so the model emits a single `spawn`, `move` or `remove` object. Keys stay in a fixed order, integers have no leading zeros, and half extents are at least 1. The engine still checks the call: an id longer than 16 characters, a coordinate outside `±1000000`, or an unknown field is refused, and a failed batch does not keep a partial edit.

The agent page `book/agents/compact-surface.md` lists every parameter, result field and error code.
