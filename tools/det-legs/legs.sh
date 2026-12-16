#!/usr/bin/env bash
# Determinism legs (ADR-10568): run every determinism golden and cross-arch pin suite on one host, so each pass
# repeats the same set. The suites are listed in suites.txt next to this script.
#
#   legs.sh native <out-dir> [suite...]
#       cargo test each suite on this host (x86-64 Linux, macOS, Windows Git-Bash). One log per suite in
#       <out-dir>/<suite>.log. REGIA_BLESS=1 in the environment records this target's golden lines in the tree
#       (the golden harness refuses a clean line that differs from the reference, ADR-8231).
#   legs.sh build <android|qemu|windows-gnu|host> <stage-dir> [suite...]
#       cross-build the staged suites' test executables for that leg and stage them with their goldens, the
#       world-geometry vectors and a partner game inputs (fixtures/t3-vectors, fixtures/partner) and run-stage.sh. Copy the stage to the device (or run it under qemu) and run
#       `sh run-stage.sh check` there; logs go to <stage-dir>/logs/.
#   legs.sh timing <native|android|windows-gnu> <out-or-stage-dir>
#       R3: the broadphase cost example (release). native runs it here; the others stage it under timing/, and
#       `sh run-stage.sh timing` runs it on the device (pin one quiet core where the host allows it).
#   legs.sh summarize [--suite name]... <leg-dir>...
#       one table of every golden line and test result across the legs (the leg name is the directory name). The
#       expected goldens are the committed goldens of the selected suites (--suite, else every suite with goldens).
#   legs.sh accept <leg-dir> [--apply]
#       merge the target lines a bless run added (each equal to the reference line) into this tree's goldens.
#
# Environment: CARGO (default `cargo`; on the test machine run legs.sh itself under ~/bin/rig-slot.sh), THREADS (default 8),
# ANDROID_NDK_HOME (android: r27 or r28; qemu: r27, whose libdl.a links statically), CARGO_TARGET_DIR, RUSTC (qemu:
# builds the no-op liblog, default `rustc`).
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
SUITES="$HERE/suites.txt"
CARGO=${CARGO:-cargo}
THREADS=${THREADS:-8}
TIMING_ARGS=${TIMING_ARGS:-900 600 --queries}

die() { echo "regia-det-legs-error $*" >&2; exit 2; }

# suite_field <name> <field 2..5>
suite_field() {
  awk -F' *\\| *' -v n="$1" -v f="$2" '$0 !~ /^#/ && NF >= 5 { gsub(/^ +| +$/, "", $1); if ($1 == n) { print $f; exit } }' "$SUITES"
}
suite_names() {
  awk -F' *\\| *' -v w="$1" '$0 !~ /^#/ && NF >= 5 { gsub(/^ +| +$/, "", $1); if (w == "native" || $2 == "all") print $1 }' "$SUITES"
}

