# Browser lockstep proof

Browser games default to server-authoritative play (spec 141 § 7 and § 9). Lockstep in a browser is
allowed only for one documented arithmetic profile, and only after a corpus run has shown that every
required target computes the same bits. Until then a lockstep session is refused **before joining**
with `web_lockstep_unverified`, and a game that allows it plays server-authoritative instead.
This page covers `regia_detsim::web_lockstep` (ADR-11354). It adds no protocol method: the corpus
driver's output files and the `web_lockstep_matrix` exit status are the agent surface. The browser
game status methods (`web.network_status` and the rest) belong to the browser agent facade.

WebAssembly's IEEE float operations alone do not give native/wasm bit identity: a NaN's sign and
payload are unspecified, transcendentals come from whichever library a build links, and the
FTZ/DAZ guard (`regia_detsim::fpu`) sets no flag in wasm, because wasm has none. Nothing here claims
that it does.

## The arithmetic profile

`ArithmeticProfile::current()` is the profile a build implements. Every field is in its hash.

| Field | Rule |
|---|---|
| `math_bits_version` | Transcendentals through `regia_detsim::math` (the pinned pure-Rust libm), never browser `Math` or std float methods. |
| `canonical_nan_bits` | Every NaN becomes `0x7fc0_0000` at the hash (`StateHasher::f32`). `-0` stays distinct from `+0` in the hash; `float::canonical` folds `-0` to `+0` only for values explicitly stored through it. |
| `subnormals_preserved` | Subnormals are kept. The native sim thread runs on the IEEE default environment; wasm has no flush mode. |
| `fused_ops_explicit_only` | Fused multiply-add only where a call asks for it. Rust never contracts `a * b + c`. |
| `scalar_only` | Scalar float code only: no SIMD or relaxed SIMD on a lockstep path. |
| `tick_hz`, `corpus_seed`, `corpus_ticks`, `corpus_version` | Fixed tick, the corpus that proved it. |

A peer advertises a `DeterminismProfile`: its game code hash, its content hash and the arithmetic
profile.

## The corpus

`LockstepCorpus` steps 10,000 ticks (`CORPUS_TICKS`) from the checked-in seed `CORPUS_SEED` and the
edge table `EDGE_BITS` (both zeros, subnormals of both signs, the smallest normal, the largest finite
values, both infinities, quiet, signalling and payload NaNs). Nine components are hashed separately
every tick: `bodies`, `trig`, `subnormal`, `signed_zero`, `nan_boundary`, `fused`, `fixed`, `rng`
and `resync` (every 2,500 ticks the whole state goes through its byte codec and back).
`CorpusCoverage` counts each edge class the run reached; the tests require every count to be
nonzero.

`record_corpus(label, ticks)` returns a `CorpusTrace` (a hash per component per tick). Its text form
is `regia-web-lockstep-trace-1`; `CorpusTrace::parse` is strict and checks the `digest=` line
against `CorpusTrace::trace_digest` (which folds `target`, `coverage`, the arithmetic hash, and
every tick row), so editing `target=` or `coverage=` on disk invalidates the trace. Cross-target
comparisons and `LockstepProof` use the target-independent `CorpusTrace::digest`, pinned by
`CORPUS_DIGEST`. `first_divergence(reference, candidate)` returns the first tick and the first
component (in the order above) where they differ, with both hashes and every component that differs
at that tick. Different tick counts or arithmetic profiles are an error, not a divergence.

## Running the matrix

The browser half is the `web_lockstep_wasm` example: a `wasm32-unknown-unknown` cdylib with two
plain exports and no imports. The native `web_lockstep_matrix` example records native traces, serves
the wasm to a real browser on 127.0.0.1 and collects the browser's trace, and compares traces into a
proof ledger:

