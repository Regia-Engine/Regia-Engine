#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# clean-machine-linux-agent.sh: an agent installs Regia Engine on a clean Linux machine from the book alone,
# creates a project from a template, and builds it in the headless editor (ADR-12415,
# book/agents/clean-machine-linux.md).
#
# Usage:
#   clean-machine-linux-agent.sh --container IMAGE --archive regia-engine-<version>.tar.gz [options]
#   clean-machine-linux-agent.sh --here --archive regia-engine-<version>.tar.gz [options]
#
#   --container IMAGE   start a fresh container of IMAGE (debian:bookworm, ubuntu:24.04, fedora:41,
#                       archlinux:latest) and run the steps inside it
#   --here              this machine is the clean machine (a fresh VM or user); it must have no Rust and no
#                       Regia Engine tools yet
#   --archive FILE      the engine archive, made with `regia engine package` (book/start/install.md § 0)
#   --template ID       the project template; the book must have a `walkthrough=new,template=ID` fence
#                       (default first_person)
#   --profile NAME      the cargo profile agent.build_game builds (default debug)
#   --distro NAME       debian, fedora or arch: the row of the book's package table (default: from
#                       /etc/os-release, or from the image name)
#   --book DIR          read the book from DIR instead of the unpacked engine (dry runs default to the book
#                       next to this script)
#   --out DIR           log, clean-machine.json and the editor's output (default ./clean-machine-out)
#   --runtime NAME      podman or docker (default: podman when installed)
#   --cpus N            container CPU cap (default 8)
#   --cpuset LIST       container CPU list (for example 0-15)
#   --memory SIZE       container memory cap (default 24g)
#   --home DIR          mount the empty host folder DIR as the container's home, so the toolchain and the
#                       build land on a disk you choose (it must be empty: the machine stays clean)
#   --editor-timeout S  seconds to wait for the editor's ready line (default 600)
#   --build-timeout S   seconds to wait for the build job (default 7200)
#   --allow-dirty       run --here on a machine that already has Rust or Regia Engine tools
#   --keep              keep the container after the run
#   --dry-run           print the plan (the book's commands, in order) and exit; works on any host
#
# Exit status: 0 every step passed, 1 a step failed, 2 usage. Error codes start a line on stderr:
# clean_machine_usage, clean_machine_archive_missing, clean_machine_not_clean,
# clean_machine_book_fence_missing, clean_machine_book_row_missing, clean_machine_unsupported_distro,
# clean_machine_runtime_missing, clean_machine_step_failed, clean_machine_editor_not_ready,
# clean_machine_build_failed, clean_machine_build_timeout.

MODE=
ARCHIVE=
HOME_DIR=
TEMPLATE=first_person
PROFILE=debug
DISTRO=
BOOK=
OUT=./clean-machine-out
RUNTIME=
CPUS=8
CPUSET=
MEMORY=24g
EDITOR_TIMEOUT=600
BUILD_TIMEOUT=7200
ALLOW_DIRTY=0
# Set by the container mode only: an image lacks what every desktop install has (package lists, curl, CA
# certificates); installing those is the harness's job, not the book's.
CONTAINER_PREP=0
KEEP=0
DRY=0
IMAGE=
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
SCRIPT_PATH="$SCRIPT_DIR/$(basename "$0")"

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

while [ $# -gt 0 ]; do
    case "$1" in
    -h | --help)
        sed -n '3,40p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    --here)
        [ -n "$MODE" ] && usage "--here and --container exclude each other"
        MODE=here
        ;;
    --container)
        [ -n "$MODE" ] && usage "--here and --container exclude each other"
        [ $# -ge 2 ] || usage "--container needs an image"
        MODE=container
        IMAGE=$2
        shift
        ;;
    --archive | --template | --profile | --distro | --book | --out | --runtime | --cpus | --cpuset | --memory | --home | --editor-timeout | --build-timeout)
        [ $# -ge 2 ] || usage "$1 needs a value"
        case "$1" in
        --archive) ARCHIVE=$2 ;;
        --template) TEMPLATE=$2 ;;
        --profile) PROFILE=$2 ;;
        --distro) DISTRO=$2 ;;
        --book) BOOK=$2 ;;
        --out) OUT=$2 ;;
        --runtime) RUNTIME=$2 ;;
        --cpus) CPUS=$2 ;;
        --cpuset) CPUSET=$2 ;;
        --memory) MEMORY=$2 ;;
        --home) HOME_DIR=$2 ;;
        --editor-timeout) EDITOR_TIMEOUT=$2 ;;
        --build-timeout) BUILD_TIMEOUT=$2 ;;
        esac
        shift
        ;;
    --allow-dirty) ALLOW_DIRTY=1 ;;
    --container-prep) CONTAINER_PREP=1 ;;
    --keep) KEEP=1 ;;
    --dry-run) DRY=1 ;;
    *) usage "unknown argument: $1" ;;
    esac
    shift
