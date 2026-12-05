#!/bin/sh
# Clean-Mac install proof for a packaged game (ADR-10297, plan item A exit bar 2).
#
# Takes the .dmg that `regia package --platform macos` wrote and runs it the way a player's Mac would,
# without developer setup: a fresh HOME, a PATH with no cargo, rustup or Homebrew, no Xcode tools
# (DEVELOPER_DIR points nowhere), the .dmg carrying the quarantine attribute a browser sets, the image
# mounted, the .app copied to a temporary Applications folder, then started. It records what Gatekeeper
# says about the unsigned build, checks that the game reaches its first frame through the agent protocol
# (play.wait_until + play.expect + a screenshot), and writes a report.
#
# Usage: scripts/macos-clean-install.sh [options] <game.dmg>
#   --regia PATH      the regia binary used as the agent client (default: `regia` on the caller's PATH)
#   --out DIR         report folder (default: ./clean-install-out); holds clean-install.log, .json, first-frame.png
#   --launch MODE     exec (default): run Contents/MacOS/<exe> directly with the quarantine kept. A build Gatekeeper
#                     rejects waits for an approval nobody can give over ssh; after --gk-wait seconds the run
#                     records that, stops the process, copies the app to a new path with the quarantine cleared (the
#                     effect of Open Anyway or `xattr -cr`; a blocked path stays blocked) and starts that copy. A signed and notarized build passes the first start.
#                     open: `open -n` the quarantined .app, as a double-click does; records what happens
#                     open-cleared: clear the quarantine first, then `open -n`
#   --gk-wait SECONDS how long the quarantined start may take to answer the agent before it counts as
#                     blocked (default 15)
#   --frames N        frames the game must have drawn (default 3)
#   --timeout SECONDS wait for the agent endpoint and the first frame (default 120)
#   --keep            keep the temporary folder (clean HOME, Applications, agent files)
#   --dry-run         print the plan; touch nothing, run nothing (any host)
#
# Exit codes: 0 every check passed; 1 a check failed; 2 usage, or not a Mac. Error codes are lowercase
# `clean_install_*` words at the start of a line.
set -u

SELF=$(basename "$0")
REGIA=""
OUT="./clean-install-out"
LAUNCH="exec"
FRAMES=3
TIMEOUT=120
GK_WAIT=15
KEEP=0
DRY=0
DMG=""

usage_error() {
    echo "clean_install_usage: $1" >&2
    echo "usage: $SELF [--regia PATH] [--out DIR] [--launch exec|open|open-cleared] [--frames N] [--timeout S] [--gk-wait S] [--keep] [--dry-run] <game.dmg>" >&2
    exit 2
}

while [ $# -gt 0 ]; do
    case "$1" in
        --regia) [ $# -ge 2 ] || usage_error "--regia needs a path"; REGIA="$2"; shift 2 ;;
        --out) [ $# -ge 2 ] || usage_error "--out needs a folder"; OUT="$2"; shift 2 ;;
        --launch) [ $# -ge 2 ] || usage_error "--launch needs a mode"; LAUNCH="$2"; shift 2 ;;
        --frames) [ $# -ge 2 ] || usage_error "--frames needs a number"; FRAMES="$2"; shift 2 ;;
        --timeout) [ $# -ge 2 ] || usage_error "--timeout needs seconds"; TIMEOUT="$2"; shift 2 ;;
        --gk-wait) [ $# -ge 2 ] || usage_error "--gk-wait needs seconds"; GK_WAIT="$2"; shift 2 ;;
        --keep) KEEP=1; shift ;;
        --dry-run) DRY=1; shift ;;
        -h | --help) sed -n '2,32p' "$0"; exit 0 ;;
        -*) usage_error "unknown option $1" ;;
        *) [ -z "$DMG" ] || usage_error "one .dmg only"; DMG="$1"; shift ;;
    esac
done
[ -n "$DMG" ] || usage_error "no .dmg given"
case "$LAUNCH" in exec | open | open-cleared) ;; *) usage_error "--launch is exec, open or open-cleared" ;; esac
case "$FRAMES" in '' | *[!0-9]*) usage_error "--frames is a whole number" ;; esac
case "$TIMEOUT" in '' | *[!0-9]*) usage_error "--timeout is whole seconds" ;; esac
case "$GK_WAIT" in '' | *[!0-9]*) usage_error "--gk-wait is whole seconds" ;; esac

