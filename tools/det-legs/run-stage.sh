#!/bin/sh
# Determinism legs (ADR-10568): run every staged test executable of one leg. POSIX sh only, so it runs on
# Android (mksh/toybox), SteamOS, Git-Bash and under qemu-aarch64. Layout next to this script (legs.sh build):
#   bin/<suite>__<target>-<hash>[.exe], goldens/<suite>/, fixtures/t3-vectors/, fixtures/partner/, stage-skips.txt
# Usage: sh run-stage.sh [check|bless|timing] [threads] [binary glob]
#   RUNNER=qemu-aarch64 sh run-stage.sh check   runs each binary under qemu user mode.
# Logs go to logs/<mode>.log next to this script; logs/ is what `legs.sh summarize` reads.
MODE=${1:-check}
THREADS=${2:-4}
ONLY=${3:-*}
D=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$D/tmp" "$D/logs"
LOG="$D/logs/$MODE.log"
winpath() { if command -v cygpath >/dev/null 2>&1; then cygpath -w "$1"; else printf '%s' "$1"; fi; }
# Tests that need the source tree or build-host binaries; libtest --skip matches by substring.
SKIPS=""
SKIPBINS=" "
if [ -f "$D/stage-skips.txt" ]; then
  while IFS= read -r line; do
    case "$line" in
      ''|'#'*) continue ;;
      bin:*) SKIPBINS="$SKIPBINS${line#bin:} " ;;
      *) SKIPS="$SKIPS --skip $line" ;;
    esac
  done < "$D/stage-skips.txt"
fi
if [ "$MODE" = timing ]; then
  # R3: the staged broadphase cost example (legs.sh timing), three runs.
  {
  for i in 1 2 3; do
    for b in "$D"/timing/*; do echo "=== regia-leg-timing $(basename "$b") run $i"; $RUNNER "$b" ${TIMING_ARGS:-900 600 --queries} 2>&1; echo "=== regia-leg-rc $(basename "$b") $?"; done
  done
  } > "$LOG" 2>&1
  echo "wrote $LOG"
  exit 0
fi
{
echo "regia-leg-start mode=$MODE dir=$D uname=$(uname -a) runner=${RUNNER:-none}"
for b in "$D"/bin/*; do
  n=$(basename "$b")
  case "$n" in $ONLY) ;; *) continue ;; esac
  suite=${n%%__*}
  target=${n#*__}
  target=${target%.exe}
  target=${target%-*}
  case "$SKIPBINS" in *" $target "*) echo "=== regia-leg-skip-binary $n (stage-skips.txt)"; continue ;; esac
  G="$D/goldens/$suite"
  echo "=== regia-leg-binary $n"
  if [ "$MODE" = bless ]; then BLESS=1; else BLESS=; fi
  # shellcheck disable=SC2086
  if [ -d "$G" ]; then
    REGIA_BLESS=$BLESS REGIA_DET_GOLDEN_DIR="$(winpath "$G")" REGIA_WORLD_GEOM_FIXTURES="$(winpath "$D/fixtures/t3-vectors")" \
      REGIA_WORLD_GEOM_PARTNER_FIXTURES="$(winpath "$D/fixtures/partner")" \
      TMPDIR="$D/tmp" TMP="$(winpath "$D/tmp")" TEMP="$(winpath "$D/tmp")" $RUNNER "$b" --nocapture --test-threads="$THREADS" $SKIPS 2>&1
  else
    REGIA_BLESS=$BLESS REGIA_WORLD_GEOM_FIXTURES="$(winpath "$D/fixtures/t3-vectors")" \
      REGIA_WORLD_GEOM_PARTNER_FIXTURES="$(winpath "$D/fixtures/partner")" \
      TMPDIR="$D/tmp" TMP="$(winpath "$D/tmp")" TEMP="$(winpath "$D/tmp")" $RUNNER "$b" --nocapture --test-threads="$THREADS" $SKIPS 2>&1
  fi
  echo "=== regia-leg-rc $n $?"
done
echo "regia-leg-done"
} > "$LOG" 2>&1
echo "wrote $LOG"
