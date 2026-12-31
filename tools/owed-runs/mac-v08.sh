#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# mac-v08.sh LEG... : the v0.8 Mac M5 owed runs (plan § 3.1 A and § 3.3).
#
# Run ON THE MAC (the test Mac, Apple Silicon, bash 3.2) from a `git archive` of the base in <root>/src, with the
# cargo target in <root>/target and logs in <root>/out (<root> is this script's ../../.. ; override with ROOT=).
# The script keeps the Mac awake itself (`caffeinate -i -s -w $$`: -s only holds on AC power, -i holds on battery).
# Every leg writes <out>/<leg>.log, ends that log with `regia-leg-rc <leg> <rc>`, and prints one or more lines that
# start with the PO id into <out>/summary.txt. `check` fails when any of the brief's ids has no line there.
# No leg asserts a time: numbers are read against the bars in the report, never inside this script. Nothing here
# changes engine behavior or the tree (no bless: REGIA_BLESS is unset for every leg).
#
# Legs: anim detlegs aipins physics agent platform netclippy net terrain cli testutils render fsr editor sweep
#       macpass doctor live perf others detrows passrows cleanup_rows prune check
# `others` prints a NOT-RUN line with the reason for rows this host cannot run (owner, signing, other hosts), so the
# summary still names every id.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=${ROOT:-$(cd "$HERE/../../.." && pwd)}
SRC=$ROOT/src
O=${OUT:-$ROOT/out}
mkdir -p "$O"
SUM=$O/summary.txt
IDS="PO-300 PO-302 PO-304 PO-305 PO-306 PO-308 PO-313 PO-319 PO-361 PO-363 PO-364 PO-371 PO-379 PO-384 PO-390 PO-405
PO-407 PO-408 PO-409 PO-411 PO-412 PO-417 PO-418 PO-422 PO-431 PO-452 PO-453 PO-455 PO-456 PO-457 PO-461 PO-463"
export PATH=$HOME/.cargo/bin:/opt/homebrew/bin:$PATH
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target} CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-8}
unset REGIA_BLESS
caffeinate -i -s -w $$ &
say() { echo "$*" | tee -a "$SUM"; }
# results <log>: libtest's totals, summed over every `test result:` line of the log.
results() {
    awk '/^test result:/ { for (i = 1; i <= NF; i++) { if ($(i+1) ~ /^passed/) p += $i; if ($(i+1) ~ /^failed/) f += $i;
         if ($(i+1) ~ /^ignored/) g += $i }; n++ }
         END { printf "results=%d passed=%d failed=%d ignored=%d", n, p, f, g }' "$1"
}
# firstfail <log>: the first failing test name or panic line, or `-`.
firstfail() { grep -m1 -E '^test .* FAILED$|panicked at|^error(\[|:)' "$1" | cut -c1-240 || true; }
# run <leg> <cargo args...>: one cargo command, logged.
run() {
    local leg=$1; shift
    echo "== $(date +%T) $leg: cargo $*" >> "$O/$leg.log"
    (cd "$SRC" && nice -n 10 cargo "$@") >> "$O/$leg.log" 2>&1
    local rc=$?
    echo "regia-leg-rc $leg $rc" >> "$O/$leg.log"
    return $rc
}
# prune: drop linked test executables (no extension, executable) older than PRUNE_MIN minutes (default 90) so the
# disk lasts; rlibs and build scripts stay. The age floor keeps a binary another change in the same target just linked
# (the cargo lock covers the build, not the run).
prune() {
    find "$CARGO_TARGET_DIR/debug/deps" -maxdepth 1 -type f -perm -u+x ! -name '*.*' -mmin +${PRUNE_MIN:-90} -delete 2>/dev/null
    say "# prune $(date +%T) free $(df -h "$ROOT" | awk 'NR==2 {print $4}')"
}
notrun() { local id=$1; shift; say "$id NOT-RUN $*"; }