done

[ -n "$MODE" ] || usage "choose --here or --container IMAGE"
[ -n "$ARCHIVE" ] || usage "--archive FILE is required"
ARCHIVE_NAME=$(basename "$ARCHIVE")
case "$ARCHIVE_NAME" in
regia-engine-?*.tar.gz) VERSION=${ARCHIVE_NAME#regia-engine-} VERSION=${VERSION%.tar.gz} ;;
*) usage "the archive must be named regia-engine-<version>.tar.gz (book/start/install.md § 0)" ;;
esac
case "$TEMPLATE" in '' | *[!a-z0-9_]*) usage "--template is a template id like first_person" ;; esac
case "$PROFILE" in '' | -* | *[!A-Za-z0-9_.:-]*) usage "--profile is a cargo profile name" ;; esac
case "$DISTRO" in '' | debian | fedora | arch) ;; *) usage "--distro is debian, fedora or arch" ;; esac
for n in "$CPUS" "$EDITOR_TIMEOUT" "$BUILD_TIMEOUT"; do is_count "$n" || usage "a count option is not a number: $n"; done
case "$CPUSET" in *[!0-9,-]*) usage "--cpuset is a CPU list like 0-15" ;; esac
case "$MEMORY" in '' | *[!0-9a-zA-Z]*) usage "--memory is a size like 24g" ;; esac
case "$RUNTIME" in '' | podman | docker) ;; *) usage "--runtime is podman or docker" ;; esac

# The row label of book/start/install.md § 2 for a distribution.
distro_label() {
    case "$1" in
    debian) echo "Debian, Ubuntu" ;;
    fedora) echo "Fedora" ;;
    arch) echo "Arch" ;;
    esac
}

# The distribution family of this machine, from /etc/os-release.
host_distro() {
    [ -r /etc/os-release ] || return 1
    ids=$(. /etc/os-release && echo "${ID:-} ${ID_LIKE:-}")
    for id in $ids; do
        case "$id" in
        debian | ubuntu) echo debian && return 0 ;;
        fedora | rhel) echo fedora && return 0 ;;
        arch) echo arch && return 0 ;;
        esac
    done
    return 1
}

# The distribution family of a container image, from its name.
image_distro() {
    case "$1" in
    *fedora*) echo fedora ;;
    *arch*) echo arch ;;
    *debian* | *ubuntu*) echo debian ;;
    *) return 1 ;;
    esac
}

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

