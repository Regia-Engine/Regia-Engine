# Repository name checks

These repository tools are the agent surface for source and export policy. They operate on files
before publication; a running game's RPC server is not involved.

```sh
cargo xtask check-partner-names
cargo xtask check-partner-names --branch work branch example
cargo xtask check-public-names /path/to/export
cargo xtask public-export --rev HEAD --out /path/to/empty-export
cargo xtask public-export --check /path/to/export
```

`check-partner-names` scans tracked files (or files on disk when Git metadata is absent).
Repeat `--branch NAME` to validate proposed branch or file names instead. Development prose, release notes,
paths and branch names use generic project descriptions. The prohibited two-letter short code has no allowance in either check, including
lowercase vector/index bindings and suffixed identifiers. Use neutral identifiers and generic descriptions
such as “a partner game” in product text. Encoded binary data has a context exception.

`check-public-names DIR` scans the complete exported tree, including ignored files, file names,
symlink text and binary payloads. It never follows symlink targets. It uses the same matcher as
the export's name rule and has no development-prose allowance. The root `.git` and `target`
are skipped. Publishing also checks the requested snapshot message, branch and author before writing files.
A forbidden metadata name returns `snapshot_metadata_name`.

Both commands report `file:line` hits and exit 1 when names are found, 0 when clean. The
development command also exits 0 with an explicit “nothing to check” message when policy is
absent, as it is in a public snapshot; this is not a publication verdict. A malformed policy is
an error. The public command requires policy and fails on loading or filesystem errors.
The `xtask/partner-names.toml` policy
is private and excluded from public snapshots. A public checkout cannot claim a name-policy
pass until the publisher supplies that policy through its authorized private build environment.
`demo-package` also requires it: missing policy is `name_policy_missing`, unreadable or
malformed policy is `name_policy_invalid`; packaging stops before examining or building content.
The packaging marker subset covers the content project configured by that private policy,
not every project covered by the text scanner.

Frozen replay fixtures may be exported as whitespace-separated hex bytes with a `.hex` suffix.
The tests decode them, then verify the original lengths and hashes and call the real reader.
Wire signatures, versions, protocol strings and payload bytes are preserved. Encoding fixture
storage does not migrate the replay format.

The test-support build script materializes decoded replay fixtures under Cargo build output.
`regia_test_utils::replay_fixture_path(stem)` locates them for cross-crate protocol, path-security,
render-out and fuzz tests. Tests read the original bytes without writing into the source tree.

Both checks use the comment scanner's complete-identifier ranges across the entire source file.
Multiline strings and nested comments receive no identifier allowance. Public source-storage
filenames may be neutral, while decoded fixtures keep their historical runtime extensions.
Serialized schema identifiers use equivalent escaped literals so existing content still loads.
Unicode identifier prefixes and suffixes cannot hide a prohibited short code. Encoded-payload
exceptions apply only to file bodies; paths, snapshot metadata and symlink targets are checked
without that exception.

The library entry point `public_export::export` requires that policy before creating output,
just like the CLI. Low-level callers receive the same missing/invalid-policy errors.

A reviewed scrub that removes a private module or Cargo target across lines uses
`whole_file = true` with `code = true` and explicit `paths`. Unscoped rules and binary
rules cannot use this option. Ordinary rules keep their comment-aware line behavior;
rules spanning lines execute in their declared order between those line-based batches.

The `private_fixture_guide` publication rule rejects geometry guides that require excluded fixture
registries or reference-vector corpora.
