# `release-evidence.json` (release scenario results, format 1)

Owner: `regia_release_chunks` (`evidence`, ADR-16774; registered as `release-evidence`). One JSON document in a
release directory. `regia release evidence record` writes it, `regia release evidence check`, `regia release upload`
and the agent method `release.evidence` read it. `regia upgrade-project` lists it and leaves v1 in place.

Example (`docs/formats/release-evidence.example.json`, the writer's output for a one-file release and a two-scenario
catalog):

```json
{
  "format_version": 1,
  "tag": "v1.0.0",
  "source_commit": "0123456789abcdef0123456789abcdef01234567",
  "scenarios": [
    {
      "name": "fresh-install",
      "result": "pass",
      "fixtures": [],
      "artifacts": [
        {
          "asset": "core.tar.zst",
          "sha256": "0d45f5fd462b8c70bffb10021ac1bcff3f58f29b1faf7568595095427d42812c"
        }
      ]
    },
    {
      "name": "update-in-place",
      "result": "pass",
      "fixtures": [
        {
          "path": "fixtures/old-install.bin",
          "sha256": "cba06b5736faf67e54b07b561eae94395e774c517a7d910a54369e1263ccfbd4"
        }
      ],
      "artifacts": [
        {
          "asset": "core.tar.zst",
          "sha256": "0d45f5fd462b8c70bffb10021ac1bcff3f58f29b1faf7568595095427d42812c"
        }
      ]
    }
  ]
}
```

| Field | Meaning |
|---|---|
| `format_version` | 1. A newer document is refused with `release_evidence_newer`. |
| `tag` | The release tag of the manifests. Empty when the release has only a `SHA256SUMS`. |
| `source_commit` | The commit the manifests name. Empty when the release has only a `SHA256SUMS`. |
| `scenarios` | One entry per recorded scenario, sorted by name; names are unique. |
| `scenarios[].name` | The scenario's name in the catalog: lowercase ASCII letters, digits and `-`. |
| `scenarios[].result` | `pass` or `fail`. |
| `scenarios[].fixtures` | `path` (relative to the catalog's folder, `/` separated) and `sha256` of each input. |
| `scenarios[].artifacts` | `asset` (the release file's name) and `sha256` of each file the scenario ran against. |

Every digest is SHA-256 as 64 lowercase hex digits, from the function that writes the manifests' digests
(`release_checksum`). Unknown fields are refused. Files are at most 16 MiB. The writer emits pretty JSON (two-space
indent), fields in the order above and a final newline; `canonical_evidence_json` writes that form back. The schema
fingerprint `cargo xtask check-formats` hashes is
`format_version,tag,source_commit,scenarios{name,result,fixtures{path,sha256},artifacts{asset,sha256}}`.

Frozen: a field change bumps `format_version`, with a migrator, an `upgrade-project` row, a corpus file
(`crates/regia_agent/tests/fixtures/format-corpus/release-evidence/`), the fuzz tests of the reader
(`crates/regia_release_chunks/tests/evidence_fuzz.rs`) and the `format-hashes.ron` row.
