#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Store proofs (ADR-11314; KI-NT-049, KI-NT-052, KI-TD-011, FI-10, FI-26, FI-27, FI-29).
#
# The owner runs the Steam steps; contributors run only `plan`, `check`, `gog` and `upload-dry-run`. The script never
# asks for, reads, prints or stores a password, a Steam Guard code, a token or an account name. Sign in to the
# Steam client yourself. A real upload reads the build account from the environment inside `regia steam upload`
# (specs/24 section 3); this script only tests whether those variables are set.
#
#   store-proofs.sh plan                          what each proof needs, who runs it, what it records
#   store-proofs.sh check                         offline: files present, this script credential-free, git state
#   store-proofs.sh session build|smoke           both machines (the two-account session, KI-NT-049/052)
#   store-proofs.sh session host                  A: the lobby/sockets/cloud leg; prints REGIA_STEAM_LOBBY_ID=<id>
#   store-proofs.sh session guest <id>            B, within 4 minutes, with A's id
#   store-proofs.sh session verdict               A, after copying B's guest.log next to host.log
#   store-proofs.sh overlay                       either machine: builds the overlay client folder (KI-NT-052)
#   store-proofs.sh overlay-result open|closed|none   the owner records what Shift+Tab showed
#   store-proofs.sh relay-soak host <round>       A: round <round> of the net_game leg over Steam sockets (KI-TD-011)
#   store-proofs.sh relay-soak guest <round> <id> B: the same round, with A's id
#   store-proofs.sh relay-soak verdict            A, after copying B's net-guest-r1..rN.log files over
#   store-proofs.sh upload-dry-run <project> [branch]   regia steam upload --dry-run; records "not sent" (FI-27/29)
#   store-proofs.sh upload-dry-run --fixture      the same against a throwaway project (app 480, branch beta)
#   store-proofs.sh upload-send <project> <branch>    owner only, at the keyboard: the real beta-branch send
#   store-proofs.sh gog                           GOG status: hooks only until O-GOG (KI-NT-052)
#   store-proofs.sh summary                       one line per proof from the session folder
#
# Everything goes to $REGIA_SESSION_DIR (default target/store-proofs). STEAM_APP_ID defaults to 480 (Valve's
# public test app). Paste `summary` and the session folder's logs into the work report; the logs carry
# account tags (acct-...) only, never Steam ids.
set -u

die() { echo "store-proofs: $*" >&2; exit 2; }

[ -f Cargo.toml ] && [ -d crates/regia_steam ] || die "run this from the repository root"

ROOT="$(pwd)"
SELF="tools/store-proofs/store-proofs.sh"
OWNER_SESSION="docs/evidence/steam/2026-11-10/steam-owner-session.sh"
export STEAM_APP_ID="${STEAM_APP_ID:-480}"
SESSION="${REGIA_SESSION_DIR:-target/store-proofs}"
mkdir -p "$SESSION" || die "cannot create $SESSION"
SESSION="$(cd "$SESSION" && pwd)"
export REGIA_SESSION_DIR="$SESSION"
# Rounds the relay soak needs before its verdict reads PASS.
RELAY_ROUNDS="${REGIA_RELAY_SOAK_ROUNDS:-5}"

stamp() { date -u +%Y-%m-%dT%H:%M:%SZ; }
commit() { git rev-parse HEAD 2>/dev/null || echo unknown; }
record() { # record <file> <line>: append one result line, timestamped, to the session folder
    printf '%s %s\n' "$(stamp)" "$2" >> "$SESSION/$1"
    echo "$2"
}
regia_cli() { cargo run -q -p regia_cli --bin regia -- "$@"; }

need_cargo() { command -v cargo >/dev/null 2>&1 || die "cargo is not on PATH"; }

# First non-empty line of a log, trimmed (matches regia_steam::real_run_net::header).
log_header() {
    [ -f "$1" ] || return 1
    awk '{ sub(/^[ \t\r\n]+/, ""); sub(/[ \t\r\n]+$/, ""); if (length($0) > 0) { print; exit } }' "$1"
}

# The lobby lines of one echo-leg log (lobby create, join, leave), and the account check: the endpoint line
# names the signed-in account by tag only.
lobby_lines() {
    local log="$1" role="$2"
    [ -f "$log" ] || { echo "  $role: no log at $log"; return 1; }
    local tag
    tag="$(sed -n 's/^endpoint .* me=\(acct-[0-9a-f]*\).*/\1/p' "$log" | head -n 1)"
    echo "  $role account: ${tag:-missing} (signed-in account, tag only)"
    if [ "$role" = host ]; then
        echo "  lobby create: $(grep -c '^lobby_created ' "$log") (host)"
        echo "  member join:  $(grep -c '^member_joined ' "$log") (host saw the guest join; 2 = join and rejoin)"
        echo "  member leave: $(grep -c '^member_left ' "$log") (host saw the guest leave)"
    else
        echo "  lobby join:   $(grep -c '^lobby_entered ' "$log") (guest; 2 = join and rejoin)"
        echo "  content:      $(grep -c 'status=match' "$log") match line(s)"
    fi
    echo "  lobby leave:  $(grep -c '^left lobby=' "$log") ($role)"
    echo "  result:       $(grep '^result ' "$log" | tail -n 1)"
}