```sh
cargo build --profile web-release --target wasm32-unknown-unknown -p regia_detsim --example web_lockstep_wasm
cargo build --release -p regia_detsim --example web_lockstep_matrix
M=target/release/examples/web_lockstep_matrix
W=target/wasm32-unknown-unknown/web-release/examples/web_lockstep_wasm.wasm
$M trace native-x86_64 out/native-x86_64.trace
$M serve $W chrome-single out/chrome-single.trace -- chrome-headless-shell --user-data-dir=/tmp/x
$M serve $W safari-single out/safari-single.trace        # then: open -a Safari <printed url>
$M compare out/native-x86_64.trace out/lockstep.proof out/chrome-single.trace out/safari-single.trace
REGIA_WEB_LOCKSTEP_TRACES=out REGIA_WEB_LOCKSTEP_REQUIRE=all \
  cargo test -p regia_detsim --test web_lockstep_corpus -- --ignored cross_target
```

`serve` exits non-zero when the browser cannot start, exits first, reports a page error, sends a
malformed trace or sends nothing before `--timeout-secs`: a missing browser fails its row and is
never a skip. Each trace gets a `.trace.meta` file with the browser's user agent and the wasm size
and FNV-1a 64. `compare` prints every row and the first divergence, writes the
`regia-web-lockstep-proof-1` ledger, and says whether lockstep stays refused.

A browser row must come from the browser its label names (ADR-11509). The browser is the label's
first word (`chrome`, `edge`, `firefox`, `safari`); `serve` checks the user agent the page reports,
and `adopt` checks its `--ua`, and both refuse a row that names another browser or none
(`web_lockstep_matrix: row safari-single names safari but its user agent is chrome (...)`). Chromium
browsers also send the `Chrome/` and `Safari/` tokens, so the most specific token decides: `Edg/` is
Edge, `Chrome/` (which covers `HeadlessChrome/`) is Chrome, and Safari is `Safari/` with `Version/` and
no Chromium token. Labels whose first word is not a browser (`native-x86_64`, `jsc-shell`,
`node-single`) are not checked this way. A user agent is reported, not attested: this check catches
a wrong browser command or a capture adopted under the wrong label, and the `.trace.meta` files stay
part of the evidence.

The required rows are `REQUIRED_TARGETS`: `native-x86_64`, `native-aarch64`, and `single` and
`threaded` wasm in Chrome, Firefox and Safari. Extra rows (`edge-single`, `chrome-single-windows`,
`node-single`) are allowed and must match too.

`serve` binds 127.0.0.1 only. To run a browser on another machine, forward the port (for example
`ssh -L P:127.0.0.1:P` to the serving host and `ssh -R P:127.0.0.1:P` to the browser's host, with
`--port P`) and start the browser there on `http://127.0.0.1:P/`. The page and the trace travel
through the tunnel; the wasm bytes are the serving host's, so every row compares the same artifact.

A JavaScript engine shell runs the same wasm without a browser:

```sh
$M shell-script $W out/loader.js                       # reads $W, prints the trace text
jsc out/loader.js > out/jsc.raw                         # or d8, or SpiderMonkey's js
$M adopt jsc-shell out/jsc.raw out/jsc-shell.trace --ua "jsc of Safari 27.2" --wasm $W
```

`adopt` parses the capture strictly (a partial or damaged capture fails), checks its build stamp
(below), sets the label and writes the trace and its `.trace.meta`. An engine-shell row is evidence for that engine's wasm compiler; it
is not a browser row and never stands in for one (`jsc-shell` is not `safari-single`).

### Threaded rows

A browser game ships a `single` and a `threaded` wasm (spec 141 § 4), and the proof needs both in
every browser. The corpus wasm is built the same two ways. The threaded build uses the threads
phase's recipe (ADR-11413: atomics, bulk memory and a standard library rebuilt from the pinned
toolchain's `rust-src`), here with a profile defined on the command line so it never overwrites the
single build:

