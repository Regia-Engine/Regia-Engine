#!/usr/bin/env bash
# AddressSanitizer over the tests Miri cannot reach (docs/06-testing-and-ci.md § 14, ADR-2726, ADR-11215): the Opus
# voice codec, the codec tests and the WebM fuzz corpus through `rav1d` and the demuxer. Needs a nightly toolchain,
# and no GPU. A report is a finding: an `ERROR: AddressSanitizer` line fails the group even when every test passed.
# Usage: scripts/asan-subset.sh [log directory] [group...]   (no group: all of them)
set -u
cd "$(dirname "$0")/.."
LOGS=${1:-target/asan-logs}
mkdir -p "$LOGS"
LOGS=$(cd "$LOGS" && pwd)
shift || true
WANTED=" $* "
# `crash-handler` defines its own `pthread_create`, which hides every thread from the sanitizer unless this cfg makes
# it call the sanitizer's interceptor: without it, AddressSanitizer aborts with `Joining already joined thread`.
export RUSTFLAGS="-Zsanitizer=address --cfg sanitizer_compat" RUSTDOCFLAGS="-Zsanitizer=address --cfg sanitizer_compat"
TOOLCHAIN=${ASAN_TOOLCHAIN:-nightly}
failed=0
run() {
    local name=$1 options=$2
    shift 2
    if [ "$WANTED" != "  " ] && [[ "$WANTED" != *" $name "* ]]; then
        return
    fi
    echo "=== $name: ASAN_OPTIONS=$options cargo test $*"
    ASAN_OPTIONS=$options cargo "+$TOOLCHAIN" test --target x86_64-unknown-linux-gnu --no-fail-fast "$@" >"$LOGS/$name.log" 2>&1
    local status=$?
    grep -E "^(test result|error)|ERROR: AddressSanitizer|SUMMARY: AddressSanitizer" "$LOGS/$name.log"
    if grep -q "ERROR: AddressSanitizer" "$LOGS/$name.log"; then
        echo "$name: AddressSanitizer report; the log is $LOGS/$name.log"
        failed=1
    elif [ "$status" -ne 0 ]; then
        echo "$name FAILED with $status; the log is $LOGS/$name.log"
        failed=1
    fi
}
# The leak check stays on where it was clean (voice_opus); the two others ran clean with it off (docs/06 § 14).
run voice_opus "detect_leaks=1" -p regia_media --features voice-opus --test voice_opus
run codecs "detect_leaks=0" -p regia_media --features opus --test codecs
run webm_corpus "detect_leaks=0" -p regia_media --features video --test fuzz
exit "$failed"
