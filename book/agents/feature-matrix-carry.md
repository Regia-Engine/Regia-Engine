# Feature-matrix carry

Repository automation can reuse a successful optional-feature check when its inputs are identical:

```sh
cargo xtask check-features --carry target/check-features-carry.json
```

The same `--carry FILE` flag works with `--set NAME`, `--packages CRATES`, `--check` and `--fail-fast`.
Coverage is still checked on every invocation. A reused row prints
`CARRIED <row> (inputs unchanged since <rev>)`; the summary labels it `CARRIED`.
A missing host prerequisite still prints `skipped`, which is separate from a carried pass.
The process exit status remains zero for success and nonzero for a failed row or coverage finding.
This is an offline CLI surface; it adds no runtime agent protocol method or error code.

A pass covers the exact Cargo arguments and effective environment, compiler/Cargo/Clippy versions,
Cargo.lock, explicit OIDN check-stub contents, Cargo configuration and all files inside the resolved local dependency packages, except
each package root’s `target/` directory. This includes build scripts' local data and untracked files. Dependency selection
uses the row's features and platform and also retains host build dependencies. A change outside the
closure leaves the row eligible unless it changes a global input such as Cargo.lock or configuration.
No raw environment values are written to the file.

Keep the file under `target/` or outside package input directories. A successful check records a pass
only if the inputs still match afterward. Failed rows are removed; a corrupt, unreadable or incompatible
carry file runs the checks. A checksum mismatch discards every stored pass, even if the JSON still parses. A resolution/read error, symlink, unsupported custom target/compiler or
ambiguous package identity runs the affected row. Deleting the file forces a complete run. Git revisions
are audit labels; content hashes decide reuse even for dirty trees. Archives without Git metadata show
`unversioned`. The JSON is disposable tool state, not an engine content format.

To verify the behavior on a small temporary workspace, run
`cargo test -p xtask --test feature_carry`. Key and store controls are in
`cargo test -p xtask --lib feature_matrix`.
