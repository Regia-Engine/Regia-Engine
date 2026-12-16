# The typed pass of `cargo xtask det-scan` (agents)

`cargo xtask det-scan` checks the lockstep closure (`docs/ci/lockstep-closure.toml`) in two passes
(ADR-11128). A clean scan means both passed.

1. **The lexical pass** reads the text of each listed crate's `src/` (and of each `[[module]]` row):
   the rule catalog of [Lockstep math](lockstep-math.md#cargo-xtask-det-scan), the closure's
   workspace dependencies, each crate's `clippy.toml` and the pins. It is fast and reads no build.
2. **The typed pass** asks rustc for the typed tree of every closure crate and of the crate that holds
   each module row, after macro expansion, and lints that with the same rules. Cargo metadata supplies the target names, including implicit `src/main.rs` binaries and explicitly renamed binaries. Binary requirements follow the package's default feature graph. Multiple module rows in one package are all checked; host-only sibling bodies stay outside that union (ADR-11272).

The second pass closes the gaps that made "a clean scan" weaker than a check of the compiled code.

## What the typed pass sees that text cannot

| The code | The lexical pass | The typed pass |
|---|---|---|
| `a.max(b)` where `a: f32`, on a line with no `f32` token and no float literal | clean: it cannot tell the receiver from `usize` | `std_float_fn`: the callee is `core::f32::{impl#0}::max` |
| a `macro_rules!` whose body is `$a.max($b)`, called as `larger!(a, b)` | clean: the call site has no method name and the macro's line no float hint | `std_float_fn` on the macro's own line |
| a module a `#[path = "../gen.rs"]` attribute pulls from outside `src/`, code an `include!` takes from a build script's output | never read: the pass collects `.rs` files under `src/` | linted: the compiler lists that code in the crate's typed tree |
| `use std::time::Instant as Clock;` then `Clock::now()` | clean: it matches the path `Instant::now` | `wall_clock`: the callee is `std::time::{impl#0}::now` |
| `let p = xs.as_ptr();` then `p as usize` on the next line | clean: the cast line shows no pointer syntax | `address_order`: the operand's type is `*const f32` |
| a dependency's `pub type Bag = HashMap<u32, f32>`, used as `&Bag` | clean: the lockstep crate's text never names the container | `hash_iteration`: the parameter's type is `HashMap` |

Integer `min`, `max` and `clamp`, `Iterator::max`, `Ord` bounds and the allowed float methods
(`abs`, `total_cmp`, `from_bits`, ...) stay clean: the pass matches the called item's definition path,
not a name.

`hash_iteration` and `simd_type` are judged per line (ADR-12319). A waiver or `[[pin]]` on a hash
container's mention covers that mention and the lines that only look the container up (`get`,
`contains_key`, `insert`); every line that iterates it (`iter`, `keys`, `values`, `drain`,
`into_iter`, a `for` loop over it, any value of a `hash_map::`/`hash_set::` iterator type) is a typed
finding of its own unless that line, or the line above, carries its own waiver. In a file whose text
never names the container (it arrives through a dependency or an alias), every typed use is reported.
A SIMD-typed use is reported on every line the text pass did not report.

| Source | Text pass | Typed pass |
|---|---|---|
| a waived `by_id: &HashMap<u32, f32>` parameter, then `by_id.values().sum()` | clean: the mention is waived and the body names no container | `hash_iteration` on the `values()` line |
| `let n: Vec<f32>` in a `#[path]` module, then `n.sort_by(\|a, b\| a.partial_cmp(b).unwrap())` | never read | `float_sort`: the comparator calls `PartialOrd::partial_cmp` (slice, `Vec` and `VecDeque` sorts) |

## How to read a typed finding

A typed finding prints like a lexical one: ``file:line: rule `what`: the source line``. Two lines are
not where you may expect them:

- a token a macro wrote is reported on the **macro's own line**, in the file that defines the macro;
- code no source tree lists (a build script's output) is reported under the build directory
  (`target/debug/build/<crate>-<hash>/out/<file>`); when the target directory is outside the workspace
  (`CARGO_TARGET_DIR` or `build.target-dir`), by its absolute path under that directory.

Put the waiver there, on the finding's line or the line above, with the rule and a reason:

<!-- ignore-reason: shows the waiver comment the scanner reads, not a compilable item -->
```rust,ignore
macro_rules! larger {
    ($a:expr, $b:expr) => { $a.max($b) }; // det-scan: allow(std_float_fn): host-only preview, never stepped by the sim
}
```

A line the lexical pass already reports is not reported twice. A finding whose file is outside the
workspace is a dependency's macro that expands to a forbidden operation: the fix is to stop using that
macro in lockstep code, or to ask its owner.

## What the pass does not cover

- Code the compiler did not build: `#[cfg(test)]` items, a non-default feature, another target's
  `cfg` branch. The lexical pass still reads those files.
- `arch_cfg` (a `cfg!` is decided before a typed tree exists) and tokens that are not a call, a type
  or a cast.
- The external scan (`cargo xtask det-scan --external`) stays read-only and lexical: it never runs
  Cargo in a game's tree ([Scan a game's lockstep crates](external-det-scan.md)).
