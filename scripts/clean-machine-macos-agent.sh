#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# clean-machine-macos-agent.sh: an agent installs Regia Engine on a clean Mac from the book alone, creates a
# project from a template, and packages it through the headless editor into an unsigned (ad-hoc signed, not
# notarized) arm64 .app (ADR-12491, book/agents/clean-machine-macos.md).
#
# Usage:
#   clean-machine-macos-agent.sh --home DIR --archive regia-engine-<version>.tar.gz [options]
#
#   --home DIR          an empty folder that becomes the clean user's home: rustup, the toolchain, the engine
#                       and the project all land in it. The run starts from an empty environment (no CARGO_HOME,
#                       RUSTUP_HOME or Homebrew; PATH=/usr/bin:/bin:/usr/sbin:/sbin)
#   --archive FILE      the engine archive, made with `regia engine package` (book/start/install.md § 0)
#   --template ID       the project template; the book must have a `walkthrough=new,template=ID` fence
#                       (default first_person)
#   --profile NAME      the package profile agent.package builds: dev, shipping or a [profiles.<name>] entry
#                       (default dev)
#   --book DIR          read the book from DIR instead of the unpacked engine (dry runs default to the book
#                       next to this script)
#   --out DIR           log, clean-machine.json and the editor's output (default ./clean-machine-out)
#   --min-free-gb N     refuse to start with less than N GB free on the home folder's disk (default 40)
#   --editor-timeout S  seconds to wait for the editor's ready line (default 600)
#   --package-timeout S seconds to wait for the package job (default 7200)
#   --allow-dirty       run with a home folder that is not empty
#   --dry-run           print the plan (the book's commands, in order) and exit; works on any host
#
# The run holds `caffeinate -s -i -w <its pid>` so the Mac does not sleep while it builds. It never signs with
# an identity and never notarizes: the .app it checks carries the ad-hoc signature `regia package` writes.
#
# Exit status: 0 every step passed, 1 a step failed, 2 usage. Error codes start a line on stderr:
# clean_machine_usage, clean_machine_needs_macos, clean_machine_archive_missing, clean_machine_not_clean,
# clean_machine_disk_low, clean_machine_xcode_missing, clean_machine_book_fence_missing,
# clean_machine_step_failed, clean_machine_editor_not_ready, clean_machine_package_failed,
# clean_machine_package_timeout, clean_machine_app_missing, clean_machine_app_signed.

HOME_DIR=
ARCHIVE=
TEMPLATE=first_person
PROFILE=dev
BOOK=
OUT=./clean-machine-out
MIN_FREE_GB=40
EDITOR_TIMEOUT=600
PACKAGE_TIMEOUT=7200
ALLOW_DIRTY=0
DRY=0
# Set on the second pass, after the script has restarted itself in the clean environment.
INNER=0
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
SCRIPT_PATH="$SCRIPT_DIR/$(basename "$0")"
CLEAN_PATH=/usr/bin:/bin:/usr/sbin:/sbin

usage() {
    echo "clean_machine_usage: $1" >&2
    echo "run with --help for the options" >&2
    exit 2
}

fail() {
    # $1 code, $2 message
    echo "$1: $2" >&2
    [ -n "${LOG:-}" ] && echo "$1: $2" >>"$LOG"
    FAILED="$1"
    finish 1
}

is_count() {
    case "$1" in '' | *[!0-9]*) return 1 ;; *) return 0 ;; esac
}

ORIG_ARGS=
while [ $# -gt 0 ]; do
    case "$1" in
    -h | --help)
        sed -n '3,34p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    --home | --archive | --template | --profile | --book | --out | --min-free-gb | --editor-timeout | --package-timeout)
        [ $# -ge 2 ] || usage "$1 needs a value"
        case "$1" in
        --home) HOME_DIR=$2 ;;
        --archive) ARCHIVE=$2 ;;
        --template) TEMPLATE=$2 ;;
        --profile) PROFILE=$2 ;;
        --book) BOOK=$2 ;;
        --out) OUT=$2 ;;
        --min-free-gb) MIN_FREE_GB=$2 ;;
        --editor-timeout) EDITOR_TIMEOUT=$2 ;;
        --package-timeout) PACKAGE_TIMEOUT=$2 ;;
        esac
        shift
        ;;
    --allow-dirty) ALLOW_DIRTY=1 ;;
    --dry-run) DRY=1 ;;
    --inner) INNER=1 ;;
    *) usage "unknown argument: $1" ;;
    esac
    shift
