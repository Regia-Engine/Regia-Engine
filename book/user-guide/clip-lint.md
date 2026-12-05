# Clip lint

Clip lint checks an animation before you cook it, and a cooked clip after you have one. It reports
evidence. It does not repair the clip.

## Source and cooked

A `.gltf` or `.glb` is a source. The check uses the same split names and the same channel classes
as the animation importer. An out-of-range split is reported before the importer clamps that range
into the clip. A finite rotation that is not zero is normalized when the clip is imported, so the
source check does not flag a non-unit quaternion. It does flag a non-finite sample and a rotation
whose length is zero, because normalizing a zero quaternion is not safe. Cubic tangents are
derivatives. Only the value between the tangents is a rotation, and a zero tangent is allowed.

A `.fckd` file is a cooked clip. The check reads the cooked-clip versions the loader already
accepts. It does not change that format. Cooked keys are already imported, so a cooked rotation
must be finite, non-zero, and a unit quaternion.

The same source findings are published with the other source-lint rows. The Problems list shows
them. A cook that fails on geometry warnings does not fail on these clip rows alone. A strict
validation does fail on any warning you have not suppressed.

## What it will not change

The check never writes the source or the cooked file. It does not resample keys, retarget a
skeleton, or edit a loop so that the first and last poses match. Those repairs stay manual.

A loop gap and a root-motion gap are checked only when you name a class and give that class a
tolerance. No class means no loop check and no root-motion check.

## Delivery

By default the importer delivers joint transforms and morph weights. A transform on a node that
is not a skin joint is recorded and marked unsupported. Turning on plain-node delivery changes
that mark. It does not drop the channel. Turning a class off marks those channels unsupported and
still lists them.

Required clip names are a separate check. This one reports whether the keys, the ranges, and the
targets are valid.

## In the editor

`asset.clip_lint` takes `path`, and optionally `settings`, `clip`, and `channel`. `clip` and
`channel` choose which clip the diagnostic examines. They do not move the clip timeline. See
[Clip lint (agents)](../agents/clip-lint.md) for the reason codes and the result fields.