- Clippy is not replaced: a crate's own `clippy.toml` still denies the same calls by type.

## For agents: `--json`

`cargo xtask det-scan --json` prints the findings of both passes in one `findings` array, and a
`typed` object that says what the typed pass linted. All counts are zero when the pass did not run. `calls` counts function uses: a callee item and its call expression count once together, and an uncalled function value counts once.

```json,ignore
{
  "ok": true,
  "findings": [],
  "problems": [],
  "typed": {
    "packages": ["crates/regia_detsim", "crates/regia_world_geom"],
    "targets": 5,
    "bodies": 4210,
    "expressions": 61033,
    "calls": 18744,
    "carried_targets": 5
  }
}
```

`ok` is `false` and `problems` holds a sentence starting with `typed pass:` when a closure crate does
not compile, prints no typed tree, or prints bodies and no expression (the dump format moved with the
toolchain). The pass never fails open. The exit code is 0 when clean, 1 otherwise.

`cargo xtask det-scan --lexical-only` skips the typed pass: a fast pre-pass, not a determinism check.
The summary line names the pass when it ran:

```text
det-scan: 4 crate(s), 3 module(s), 61 file(s), 0 finding(s), 0 closure problem(s); typed pass: 7 package(s), 9 target(s), 24105 bodies linted on the typed tree
```

The pass needs the pinned toolchain (`rust-toolchain.toml`) and a build of the closure crates'
dependencies; in a built tree each target is one check-level compile.

### Target isolation and sealed carry (ADR-15561)

The typed pass invokes `cargo rustc` with `RUSTC_BOOTSTRAP=1` inside an isolated target directory,
`<target>/det-scan-typed` (where `<target>` is Cargo's resolved target directory). Keeping
`RUSTC_BOOTSTRAP=1` out of the main workspace target directory prevents build scripts that watch
`RUSTC_BOOTSTRAP` (such as `proc-macro2` and `thiserror`) from invalidating ordinary builds,
tests, and doctests.

Clean per-target results are stored in a BLAKE3-sealed cache (`<target>/det-scan-typed/carry-v1.json`)
keyed on the schema version, the running `xtask` executable, `rustc -vV`, `cargo --version`,
compiler-affecting environment variables, workspace manifests/lockfile/config/wrapper/closure files,
every file in the target crate and its transitive local dependencies, and dynamic inputs recorded
during the clean run (workspace THIR span files and transitive build-script `rerun-if-changed` /
`rerun-if-env-changed` directives). Any missing, corrupt, tampered, or mismatched input fails closed
and re-runs `cargo rustc`; failing runs are never cached. When one or more targets carry over,
`carried_targets` reports the count in `--json` and the summary appends `(N carried)`. Pass
`--no-carry` (or set `REGIA_DET_SCAN_NO_CARRY=1`) to force a fresh compiler pass for every target.

## Tests

- `cargo test -p xtask --test det_scan_typed`: the acceptance tests, each on a throwaway workspace
  (`ki_gp_002_float_max_is_flagged`, `ki_gp_002_macro_expands`,
  `ki_gp_002_generated_module_is_scanned`, `ki_gp_002_generated_build_output_is_scanned`, the clean
  integer and iterator cases, the waivers, a broken crate as a closure problem, host rules through a
  dependency's aliases and the once-per-file type rules, and the repository closure clean on the typed
  tree). The suite also checks implicit binaries, default-enabled and disabled binary features, and multiple module rows in one package.
- `cargo test -p xtask --test det_scan_carry`: verifies `RUSTC_BOOTSTRAP=1` isolation from the main
  target directory, clean carry reuse and `--no-carry` bypass, invalidation on crate source edits,
  transitive dependency edits, external `#[path]` edits, build-script input edits, `.cargo/config.toml`
  changes, and fail-closed behavior on corrupt/tampered caches and failing runs.
- `cargo test -p xtask --lib det_scan::typed`: the reader on a recorded dump and the rule matching.
- `cargo test -p regia_detsim --test math_bits`: `ki_gp_002_negative_sqrt_bits` pins the other half
  of ADR-11128: `regia_detsim::math::sqrt` of a negative number is the canonical NaN
  (`0x7fc0_0000`) on every host, and `MATH_BITS_VERSION` is 2.

A toolchain bump must re-run the first two: the dump is the compiler's printed text.
