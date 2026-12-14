#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# deck-v08.sh LEG... : the v0.8 Steam Deck owed runs (plan § 3.1 A).
#
# Run ON THE DECK from a staged directory that holds the binaries (built on a glibc <= 2.41 host; SteamOS 3.8 has
# glibc 2.41, so a the test machine build that needs GLIBC_2.44 does not start there):
#   broadphase_cost         cargo build --release -p regia_detsim --example broadphase_cost
#   shadow_overlay_cost     cargo build --release -p regia_render --example shadow_overlay_cost
#   tunnels_frames          cargo test --release -p showcase --test tunnels_frames --no-run   (+ tunnels_scene/)
#   tsr_motion              cargo test -p lookdev --test tsr_motion --no-run                  (dev profile)
#   hello_window, agentcall.py, deckprobe.sh                                                  (PO-415, Game Mode)
#   Regia.toml              a copy of samples/hello_window/Regia.toml: hello_window must find a project in its
#                           working directory, or the agent ignores REGIA_AGENT_DIR and advertises its endpoint
#                           under the per-user data directory instead (the probe then finds no endpoint)
# Every leg takes the Deck's device lock itself (flock /tmp/regia-deck.lock), writes logs under out/, and prints
# one or more lines that start with the PO id. Legs: po400 po424 po446 po449 po440 po415 all check.
# `check` reads out/summary.txt and fails when any of the six ids has no line. No leg asserts a time: the numbers
# are read against the bars in the report, never inside this script. Nothing here changes engine behavior.
set -u
D=$(cd "$(dirname "$0")" && pwd)
O=$D/out
mkdir -p "$O"
SUM=$O/summary.txt
IDS="PO-400 PO-415 PO-424 PO-440 PO-446 PO-449"
LOCK=/tmp/regia-deck.lock
say() { echo "$*" | tee -a "$SUM"; }