if [ "$DRY" -eq 0 ]; then
    if [ "$(uname -s)" != "Darwin" ] || [ "$(uname -m)" != "arm64" ]; then
        echo "clean_install_needs_macos: this run needs an Apple Silicon Mac (use --dry-run to print the plan)" >&2
        exit 2
    fi
    [ -f "$DMG" ] || { echo "clean_install_dmg_missing: $DMG is not a file" >&2; exit 2; }
fi

# The caller's regia (agent client) is resolved before the PATH is scrubbed.
if [ -z "$REGIA" ]; then REGIA=$(command -v regia 2>/dev/null || true); fi
if [ -z "$REGIA" ] && [ "$DRY" -eq 0 ]; then
    echo "clean_install_regia_missing: pass --regia <path to the regia binary> (the agent client)" >&2
    exit 2
fi
[ -n "$REGIA" ] || REGIA="regia"

CLEAN_PATH="/usr/bin:/bin:/usr/sbin:/sbin"

# --- plumbing -------------------------------------------------------------------------------------------
if [ "$DRY" -eq 1 ]; then
    WORK="<work>"
else
    mkdir -p "$OUT" || exit 2
    OUT=$(cd "$OUT" && pwd)
    WORK=$(mktemp -d "${TMPDIR:-/tmp}/regia-clean-install.XXXXXX") || exit 2
fi
LOG="$OUT/clean-install.log"
[ "$DRY" -eq 1 ] || : >"$LOG"

say() {
    echo "$*"
    [ "$DRY" -eq 1 ] || echo "$*" >>"$LOG"
}

FAILS=0
check() { # name, ok(0/1), detail
    if [ "$2" -eq 0 ]; then say "PASS $1: $3"; else say "FAIL $1: $3"; FAILS=$((FAILS + 1)); fi
}

# Runs a command, or prints it in a dry run. The environment words are part of the printed line.
plan() { say "+ $*"; }

json_escape() { printf '%s' "$1" | tr '\n' ' ' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/[[:cntrl:]]/ /g'; }

APP_PID=""
MNT="$WORK/mnt"
MOUNTED=0
cleanup() {
    [ "$DRY" -eq 1 ] && return 0
    if [ -n "$APP_PID" ] && kill -0 "$APP_PID" 2>/dev/null; then kill "$APP_PID" 2>/dev/null; fi
    if [ "$MOUNTED" -eq 1 ]; then hdiutil detach "$MNT" -force >/dev/null 2>&1; MOUNTED=0; fi
    if [ "$KEEP" -eq 0 ]; then
        case "$WORK" in "${TMPDIR:-/tmp}"/regia-clean-install.*) rm -rf "$WORK" ;; esac
    fi
}
trap cleanup EXIT INT TERM

HOME_CLEAN="$WORK/home"
APPS="$WORK/Applications"
DL="$WORK/Downloads"
AGENT_DIR="$WORK/agent"
NO_DEV_DIR="$WORK/no-developer-dir"
DMG_NAME=$(basename "$DMG")
DMG_DL="$DL/$DMG_NAME"
UUID_Q="00000000-0000-4000-8000-000000000000"

say "== regia macOS clean-install run: $DMG_NAME, launch=$LAUNCH, frames>=$FRAMES =="

# --- 1. the clean environment ---------------------------------------------------------------------------
if [ "$DRY" -eq 1 ]; then
    plan "mktemp -d ${TMPDIR:-/tmp}/regia-clean-install.XXXXXX"
    plan "mkdir -p HOME=$HOME_CLEAN $APPS $DL $AGENT_DIR"
    plan "PATH=$CLEAN_PATH command -v cargo rustc rustup brew   # each must be absent"
    plan "DEVELOPER_DIR=$NO_DEV_DIR xcrun --find clang   # must fail: no Xcode tools"