anim() { # PO-300, PO-302
    local L=$O/anim.log
    : > "$L"
    run anim test -p regia_animation --test plant_lock_identity --test chain_ik_nodes_review_c --no-fail-fast -- --nocapture
    local rc=$?
    say "PO-300 rc=$rc plant_lock_identity $(grep -E '^test .*(ok|FAILED)$' "$L" | grep -c . ) tests; $(grep -m3 -iE 'digest|0x[0-9a-f]{16}' "$L" | tr '\n' ' ' | cut -c1-300)"
    say "PO-302 rc=$rc $(grep -E 'finding_retargeted_body_aim_axis_follows_the_target_rigs_bone_roll' "$L" | head -1)"
    say "# anim $(results "$L") first: $(firstfail "$L")"
}

detlegs() { # PO-304 PO-305 PO-306 PO-456 PO-457 PO-461 PO-463 PO-455 (world_geom part)
    local D=$O/detlegs
    (cd "$SRC" && nice -n 10 tools/det-legs/legs.sh native "$D") > "$O/detlegs.log" 2>&1
    echo "regia-leg-rc detlegs $?" >> "$O/detlegs.log"
    for s in detsim nav navdet wgeom terrain netsoak; do
        say "# detlegs $s $(grep -m1 regia-leg-rc "$D/$s.log" 2>/dev/null) $(results "$D/$s.log") first: $(firstfail "$D/$s.log")"
    done
    detrows
}