plan() {
    cat <<PLAN
Store proofs, commit $(commit), app $STEAM_APP_ID, folder $SESSION

1. Two-account Steam session (KI-NT-049; FI-10, FI-26)        OWNER: two machines, two signed-in accounts
   session build|smoke on both, session host on A, session guest <id> on B, session verdict on A.
   Records: host.log, guest.log (lobby create, join, leave, rejoin, Steam sockets, content check, cloud),
   verdict.txt. Accounts appear as tags only.
2. Steam account and overlay (KI-NT-052, Steam half)            OWNER: same session
   The account check is the endpoint line of step 1. overlay builds the client folder; add its launcher to
   Steam as a non-Steam game, press Shift+Tab once, then: overlay-result open|closed|none.
3. Steam relay soak (KI-TD-011)                                 OWNER: two machines on different networks
   relay-soak host <n> / relay-soak guest <n> <id> for rounds 1..=$RELAY_ROUNDS (rerunning round <n>
   overwrites that round's pair), then relay-soak verdict on A. Each round is the
   net_game template over Steam sockets (lobby.create, listen server, a bot plays 600 fixed steps). Steam
   picks the route (relay or direct) and the log does not record it: put the machines on different networks
   (for example one on a phone hotspot) to exercise cross-network connectivity; this does not prove relay
   selection. This is not the
   net-soak profile relay-path (Regia's own relay in the in-process soak, declared and skipped until relay v2,
   ADR-7899): a Steam result never marks that profile passed.
4. Steam upload (FI-27, FI-29)                                  LANE: dry run; OWNER: the send
   upload-dry-run <project> [branch] regenerates the VDFs and prints the steamcmd line, then stops: "not sent".
   upload-send <project> <branch> is the real send of a beta branch, at the keyboard only, after the owner
   approved it; the default branch is never sent from here (use regia steam upload --live yourself).
5. GOG (KI-NT-052, GOG half; O-GOG)                             LANE: status only
   gog runs the store hooks test and records NOT RUN (o_gog_absent): no Galaxy SDK is linked or vendored.
   Cloud notifications on GOG are hooks only (regia_steam::store::GogPlatform is inert).
PLAN
}

check() {
    local rc=0
    for f in "$SELF" "$OWNER_SESSION" crates/regia_steam/tests/store_proofs_script.rs; do
        if [ -f "$f" ]; then echo "ok    $f"; else echo "MISS  $f"; rc=1; fi
    done
    # The full scan is the crate test; this is the quick form for a shell without cargo.
    if grep -nE '(PASSWORD|PASSWD|SECRET|TOKEN|TOTP)[A-Z_]*=[^$" ]' "$SELF" "$OWNER_SESSION" >/dev/null; then
        echo "FAIL  a key-shaped assignment is in a store-proof script"; rc=1
    else
        echo "ok    no key-shaped assignment (quick scan)"
    fi
    if [ -n "$(git status --porcelain --untracked-files=no 2>/dev/null)" ]; then
        echo "warn  the checkout has local changes; both machines must run the same build"
    fi
    if command -v cargo >/dev/null 2>&1; then
        cargo test -q -p regia_steam --test store_proofs_script || rc=1
    else
        echo "skip  cargo is not on PATH: run cargo test -p regia_steam --test store_proofs_script"
    fi
    return "$rc"
}

session() {
    need_cargo
    local step="${1:-}"
    case "$step" in
        build|smoke) bash "$OWNER_SESSION" "$step" ;;
        host|guest)
            bash "$OWNER_SESSION" echo "$step" "${2:-}"
            local status=$?
            echo "session $step (test exit $status):"
            lobby_lines "$SESSION/$step.log" "$step"
            record session.txt "session $step exit=$status commit=$(commit)"
            return "$status"
            ;;
        verdict)
            lobby_lines "$SESSION/host.log" host
            lobby_lines "$SESSION/guest.log" guest
            local line code
            line="$(cargo run -q -p regia_steam --example steam_real_run_verdict -- "$SESSION/host.log" "$SESSION/guest.log")"
            code=$?
            record session.txt "session verdict: $line"
            return "$code"
            ;;
        *) die "usage: $0 session build|smoke|host|guest <id>|verdict" ;;
    esac
}

