# Release evidence

A release is published only with proof that its named scenarios ran against its files. A **scenario catalog**
names the scenarios, an **evidence file** in the release directory records each result with the digests of the
files it ran against, and `regia release upload` refuses the release when the two do not agree with the release
manifest (spec 21 § 9.1, ADR-16774).

```bash
regia release evidence record <dir> --scenario NAME --result pass|fail [--artifact FILE]... [--scenarios FILE] [--json]
regia release evidence check <dir> [--scenarios FILE] [--json]
regia release upload <dir> --backend <backend> [--scenarios FILE] [--require-evidence] ...
```

`--scenarios` defaults to `release-scenarios.toml` in the working directory. `<dir>` is the directory
`regia release` writes: the files, their manifests and, for an engine release, `SHA256SUMS`.

## The catalog

```toml
release_scenarios = 1                # version of this file

[[scenario]]
name = "fresh-install"               # lowercase ASCII letters, digits and `-`
description = "Install into an empty folder and start"

[[scenario]]
name = "update-in-place"
description = "Update an older install and keep its settings"

[[scenario.fixture]]
path = "fixtures/old-install.bin"    # relative to the catalog's folder
sha256 = "cba06b5736faf67e54b07b561eae94395e774c517a7d910a54369e1263ccfbd4"
```

A fixture is an input the scenario needs, pinned by its SHA-256. Unknown keys, repeated names, paths that leave the
catalog's folder and digests that are not 64 lowercase hex digits are refused (`evidence_catalog_invalid`). Keep the
catalog in the project's repository, beside the scripts that run the scenarios.

## Recording a result

Run the scenario against the finished release directory, then record it:

```bash
regia release evidence record dist/release --scenario fresh-install --result pass
regia release evidence record dist/release --scenario update-in-place --result pass --artifact core.tar.zst
```

`record` runs nothing itself. It hashes the scenario's fixtures again and refuses one that is not the pinned file
(`evidence_fixture_mismatch`). It hashes every named release file and refuses one whose digest is not the listed one
(`evidence_digest_mismatch`). Without `--artifact` the result covers every listed file. Recording a scenario again
replaces its earlier result. Results recorded for another tag or commit are dropped, and the command names them.

The result goes to `release-evidence.json` in the release directory, the frozen format `release-evidence` v1
([`docs/formats/release-evidence.md`](../../docs/formats/release-evidence.md)). It is uploaded with the release.

**One checksum.** The digests in the evidence, in the release manifests and in this check come from one function,
`regia_release_chunks::release_checksum` (SHA-256 of the file, lowercase hex).

**What it does not prove.** The evidence is a record, not a signature: whoever can write the directory can write a
result. It shows that results exist, that they passed and that they belong to exactly these files. Who published the
files is the job of the [signatures](release-sign.md).

## Checking

`check` compares the catalog, the evidence, the listing and the files on disk, and prints every problem. The
release is complete when each catalog scenario has a passing result with the pinned fixtures and the listed digests,
and each listed file is covered by at least one scenario.

Exit codes: 0 when the evidence is complete, 1 when it is refused, 2 when an input cannot be read.

```text
release evidence refused: 1 problem(s)
  [evidence_scenario_missing] update-in-place: no result is recorded
```

`--json` prints `ok`, `release_dir`, `scenarios`, `problems` (`[{code, scenario, message}]`, `scenario` empty for a
problem of the whole release) and `problem_count`.

## The upload gate

`regia release upload` runs the same check before it contacts a backend or copies a file, with `--dry-run` too:

| Catalog | Evidence file | `--require-evidence` | Outcome |
|---|---|---|---|
| found | any | either | Checked. A problem refuses the upload with that problem's code. |
| none | present | either | Refused, `evidence_no_catalog`: evidence that cannot be checked is not evidence. |
| none | none | set | Refused, `evidence_no_catalog`. |
| none | none | not set | Uploaded, and the output says `release evidence not checked: no scenario catalog`. |

A release script passes `--require-evidence`, so a missing catalog cannot turn the gate off. A publish script that
does not use `regia release upload` runs `regia release evidence check <dir>` after it wrote `SHA256SUMS` and before
its first upload, and stops on a non-zero exit code.

## Agent method

`release.evidence` is an editor-host method (ADR-10356), like the other `release.*` methods: the editor and its
headless agent host answer it. It takes `dir` and `scenarios` (the catalog file), both required. Permission `Read`;
nothing is written. It answers `{ ok, release_dir, scenarios, problems, problem_count }`. A release with missing or
wrong evidence answers success with `ok` false. An input that cannot be read is an error with its code: `F0002` (a
missing or mistyped param), `release_dir`, or an "error" row below. There is no method that records a result or
uploads; use the CLI.

## Codes

| Code | Kind | When |
|---|---|---|
| `evidence_missing` | problem | The release has no `release-evidence.json`. |
| `evidence_invalid` | problem | The file is not a `release-evidence` document, or is over 16 MiB. |
| `release_evidence_newer` | problem | The file has a `format_version` above 1. |
| `evidence_stale` | problem | The evidence is for another tag or commit, records other fixtures than the catalog pins, or names a scenario the catalog does not have. |
| `evidence_scenario_missing` | problem | A catalog scenario has no result. |
| `evidence_failed` | problem | The recorded result is a failure. |
| `evidence_digest_mismatch` | problem | A recorded digest is not the listed one or not the one on disk, or the file is not listed. `record` refuses with it too. |
| `evidence_uncovered` | problem | A listed file was in no scenario's run. |
| `evidence_no_catalog` | error | The upload needs a catalog and has none. |
| `evidence_catalog_invalid` | error | The catalog cannot be read or parsed. |
| `evidence_scenario_unknown` | error | `record --scenario` is not in the catalog. |
| `evidence_fixture_mismatch` | error | A fixture on disk is not the pinned file. |
| `evidence_no_listing` | error | The directory has neither a release manifest nor `SHA256SUMS`. |
| `release_manifests_disagree` | error | Two manifests name different tags or commits, or list different digests for one file. |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

Host methods outside the runtime schema (the `agent-examples` check does not read this block):

```text
release.evidence {"dir": "<dir>", "scenarios": "<file>"}
```
