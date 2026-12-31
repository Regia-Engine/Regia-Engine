# Check export round trips from automation

Run the repository check on a Linux build host. It writes a versioned JSON report
that an agent can read without starting a game or opening an editor.

```sh
cargo xtask export-roundtrip --out target/export-roundtrip/report.json
```

Check the exit status and read the report from this run. Require `version` 1
and look up each entry in `formats` by `format` (`gltf`, `obj`, `usd`).
A nonzero exit with no new report means the command could not finish.
For a failed row, record its `code`, `note` and the failing entries in `tools`.
Keep the inputs for diagnosis by adding `--work` with a fresh directory.

A passing re-import can still have skipped tools. Report those skips separately.
To check importers alone, add `--no-path`. To exercise specific validators,
combine that switch with `--tools-dir` pointing to the trusted tools directory.
See [Export round-trip check](../how-to/export-roundtrip.md) for the complete
code list and the criteria for a passing render.

## Reading a skipped tool

With `--no-path` and no tools directory, the OBJ row contains this entry in `tools`.

```json
{"tool":"f3d","status":"skip","code":"tool_missing","note":"tool missing"}
```

If the OBJ row says `pass`, the importer found the sample triangle. This tool
entry means the run has no evidence about how the OBJ looks in the viewer.
To require that evidence, check for `status` equal to `pass` on the `f3d` entry
for each required format. Use the stable codes for automation. The text in
`note` is for diagnostics.