overlay_result() {
    case "${1:-}" in
        open|closed|none) record overlay.txt "overlay Shift+Tab showed: $1 (owner observation; commit $(commit))" ;;
        *) die "usage: $0 overlay-result open|closed|none (what the HUD's first row read after Shift+Tab)" ;;
    esac
}

relay_soak() {
    need_cargo
    local role="${1:-}" n
    [[ "$RELAY_ROUNDS" =~ ^[1-9][0-9]*$ ]] || die "REGIA_RELAY_SOAK_ROUNDS must be a positive decimal integer without leading zeros"
    case "$role" in
        host|guest)
            n="${2:-}"
            [[ "$n" =~ ^[1-9][0-9]*$ ]] || die "usage: $0 relay-soak host <round> | guest <round> <id> | verdict (round must be a positive decimal integer without leading zeros)"
            if [ "$role" = guest ]; then
                [ -n "${3:-}" ] || die "the guest needs the lobby id A printed: $0 relay-soak guest <round> <id>"
            fi
            local run_commit
            run_commit="$(git rev-parse HEAD 2>/dev/null)" || die "not a git checkout"
            [ -n "$run_commit" ] || die "not a git checkout"
            if [ "$role" = guest ]; then
                export REGIA_STEAM_LOBBY_ID="$3"
                rm -f "$SESSION/net-guest-r$n.log" "$SESSION/net-guest-r$n.txt"
            else
                rm -f "$SESSION/net-host-r$n.log" "$SESSION/net-host-r$n.txt" "$SESSION/net-guest-r$n.log"
            fi
            REGIA_STEAM_RUN_COMMIT="$run_commit" REGIA_STEAM_NET_LEG="$role" \
                REGIA_STEAM_NET_LOG="$SESSION/net-$role-r$n.log" \
                cargo test -p net_game --features steamworks --test steam_leg_real -- --ignored --nocapture \
                2>&1 | tee "$SESSION/net-$role-r$n.txt"
            local status=${PIPESTATUS[0]}
            record relay-soak.txt "relay-soak $role round=$n exit=$status"
            echo "next: round $((n + 1)) of $RELAY_ROUNDS (A: relay-soak host $((n + 1)), B: relay-soak guest $((n + 1)) <id>), rerun round $n to retry, or relay-soak verdict on A after copying B's net-guest-r1..r$RELAY_ROUNDS.log here"
            return "$status"
            ;;
        verdict)
            local pass=0 rounds=0 line code r host_log guest_log host_hdr guest_hdr
            for ((r = 1; r <= RELAY_ROUNDS; r++)); do
                host_log="$SESSION/net-host-r$r.log"
                guest_log="$SESSION/net-guest-r$r.log"
                if [ ! -f "$host_log" ]; then
                    echo "  round $r: NOT RUN (missing_host_log)"
                    continue
                fi
                rounds=$((rounds + 1))
                if [ ! -f "$guest_log" ]; then
                    echo "  round $r: NOT RUN (missing_guest_log)"
                    continue
                fi
                host_hdr="$(log_header "$host_log")"
                guest_hdr="$(log_header "$guest_log")"
                if [ "$host_hdr" != "regia_steam_net_leg version=1" ] || [ "$guest_hdr" != "regia_steam_net_leg version=1" ]; then
                    echo "  round $r: FAIL (wrong_leg): expected header 'regia_steam_net_leg version=1' in both logs"
                    continue
                fi
                line="$(cargo run -q -p regia_steam --example steam_real_run_verdict -- "$host_log" "$guest_log")"
                code=$?
                echo "  round $r: $line"
                [ "$code" -eq 0 ] && [ "$line" = "PASS" ] && pass=$((pass + 1))
            done
            if [ "$rounds" -eq "$RELAY_ROUNDS" ] && [ "$pass" -eq "$RELAY_ROUNDS" ]; then
                record relay-soak.txt "relay soak: PASS ($pass/$RELAY_ROUNDS rounds; route not recorded; the net-soak profile relay-path stays skipped)"
            else
                record relay-soak.txt "relay soak: NOT PASSED ($pass/$rounds rounds passed, $RELAY_ROUNDS needed)"
                return 1
            fi
            ;;
        *) die "usage: $0 relay-soak host <round> | guest <round> <id> | verdict" ;;
    esac
}

# A throwaway project the dry run can regenerate VDFs for: app 480, one linux depot, branch beta.
fixture_project() {
    local dir="$SESSION/upload-fixture"
    rm -rf "$dir"
    mkdir -p "$dir/dist/linux/com.example.storeproof/content" || die "cannot create $dir"
    cat > "$dir/Regia.toml" <<'TOML'
[project]
name = "Store Proof"
id = "com.example.storeproof"

[steam]
app_id = 480
branches = ["beta"]

[steam.depots]
linux = 480001
TOML
    printf 'placeholder\n' > "$dir/dist/linux/com.example.storeproof/Store Proof"
    echo "$dir"
}