```sh
RUSTC_BOOTSTRAP=1 cargo build --locked --profile web-release-threaded \
  --config 'profile.web-release-threaded.inherits="web-release"' \
  --config 'target.wasm32-unknown-unknown.rustflags=["-Clink-arg=--max-memory=536870912","-Ctarget-feature=+atomics,+bulk-memory,+mutable-globals","-Clink-arg=--shared-memory","-Clink-arg=--import-memory","-Clink-arg=--export=__wasm_init_tls","-Clink-arg=--export=__tls_size","-Clink-arg=--export=__tls_align","-Clink-arg=--export=__tls_base"]' \
  -Zbuild-std=std,panic_abort --target wasm32-unknown-unknown -p regia_detsim --example web_lockstep_wasm
T=target/wasm32-unknown-unknown/web-release-threaded/examples/web_lockstep_wasm.wasm
$M inspect $T                                           # threaded (imports shared memory env.memory, ...)
$M serve $T chrome-threaded out/chrome-threaded.trace -- chrome-headless-shell --user-data-dir=/tmp/y
```

`inspect` reads the wasm's import and export sections: a `single` corpus imports nothing and exports
its memory, a `threaded` one imports exactly one shared memory with a maximum and nothing else; any
other shape is refused. `serve` and `adopt` refuse `native-*` labels (native rows must be recorded
with `trace`), `adopt` requires `--wasm` (an inspected threaded build) for every `threaded` label,
and both refuse a row whose label names the other variant (`threaded` needs the threaded build; any
other non-native label needs the single one).

The corpus wasm stamps every trace it records with the build it came from: `target=wasm32-single`,
or `target=wasm32-threaded` when it was built with the `atomics` target feature (only the threaded
recipe sets it). `serve` and `adopt` read that stamp before relabelling the trace and refuse it
unless it is the variant the row label names, so a native trace (`target=native-x86_64`), the other
build's capture, a trace already relabelled as a row, or a capture from an older corpus build (which
stamped plain `wasm32`) cannot fill a browser row; recapture with the current build. The row's
`.trace.meta` keeps the stamp as `build=`. `trace` records this host's native run and accepts only
`native-*` labels: `trace chrome-threaded` or `trace safari-single` is refused (ADR-12310).

For a threaded artifact, `serve` sends `Cross-Origin-Opener-Policy: same-origin`,
`Cross-Origin-Embedder-Policy: require-corp` and `Cross-Origin-Resource-Policy: same-origin` on every
response. The page fails the row unless `crossOriginIsolated` is true, `Worker` exists and the
memory it creates is a `SharedArrayBuffer`. It runs the corpus in a dedicated Web Worker on that
shared memory, then reads the trace bytes back out of the shared memory on the main thread and fails
the row if they differ from the worker's copy. It never falls back to the single build. The
`.trace.meta` file gets `variant=threaded` and the page's report, for example `threads=variant=threaded
isolated=true sab=true worker=true in_worker=true worker_shared=true main_read=match`. `shell-script`
accepts a threaded build too (the loader creates the shared memory and runs on the shell's main
thread: engine evidence only).

## Admission

```rust
use regia_detsim::web_lockstep::{
    ArithmeticProfile, DeterminismProfile, JoinPolicy, LiveSession, SessionModel, admit_lockstep,
    decide_session,
};