# KI-PL-005: index query at 900 rows, 600 samples, pinned to core 3, five runs. One run lasts about a second, and
# the powersave governor (amd-pstate-epp, EPP balance_performance) can leave core 3 at its 1.70 GHz floor
# for all five back-to-back runs. Each run therefore first spins core 3 for WARM_S seconds (default 10; 0 = the
# unwarmed run) and logs core 3's clock after the spin, so the line says which clock the number was read at.
# Nothing is set: the governor, EPP, boost and TDP stay as they are.
po400() {
    local warm=${WARM_S:-10}
    for i in 1 2 3 4 5; do
        local tag="po400-w$warm-$i"
        taskset -c 3 bash -c '[ "$1" -gt 0 ] && timeout "$1" bash -c "while :; do :; done"
            echo "core3_mhz_before_run $(awk -F: "/^processor/{p=\$2+0} /cpu MHz/{if(p==3){gsub(/ /,\"\",\$2);print \$2}}" /proc/cpuinfo)"
            exec "$2" 900 600 --queries' _ "$warm" "$D/broadphase_cost" > "$O/$tag.log" 2>&1
        local rc=$?
        local p mhz
        p=$(python3 "$D/deck_v08_summ.py" broadphase "$O/$tag.log")
        mhz=$(grep -m1 core3_mhz_before_run "$O/$tag.log" | cut -d' ' -f2)
        say "PO-400 warm=${warm}s run $i rc=$rc query_index $p core3_mhz $mhz load $(cut -d' ' -f1 /proc/loadavg)"
    done
}

# One tunnels frame job (release binary). Env: PROFILE SIZE FRAMES PAIR MASKED GPUD.
tunnels() {
    local tag=$1
    (
        export REGIA_TUNNELS_SCENE="$D/tunnels_scene" REGIA_TUNNELS_PROFILE=${PROFILE:-Deck}
        export REGIA_TUNNELS_SIZE=${SIZE:-1280x800} REGIA_TUNNELS_FRAMES=${FRAMES:-240}
        export REGIA_TUNNELS_REPORT="$O/$tag.json"
        [ -n "${PAIR:-}" ] && export REGIA_TUNNELS_PAIR=$PAIR
        [ -n "${MASKED:-}" ] && export REGIA_TUNNELS_MASKED=$MASKED
        [ -n "${GPUD:-}" ] && export REGIA_TUNNELS_GPU_DRIVEN=$GPUD
        timeout 1200 "$D/tunnels_frames" --nocapture --test-threads=1 > "$O/$tag.log" 2>&1
    )
    local rc=$?
    local res row
    res=$(grep -m1 -E '^test result' "$O/$tag.log" | cut -c1-40)
    row=$(python3 "$D/deck_v08_summ.py" tunnels "$O/$tag.json")
    echo "rc=$rc $res | ${row:-no report}"
}

# Masked occlusion A/B on the Deck preset (the brief's command names no pair: the test's default, west).
po424() {
    for m in 0 1; do
        say "PO-424 masked=$m $(MASKED=$m tunnels po424-masked$m)"
    done
}

# Release rerun of the tunnels pair (east bar <= 1.0), both draw paths, three rounds; west once per path.
po449() {
    for r in 1 2 3; do
        for g in 0 1; do
            say "PO-449 east gpu_driven=$g round $r $(PAIR=east GPUD=$g tunnels po449-east-g$g-r$r)"
        done
    done
    for g in 0 1; do
        say "PO-449 west gpu_driven=$g $(PAIR=west GPUD=$g tunnels po449-west-g$g)"
    done
}

# Shadow overlay off/on (one binary draws both renderers), both sizes, both arg sets.
po446() {
    for size in "1280 800" "1280 720"; do
        for args in "240 40 8 2048" "240 100 24 2048"; do
            local tag="po446-${size// /x}-${args// /-}"
            # shellcheck disable=SC2086
            timeout 900 "$D/shadow_overlay_cost" $size $args > "$O/$tag.log" 2>&1
            local rc=$?
            say "PO-446 $size $args rc=$rc"
            grep -E '^(adapter|overlay )' "$O/$tag.log" | sed 's/^/PO-446   /' | tee -a "$SUM"
        done
    done
}

# TSR motion chart, dev profile, 4 tests.
po440() {
    timeout 1800 "$D/tsr_motion" --nocapture --test-threads=1 > "$O/po440-tsr_motion.log" 2>&1
    local rc=$?
    say "PO-440 tsr_motion rc=$rc $(grep -m1 -E '^test result' "$O/po440-tsr_motion.log" | cut -c1-60)"
    grep -E '^test .* \.\.\. ' "$O/po440-tsr_motion.log" | sed 's/^/PO-440   /' | tee -a "$SUM"
}

# The X display and auth file of the running Steam client (gamescope's Xwayland in Game Mode).
steam_x_env() {
    local pid
    for pid in $(pgrep -u "$(id -u)" -x steam) $(pgrep -u "$(id -u)" -x steamwebhelper); do
        local env
        env=$(tr '\0' '\n' < "/proc/$pid/environ" 2>/dev/null | grep -E '^(DISPLAY|XAUTHORITY)=')
        if echo "$env" | grep -q '^DISPLAY='; then
            echo "$env"
            return 0
        fi
    done
    return 1
}

# Wait (bounded, polling device state, not a test assert) until CMD succeeds; N tries 2 s apart.
wait_for() {
    local n=$1
    shift
    local i
    for i in $(seq 1 "$n"); do
        "$@" && return 0
        sleep 2
    done
    return 1
}
desktop_up() { pgrep -u "$(id -u)" -x kwin_wayland > /dev/null && [ -S "/run/user/$(id -u)/wayland-0" ]; }
game_up() { pgrep -u "$(id -u)" -f "^gamescope " > /dev/null && steam_x_env > /dev/null; }

# Exclusive fullscreen probe through gamescope's Xwayland (Game Mode). From Desktop Mode it switches the Deck to
# Game Mode for the probe and back to the Plasma Wayland session after it, all under ONE hold of the device lock
# (fd 9; a nested `flock` on the same file would wait for itself). The default login mode is not changed
# (`steamosctl switch-to-*` is a one-shot session switch). The probe's own calls log is the evidence.
# The session switch ends every process of the ssh login session, so start this leg outside it:
#   systemd-run --user --collect --unit regia-po415 --working-directory="$PWD" ./deck-v08.sh po415
# and read out/po415/driver.log afterwards.
po415() {
    local P=$O/po415
    mkdir -p "$P"
    (
        flock 9
        local was=desktop now=desktop
        game_up && was=game && now=game
        # PO415_WAS=desktop: the Deck was in Desktop Mode before an earlier, interrupted run; restore it after.
        was=${PO415_WAS:-$was}
        echo "start: was=$was now=$now login_mode=$(steamosctl get-default-login-mode 2>&1)" >> "$P/driver.log"
        if [ $now = desktop ]; then
            # systemd can refuse the switch while a session job is still queued (TransactionIsDestructive, seen
            # minutes after a session restart): ask again, three times at most.
            local t
            for t in 1 2 3; do
                steamosctl switch-to-game-mode >> "$P/driver.log" 2>&1 && break
                sleep 30
            done
            if ! wait_for 90 game_up; then
                echo "game mode did not come up in 180 s" >> "$P/driver.log"
            fi
            # Let the Steam client finish starting before a second client asks gamescope for modes.
            sleep 20
        fi
        local xenv
        xenv=$(steam_x_env)
        echo "steam x env: $(echo "$xenv" | tr '\n' ' ')" >> "$P/driver.log"
        pgrep -a gamescope >> "$P/driver.log" 2>&1
        pgrep -a Xwayland >> "$P/driver.log" 2>&1
        if pgrep -u "$(id -u)" -f "^gamescope " > /dev/null && [ -n "$xenv" ]; then
            echo "probe in game mode: gamescope $(pgrep -u "$(id -u)" -f "^gamescope " | head -1)" >> "$P/driver.log"
            (
                # shellcheck disable=SC2163
                while read -r kv; do export "$kv"; done <<< "$xenv"
                timeout 300 "$D/deckprobe.sh" "$D" "$P" x11
            ) >> "$P/probe.log" 2>&1
            echo "probe rc=$?" >> "$P/driver.log"
        else
            echo "probe skipped: not in Game Mode" >> "$P/driver.log"
        fi
        if [ $was = desktop ] && ! desktop_up; then
            steamosctl switch-to-desktop-mode plasma.desktop >> "$P/driver.log" 2>&1
            if wait_for 90 desktop_up; then
                echo "restored: kwin_wayland + wayland-0 up" >> "$P/driver.log"
            else
                echo "NOT RESTORED: desktop session did not come back in 180 s" >> "$P/driver.log"
            fi
        fi
        echo "end: login_mode=$(steamosctl get-default-login-mode 2>&1)" >> "$P/driver.log"
    ) 9> "$LOCK"
    say "PO-415 $(grep -E '^(start|probe in game mode|probe skipped|probe rc|restored|NOT RESTORED|end)' "$P/driver.log" | tr '\n' ';') $(grep -c '^## ' "$P/calls.log" 2>/dev/null) calls"
}

check() {
    local missing=0
    for id in $IDS; do
        if ! grep -q "^$id " "$SUM" 2>/dev/null; then
            echo "missing: $id"
            missing=1
        fi
    done
    [ $missing = 0 ] && echo "all six ids have a line in $SUM"
    return $missing
}

[ $# -eq 0 ] && { sed -n '3,14p' "$0"; exit 2; }
for leg in "$@"; do
    case "$leg" in
        po400 | po424 | po440 | po446 | po449)
            ( flock 9; "$leg"; ) 9>"$LOCK" ;;
        po415 | check) "$leg" ;;
        all)
            ( flock 9; po400; po446; po424; po449; po440; ) 9>"$LOCK" ;;
        *) echo "unknown leg: $leg"; exit 2 ;;
    esac
done