else
    mkdir -p "$HOME_CLEAN/tmp" "$APPS" "$DL" "$AGENT_DIR" "$MNT"
    chmod 700 "$AGENT_DIR"
    say "+ clean HOME=$HOME_CLEAN PATH=$CLEAN_PATH"
    leak=""
    for t in cargo rustc rustup brew; do
        if PATH="$CLEAN_PATH" command -v "$t" >/dev/null 2>&1; then leak="$leak $t"; fi
    done
    check "clean_path" "$([ -z "$leak" ] && echo 0 || echo 1)" "cargo, rustc, rustup and brew are not resolvable on PATH=$CLEAN_PATH${leak:+ (found:$leak)}"
    if DEVELOPER_DIR="$NO_DEV_DIR" PATH="$CLEAN_PATH" xcrun --find clang >/dev/null 2>&1; then
        NO_XCODE=false
    else
        NO_XCODE=true
    fi
    check "no_xcode_tools" "$([ "$NO_XCODE" = true ] && echo 0 || echo 1)" "xcrun --find clang fails with DEVELOPER_DIR=$NO_DEV_DIR"
fi

# --- 2. the download: the .dmg as a browser saves it ----------------------------------------------------
if [ "$DRY" -eq 1 ]; then
    plan "cp $DMG $DMG_DL"
    plan "xattr -w com.apple.quarantine '0083;<unix time in hex>;Safari;$UUID_Q' $DMG_DL"
else
    cp "$DMG" "$DMG_DL"
    QVAL="0083;$(printf '%x' "$(date +%s)");Safari;$UUID_Q"
    xattr -w com.apple.quarantine "$QVAL" "$DMG_DL"
    say "+ xattr -w com.apple.quarantine '$QVAL' $DMG_DL"
    have=$(xattr -p com.apple.quarantine "$DMG_DL" 2>/dev/null || true)
    check "dmg_quarantined" "$([ -n "$have" ] && echo 0 || echo 1)" "the downloaded copy carries com.apple.quarantine"
fi

# --- 3. mount, copy the .app to a temp Applications folder ----------------------------------------------
APP_NAME="<App>.app"
if [ "$DRY" -eq 1 ]; then
    plan "hdiutil attach -nobrowse -readonly -noverify -mountpoint $MNT $DMG_DL"
    plan "ls $MNT   # holds <App>.app and an Applications link"
    plan "ditto $MNT/$APP_NAME $APPS/$APP_NAME   # the drag onto Applications"
    plan "xattr -w com.apple.quarantine <same value> $APPS/$APP_NAME   # what Finder does for a copy out of a quarantined image"
