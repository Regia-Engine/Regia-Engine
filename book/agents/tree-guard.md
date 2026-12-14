# Source-tree guard

`cargo xtask tree-guard` is a repository tool for automated test runners. It has no
runtime agent method. Run both commands with the same root and exclusions:

```sh
cargo xtask tree-guard snapshot --out /path/outside/source/before.txt
# Run the scoped test pass.
cargo xtask tree-guard check --snapshot /path/outside/source/before.txt
```

The default root is the workspace. `--root DIR` selects an archive tree or fixture;
repeat `--exclude PREFIX` to skip root-relative paths by whole path segments.
The walk skips `.git`, `target`, an in-tree `CARGO_TARGET_DIR` and the snapshot itself.
Directories are recorded with a trailing slash. Symlinks are listed without following them.
No git checkout is required.

An unchanged path list exits 0. Added or removed paths exit 1 with
`tree_guard_changed` and sorted `added:` / `removed:` lines. A snapshot with a missing
or incorrect header is refused with `tree_guard_snapshot_invalid`. Filesystem errors
include the failed operation and path. Changes to the contents of existing paths
are outside this check; files created and deleted entirely during the pass are also
outside it. Keep reports and build output outside the guarded tree or under `target`.

Verify the guard with `cargo test -p xtask --lib tree_guard`. The tests include a
stray `crates/regia_agent/asset_ids.assetids.ron`, removal detection, exclusions and
snapshot-header validation. See testing and CI
for integration guidance.
