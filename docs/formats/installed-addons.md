# `installed-addons.toml`, format 1

The installed-add-ons record (ADR-15361), written at `<user dir>/installed-addons.toml` by
`regia plugin install` and `plugin.install`. It is a record of what was copied into
`<user dir>/extensions/`. It is not a signature. This file is not in
`docs/formats/format-hashes.ron`.

```toml
format = 1

[[addon]]
id = "sample_pack"
version = "1.0.0"
publisher = "Ada"
package_hash = "<blake3 hex>"
```

| Key | Meaning |
|---|---|
| `format` | integer, 1. A higher value is `manifest_too_new` and the file is left untouched. Any other value is `manifest_invalid`. |
| `[[addon]]` | one row per installed out-of-process add-on |
| `id` | the extension id |
| `version` | the package version, as text |
| `publisher` | the manifest publisher, or empty |
| `package_hash` | BLAKE3 hex of the package files |

A missing file is an empty record. A present file that is empty or does not parse is
`manifest_invalid` and is not overwritten. Unknown keys are refused.

`package_hash` is BLAKE3 over the regular files under the package root, in sorted
relative-path order. Each file contributes its `/`-separated relative path, a NUL, the byte
length as a little-endian `u64`, then the file bytes. A symlink is `path_escape` and is not
followed. A directory and an archive of the same files hash the same.

`regia plugin update` (and `plugin.update`) warns when `publisher` or `package_hash` differs
from the recorded row, and still installs. The warning text is `publisher changed from \`old\`
to \`new\`` and `package hash changed from \`old\` to \`new\``.