else
    if hdiutil attach -nobrowse -readonly -noverify -mountpoint "$MNT" "$DMG_DL" >>"$LOG" 2>&1; then
        MOUNTED=1
        check "dmg_mounts" 0 "hdiutil attach of the quarantined image"
    else
        check "dmg_mounts" 1 "hdiutil attach failed (see the log)"
        exit 1
    fi
    APP_NAME=""
    for a in "$MNT"/*.app; do [ -d "$a" ] && APP_NAME=$(basename "$a") && break; done
    [ -n "$APP_NAME" ] || { check "dmg_holds_app" 1 "no .app at the top of the image"; exit 1; }
    check "dmg_holds_app" 0 "$APP_NAME"
    [ -e "$MNT/Applications" ] && check "dmg_has_applications_link" 0 "Applications link present" || check "dmg_has_applications_link" 1 "no Applications link"
    say "+ ditto $MNT/$APP_NAME $APPS/$APP_NAME"
    ditto "$MNT/$APP_NAME" "$APPS/$APP_NAME" || { check "app_copy" 1 "ditto failed"; exit 1; }
    xattr -w com.apple.quarantine "$QVAL" "$APPS/$APP_NAME"
    say "+ xattr -w com.apple.quarantine <same value> $APPS/$APP_NAME"
    hdiutil detach "$MNT" >/dev/null 2>&1 && MOUNTED=0
fi
APP="$APPS/$APP_NAME"
PLIST="$APP/Contents/Info.plist"
if [ "$DRY" -eq 0 ]; then
    EXE=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$PLIST" 2>/dev/null || true)
    BUNDLE_ID=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$PLIST" 2>/dev/null || true)
    MINOS=$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$PLIST" 2>/dev/null || true)
    check "bundle_executable" "$([ -x "$APP/Contents/MacOS/$EXE" ] && echo 0 || echo 1)" "CFBundleExecutable=$EXE, id=$BUNDLE_ID, LSMinimumSystemVersion=$MINOS"
else
    EXE="<exe>"
    BUNDLE_ID="<id>"
    MINOS="13.0"
fi

# --- 4. what the bundle needs from the machine ----------------------------------------------------------
if [ "$DRY" -eq 1 ]; then
    plan "otool -L $APP/Contents/MacOS/$EXE   # every dylib under /usr/lib, /System or @executable_path"
    plan "codesign --verify --deep --strict -vv $APP"
    plan "codesign -dvv $APP   # Signature=adhoc"
else
    LIBS=$(otool -L "$APP/Contents/MacOS/$EXE" 2>/dev/null | tail -n +2 | awk '{print $1}')
    outside=""
    for l in $LIBS; do
        case "$l" in /usr/lib/* | /System/Library/* | @executable_path/* | @loader_path/*) ;; *) outside="$outside $l" ;; esac
    done
    check "dylibs_system_only" "$([ -z "$outside" ] && echo 0 || echo 1)" "$(echo "$LIBS" | wc -l | tr -d ' ') linked libraries${outside:+; outside the system:$outside}"
    if cs=$(codesign --verify --deep --strict -vv "$APP" 2>&1); then rc=0; else rc=1; fi
    check "codesign_verify" "$rc" "$(echo "$cs" | tr '\n' ' ')"
    CS_INFO=$(codesign -dvv "$APP" 2>&1 | tr '\n' ' ')
    say "codesign -dvv: $CS_INFO"
    case "$CS_INFO" in *"Signature=adhoc"*) SIG="adhoc" ;; *"Authority=Developer ID"*) SIG="developer_id" ;; *) SIG="other" ;; esac
fi

# --- 5. Gatekeeper's verdict ----------------------------------------------------------------------------
if [ "$DRY" -eq 1 ]; then
    plan "spctl --assess --type execute -vv $APP   # unsigned or ad-hoc: rejected; Developer ID + notarized: accepted"
    plan "spctl --assess --type open --context context:primary-signature -vv $DMG_DL"
    plan "syspolicy_check distribution $APP   # where the macOS release has it"
else
    GK_APP=$(spctl --assess --type execute -vv "$APP" 2>&1); GK_APP_RC=$?
    GK_DMG=$(spctl --assess --type open --context context:primary-signature -vv "$DMG_DL" 2>&1); GK_DMG_RC=$?
    say "spctl execute rc=$GK_APP_RC: $(echo "$GK_APP" | tr '\n' ' ')"
    say "spctl open (dmg) rc=$GK_DMG_RC: $(echo "$GK_DMG" | tr '\n' ' ')"
    if command -v syspolicy_check >/dev/null 2>&1; then
        SP=$(syspolicy_check distribution "$APP" 2>&1 | head -c 600 | tr '\n' ' ')
        say "syspolicy_check distribution: $SP"
    fi
    if [ "$GK_APP_RC" -eq 0 ]; then GK_VERDICT="accepted"; else GK_VERDICT="rejected"; fi
    say "RECORD gatekeeper verdict for the .app: $GK_VERDICT (signature $SIG)"
fi

# --- 6. launch in the clean environment -----------------------------------------------------------------
CLEAN_ENV="HOME=$HOME_CLEAN PATH=$CLEAN_PATH DEVELOPER_DIR=$NO_DEV_DIR TMPDIR=$HOME_CLEAN/tmp USER=player LOGNAME=player LANG=en_US.UTF-8 REGIA_AGENT_DIR=$AGENT_DIR"
GK_LAUNCH="not_run"
start_app() { # starts the app; sets APP_PID for exec
    case "$LAUNCH" in
        exec)
            # shellcheck disable=SC2086
            env -i $CLEAN_ENV "$APP/Contents/MacOS/$EXE" >"$OUT/app.stdout.log" 2>"$OUT/app.stderr.log" &
            APP_PID=$!
            say "+ env -i <clean env> $APP/Contents/MacOS/$EXE   (pid $APP_PID)"
            ;;
        open | open-cleared)
            # shellcheck disable=SC2086
            env -i $CLEAN_ENV open -n --env "REGIA_AGENT_DIR=$AGENT_DIR" --stdout "$OUT/app.stdout.log" --stderr "$OUT/app.stderr.log" "$APP"
            say "+ open -n --env REGIA_AGENT_DIR=$AGENT_DIR $APP   (rc $?)"
            ;;
    esac
}
wait_endpoint() { # seconds; sets waited
    waited=0
    while [ ! -f "$AGENT_DIR/endpoint.json" ] && [ "$waited" -lt "$1" ]; do
        sleep 1
        waited=$((waited + 1))
    done
}
gk_prompt_logged() { # did syspolicyd log a prompt that waits for a response?
    log show --last 5m --predicate 'process == "syspolicyd"' 2>/dev/null | grep -c "Prompt shown" | tr -d ' '
}
if [ "$DRY" -eq 1 ]; then
    case "$LAUNCH" in
        exec)
            plan "env -i $CLEAN_ENV $APP/Contents/MacOS/$EXE &   # quarantine kept"
            plan "wait ${GK_WAIT}s for endpoint.json; none: log show --predicate 'process == \"syspolicyd\"' | grep 'Prompt shown'   # Gatekeeper is waiting for an approval"
            plan "kill <pid>; ditto $APP $WORK/Applications-opened/<App>.app; xattr -dr com.apple.quarantine $WORK/Applications-opened/<App>.app   # the effect of Open Anyway / xattr -cr; the blocked path stays blocked, so a fresh copy"
            plan "env -i $CLEAN_ENV $WORK/Applications-opened/<App>.app/Contents/MacOS/$EXE &"
            ;;
        open) plan "env -i $CLEAN_ENV open -n --env REGIA_AGENT_DIR=$AGENT_DIR $APP   # a double-click: Gatekeeper decides" ;;
        open-cleared)
            plan "xattr -dr com.apple.quarantine $APP   # the effect of Open Anyway / xattr -cr"
            plan "env -i $CLEAN_ENV open -n --env REGIA_AGENT_DIR=$AGENT_DIR $APP"
            ;;
    esac
else
    [ "$LAUNCH" = "open-cleared" ] && { xattr -dr com.apple.quarantine "$APP"; say "+ xattr -dr com.apple.quarantine $APP"; }
    PROMPTS_BEFORE=$(gk_prompt_logged)
    start_app
    if [ "$LAUNCH" = "exec" ]; then
        wait_endpoint "$GK_WAIT"
        if [ -f "$AGENT_DIR/endpoint.json" ]; then
            GK_LAUNCH="started_without_prompt"
        else
            PROMPTS_AFTER=$(gk_prompt_logged)
            # Alive, silent, no agent: the start is held. The prompt lines are supporting evidence only (the
            # system policy daemon does not log a second prompt for a build it already asked about).
            if kill -0 "$APP_PID" 2>/dev/null; then
                GK_LAUNCH="blocked_waiting_for_approval"
            else
                GK_LAUNCH="exited_before_agent"
            fi
            say "RECORD quarantined start: $GK_LAUNCH (no agent endpoint after ${GK_WAIT}s; syspolicyd prompt lines ${PROMPTS_BEFORE:-0} -> ${PROMPTS_AFTER:-0}; process $(ps -o state=,command= -p "$APP_PID" 2>/dev/null | cut -c1-60 | tr -s ' '))"
            kill "$APP_PID" 2>/dev/null
            i=0; while kill -0 "$APP_PID" 2>/dev/null && [ "$i" -lt 10 ]; do sleep 1; i=$((i + 1)); done
            kill -9 "$APP_PID" 2>/dev/null
            # The blocked path stays blocked, even once the quarantine is gone (the system policy daemon keeps its
            # verdict per path), so the approved app is a fresh copy.
            APP_OPENED="$WORK/Applications-opened/$APP_NAME"
            mkdir -p "$WORK/Applications-opened"
            ditto "$APP" "$APP_OPENED"
            xattr -dr com.apple.quarantine "$APP_OPENED"
            say "+ ditto <app> $APP_OPENED; xattr -dr com.apple.quarantine $APP_OPENED   (what Open Anyway ends in: a launch with no quarantine)"
            APP="$APP_OPENED"
            rm -rf "$AGENT_DIR"; mkdir -p "$AGENT_DIR"; chmod 700 "$AGENT_DIR"
            start_app
        fi
    elif [ "$LAUNCH" = "open" ]; then
        wait_endpoint "$GK_WAIT"
        if [ -f "$AGENT_DIR/endpoint.json" ]; then
            GK_LAUNCH="started_without_prompt"
        else
            PROMPTS_AFTER=$(gk_prompt_logged)
            if [ "${PROMPTS_AFTER:-0}" -gt "${PROMPTS_BEFORE:-0}" ]; then GK_LAUNCH="blocked_waiting_for_approval"; else GK_LAUNCH="no_agent_no_new_prompt_line"; fi
            say "RECORD quarantined open: $GK_LAUNCH (no agent endpoint after ${GK_WAIT}s; syspolicyd prompt lines ${PROMPTS_BEFORE:-0} -> ${PROMPTS_AFTER:-0}); a dialog may be waiting on the Mac's screen"
        fi
    fi
fi

# --- 7. the agent protocol: first frame -----------------------------------------------------------------
agent() { # method, params-json: the agent client runs in the same clean environment
    # shellcheck disable=SC2086
    env -i HOME="$HOME_CLEAN" PATH="$CLEAN_PATH" REGIA_AGENT_DIR="$AGENT_DIR" "$REGIA" agent call "$1" "$2" --project "$WORK" ${3:+--out "$3"}
}
COND="{\"resource\":\"Time\",\"path\":\"frame\",\"op\":\"gte\",\"value\":$FRAMES}"
if [ "$DRY" -eq 1 ]; then
    plan "wait for $AGENT_DIR/endpoint.json (up to ${TIMEOUT}s)"
    plan "regia agent call agent.hello '{\"client\":\"macos-clean-install\",\"model\":\"script\"}' --project $WORK"
    plan "regia agent call play.wait_until '{\"condition\":$COND,\"timeout_ms\":<timeout>}'"
    plan "regia agent call play.expect '{\"assertions\":[{\"name\":\"first frames drawn\",\"condition\":$COND}]}'"
    plan "regia agent call seeing.screenshot '{\"target\":\"window\",\"timeout_ms\":30000}' --out $OUT/first-frame.png"
    plan "kill <pid from endpoint.json>   # the game exits; exit status recorded"
    plan "hdiutil detach $MNT   # already detached after the copy; the trap detaches again on failure"
    exit 0
fi

wait_endpoint "$TIMEOUT"
FRAME_OK=1
HELLO=""
SHOT_BYTES=0
if [ -f "$AGENT_DIR/endpoint.json" ]; then
    check "agent_endpoint" 0 "endpoint.json appeared after ${waited}s"
    EP_PID=$(sed -n 's/.*"pid" *: *\([0-9][0-9]*\).*/\1/p' "$AGENT_DIR/endpoint.json" | head -n 1)
    [ -n "$EP_PID" ] && APP_PID="$EP_PID"
    HELLO=$(agent agent.hello '{"client":"macos-clean-install","model":"script"}' 2>&1 | tr '\n' ' ')
    say "agent.hello: $(echo "$HELLO" | head -c 300)"
    WAIT_OUT=$(agent play.wait_until "{\"condition\":$COND,\"timeout_ms\":$((TIMEOUT * 1000 > 120000 ? 120000 : TIMEOUT * 1000))}" 2>&1 | tr '\n' ' ')
    say "play.wait_until: $WAIT_OUT"
    case "$WAIT_OUT" in *'"satisfied": true'* | *'"satisfied":true'*) check "first_frame_wait_until" 0 "Time.frame >= $FRAMES" ;; *) check "first_frame_wait_until" 1 "Time.frame did not reach $FRAMES" ;; esac
    EXPECT_OUT=$(agent play.expect "{\"assertions\":[{\"name\":\"first frames drawn\",\"condition\":$COND}]}" 2>&1 | tr '\n' ' ')
    say "play.expect: $EXPECT_OUT"
    case "$EXPECT_OUT" in *'"pass": true'* | *'"pass":true'*) check "first_frame_expect" 0 "assertion held" ;; *) check "first_frame_expect" 1 "assertion did not hold" ;; esac
    if agent seeing.screenshot '{"target":"window","timeout_ms":30000}' "$OUT/first-frame.png" >>"$LOG" 2>&1 && [ -s "$OUT/first-frame.png" ]; then
        SHOT_BYTES=$(wc -c <"$OUT/first-frame.png" | tr -d ' ')
        MAGIC=$(head -c 8 "$OUT/first-frame.png" | od -An -tx1 | tr -d ' \n')
        DIMS=$(sips -g pixelWidth -g pixelHeight "$OUT/first-frame.png" 2>/dev/null | awk '/pixel/{printf "%s ", $2}')
        # A uniform 16:9 frame compresses to a few hundred bytes; a lit scene is far larger.
        if [ "$MAGIC" = "89504e470d0a1a0a" ]; then pngok=0; else pngok=1; fi
        check "first_frame_screenshot_png" "$pngok" "$SHOT_BYTES bytes, ${DIMS:-unknown size}"
        check "first_frame_not_blank" "$([ "$SHOT_BYTES" -gt 8192 ] && echo 0 || echo 1)" "PNG larger than 8192 bytes ($SHOT_BYTES)"
    else
        check "first_frame_screenshot_png" 1 "seeing.screenshot gave no image"
    fi