# qemu_liblog <dir>: build qemu-liblog-stub.rs into <dir>/liblog.a and print <dir>. The NDK has no static liblog, and a
# +crt-static executable that reaches regia_core (android_logger) links -llog; a qemu run reads no logcat.
qemu_liblog() {
  out="$1"
  mkdir -p "$out" || return 1
  ar=$(ls "${ANDROID_NDK_HOME:-/nonexistent}"/toolchains/llvm/prebuilt/*/bin/llvm-ar 2>/dev/null | head -n 1)
  [ -n "$ar" ] && [ -x "$ar" ] || { echo "no llvm-ar under ANDROID_NDK_HOME" >&2; return 1; }
  "${RUSTC:-rustc}" --edition 2024 --crate-type lib --crate-name regia_qemu_liblog --emit obj -C panic=abort \
    -C codegen-units=1 -C opt-level=1 --target aarch64-linux-android -o "$out/liblog.o" "$HERE/qemu-liblog-stub.rs" \
    || return 1
  rm -f "$out/liblog.a"
  "$ar" rcs "$out/liblog.a" "$out/liblog.o" || return 1
  echo "$out"
}

cmd=${1:-}
[ -n "$cmd" ] || { sed -n '2,23p' "$0"; exit 2; }
shift

case "$cmd" in
native)
  out=${1:?out-dir}; shift
  mkdir -p "$out"
  names=${*:-$(suite_names native)}
  echo "regia-det-legs native host=$(uname -srm) rustc=$(rustc -V 2>/dev/null) names=$(echo $names)" | tee "$out/legs.txt"
  cd "$REPO" || die "no repo"
  for s in $names; do
    args=$(suite_field "$s" 4)
    [ -n "$args" ] || die "unknown suite $s"
    echo "== $(date +%T) $s: cargo test $args" | tee -a "$out/legs.txt"
    # shellcheck disable=SC2086
    $CARGO test $args --no-fail-fast -- --nocapture --test-threads="$THREADS" > "$out/$s.log" 2>&1
    rc=$?
    echo "regia-leg-rc $s $rc" >> "$out/$s.log"
    echo "== $(date +%T) $s rc=$rc" | tee -a "$out/legs.txt"
  done
  ;;
build)
  leg=${1:?leg}; stage=${2:?stage-dir}; shift 2
  names=${*:-$(suite_names all)}
  cd "$REPO" || die "no repo"
  tdir=${CARGO_TARGET_DIR:-$REPO/target}
  for s in $names; do
    [ "$(suite_field "$s" 2)" = all ] || { echo "skip $s: native only"; continue; }
    args=$(suite_field "$s" 4)
    # A stage holds only library and integration-test executables. Without an explicit target selection,
    # `cargo test --no-run` also builds examples, and a cdylib example cannot link as a +crt-static Android
    # executable (the qemu leg), so a row that selects no targets builds `--lib --tests` here.
    case " $args " in
      *" --lib "*|*" --test "*|*" --tests "*) ;;
      *) args="$args --lib --tests" ;;
    esac
    echo "== $(date +%T) build $leg $s"
    case "$leg" in
      android)
        # shellcheck disable=SC2086
        $CARGO ndk -t arm64-v8a --platform 26 test $args --no-run || die "build $leg $s failed"
        deps="$tdir/aarch64-linux-android/debug/deps" ;;
      qemu)
        # A static Android executable, so qemu-aarch64 user mode needs no bionic sysroot (det-golden-runners), with
        # the no-op liblog on the search path (qemu_liblog).
        liblog=$(qemu_liblog "$tdir/static/qemu-liblog") || die "build the qemu liblog stub failed"
        # shellcheck disable=SC2086
        RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static -L native=$liblog" CARGO_TARGET_DIR="$tdir/static" \
          $CARGO ndk -t arm64-v8a --platform 26 test $args --no-run || die "build $leg $s failed"
        deps="$tdir/static/aarch64-linux-android/debug/deps" ;;
      windows-gnu)
        # shellcheck disable=SC2086
        $CARGO test --target x86_64-pc-windows-gnu $args --no-run || die "build $leg $s failed"
        deps="$tdir/x86_64-pc-windows-gnu/debug/deps" ;;
      host)
        # This host's own executables (after `legs.sh native`, nothing rebuilds), for the Deck.
        # shellcheck disable=SC2086
        $CARGO test $args --no-run || die "build $leg $s failed"
        deps="$tdir/debug/deps" ;;
      *) die "unknown leg $leg (android, qemu, windows-gnu, host)" ;;
    esac
    python3 -I "$HERE/stage.py" "$REPO" "$SUITES" "$deps" "$stage" "$s" || die "stage $s failed"
  done
  cp "$HERE/run-stage.sh" "$HERE/stage-skips.txt" "$stage/"
  echo "$leg" > "$stage/leg.txt"
  echo "staged $leg in $stage"
  ;;
timing)
  # R3: the lockstep broadphase cost (release; ADR-8875's bar is 0.4 ms p99 for the index total).
  where=${1:?native|android|windows-gnu}; out=${2:?out-dir}
  cd "$REPO" || die "no repo"
  tdir=${CARGO_TARGET_DIR:-$REPO/target}
  mkdir -p "$out"
  case "$where" in
    native)
      $CARGO run --release -p regia_detsim --example broadphase_cost -- $TIMING_ARGS > "$out/timing.log" 2>&1
      echo "regia-leg-rc timing $?" >> "$out/timing.log" ;;
    android)
      $CARGO ndk -t arm64-v8a --platform 26 build --release -p regia_detsim --example broadphase_cost || die "build failed"
      mkdir -p "$out/timing" && cp "$tdir/aarch64-linux-android/release/examples/broadphase_cost" "$out/timing/" && cp "$HERE/run-stage.sh" "$out/" ;;
    windows-gnu)
      $CARGO build --release --target x86_64-pc-windows-gnu -p regia_detsim --example broadphase_cost || die "build failed"
      mkdir -p "$out/timing" && cp "$tdir/x86_64-pc-windows-gnu/release/examples/broadphase_cost.exe" "$out/timing/" && cp "$HERE/run-stage.sh" "$out/" ;;
    *) die "unknown timing host $where" ;;
  esac
  ;;
summarize)
  python3 -I "$HERE/summarize.py" "$@"
  ;;
accept)
  python3 -I "$HERE/accept.py" "$REPO" "$SUITES" "$@"
  ;;
*)
  die "unknown command $cmd (native, build, timing, summarize, accept)"
  ;;
esac