fn check_admission() {
    let p = DeterminismProfile {
        game_code_hash: 1,
        content_hash: 2,
        arithmetic: ArithmeticProfile::current(),
    };
    // No proof: refused before joining. This game allows server-authoritative play, so it joins that way and is told why.
    let decision =
        decide_session(JoinPolicy::LockstepOrAuthoritative, admit_lockstep(&p, &p, None)).unwrap();
    assert_eq!(decision.model, SessionModel::ServerAuthoritative);
    assert_eq!(
        decision.lockstep_refusal.as_ref().unwrap().code(),
        "web_lockstep_unverified"
    );
    // A started session never changes model.
    let mut live = LiveSession::start(&decision);
    assert_eq!(
        live.switch_model(SessionModel::Lockstep).unwrap_err().code(),
        "web_lockstep_model_locked"
    );
}
```

`admit_lockstep(local, remote, proof)` refuses unless both profiles are identical and the proof is
for their arithmetic hash, its `reference_digest` equals this build's pinned `CORPUS_DIGEST`, it has
every required row, and every row matched the reference digest. `decide_session` applies it:
`LockstepRequired` does not join on a refusal, `LockstepOrAuthoritative` joins server-authoritative
with the refusal attached, and `ServerAuthoritative` never needs a proof. A lockstep match that
desyncs later is handled by the lockstep host's quorum (`regia_net::lockstep`) or ends; it never
continues as another model.

## Error codes

| Code | Meaning |
|---|---|
| `web_lockstep_unverified` | Lockstep refused before joining: profiles differ (the fields are named), no proof, a proof for another arithmetic profile, a proof whose reference digest does not match this build's pinned `CORPUS_DIGEST`, or a proof with missing or diverged rows (named). |
| `web_lockstep_model_locked` | A started session was asked to change model. End it and join again. |

## Current proof status

For `CORPUS_VERSION` 2 (`CORPUS_DIGEST` `72353b196a73e0de`) a corpus run has recorded every required
row (native x86_64 and aarch64, Chrome, Firefox and Safari, single and threaded), and `compare` wrote a
complete proof: every row matched the reference at every tick. The proof is not checked in or
shipped, so `admit_lockstep` still refuses wherever no host passes it a proof. Safari rows run
unattended through `safaridriver` (a bare WebDriver session that opens the served page); the corpus
page needs no animation frames or user activation, so the page's visibility and Safari's
WebDriver-set activation do not affect a row. Each lane's measured rows are in its
report; this page is not a support claim. The threaded build needs
`RUSTC_BOOTSTRAP` for `-Zbuild-std` on the pinned stable compiler; ADR-11413 holds that for review,
so a threaded row proves the arithmetic of that build, not that the build is approved for shipping.

## Tests

`cargo test -p regia_detsim --test web_lockstep_corpus --test web_lockstep_refusal --test web_lockstep_artifact --test web_lockstep_browser --lib web_lockstep`
and `cargo test -p regia_detsim --example web_lockstep_matrix`:
`web_lockstep_artifact_single_has_no_imports_and_exports_memory`,
`web_lockstep_artifact_threaded_imports_one_shared_memory`, `web_lockstep_artifact_rejects_other_shapes`,
`web_lockstep_artifact_row_label_must_match_variant`, `web_lockstep_artifact_refuses_native_labels`,
`web_lockstep_adopt_requires_wasm_for_threaded_and_refuses_native`,
`web_lockstep_build_stamp_names_one_variant`, `web_lockstep_trace_build_must_match_row_variant`,
`web_lockstep_native_trace_label_must_be_native`,
`web_lockstep_row_browser_family_from_label`, `web_lockstep_row_browser_reads_recorded_user_agents`,
`web_lockstep_row_browser_accepts_the_named_browser`, `web_lockstep_row_browser_refuses_another_browser`,
`web_lockstep_hash_corpus_is_reproducible_for_10000_ticks`, `web_lockstep_hash_corpus_covers_float_edges`,
`web_lockstep_hash_corpus_reports_first_divergent_component`, `web_lockstep_trace_round_trips_and_rejects_malformed`,
`web_lockstep_trace_digest_covers_target_and_coverage`, `web_lockstep_cross_target_rejects_mismatched_file_target`,
`signed_zero_component_hashes_reciprocal_of_negative_zero`,
`web_lockstep_unverified_refused_on_profile_mismatch`, `web_lockstep_unverified_refused_without_complete_proof`,
`web_lockstep_unverified_refused_on_unpinned_reference_digest`,
`refusal_keeps_server_authoritative_play_and_reports_it`, `live_session_never_changes_model`,
`arithmetic_profile_hash_covers_every_field`,
`adopt_refuses_threaded_row_without_wasm`, `adopt_refuses_native_label`, `serve_refuses_native_label`,
`trace_refuses_browser_row_labels`, `adopt_refuses_single_build_trace_with_threaded_wasm`,
`adopt_refuses_native_or_unstamped_trace_as_browser_row`, `write_row_refuses_build_stamp_of_the_other_variant`,
`adopt_keeps_matching_build_stamp_in_meta`, `serve_kills_spawned_child_on_accept_error` (asserts the
spawned child's process is gone after an accept error, not that its pipe closed), and the ignored `cross_target_traces_match_the_native_run`
that a runner enables with `REGIA_WEB_LOCKSTEP_TRACES` (and which checks each file's `trace.target`
against its required row label).
