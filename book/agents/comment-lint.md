# Comment lint

A comment in engine code says what the code does and the technical reason why. `cargo xtask comment-lint` lists the comment lines that carry anything else: who decided or asked for a change, which tool or account wrote it, review and audit history, decision dates, commit SHAs and release history.

This is repository tooling. It adds no engine API and no agent method. The rule is `docs/04-conventions.md` § 16 (ADR-12214). Process notes belong in commit messages, work reports and `docs/progress.md`.

## Run it

```text
cargo xtask comment-lint [--check] [--by-dir] [--rule ID] [--path PREFIX]
```

It reads every comment (`//`, `///`, `//!`, `/* */`, nested block comments) of the first-party `.rs` and `.wgsl` files, the same files `cargo xtask spdx` covers, plus WGSL comments (`//` and nested `/* */`) inside embedded WGSL string literals in `.rs` files (ADR-16633). Non-WGSL string, raw-string, byte-string, C-string and character literals are not comments. Test inputs under `tests/**/fixtures/` are skipped.

Each hit is one line: `path:line: [rule] `words`: comment text`. The last line counts the hits per rule. Without `--check` the exit code is 0. With `--check` it is 1 when any hit remains. `--by-dir` prints the hit count per crate directory instead of every hit. `--rule ID` and `--path PREFIX` narrow the run and can repeat.

## Rules

| Rule | What it catches |
|---|---|
| `person` | Who decided, asked or will run something: an owner rule or decision, "the maintainers run", "per the owner", a maintainer. |
| `tool` | Which AI model or account wrote the code. |
| `lane` | A work-lane name, its report or brief, "the fix". |
| `review` | Review, audit and sprint history: "review finding 3", `fixrev-*`, `rev-*`, `corr-*`, `sprint-*`, `integ-v*`, "fail-before", "reviewed head". |
| `decision` | "We chose", "it was decided by". |
| `date` | A calendar date from 2025 to 2029 outside a file path. |
| `sha` | A commit SHA after a word such as "at", "on", "since" or "commit". |
| `release` | Which release or gate a line came from: "since v0.7.3", "the v0.8.0 gate". |
| `people` | Partner, agent and machine names. |
| `sibling_source` | Sibling source paths, snapshot history and copied/adapted origin attribution. |

The code senses of the same words are not hits: `owner` as ECS, network, lobby or lock ownership, `lane` as a GPU, SIMD, road or navigation lane, `lead` as a lead distance or time, and "the gate" of an upload plan or a trigger. Two kinds of line are exempt. A third-party copy-attribution line ("Portions copied from …", "Adapted from …") stays, because `cargo xtask notices` checks its source path and commit. A line that cites a third-party upstream source (a repository, tag or license) may keep its commit. Sibling origin history receives no such exemption.

## Fix a hit

Rewrite the comment to the technical fact, or delete the process part:

- `// Review finding 3: the steal waits until the new play is audible.` → `// The steal waits until the new play is audible.`
- `/// (work item W-30, ADR-8323)` → `/// (ADR-8323)`
- `/// Measured on the build host's lavapipe, 2026-11-03: 21.5 s.` → `/// Measured on lavapipe: 21.5 s.`

Bare pointers such as "see ADR-1234" or "spec 21 § 4" are fine. So are `// SAFETY:` arguments, units and invariants.

A line the rules hit that states a code fact anyway, such as a date a test passes in, gets a row in `docs/ci/comment-lint.toml`:

```toml
[[allow]]
path = "crates/regia_release_chunks/src/sign_tests/tests.rs"
rule = "date"
text = "The date is an argument, `2026-11-18`."
reason = "the fixed signing date the tests pass in"
```

`text` is a substring of the comment line. A row that matches no hit is reported as stale, and `--check` fails on it.

## In preflight

`cargo xtask preflight` runs `comment-lint --check` after `agent-snapshot`, and CI and the merge gate run the same command: one hit fails the step.