upload_dry_run() {
    need_cargo
    local project="${1:-}" branch="${2:-beta}"
    if [ "$project" = --fixture ]; then project="$(fixture_project)"; branch=beta; fi
    [ -n "$project" ] && [ -f "$project/Regia.toml" ] || die "usage: $0 upload-dry-run <project with Regia.toml> [branch] | --fixture"
    [ "$branch" != default ] || die "the dry run checks a beta branch; the default branch is the owner's live decision"
    # The dry run runs with the login removed from its environment, so its output names no account.
    env -u STEAM_USERNAME -u STEAM_PASSWORD -u STEAM_TOTP \
        cargo run -q -p regia_cli --bin regia -- steam upload --dry-run --branch "$branch" --project "$project" \
        2>&1 | tee "$SESSION/upload-dry-run.txt"
    local status=${PIPESTATUS[0]}
    if [ "$status" -eq 0 ] && grep -q '^dry run: ' "$SESSION/upload-dry-run.txt"; then
        record upload.txt "upload dry run: ok, branch $branch, not sent (stopped before steamcmd; commit $(commit))"
    else
        record upload.txt "upload dry run: FAILED (exit $status), not sent"
        return 1
    fi
}

upload_send() {
    need_cargo
    local project="${1:-}" branch="${2:-}"
    [ -n "$project" ] && [ -f "$project/Regia.toml" ] && [ -n "$branch" ] || die "usage: $0 upload-send <project> <branch>"
    [ "$branch" != default ] || die "the default branch is never sent from this script: run regia steam upload --live yourself"
    if [ ! -t 0 ]; then
        record upload.txt "upload send: not sent (no terminal; the owner must be at the keyboard)"
        return 1
    fi
    if [ -z "${STEAM_USERNAME:+set}" ] || [ -z "${STEAM_PASSWORD:+set}" ]; then
        record upload.txt "upload send: not sent (STEAM_USERNAME or STEAM_PASSWORD is not set in this shell)"
        return 1
    fi
    echo "This uploads the packaged depots of $project to Steam branch '$branch' of the app in its Regia.toml."
    printf 'Type SEND %s to confirm, anything else stops: ' "$branch"
    local answer
    read -r answer || answer=""
    if [ "$answer" != "SEND $branch" ]; then
        record upload.txt "upload send: not sent (the owner did not confirm)"
        return 1
    fi
    regia_cli steam upload --branch "$branch" --project "$project"
    local status=$?
    local line
    if [ "$status" -eq 0 ]; then
        line="upload send: sent to branch $branch (owner approved at the prompt; commit $(commit))"
        printf '%s %s\n' "$(stamp)" "$line" > "$SESSION/upload-send.txt"
        record upload.txt "$line"
    else
        line="upload send: not sent (FAILED exit $status; commit $(commit))"
        printf '%s %s\n' "$(stamp)" "$line" > "$SESSION/upload-send.txt"
        record upload.txt "$line"
        return 1
    fi
}

gog() {
    # No Galaxy SDK is linked or vendored (O-GOG has no default). The store layer's GOG adapter is inert:
    # it reports no account, unlocks nothing, and its cloud-saved notification is a hook that does nothing.
    local hooks="not run (cargo is not on PATH)" rc=0
    if command -v cargo >/dev/null 2>&1; then
        cargo test -q -p regia_steam --test store_neutral > "$SESSION/gog-hooks.txt" 2>&1
        local status=$?
        tail -n 3 "$SESSION/gog-hooks.txt"
        if [ "$status" -eq 0 ]; then
            hooks="store_neutral ok"
        else
            hooks="store_neutral FAILED (exit $status, see gog-hooks.txt)"
            rc="$status"
        fi
    fi
    record gog.txt "gog: NOT RUN (o_gog_absent): Galaxy SDK not linked, cloud notifications are hooks only; $hooks"
    return "$rc"
}

summary() {
    echo "store proofs, commit $(commit), folder $SESSION"
    local f
    for f in session.txt overlay.txt relay-soak.txt upload.txt gog.txt; do
        if [ -f "$SESSION/$f" ]; then
            echo "$f: $(tail -n 1 "$SESSION/$f")"
        else
            echo "$f: not run"
        fi
    done
}

cmd="${1:-plan}"
[ $# -gt 0 ] && shift
case "$cmd" in
    plan) plan ;;
    check) check ;;
    session) session "$@" ;;
    overlay) need_cargo; bash "$OWNER_SESSION" overlay "$@" ;;
    overlay-result) overlay_result "$@" ;;
    relay-soak) relay_soak "$@" ;;
    upload-dry-run) upload_dry_run "$@" ;;
    upload-send) upload_send "$@" ;;
    gog) gog ;;
    summary) summary ;;
    *) sed -n '2,30p' "$ROOT/$SELF"; exit 2 ;;
esac