# detrows: one line per PO id from the det-leg logs (the pinned value or test line each row names).
detrows() {
    local D=$O/detlegs
    t() { grep -h -m1 -E "^test $1 \.\.\. " "$D"/*.log 2>/dev/null | sed 's/^test //'; }
    say "PO-304 $(grep -h -m1 'portal_sound digest' "$D/wgeom.log") | $(t portal_sound_bits_are_pinned)"
    say "PO-305 $(grep -h -m1 '^LP corpus' "$D/detsim.log") | $(t lp_bits_match_the_pinned_hash)"
    say "PO-306 $(grep -h 'regia-atan2-vectors' "$D/detsim.log" | sed 's/.*"set":"\([a-z]*\)".*"hash":"\([0-9a-f]*\)","expected":"\([0-9a-f]*\)".*/\1 \2 expected \3/' | tr '\n' ' ')| det goldens not ok: $(grep -h 'regia-det-golden' "$D"/*.log | grep -v -c -E '"status":"(ok|unrecorded_target)"') | $(t the_lockstep_drivers_scripted_match_has_the_pinned_digest_on_this_host)"
    say "PO-456 $(t lattice_cook_hashes_are_pinned)"
    say "PO-457 $(t pages_bytes_are_equal_on_every_target)"
    say "PO-461 $(t lattice_cook_hashes_are_pinned) | $(t section_bytes_are_pinned_across_hosts) | query_pyramid ok $(grep -h -c -E '^test query_pyramid::.* ok$' "$D/wgeom.log")"
    say "PO-463 $(t two_peer_tunnel_drive_checksums_equal_x86_aarch64) | $(t native_sweep_bars_switchbacks_and_cinder)"
}

aipins() { # PO-306 crowd/ai pins (`-p regia_ai -p regia_rules`)
    : > "$O/aipins.log"
    run aipins test -p regia_ai -p regia_rules --no-fail-fast
    say "PO-306 aipins rc=$? $(results "$O/aipins.log") first: $(firstfail "$O/aipins.log")"
}

physics() { # PO-313
    : > "$O/physics.log"
    run physics test -p regia_physics --features physics-cross-platform-determinism --test aircraft --test vehicle \
        --test vehicle_tire --test vehicle_tire_transients --test vehicle_trailer --test vehicle_v1_pin --no-fail-fast
    local a=$?
    run physics test -p regia_detsim --lib profile -- --nocapture
    local b=$?
    say "PO-313 rc=$a/$b $(results "$O/physics.log") first: $(firstfail "$O/physics.log")"
}

agent() { # PO-308
    : > "$O/agent.log"
    run agent test -p regia_agent -p regia_agent_sim -p regia_agent_play --lib --no-fail-fast -- sim_grid_flow sim_det_debug_draw
    say "PO-308 rc=$? $(results "$O/agent.log") first: $(firstfail "$O/agent.log")"
}

platform() { # PO-409, PO-408 (the Mac half)
    : > "$O/platform.log"
    run platform test -p regia_platform --test process_guards --no-fail-fast
    local a=$?
    say "PO-409 rc=$a $(results "$O/platform.log") first: $(firstfail "$O/platform.log")"
    : > "$O/platform-crash.log"
    run platform-crash test -p regia_platform --lib --no-fail-fast -- native_crash
    local b=$?
    : > "$O/platform-clippy.log"
    run platform-clippy clippy -p regia_platform --all-targets -- -D warnings
    local c=$?
    say "PO-408 mac native_crash rc=$b clippy rc=$c $(results "$O/platform-crash.log") errors=$(grep -c '^error' "$O/platform-clippy.log")"
}

netclippy() { # PO-411
    : > "$O/netclippy.log"
    run netclippy clippy -p regia_net --all-targets -- -D warnings
    say "PO-411 rc=$? warnings=$(grep -c '^warning' "$O/netclippy.log") errors=$(grep -c '^error' "$O/netclippy.log")"
}

net() { # PO-412 Mac leg
    : > "$O/net.log"
    run net test -p regia_net --no-fail-fast
    local a=$?
    run net test -p regia_net_soak --no-fail-fast -- --nocapture
    local b=$?
    say "PO-412 rc=$a/$b $(results "$O/net.log") first: $(firstfail "$O/net.log")"
}

terrain() { # PO-455
    : > "$O/terrain.log"
    run terrain test -p regia_terrain --test cliff_shells --no-fail-fast
    local a=$?
    run terrain test -p regia_world_geom --test cliff_shells_cook --test meshlayers_v2 --no-fail-fast
    local b=$?
    say "PO-455 rc=$a/$b $(results "$O/terrain.log") first: $(firstfail "$O/terrain.log")"
}

cli() { # PO-379
    : > "$O/cli.log"
    run cli check -p regia_cli
    local a=$?
    run cli test -p regia_cli --bin regia --no-fail-fast -- doctor
    local b=$?
    run cli build -p regia_cli
    (cd "$SRC" && "$CARGO_TARGET_DIR/debug/regia" doctor --json) > "$O/doctor.json" 2> "$O/doctor.err"
    local c=$?
    say "PO-379 check rc=$a doctor tests rc=$b $(results "$O/cli.log") doctor rc=$c"
}

testutils() { # PO-363
    : > "$O/testutils.log"
    run testutils test -p regia_test_utils --no-fail-fast
    say "PO-363 rc=$? $(results "$O/testutils.log") first: $(firstfail "$O/testutils.log")"
}

render() { # PO-422 native tests (macos-metal-timing)
    : > "$O/render.log"
    run render test -p regia_render --lib --no-fail-fast -- capabilities:: frame::timing scene_hold:: \
        timer_maps_only_when_timing_is_on gpu_driven:: --nocapture
    local a=$?
    run render test -p regia_render --test pass_timestamps_graph --test glass_split_stamps \
        --test breadcrumbs_timestamps --test desktop_high_timings --no-fail-fast -- --nocapture
    local b=$?
    say "PO-422 native rc=$a/$b $(results "$O/render.log") first: $(firstfail "$O/render.log")"
}

fsr() { # PO-431 Mac leg
    : > "$O/fsr.log"
    run fsr test -p regia_render --test fsr_chart --no-fail-fast -- --nocapture
    local a=$?
    run fsr test -p regia_render --test temporal_chart --no-fail-fast -- --nocapture fsr3_067_ghosting tsr_067_beats
    local b=$?
    say "PO-431 mac rc=$a/$b $(results "$O/fsr.log") first: $(firstfail "$O/fsr.log")"
}

editor() { # PO-452 native a11y tests, PO-319 clippy
    : > "$O/editor.log"
    run editor test -p regia_editor --lib --no-fail-fast -- canvas_keys seq_timeline montage_panel tables_panel \
        procgen::widgets chrome_color_vision a11y_bridge editor_prefs a11y_audit seq_curve_panel ui_designer gpu_browser
    local a=$?
    say "PO-452 mac lib rc=$a $(results "$O/editor.log") first: $(firstfail "$O/editor.log")"
    : > "$O/editor-clippy.log"
    run editor-clippy clippy -p regia_editor -p regia_platform -p regia_ui --all-targets -- -D warnings
    say "PO-319 clippy rc=$? errors=$(grep -c '^error' "$O/editor-clippy.log")"
}

sweep() { # PO-407: every crate's tests at this head, one crate at a time, pruning test executables after each
    local crates c
    crates=$(cd "$SRC" && cargo metadata --no-deps --format-version 1 2>/dev/null \
        | python3 -c 'import json,sys; print(" ".join(sorted(p["name"] for p in json.load(sys.stdin)["packages"])))')
    for c in ${SWEEP_CRATES:-$crates}; do
        grep -q "^PO-407 crate $c " "$SUM" 2>/dev/null && continue
        : > "$O/sweep-$c.log"
        echo "== $(date +%T) sweep $c" >> "$O/sweep-$c.log"
        (cd "$SRC" && nice -n 10 cargo test -p "$c" --no-fail-fast) >> "$O/sweep-$c.log" 2>&1
        say "PO-407 crate $c rc=$? $(results "$O/sweep-$c.log") first: $(firstfail "$O/sweep-$c.log")"
        prune > /dev/null
    done
}

# Release legs. macpass builds target/release/{showcase,regia,regia-editor}; live and perf reuse them.
REL=$CARGO_TARGET_DIR/release
EMPTY='{}'
# to SECS CMD...: a time limit without timeout(1) (a stock Mac has perl).
to() { local s=$1; shift; perl -e 'alarm shift; exec @ARGV or exit 127' "$s" "$@"; }
acall() { to 30 "$REL/regia" agent call "$2" "${3:-$EMPTY}" --project "$1" 2>&1; }
console() { ioreg -n Root -d1 | grep -o 'IOConsoleLocked" = [A-Za-z]*\|CGSSessionScreenIsLocked"=[A-Za-z]*' | tr '\n' ' '; }
power() { pmset -g batt | sed -n '1p;2p' | tr -s '\t ' ' ' | tr '\n' ' '; }

doctor() { # PO-379 smoke with the release `regia` macpass built (Metal); exit 0 = ready, 1 = a failed section
    (cd "$SRC" && to 300 "$REL/regia" doctor --json) > "$O/doctor.json" 2> "$O/doctor.err"
    local rc=$?
    say "PO-379 doctor rc=$rc $(python3 -I -c 'import json,sys
d=json.load(open(sys.argv[1])); d=d.get("result", d)
secs=d.get("sections") or []
print("sections", json.dumps([s.get("name", s) if isinstance(s, dict) else s for s in secs])[:300], "ok", d.get("ok", d.get("status", "?")))' "$O/doctor.json" 2>&1 | head -c 600)"
}

macpass() { # PO-417 (Mac leg on the v0.8 candidate), PO-405 (its window step is a real window), PO-418 (see report)
    (cd "$SRC" && nice -n 10 cargo xtask mac-pass --out "$O/mac-pass") > "$O/macpass.log" 2>&1
    local rc=$?
    echo "regia-leg-rc macpass $rc" >> "$O/macpass.log"
    say "PO-417 mac-pass rc=$rc console=[$(console)] power=[$(power)] $(grep -E 'mac-m5\.' "$O/mac-pass/budgets.tsv" 2>/dev/null | cut -f1,4,5 | tr '\t\n' ' ;')"
    passrows
}

# passrows: the rows the mac-pass verdict file answers besides PO-417.
passrows() {
    say "PO-405 window $(grep -E '^mac-m5\.frame\.window_low' "$O/mac-pass/budgets.tsv" 2>/dev/null | cut -f4,5 | tr '\t' ' ')"
    say "PO-418 v0.8 candidate Mac pass above (PO-417); the v0.7.0-tag Mac pass is work item v08-mac-pass's evidence (see report)"
}

# PO-364's Mac part and PO-308's tree cleanup: the old pass trees must be gone.
cleanup_rows() {
    local d left=""
    for d in net-hover v07-flow-agent v07-det-fp-env-owed v07-fast-quit-single-instance; do
        [ -e "$HOME/regia-pass/$d" ] && left="$left $d"
    done
    say "PO-364 mac cleanup: ${left:+still there:$left}${left:-net-hover gone}"
}

live() { # PO-319: the macos-editor-polish live rows (release editor, console must be unlocked)
    local P=$O/live pid i
    rm -rf "$P"; mkdir -p "$P"
    say "# live console=[$(console)] power=[$(power)]"
    "$REL/regia" new proj --path "$P" > "$P/new.log" 2>&1 || { say "PO-319 live FAILED: regia new"; return; }
    "$REL/regia-editor" --project "$P/proj" --normal-mode > "$P/editor.log" 2>&1 &
    pid=$!
    i=0
    until acall "$P/proj" agent.hello > /dev/null; do
        sleep 0.5; i=$((i + 1))
        { [ $i -gt 240 ] || ! kill -0 $pid 2>/dev/null; } && { say "PO-319 live FAILED: editor endpoint never answered"; kill $pid 2>/dev/null; return; }
    done
    acall "$P/proj" play.wait_until '{"condition":{"resource":"Time","path":"frame","op":"gte","value":30},"timeout_ms":30000}' > "$P/wait.json"
    acall "$P/proj" editor.os_conventions > "$P/os_conventions.json"
    acall "$P/proj" editor.viewport_gesture '{"pinch":2.0}' > "$P/g_pinch.json"
    acall "$P/proj" editor.viewport_gesture '{"rotate":0.3}' > "$P/g_rotate.json"
    acall "$P/proj" editor.viewport_gesture '{"scroll":[40,0]}' > "$P/g_scroll.json"
    acall "$P/proj" editor.viewport_gesture '{"end":true}' > "$P/g_end.json"
    acall "$P/proj" editor.menu_list > "$P/menu_list.json"
    to 30 "$REL/regia" agent call seeing.screenshot '{"timeout_ms":5000}' --project "$P/proj" --out "$P/editor-window.png" > "$P/screenshot.json" 2>&1
    sips -g pixelWidth -g pixelHeight "$P/editor-window.png" > "$P/png-size.txt" 2>&1
    acall "$P/proj" quit.request > "$P/quit.json"
    i=0; while kill -0 $pid 2>/dev/null && [ $i -lt 150 ]; do sleep 0.2; i=$((i + 1)); done
    kill -0 $pid 2>/dev/null && { kill $pid; sleep 1; kill -9 $pid 2>/dev/null; }
    wait $pid; local rc=$?
    say "PO-319 live editor_exit=$rc menu=$(grep -c 'native menu bar installed' "$P/editor.log") panics=$(grep -c panicked "$P/editor.log") png=$(awk '/pixel/ {printf "%s ", $2}' "$P/png-size.txt") os=$(head -c 300 "$P/os_conventions.json" | tr -d '\n') pinch=$(head -c 160 "$P/g_pinch.json" | tr -d '\n') rotate=$(head -c 160 "$P/g_rotate.json" | tr -d '\n')"
}

perf() { # PO-422: showcase DesktopHigh 1920x1080 --gpu-timing, the per-pass table (macos-metal-timing's mac-leg perf)
    local P=$O/perf-high pid i h c
    c=$(console)
    case "$c" in
        *Yes*|*true*) say "PO-422 perf NOT-RUN console locked"; return ;;
    esac
    rm -rf "$P"; mkdir -p "$P"
    say "# perf therm=[$(pmset -g therm | grep -v '^Note' | tr '\n' ' ')] power=[$(power)]"
    (cd "$SRC" && "$REL/showcase" samples/showcase/example_scene --window --size 1920x1080 --plain --gpu-timing \
        --render-profile DesktopHigh --project-dir "$P") > "$P/showcase.log" 2>&1 &
    pid=$!
    i=0
    until acall "$P" agent.hello > /dev/null; do
        sleep 0.5; i=$((i + 1))
        { [ $i -gt 360 ] || ! kill -0 $pid 2>/dev/null; } && { say "PO-422 perf FAILED: endpoint"; kill $pid 2>/dev/null; return; }
    done
    acall "$P" render.get_capabilities > "$P/caps.json"
    acall "$P" render.problems > "$P/problems.json"
    acall "$P" play.wait_until '{"condition":{"resource":"Time","path":"frame","op":"gte","value":600},"timeout_ms":120000}' > "$P/warm.json"
    acall "$P" play.hitch_report '{"seconds":30,"warmup_s":2,"timeout_ms":40000}' > "$P/hitch.json" &
    h=$!
    for i in 1 2 3 4 5 6; do sleep 5; acall "$P" perf_overlay.get > "$P/overlay$i.json"; done
    wait $h
    acall "$P" quit.request > /dev/null
    i=0; while kill -0 $pid 2>/dev/null && [ $i -lt 100 ]; do sleep 0.2; i=$((i + 1)); done
    kill $pid 2>/dev/null
    # hitch_report (book/agents/hitches.md): `cpu`/`gpu` percentiles, `gpu_passes` = last frame's per-pass GPU ms.
    say "PO-422 perf $(python3 -I -c 'import json,sys
d=json.load(open(sys.argv[1])); r=d.get("result", d)
gp=r.get("gpu_passes") or {}
passes={k: round(v, 3) for k, v in gp.items() if isinstance(v, (int, float))}
print("gpu", json.dumps(r.get("gpu")), "cpu", json.dumps(r.get("cpu")), "passes", json.dumps(passes))' "$P/hitch.json" 2>&1 | head -c 900)"
}

