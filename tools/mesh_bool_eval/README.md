# Mesh boolean backend evaluation

Independent fixture contract for ADR-15389. It is a standalone Cargo workspace so
scratch dependencies never enter the engine dependency graph. The initial commit
uses an unimplemented adapter to establish the acceptance failure control.

The 20 cases run union, difference and intersection. They check indexed edge
closure, consistent orientation, analytic signed volume, source face/triangle
coverage and source-plane orientation, and exact bytes across two calls. The
printed FNV-1a digest is for comparing separate process and feature runs; it is
not used as a substitute for the exact-byte assertion. The large ignored fixture
contains exactly 200,000 triangles per operand (subdivided closed boxes).

No upstream source is committed by the evaluation harness. Scratch candidates
are obtained from the approved local reference commits. Final selection and
limitations are recorded in ADR-15389 and the work report.

Prepare a scratch backend before running Cargo: extract upstream `src`,
`Cargo.toml`, `LICENSE` and `README.md` into the ignored `backend/` directory,
and change only the glam requirement from 0.32.1 to 0.33.12. The initial control
commit has no dependency and can run directly. The adapters use `candidate` for
head or `pr21` for the PR revision; add `rayon` to exercise the parallel path.
`value_sources` also supplies per-corner labels to PR #21, to test preservation
across attribute boundaries. Run `cargo run --release --features <features>`
twice, then repeat with `RAYON_NUM_THREADS=1`, `2` and `8` for the rayon build.
`-- --large` selects the 200k pair. Output timings include two operations,
constructor work and validation; they are measurements, never test budgets.

`strict_sources` enables the PR adapter and assigns each constructed input
triangle its own coplanar simplification group. This keeps result triangles
inside their original triangle regions. The `source_regions_preserved` test
fails on the unmodified PR adapter and passes in this mode; it is an additional
requirement beyond the original source-plane coverage checks. `--source-regions`
prints all 60 per-operation region diagnostics, and `--extended` runs an inclined
tetrahedron plus rationally rotated versions of the twenty fixtures.

The upstream path dependency has the same package name/version at both commits.
When changing candidates within one shared target, run `cargo clean -p boolmesh
--release` before rebuilding: an earlier artifact can otherwise be reused when
the extracted files retain older timestamps. Do not interpret a compile against
a stale candidate as evaluation evidence.

Use `cargo clippy -p mesh_bool_eval --all-targets --features strict_sources
--no-deps -- -D warnings` to check this original harness independently. Without
`--no-deps`, upstream currently has ten strict clippy findings; these are recorded
as fork work, not suppressed or modified in the evaluated source.