else
    check "agent_endpoint" 1 "no endpoint.json after ${waited}s; the game did not start, or a Gatekeeper dialog is waiting (launch=$LAUNCH)"
fi

# --- 8. where the app wrote, and the end ----------------------------------------------------------------
TOUCHED=$(cd "$HOME_CLEAN" 2>/dev/null && find . -type f ! -path './tmp/*' 2>/dev/null | head -n 20 | tr '\n' ' ')
say "files the app wrote under the clean HOME: ${TOUCHED:-none}"
if [ -n "$APP_PID" ] && kill -0 "$APP_PID" 2>/dev/null; then
    kill "$APP_PID" 2>/dev/null
    i=0
    while kill -0 "$APP_PID" 2>/dev/null && [ "$i" -lt 30 ]; do sleep 1; i=$((i + 1)); done
    if kill -0 "$APP_PID" 2>/dev/null; then
        check "app_exits_on_sigterm" 1 "still running after 30s"
        kill -9 "$APP_PID" 2>/dev/null
    else
        check "app_exits_on_sigterm" 0 "exited within ${i}s"
    fi
fi
APP_PID=""

[ "$FAILS" -eq 0 ] && RESULT="pass" || RESULT="fail"
{
    printf '{\n  "schema": "regia-macos-clean-install/1",\n'
    printf '  "result": "%s",\n  "failed_checks": %s,\n' "$RESULT" "$FAILS"
    printf '  "dmg": "%s",\n  "app": "%s",\n  "bundle_id": "%s",\n  "minimum_macos": "%s",\n' "$(json_escape "$DMG_NAME")" "$(json_escape "$APP_NAME")" "$(json_escape "$BUNDLE_ID")" "$(json_escape "$MINOS")"
    printf '  "host_macos": "%s",\n  "launch": "%s",\n' "$(sw_vers -productVersion)" "$LAUNCH"
    printf '  "signature": "%s",\n  "gatekeeper": { "verdict": "%s", "spctl_exit": %s, "spctl_text": "%s", "dmg_exit": %s, "dmg_text": "%s" },\n' "$SIG" "$GK_VERDICT" "$GK_APP_RC" "$(json_escape "$GK_APP")" "$GK_DMG_RC" "$(json_escape "$GK_DMG")"
    printf '  "quarantined_start": "%s",\n' "$GK_LAUNCH"
    printf '  "no_xcode_tools": %s,\n  "first_frame_png_bytes": %s\n}\n' "$NO_XCODE" "$SHOT_BYTES"
} >"$OUT/clean-install.json"
say "== $RESULT ($FAILS failed checks); report: $OUT/clean-install.json =="
[ "$FAILS" -eq 0 ]