done

[ -n "$HOME_DIR" ] || usage "--home DIR is required (an empty folder for the clean user's home)"
[ -n "$ARCHIVE" ] || usage "--archive FILE is required"
ARCHIVE_NAME=$(basename "$ARCHIVE")
case "$ARCHIVE_NAME" in
regia-engine-?*.tar.gz) VERSION=${ARCHIVE_NAME#regia-engine-} VERSION=${VERSION%.tar.gz} ;;
*) usage "the archive must be named regia-engine-<version>.tar.gz (book/start/install.md § 0)" ;;
esac
case "$TEMPLATE" in '' | *[!a-z0-9_]*) usage "--template is a template id like first_person" ;; esac
case "$PROFILE" in '' | -* | *[!A-Za-z0-9_.:-]*) usage "--profile is a profile name like dev or shipping" ;; esac
for n in "$MIN_FREE_GB" "$EDITOR_TIMEOUT" "$PACKAGE_TIMEOUT"; do
    is_count "$n" || usage "a count option is not a number: $n"
done

# Prints the body of fence number $3 (1-based, default 1) whose info string is exactly $2 in page $1.
book_fence() {
    awk -v info="$2" -v want="${3:-1}" '
        /^```/ {
            if (inside) { inside = 0; if (n == want) exit; next }
            if (substr($0, 4) == info) { n++; if (n == want) { inside = 1; found = 1 } }
            next
        }
        inside { print }
        END { if (!found) exit 3 }
    ' "$1"
}

# Reads fence $2 (occurrence $3) of page $1 into FENCE, or fails with the book code.
need_fence() {
    if [ ! -r "$1" ]; then
        fail clean_machine_book_fence_missing "$1 is not readable"
    fi
    FENCE=$(book_fence "$1" "$2" "${3:-1}") || fail clean_machine_book_fence_missing "$1 has no \`\`\`$2 fence (number ${3:-1})"
    [ -n "$FENCE" ] || fail clean_machine_book_fence_missing "$1: the \`\`\`$2 fence is empty"
}

json_str() {
    printf '"%s"' "$(printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g' | tr '\n\t' '  ')"
}

# A JSON number for an unsigned integer, null for anything else.
json_num() {
    case "$1" in '' | *[!0-9]*) printf 'null' ;; *) printf '%s' "$1" ;; esac
}

STEPS_JSON=
FAILED=
STEP_COUNT=0

# Records one step for clean-machine.json: name, command, exit status, seconds.
record() {
    entry="{\"step\":$(json_str "$1"),\"command\":$(json_str "$2"),\"status\":$3,\"seconds\":$4}"
    if [ -z "$STEPS_JSON" ]; then STEPS_JSON=$entry; else STEPS_JSON="$STEPS_JSON,$entry"; fi
}

say() {
    echo "$*"
    [ -n "${LOG:-}" ] && echo "$*" >>"$LOG"
    return 0
}

# Adapts one book line for an unattended run. `xcode-select --install` opens a dialog at the console that
# only a person can approve; when the tools are already present the line has nothing to do, and the run
# records the folder `xcode-select -p` reports instead. Without them the run stops with
# clean_machine_xcode_missing before anything is installed.
adapt() {
    line=$1
    case "$line" in
    "xcode-select --install") line="xcode-select -p" ;;
    esac
    printf '%s' "$line"
}

# Runs the lines of a book fence in this shell (so `cd`, `export` and `.` carry to the next step).
run_fence() {
    step=$1
    body=$2
    STEP_COUNT=$((STEP_COUNT + 1))
    say "== step $STEP_COUNT: $step"
    # A here-document keeps the loop in this shell; a pipe would run it in a subshell.
    while IFS= read -r raw; do
        [ -n "$raw" ] || continue
        cmd=$(adapt "$raw")
        [ "$cmd" != "$raw" ] && say "   (book: $raw; the command-line tools are already installed)"
        say "\$ $cmd"
        if [ "$DRY" = 1 ]; then
            continue
        fi
        t0=$(date +%s)
        eval "$cmd" >>"$LOG" 2>&1 </dev/null
        rc=$?
        t1=$(date +%s)
        record "$step" "$cmd" "$rc" $((t1 - t0))
        if [ "$rc" != 0 ]; then
            say "   exit status $rc"
            return "$rc"
        fi
    done <<EOF
$body
EOF
    return 0
}

# Runs one harness command (not from the book) with the same logging and record.
run_cmd() {
    step=$1
    shift
    say "\$ $*"
    [ "$DRY" = 1 ] && return 0
    t0=$(date +%s)
    "$@" >>"$LOG" 2>&1 </dev/null
    rc=$?
    t1=$(date +%s)
    record "$step" "$*" "$rc" $((t1 - t0))
    [ "$rc" = 0 ] || say "   exit status $rc"
    return "$rc"
}

finish() {
    status=$1
    if [ -n "${EDITOR_PID:-}" ] && kill -0 "$EDITOR_PID" 2>/dev/null; then
        kill "$EDITOR_PID" 2>/dev/null
    fi
    if [ "$DRY" = 1 ] || [ -z "${OUT_ABS:-}" ]; then
        exit "$status"
    fi
    {
        printf '{"schema":1,"ok":%s,' "$([ "$status" = 0 ] && echo true || echo false)"
        printf '"failure":%s,' "$(json_str "${FAILED:-}")"
        printf '"template":%s,"profile":%s,"version":%s,' \
            "$(json_str "$TEMPLATE")" "$(json_str "$PROFILE")" "$(json_str "$VERSION")"
        printf '"host":{"name":%s,"model":%s,"chip":%s,"memory_bytes":%s,"os":%s,"arch":%s},' \
            "$(json_str "${HOST_NAME:-}")" "$(json_str "${HOST_MODEL:-}")" "$(json_str "${HOST_CHIP:-}")" \
            "$(json_num "${HOST_MEM:-}")" "$(json_str "${OS_NAME:-}")" "$(json_str "${HOST_ARCH:-}")"
        printf '"xcode_tools":%s,"pre_state":%s,"caffeinate":%s,' \
            "$(json_str "${XCODE_PATH:-}")" "$(json_str "${PRE_STATE:-}")" "$(json_str "${CAFFEINATE:-}")"
        printf '"project":%s,"package_job":%s,"artifact":%s,' \
            "$(json_str "${PROJECT:-}")" "$(json_str "${JOB:-}")" "$(json_str "${ARTIFACT:-}")"
        printf '"app":{"path":%s,"arch":%s,"signature":%s,"team":%s,"notarized":%s,"gatekeeper":%s},' \
            "$(json_str "${APP:-}")" "$(json_str "${APP_ARCH:-}")" "$(json_str "${APP_SIGNATURE:-}")" \
            "$(json_str "${APP_TEAM:-}")" "${APP_NOTARIZED:-null}" "$(json_str "${APP_GATEKEEPER:-}")"
        printf '"editor_exit":%s,"steps":[%s]}\n' "$(json_str "${EDITOR_EXIT:-}")" "$STEPS_JSON"
    } >"$OUT_ABS/clean-machine.json"
    say "report: $OUT_ABS/clean-machine.json"
    exit "$status"
}

# ---------------------------------------------------------------- the outer pass (the caller's environment)

if [ "$INNER" != 1 ]; then
    if [ "$DRY" != 1 ]; then
        if [ "$(uname -s)" != Darwin ] || [ "$(uname -m)" != arm64 ]; then
            echo "clean_machine_needs_macos: this run needs an Apple Silicon Mac (use --dry-run to print the plan)" >&2
            exit 1
        fi
        [ -f "$ARCHIVE" ] || { echo "clean_machine_archive_missing: $ARCHIVE" >&2; exit 1; }
        mkdir -p "$HOME_DIR" "$OUT" || exit 1
        if [ -n "$(ls -A "$HOME_DIR")" ] && [ "$ALLOW_DIRTY" != 1 ]; then
            echo "clean_machine_not_clean: --home $HOME_DIR is not empty (pass --allow-dirty to run anyway)" >&2
            exit 1
        fi
        free_kb=$(df -Pk "$HOME_DIR" | awk 'NR == 2 { print $4 }')
        if ! is_count "$free_kb" || [ $((free_kb / 1048576)) -lt "$MIN_FREE_GB" ]; then
            echo "clean_machine_disk_low: $((${free_kb:-0} / 1048576)) GB free under $HOME_DIR, the run needs $MIN_FREE_GB" >&2
            exit 1
        fi
        HOME_ABS=$(cd "$HOME_DIR" && pwd)
        OUT_HOST=$(cd "$OUT" && pwd)
        ARCHIVE_ABS=$(cd "$(dirname "$ARCHIVE")" && pwd)/$ARCHIVE_NAME
    else
        HOME_ABS=$HOME_DIR
        OUT_HOST=$OUT
        ARCHIVE_ABS=$ARCHIVE
    fi
    echo "== host: a clean user environment, home $HOME_ABS, PATH=$CLEAN_PATH, nothing else inherited"
    echo "\$ caffeinate -s -i -w <this run's pid>"
    set -- --inner --home "$HOME_ABS" --archive "$ARCHIVE_ABS" --template "$TEMPLATE" --profile "$PROFILE" \
        --out "$OUT_HOST" --editor-timeout "$EDITOR_TIMEOUT" --package-timeout "$PACKAGE_TIMEOUT"
    [ -n "$BOOK" ] && set -- "$@" --book "$BOOK"
    [ "$ALLOW_DIRTY" = 1 ] && set -- "$@" --allow-dirty
    [ "$DRY" = 1 ] && set -- "$@" --dry-run
    echo "\$ env -i HOME=$HOME_ABS PATH=$CLEAN_PATH TMPDIR=$HOME_ABS/tmp sh clean-machine-macos-agent.sh $*"
    if [ "$DRY" != 1 ]; then
        mkdir -p "$HOME_ABS/tmp" || exit 1
        # `exec` keeps this pid, so the assertion lasts until the clean pass exits.
        caffeinate -s -i -w $$ &
    fi
    exec env -i HOME="$HOME_ABS" PATH="$CLEAN_PATH" TMPDIR="$HOME_ABS/tmp" USER="${USER:-}" \
        LOGNAME="${LOGNAME:-}" SHELL=/bin/zsh LANG=en_US.UTF-8 TERM=dumb REGIA_CLEAN_CAFFEINATE=1 \
        sh "$SCRIPT_PATH" "$@"
fi

# ---------------------------------------------------------------- the clean pass

CAFFEINATE=
[ "${REGIA_CLEAN_CAFFEINATE:-}" = 1 ] && [ "$DRY" != 1 ] && CAFFEINATE="caffeinate -s -i -w $$"

if [ "$DRY" = 1 ]; then
    [ -n "$BOOK" ] || BOOK="$SCRIPT_DIR/../book"
    say "== plan: a clean Mac user, template $TEMPLATE, package profile $PROFILE, reading $BOOK"
fi

# Step 0: nothing of Rust or the engine is in the clean environment yet.
PRE_STATE=
for t in cargo rustc rustup regia regia-editor brew; do
    command -v "$t" >/dev/null 2>&1 && PRE_STATE="$PRE_STATE $t"
done
[ -e "$HOME/.cargo" ] && PRE_STATE="$PRE_STATE ~/.cargo"
[ -e "$HOME/.rustup" ] && PRE_STATE="$PRE_STATE ~/.rustup"
say "== step 0: clean_machine_check: no cargo, rustc, rustup, regia, regia-editor or brew on PATH; no ~/.cargo or ~/.rustup"
if [ "$DRY" != 1 ] && [ -n "$PRE_STATE" ] && [ "$ALLOW_DIRTY" != 1 ]; then
    echo "clean_machine_not_clean: already present:$PRE_STATE (pass --allow-dirty to run anyway)" >&2
    exit 1
fi

if [ "$DRY" != 1 ]; then
    OUT_ABS=$OUT
    LOG=$OUT_ABS/clean-machine.log
    : >"$LOG"
    HOST_NAME=$(hostname -s)
    HOST_MODEL=$(sysctl -n hw.model 2>/dev/null)
    HOST_CHIP=$(sysctl -n machdep.cpu.brand_string 2>/dev/null)
    HOST_MEM=$(sysctl -n hw.memsize 2>/dev/null)
    HOST_ARCH=$(uname -m)
    OS_NAME="$(sw_vers -productName 2>/dev/null) $(sw_vers -productVersion 2>/dev/null) ($(sw_vers -buildVersion 2>/dev/null))"
    say "host: $HOST_NAME, $HOST_MODEL, $HOST_CHIP, $((${HOST_MEM:-0} / 1073741824)) GB, $OS_NAME, $HOST_ARCH"
    say "home: $HOME (empty at the start), PATH=$PATH"
    say "already present:${PRE_STATE:- nothing}"
    say "sleep: ${CAFFEINATE:-no caffeinate}"
    XCODE_PATH=$(xcode-select -p 2>/dev/null) ||
        fail clean_machine_xcode_missing "no Xcode command-line tools: run xcode-select --install at the Mac's console, approve the dialog, then run this again"
    say "xcode command-line tools: $XCODE_PATH"
fi

# The book comes from the archive itself: read it before unpacking, the way an agent reads the docs it was
# handed.
if [ -z "$BOOK" ]; then
    PREVIEW=$OUT_ABS/book-preview
    mkdir -p "$PREVIEW" || fail clean_machine_step_failed "mkdir $PREVIEW"
    run_cmd read_book tar -xzf "$ARCHIVE" -C "$PREVIEW" "regia-engine-$VERSION/book" ||
        fail clean_machine_book_fence_missing "the archive has no regia-engine-$VERSION/book folder"
    BOOK=$PREVIEW/regia-engine-$VERSION/book
fi
INSTALL=$BOOK/start/install.md
FIRST=$BOOK/getting-started.md

# Every fence the run needs, read before anything is installed, so a book gap fails at once.
need_fence "$INSTALL" "sh,walkthrough=install" 1
F_UNPACK=$(printf '%s\n' "$FENCE" | sed "s/<version>/$VERSION/g")
need_fence "$INSTALL" "sh,clean-machine=rustup" 1
F_RUSTUP=$FENCE
need_fence "$INSTALL" "sh,clean-machine=macos-tools" 1
F_TOOLS=$FENCE
need_fence "$INSTALL" "sh,walkthrough=install" 2
F_BUILD=$FENCE
need_fence "$INSTALL" "sh,walkthrough=verify" 1
F_VERIFY=$FENCE
need_fence "$INSTALL" "sh,clean-machine=macos-doctor" 1
F_DOCTOR=$FENCE
need_fence "$FIRST" "sh,walkthrough=new,template=$TEMPLATE" 1
F_NEW=$FENCE

# Book § 0: the archive sits in the download folder; unpack it there and work inside it.
DOWNLOADS=$HOME/Downloads
say "== harness: the archive is downloaded to ~/Downloads"
if [ "$DRY" != 1 ]; then
    mkdir -p "$DOWNLOADS" && cp "$ARCHIVE" "$DOWNLOADS/" && cd "$DOWNLOADS" ||
        fail clean_machine_step_failed "copy the archive to $DOWNLOADS"
fi
run_fence "book install.md § 0 (unpack)" "$F_UNPACK" || fail clean_machine_step_failed "unpack"
run_fence "book install.md § 1 (rustup)" "$F_RUSTUP" || fail clean_machine_step_failed "rustup"
run_fence "book install.md § 2 (macOS tools and target)" "$F_TOOLS" || fail clean_machine_step_failed "macOS tools"
run_fence "book install.md § 3 (build the tools)" "$F_BUILD" || fail clean_machine_step_failed "build the tools"
run_fence "book install.md § 3 (verify)" "$F_VERIFY" || fail clean_machine_step_failed "engine verify"
DOCTOR_RC=0
run_fence "book install.md § 4 (doctor, macOS)" "$F_DOCTOR" || DOCTOR_RC=$?

# Getting started § 1: a project in the home folder, outside the engine folder.
say "== harness: cd ~ (getting-started.md § 1: not inside the engine folder)"
if [ "$DRY" != 1 ]; then
    cd "$HOME" || fail clean_machine_step_failed "cd ~"
    : >"$OUT_ABS/.before-new"
fi
run_fence "book getting-started.md § 1 (new, $TEMPLATE)" "$F_NEW" || fail clean_machine_step_failed "regia new"
if [ "$DRY" != 1 ]; then
    PROJECT=$(find "$HOME" -mindepth 2 -maxdepth 2 -name Regia.toml -newer "$OUT_ABS/.before-new" 2>/dev/null | head -n 1)
    PROJECT=${PROJECT%/Regia.toml}
    [ -n "$PROJECT" ] || fail clean_machine_step_failed "regia new wrote no project with a Regia.toml under the home folder"
    say "project: $PROJECT"
    cd "$PROJECT" || fail clean_machine_step_failed "cd $PROJECT"
fi

# agents/cook-package.md and agents/safety.md: agent.package needs the build permission in .regia/agent.toml.
GRANT='permissions = ["read", "edit_scene", "assets", "play", "build"]'
say "== step: grant build (agents/cook-package.md, agents/safety.md)"
say "\$ $GRANT  >> .regia/agent.toml"
if [ "$DRY" != 1 ]; then
    mkdir -p .regia || fail clean_machine_step_failed "mkdir .regia"
    if [ -f .regia/agent.toml ] && grep -q '^permissions *=' .regia/agent.toml; then
        sed "s/^permissions *=.*/$GRANT/" .regia/agent.toml >.regia/agent.toml.new &&
            mv .regia/agent.toml.new .regia/agent.toml
    else
        printf '%s\n' "$GRANT" >>.regia/agent.toml
    fi || fail clean_machine_step_failed "write .regia/agent.toml"
    record grant_build "$GRANT" 0 0
fi

# agents/headless-editor.md: start the editor and wait for its ready line, never a timer.
say "== step: headless editor (agents/headless-editor.md)"
say "\$ regia editor --headless --project \"\$PWD\" > editor.out &"
say "   wait for {\"event\":\"ready\"} on the editor's stdout (at most $EDITOR_TIMEOUT s)"
if [ "$DRY" != 1 ]; then
    t0=$(date +%s)
    regia editor --headless --project "$PROJECT" >"$OUT_ABS/editor.out" 2>"$OUT_ABS/editor.err" </dev/null &
    EDITOR_PID=$!
    while ! grep -q '"event":"ready"' "$OUT_ABS/editor.out" 2>/dev/null; do
        kill -0 "$EDITOR_PID" 2>/dev/null ||
            fail clean_machine_editor_not_ready "the editor exited before its ready line (see editor.err)"
        [ $(($(date +%s) - t0)) -lt "$EDITOR_TIMEOUT" ] ||
            fail clean_machine_editor_not_ready "no ready line in $EDITOR_TIMEOUT s"
        sleep 1
    done
    record editor_ready "regia editor --headless --project $PROJECT" 0 $(($(date +%s) - t0))
    say "   $(grep '"event":"ready"' "$OUT_ABS/editor.out" | head -n 1)"
fi

# Pulls "key": value (a string, number or bool) out of a pretty-printed answer at nesting depth $3
# (1: the answer's own fields, 2: the fields of an object inside it, such as `result`). The depth is the
# indent `regia agent call` prints (two spaces a level), so an event's fields never match.
json_field() {
    sed -n "s/^ \{$((${3:-1} * 2))\}\"$1\": *\"\{0,1\}\([^\",]*\)\"\{0,1\},\{0,1\}$/\1/p" "$2" | head -n 1
}

# agents/cook-package.md and agents/jobs.md: agent.package answers a package job; poll agent.job_status
# with the answer's `next` until the job is finished.
PARAMS="{\"platform\": \"macos\", \"profile\": \"$PROFILE\", \"confirm\": true}"
say "== step: package in the editor (agents/cook-package.md)"
say "\$ regia agent call agent.package '$PARAMS'"
say "\$ regia agent call agent.job_status '{\"job\": \"<job>\", \"since\": <next>}'   (until finished)"
if [ "$DRY" != 1 ]; then
    t0=$(date +%s)
    regia agent call agent.package "$PARAMS" >"$OUT_ABS/package-call.json" 2>>"$LOG" </dev/null || {
        cat "$OUT_ABS/package-call.json" >>"$LOG"
        fail clean_machine_package_failed "agent.package was refused (see clean-machine.log)"
    }
    JOB=$(json_field job "$OUT_ABS/package-call.json")
    [ -n "$JOB" ] || {
        cat "$OUT_ABS/package-call.json" >>"$LOG"
        fail clean_machine_package_failed "agent.package answered no job (see clean-machine.log)"
    }
    say "   job $JOB"
    NEXT=0
    while :; do
        regia agent call agent.job_status "{\"job\": \"$JOB\", \"since\": $NEXT}" >"$OUT_ABS/job-status.json" 2>>"$LOG" </dev/null ||
            fail clean_machine_package_failed "agent.job_status failed (see clean-machine.log)"
        cat "$OUT_ABS/job-status.json" >>"$OUT_ABS/package-job.log"
        n=$(json_field next "$OUT_ABS/job-status.json")
        is_count "$n" && NEXT=$n
        [ "$(json_field finished "$OUT_ABS/job-status.json")" = true ] && break
        if [ $(($(date +%s) - t0)) -ge "$PACKAGE_TIMEOUT" ]; then
            regia agent call agent.job_cancel "{\"job\": \"$JOB\"}" >>"$LOG" 2>&1 </dev/null
            fail clean_machine_package_timeout "the package job ran past $PACKAGE_TIMEOUT s"
        fi
        [ "$(json_field more "$OUT_ABS/job-status.json")" = true ] || sleep 5
    done
    state=$(json_field state "$OUT_ABS/job-status.json")
    ok=$(json_field ok "$OUT_ABS/job-status.json" 2)
    ARTIFACT=$(json_field artifact "$OUT_ABS/job-status.json" 2)
    record package "agent.package $PARAMS" "$([ "$ok" = true ] && echo 0 || echo 1)" $(($(date +%s) - t0))
    say "   state $state, ok ${ok:-?}, artifact ${ARTIFACT:-?}, $(($(date +%s) - t0)) s"
    [ "$state" = done ] && [ "$ok" = true ] ||
        fail clean_machine_package_failed "agent.package did not finish ok (see package-job.log)"
fi

# user-guide/macos.md: the package is dist/macos/<Name>.app (and a .dmg beside it), ad-hoc signed, not
# notarized. The checks read the bundle; nothing here signs or notarizes it.
say "== step: the unsigned .app (user-guide/macos.md)"
say "\$ lipo -archs <Name>.app/Contents/MacOS/<exe>"
say "\$ codesign --verify --strict <Name>.app; codesign -dv <Name>.app   (Signature=adhoc, no TeamIdentifier)"
say "\$ spctl --assess --type execute <Name>.app   (recorded; an unnotarized app is rejected)"
if [ "$DRY" != 1 ]; then
    APP=$(find "$PROJECT/dist/macos" -mindepth 1 -maxdepth 1 -name '*.app' -type d 2>/dev/null | head -n 1)
    [ -n "$APP" ] || fail clean_machine_app_missing "no .app under $PROJECT/dist/macos"
    say "   app: $APP"
    EXE=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$APP/Contents/Info.plist" 2>/dev/null)
    [ -n "$EXE" ] && [ -f "$APP/Contents/MacOS/$EXE" ] ||
        fail clean_machine_app_missing "$APP has no Contents/Info.plist CFBundleExecutable in Contents/MacOS"
    APP_ARCH=$(lipo -archs "$APP/Contents/MacOS/$EXE" 2>>"$LOG")
    say "   arch: $APP_ARCH"
    [ "$APP_ARCH" = arm64 ] || fail clean_machine_app_missing "the executable is $APP_ARCH, not arm64 only"
    run_cmd verify_signature codesign --verify --strict --verbose=2 "$APP" ||
        fail clean_machine_app_missing "codesign --verify rejected $APP"
    codesign -dv --verbose=2 "$APP" >"$OUT_ABS/codesign.txt" 2>&1
    cat "$OUT_ABS/codesign.txt" >>"$LOG"
    APP_SIGNATURE=$(sed -n 's/^Signature=//p' "$OUT_ABS/codesign.txt" | head -n 1)
    APP_TEAM=$(sed -n 's/^TeamIdentifier=//p' "$OUT_ABS/codesign.txt" | head -n 1)
    say "   signature: ${APP_SIGNATURE:-none}, team: ${APP_TEAM:-none}"
    case "$APP_TEAM" in '' | "not set") ;; *) fail clean_machine_app_signed "$APP carries team $APP_TEAM: not an unsigned build" ;; esac
    [ "$APP_SIGNATURE" = adhoc ] || fail clean_machine_app_signed "$APP signature is '${APP_SIGNATURE:-none}', not the ad-hoc one"
    # A stapled notarization ticket appears in `codesign -dv` as `Notarization Ticket=stapled`.
    if grep -q '^Notarization Ticket=stapled' "$OUT_ABS/codesign.txt"; then APP_NOTARIZED=true; else APP_NOTARIZED=false; fi
    [ "$APP_NOTARIZED" = false ] || fail clean_machine_app_signed "$APP has a stapled notarization ticket"
    # spctl prefixes its verdict with the bundle path; the report keeps the verdict lines only.
    APP_GATEKEEPER=$(spctl --assess --type execute -vv "$APP" 2>&1 | tr '\n' ' ' | sed 's/ *$//')
    APP_GATEKEEPER=${APP_GATEKEEPER#"$APP: "}
    say "   notarized: $APP_NOTARIZED; gatekeeper: $APP_GATEKEEPER"
    record unsigned_app "$APP" 0 0
fi

say "== step: end the editor (agents/headless-editor.md)"
say "\$ regia agent call agent.shutdown"
if [ "$DRY" != 1 ]; then
    regia agent call agent.shutdown >>"$LOG" 2>&1 </dev/null
    i=0
    while kill -0 "$EDITOR_PID" 2>/dev/null && [ "$i" -lt 120 ]; do
        sleep 1
        i=$((i + 1))
    done
    if kill -0 "$EDITOR_PID" 2>/dev/null; then
        kill "$EDITOR_PID" 2>/dev/null || true
        sleep 1
        kill -9 "$EDITOR_PID" 2>/dev/null || true
        wait "$EDITOR_PID" 2>/dev/null || true
        EDITOR_PID=
        fail clean_machine_editor_shutdown "editor did not exit within 120 s after agent.shutdown"
    fi
    wait "$EDITOR_PID" 2>/dev/null
    EDITOR_EXIT=$(grep '"event":"exit"' "$OUT_ABS/editor.out" | head -n 1)
    say "   ${EDITOR_EXIT:-no exit line}"
    EDITOR_PID=
fi
say "== report: clean-machine.json, clean-machine.log, editor.out, package-job.log, codesign.txt in the output folder"

if [ "$DOCTOR_RC" = 3 ]; then
    fail clean_machine_step_failed "regia doctor could not run every check (exit status 3; the ???? rows of the doctor report)"
fi
if [ "$DOCTOR_RC" != 0 ]; then
    fail clean_machine_step_failed "regia doctor reported failures (exit status $DOCTOR_RC)"
fi
finish 0