# Rows this host cannot run, with the reason; each also has a v08-po-* row in the report.
others() {
    notrun PO-361 "lane rule: lanes never run fgate/gate scripts; tools/gaterig/fgate-mac.sh --rev <head> is the lead's"
    notrun PO-371 "two LAN hosts with a travel: xtask net-match has no travel step; not a Mac row"
    notrun PO-384 "podman host with images: none of this change's hosts (Mac, the test machine, the build server) has podman"
    notrun PO-390 "needs Apple signing (O-01 stays unsigned); spctl rejects an unsigned bundle by design"
    notrun PO-453 "real-IME session needs a person typing with OS Arabic layout"
}

# check: every id needs a line in this summary or in ALSO_SUM (a sibling lane's summary for the same SHA and host,
# e.g. ALSO_SUM=<root>/out-mac2/summary.txt when two lanes split the legs).
check() {
    local miss=0 id
    for id in $IDS; do
        grep -q "^$id " "$SUM" ${ALSO_SUM:+"$ALSO_SUM"} 2>/dev/null || { echo "missing $id"; miss=$((miss + 1)); }
    done
    echo "mac-v08 check: $miss of $(echo $IDS | wc -w | tr -d ' ') ids missing"
    [ $miss -eq 0 ]
}

# guard: stop before a leg when the Mac is on battery under MIN_BATT % (default 20) or the disk is under MIN_FREE_GB
# (default 20), so a long run never drains the laptop or fills its disk. The STOP line names what is left.
guard() {
    local b free
    b=$(pmset -g batt | grep -o '[0-9]*%; discharging' | tr -dc '0-9')
    free=$(/bin/df -g "$ROOT" | awk 'NR==2 {print $4}')
    if { [ -n "$b" ] && [ "$b" -lt "${MIN_BATT:-20}" ]; } || [ "${free:-0}" -lt "${MIN_FREE_GB:-20}" ]; then
        say "# STOP before $1: battery=${b:-ac}% free=${free}G; legs left: $2"
        return 1
    fi
}

[ $# -gt 0 ] || { sed -n '2,16p' "$0"; exit 2; }
all="$*"
for leg in "$@"; do
    guard "$leg" "${all#*"$leg"}" || exit 3
    case "$leg" in
        anim|detlegs|aipins|physics|agent|platform|netclippy|net|terrain|cli|testutils|render|fsr|editor|sweep|prune|check) "$leg" ;;
        macpass|doctor|live|perf|others|detrows|cleanup_rows|passrows) "$leg" ;;
        *) echo "unknown leg $leg"; exit 2 ;;
    esac
done