# Prints the command cell of the "Distribution | Command" table row labelled $2 in page $1.
book_row() {
    awk -v label="$2" '
        /^\| *Distribution *\| *Command *\|/ { table = 1; next }
        table && !/^\|/ { exit }
        table {
            n = split($0, cell, "|")
            name = cell[2]; cmd = cell[3]
            gsub(/^ +| +$/, "", name); gsub(/^ +| +$/, "", cmd); gsub(/`/, "", cmd)
            if (name == label) { print cmd; found = 1; exit }
        }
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

# Adapts one book line for an unattended run: drops sudo when already root, and adds the package
# manager's assume-yes flag (the person who started the run approved the install by starting it).
adapt() {
    line=$1
    if [ "$(id -u)" = 0 ]; then
        case "$line" in "sudo "*) line=${line#sudo } ;; esac
    fi
    case "$line" in
    *"apt install "*) line=$(printf '%s' "$line" | sed 's/apt install /apt install -y /') ;;
    *"dnf install "*) line=$(printf '%s' "$line" | sed 's/dnf install /dnf install -y /') ;;
    *"pacman -S "*) line=$(printf '%s' "$line" | sed 's/pacman -S /pacman -S --noconfirm /') ;;
    esac
    printf '%s' "$line"
}

json_str() {
    printf '"%s"' "$(printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g' | tr '\n\t' '  ')"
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
        [ "$cmd" != "$raw" ] && say "   (book: $raw)"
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
    if [ "$DRY" = 1 ] || [ -z "${OUT_ABS:-}" ]; then
        exit "$status"
    fi
    {
        printf '{"schema":1,"ok":%s,' "$([ "$status" = 0 ] && echo true || echo false)"
        printf '"failure":%s,' "$(json_str "${FAILED:-}")"
        printf '"distro":%s,"template":%s,"profile":%s,"version":%s,' \
            "$(json_str "$DISTRO")" "$(json_str "$TEMPLATE")" "$(json_str "$PROFILE")" "$(json_str "$VERSION")"
        printf '"os":%s,"pre_state":%s,' "$(json_str "${OS_NAME:-}")" "$(json_str "${PRE_STATE:-}")"
        printf '"project":%s,"build_job":%s,"build_offline_retry":%s,' \
            "$(json_str "${PROJECT:-}")" "$(json_str "${JOB:-}")" "${OFFLINE_RETRY:-false}"
        printf '"editor_exit":%s,"steps":[%s]}\n' "$(json_str "${EDITOR_EXIT:-}")" "$STEPS_JSON"
    } >"$OUT_ABS/clean-machine.json"
    say "report: $OUT_ABS/clean-machine.json"
    if [ -n "${EDITOR_PID:-}" ] && kill -0 "$EDITOR_PID" 2>/dev/null; then
        kill "$EDITOR_PID" 2>/dev/null
    fi
    exit "$status"
}

# ---------------------------------------------------------------- container mode (the host side)

if [ "$MODE" = container ]; then
    [ -n "$DISTRO" ] || DISTRO=$(image_distro "$IMAGE") ||
        usage "cannot tell the distribution of $IMAGE: pass --distro"
    if [ -z "$RUNTIME" ]; then
        if command -v podman >/dev/null 2>&1; then RUNTIME=podman; else RUNTIME=docker; fi
    fi
    if [ "$DRY" != 1 ]; then
        command -v "$RUNTIME" >/dev/null 2>&1 || { echo "clean_machine_runtime_missing: $RUNTIME is not installed" >&2; exit 1; }
        [ -f "$ARCHIVE" ] || { echo "clean_machine_archive_missing: $ARCHIVE" >&2; exit 1; }
        mkdir -p "$OUT" || exit 1
        if [ -n "$HOME_DIR" ]; then
            mkdir -p "$HOME_DIR" || exit 1
            if [ -n "$(ls -A "$HOME_DIR")" ]; then
                echo "clean_machine_not_clean: --home $HOME_DIR is not empty" >&2
                exit 1
            fi
        fi
    fi
    ARCHIVE_ABS=$(cd "$(dirname "$ARCHIVE")" 2>/dev/null && pwd)/$ARCHIVE_NAME
    OUT_HOST=$(cd "$OUT" 2>/dev/null && pwd) || OUT_HOST=$OUT
    set -- run
    [ "$KEEP" = 1 ] || set -- "$@" --rm
    set -- "$@" --cpus "$CPUS" --memory "$MEMORY"
    [ -n "$CPUSET" ] && set -- "$@" --cpuset-cpus "$CPUSET"
    HOME_ABS=
    if [ -n "$HOME_DIR" ]; then
        HOME_ABS=$(cd "$HOME_DIR" 2>/dev/null && pwd) || HOME_ABS=$HOME_DIR
        set -- "$@" -v "$HOME_ABS:/root" -e HOME=/root
    fi
    set -- "$@" --security-opt label=disable -e DEBIAN_FRONTEND=noninteractive \
        -v "$ARCHIVE_ABS:/harness/$ARCHIVE_NAME:ro" \
        -v "$SCRIPT_PATH:/harness/clean-machine-linux-agent.sh:ro" \
        -v "$OUT_HOST:/out" \
        "$IMAGE" sh /harness/clean-machine-linux-agent.sh --here --container-prep \
        --archive "/harness/$ARCHIVE_NAME" --distro "$DISTRO" --template "$TEMPLATE" --profile "$PROFILE" \
        --editor-timeout "$EDITOR_TIMEOUT" --build-timeout "$BUILD_TIMEOUT" --out /out
    echo "== host: a fresh $IMAGE container, capped at $CPUS CPUs${CPUSET:+ ($CPUSET)} and $MEMORY"
    echo "\$ $RUNTIME $*"
    if [ "$DRY" = 1 ]; then
        echo "== inside the container:"
        sh "$SCRIPT_PATH" --dry-run --here --container-prep --distro "$DISTRO" --template "$TEMPLATE" \
            --profile "$PROFILE" --archive "$ARCHIVE" ${BOOK:+--book "$BOOK"}
        exit $?
    fi
    "$RUNTIME" "$@"
    rc=$?
    # Rootless Podman maps the container's root to the host user, but `tar` run as root keeps the archive's
    # owner ids, which land on sub-ids the host user cannot remove. Hand the output and the home back.
    if [ "$RUNTIME" = podman ] && [ "$(id -u)" != 0 ]; then
        podman unshare chown -R 0:0 "$OUT_HOST" ${HOME_ABS:+"$HOME_ABS"} ||
            echo "warning: could not hand $OUT_HOST back to this user; remove it with podman unshare rm -rf" >&2
    fi
    exit $rc
fi

# ---------------------------------------------------------------- the clean machine (--here)


if [ -z "$DISTRO" ]; then
    DISTRO=$(host_distro) || {
        echo "clean_machine_unsupported_distro: /etc/os-release names no Debian, Ubuntu, Fedora or Arch system; pass --distro" >&2
        exit 1
    }
fi
LABEL=$(distro_label "$DISTRO")
OS_NAME=$( (. /etc/os-release 2>/dev/null && echo "${PRETTY_NAME:-}") || true)

if [ "$DRY" = 1 ]; then
    [ -n "$BOOK" ] || BOOK="$SCRIPT_DIR/../book"
    say "== plan: a clean $LABEL machine, template $TEMPLATE, profile $PROFILE, reading $BOOK"
else
    [ -f "$ARCHIVE" ] || { echo "clean_machine_archive_missing: $ARCHIVE" >&2; exit 1; }
fi

# Step 0: nothing of Rust or the engine is on the machine yet.
PRE_STATE=
for t in cargo rustc rustup regia regia-editor; do
    command -v "$t" >/dev/null 2>&1 && PRE_STATE="$PRE_STATE $t"
done
[ -e "$HOME/.cargo" ] && PRE_STATE="$PRE_STATE ~/.cargo"
[ -e "$HOME/.rustup" ] && PRE_STATE="$PRE_STATE ~/.rustup"
say "== step 0: clean_machine_check: no cargo, rustc, rustup, regia or regia-editor on PATH; no ~/.cargo or ~/.rustup"
if [ "$DRY" != 1 ] && [ -n "$PRE_STATE" ] && [ "$ALLOW_DIRTY" != 1 ]; then
    echo "clean_machine_not_clean: already present:$PRE_STATE (pass --allow-dirty to run anyway)" >&2
    exit 1
fi

if [ "$DRY" != 1 ]; then
    mkdir -p "$OUT" || exit 1
    OUT_ABS=$(cd "$OUT" && pwd)
    LOG=$OUT_ABS/clean-machine.log
    : >"$LOG"
    say "machine: ${OS_NAME:-unknown}, $(uname -srm), $(nproc 2>/dev/null || echo '?') CPUs"
    say "already present:${PRE_STATE:- nothing}"
fi

# Container prep: only what a stock desktop install already has.
if [ "$CONTAINER_PREP" = 1 ]; then
    say "== harness: container prep (package lists, curl, CA certificates; a desktop install has them)"
    case "$DISTRO" in
    debian)
        run_cmd container_prep apt-get update || fail clean_machine_step_failed "apt-get update"
        run_cmd container_prep apt-get install -y --no-install-recommends curl ca-certificates ||
            fail clean_machine_step_failed "apt-get install curl"
        ;;
    fedora)
        command -v curl >/dev/null 2>&1 || run_cmd container_prep dnf install -y curl ||
            fail clean_machine_step_failed "dnf install curl"
        ;;
    arch)
        run_cmd container_prep pacman -Syu --noconfirm curl ca-certificates ||
            fail clean_machine_step_failed "pacman -Syu"
        ;;
    esac
fi

# The book comes from the archive itself: read it before unpacking, the way an agent reads the docs it
# was handed.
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
F_PACKAGES=$(book_row "$INSTALL" "$LABEL") ||
    fail clean_machine_book_row_missing "$INSTALL has no '$LABEL' row in its Distribution | Command table"
need_fence "$INSTALL" "sh,walkthrough=install" 2
F_BUILD=$FENCE
need_fence "$INSTALL" "sh,walkthrough=verify" 1
F_VERIFY=$FENCE
need_fence "$INSTALL" "sh,walkthrough=doctor" 1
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
run_fence "book install.md § 2 ($LABEL packages)" "$F_PACKAGES" || fail clean_machine_step_failed "packages"
run_fence "book install.md § 3 (build the tools)" "$F_BUILD" || fail clean_machine_step_failed "build the tools"
run_fence "book install.md § 3 (verify)" "$F_VERIFY" || fail clean_machine_step_failed "engine verify"
DOCTOR_RC=0
run_fence "book install.md § 4 (doctor)" "$F_DOCTOR" || DOCTOR_RC=$?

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

# agents/code.md and agents/safety.md: agent.build_game needs the build permission in .regia/agent.toml.
GRANT='permissions = ["read", "edit_scene", "assets", "play", "build"]'
say "== step: grant build (agents/code.md, agents/safety.md)"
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

# agents/agent-seat.md: the default seat refuses the build permission, so the project's owner gives the
# agent the drive seat.
say "== step: give the agent the drive seat (agents/agent-seat.md)"
say "\$ regia project seat drive --project \"\$PWD\""
if [ "$DRY" != 1 ]; then
    regia project seat drive --project "$PROJECT" >>"$LOG" 2>&1 </dev/null ||
        fail clean_machine_step_failed "regia project seat drive"
    record drive_seat "regia project seat drive" 0 0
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

# agents/code.md and agents/jobs.md: agent.build_game answers a build job; poll agent.job_status
# with the answer's `next` until the job is finished.
build() {
    params=$1
    say "\$ regia agent call agent.build_game '$params'"
    say "\$ regia agent call agent.job_status '{\"job\": \"<job>\", \"since\": <next>}'   (until finished)"
    [ "$DRY" = 1 ] && return 0
    t0=$(date +%s)
    regia agent call agent.build_game "$params" >"$OUT_ABS/build-call.json" 2>>"$LOG" </dev/null || {
        cat "$OUT_ABS/build-call.json" >>"$LOG"
        return 1
    }
    JOB=$(json_field job "$OUT_ABS/build-call.json")
    [ -n "$JOB" ] || { cat "$OUT_ABS/build-call.json" >>"$LOG"; return 1; }
    say "   job $JOB"
    NEXT=0
    while :; do
        regia agent call agent.job_status "{\"job\": \"$JOB\", \"since\": $NEXT}" >"$OUT_ABS/job-status.json" 2>>"$LOG" </dev/null ||
            return 1
        cat "$OUT_ABS/job-status.json" >>"$OUT_ABS/build-job.log"
        n=$(json_field next "$OUT_ABS/job-status.json")
        is_count "$n" && NEXT=$n
        if [ "$(json_field finished "$OUT_ABS/job-status.json")" = true ]; then
            break
        fi
        if [ $(($(date +%s) - t0)) -ge "$BUILD_TIMEOUT" ]; then
            regia agent call agent.job_cancel "{\"job\": \"$JOB\"}" >>"$LOG" 2>&1 </dev/null
            FAILED=clean_machine_build_timeout
            return 2
        fi
        [ "$(json_field more "$OUT_ABS/job-status.json")" = true ] || sleep 5
    done
    state=$(json_field state "$OUT_ABS/job-status.json")
    ok=$(json_field ok "$OUT_ABS/job-status.json" 2)
    errors=$(json_field error_count "$OUT_ABS/job-status.json" 2)
    record build_game "agent.build_game $params" "$([ "$ok" = true ] && echo 0 || echo 1)" $(($(date +%s) - t0))
    say "   state $state, ok ${ok:-?}, errors ${errors:-?}, $(($(date +%s) - t0)) s"
    [ "$state" = done ] && [ "$ok" = true ]
}

say "== step: build in the editor (agents/code.md)"
OFFLINE_RETRY=false
build "{\"profile\": \"$PROFILE\"}"
rc=$?
[ "$rc" = 2 ] && fail clean_machine_build_timeout "the build job ran past $BUILD_TIMEOUT s"
if [ "$rc" != 0 ]; then
    # The default is offline; `regia new` fetches the project's crates, and a project whose fetch
    # failed needs the network once (agents/code.md, `offline`).
    say "   the offline build failed; once more with \"offline\": false"
    OFFLINE_RETRY=true
    build "{\"profile\": \"$PROFILE\", \"offline\": false}"
    rc=$?
    [ "$rc" = 2 ] && fail clean_machine_build_timeout "the build job ran past $BUILD_TIMEOUT s"
    [ "$rc" = 0 ] || fail clean_machine_build_failed "agent.build_game did not finish ok (see build-job.log)"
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
    wait "$EDITOR_PID" 2>/dev/null
    EDITOR_EXIT=$(grep '"event":"exit"' "$OUT_ABS/editor.out" | head -n 1)
    say "   ${EDITOR_EXIT:-no exit line}"
    EDITOR_PID=
fi
say "== report: clean-machine.json, clean-machine.log, editor.out, build-job.log in the output folder"

if [ "$DOCTOR_RC" = 3 ]; then
    fail clean_machine_step_failed "regia doctor could not run every check (exit status 3; the ???? rows of the doctor report)"
fi
if [ "$DOCTOR_RC" != 0 ]; then
    fail clean_machine_step_failed "regia doctor reported failures (exit status $DOCTOR_RC)"
fi
finish 0
