// SPDX-License-Identifier: MPL-2.0
//! The owner's store-proof scripts carry no credential (KI-NT-049, KI-NT-052, KI-TD-011, FI-10,
//! FI-26, FI-27, FI-29; ADR-11314). `tools/store-proofs/store-proofs.sh` drives the two-account
//! Steam session, the Steam relay soak, the upload dry run and the GOG status; it delegates the
//! session legs to `docs/evidence/steam/2026-11-10/steam-owner-session.sh`. Both are scanned here
//! (the second where present: the public export drops `docs/evidence/`) for key-shaped
//! assignments (`STEAM_PASSWORD=...`, `--token abc`, `+login name`), secret-shaped values (a
//! SteamID64, a PEM private key, provider token prefixes, long mixed blobs) and for any expansion
//! of a credential variable's value. The owner session itself is not a crate test.

use std::path::{Path, PathBuf};

/// The store-proofs script, relative to the repository root. It must exist.
const SCRIPT: &str = "tools/store-proofs/store-proofs.sh";

/// The session script it delegates to. `docs/evidence/` is not in the public export
/// (`xtask/public-export.toml`), so this one is scanned wherever it is present.
const DELEGATE: &str = "docs/evidence/steam/2026-11-10/steam-owner-session.sh";

/// The variables whose values are credentials: a script may test that one is set
/// (`${NAME:+set}`) but never expand its value.
const CREDENTIAL_VARS: &[&str] = &["STEAM_USERNAME", "STEAM_PASSWORD", "STEAM_TOTP"];

/// Name fragments that make an assignment key-shaped.
const SECRET_WORDS: &[&str] = &[
    "PASSWORD",
    "PASSWD",
    "SECRET",
    "TOKEN",
    "APIKEY",
    "API_KEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
    "TOTP",
    "GUARD",
    "CREDENTIAL",
    "USERNAME",
    "ACCOUNT_NAME",
    "LOGIN",
];

/// Command-line flags whose argument is a credential.
const SECRET_FLAGS: &[&str] = &[
    "--password",
    "--passwd",
    "--token",
    "--api-key",
    "--secret",
    "--username",
    "+login",
    "+set_steam_guard_code",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// True when `value` (an assignment's right side or a flag's argument) is a literal, not an
/// expansion, a reference or nothing.
fn is_literal(value: &str) -> bool {
    let v = value.trim_matches(|c| c == '"' || c == '\'' || c == ';' || c == ')');
    !(v.is_empty() || v.starts_with('$') || v.starts_with('<') || v.starts_with('`') || v.starts_with('['))
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The key-shaped assignments in one line: `NAME=literal` or `NAME: literal` where `NAME`
/// contains a [`SECRET_WORDS`] fragment.
fn key_shaped_assignments(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    for (k, &(at, c)) in chars.iter().enumerate() {
        if c != '=' && c != ':' {
            continue;
        }
        // `==`, `:=`/`:-`/`:+` inside `${...}` are not assignments.
        if c == ':' && chars.get(k + 1).is_some_and(|&(_, n)| n != ' ') {
            continue;
        }
        if c == '=' && chars.get(k + 1).is_some_and(|&(_, n)| n == '=') {
            continue;
        }
        let name_start = line[..at]
            .char_indices()
            .rev()
            .take_while(|&(_, ch)| is_name_char(ch))
            .last()
            .map_or(at, |(i, _)| i);
        let name = &line[name_start..at];
        if name.is_empty() {
            continue;
        }
        let upper = name.to_ascii_uppercase();
        if !SECRET_WORDS.iter().any(|w| upper.contains(w)) {
            continue;
        }
        let value = line[at + c.len_utf8()..].trim_start();
        let value = value.split_whitespace().next().unwrap_or("");
        if is_literal(value) {
            found.push(format!("key-shaped assignment `{name}{c}{value}`"));
        }
    }
    found
}

/// A credential flag with a literal argument: `--token abc` or `--token=abc`.
fn secret_flags(line: &str) -> Vec<String> {
    let words: Vec<&str> = line
        .split_whitespace()
        .map(|w| w.trim_matches(|c| c == '"' || c == '\''))
        .collect();
    let mut found = Vec::new();
    for pair in words.windows(2) {
        if SECRET_FLAGS.contains(&pair[0]) && is_literal(pair[1]) {
            found.push(format!("credential flag `{} {}`", pair[0], pair[1]));
        }
    }
    for word in &words {
        if let Some((flag, value)) = word.split_once('=')
            && SECRET_FLAGS.contains(&flag)
            && is_literal(value)
        {
            found.push(format!("credential flag `{flag}={value}`"));
        }
    }
    found
}

/// Secret-shaped values anywhere in the line.
fn secret_values(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = line.as_bytes();
    // A SteamID64 of an individual account: 7656119 then ten more digits.
    for (i, _) in line.match_indices("7656119") {
        let tail = &bytes[i + 7..];
        if tail.len() >= 10 && tail[..10].iter().all(u8::is_ascii_digit) {
            found.push("a SteamID64".to_owned());
        }
    }
    for prefix in ["ghp_", "github_pat_", "AKIA", "xoxb-", "sk-ant-", "glpat-"] {
        for (i, _) in line.match_indices(prefix) {
            let tail = &line[i + prefix.len()..];
            let run = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .count();
            if run >= 16 {
                found.push(format!("a `{prefix}` token"));
            }
        }
    }
    if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
        found.push("a PEM private key".to_owned());
    }
    // A long mixed blob (base64 or hex key material): 32+ characters of [A-Za-z0-9+/=] with both
    // letters and digits.
    for word in line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')) {
        let has_digit = word.bytes().any(|b| b.is_ascii_digit());
        let has_alpha = word.bytes().any(|b| b.is_ascii_alphabetic());
        if word.len() >= 32 && has_digit && has_alpha && !word.contains('/') {
            found.push(format!("a {}-character key-like blob", word.len()));
        }
    }
    found
}

/// Expansions of a credential variable's value (`$STEAM_PASSWORD`, `${STEAM_PASSWORD}`,
/// `${STEAM_PASSWORD:-x}`); the presence test `${STEAM_PASSWORD:+...}` is allowed.
fn credential_expansions(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    for var in CREDENTIAL_VARS {
        for form in [format!("${var}"), format!("${{{var}")] {
            for (i, _) in line.match_indices(form.as_str()) {
                let rest = &line[i + form.len()..];
                if rest.chars().next().is_some_and(is_name_char) {
                    continue; // a longer name, such as `$STEAM_USERNAME_HINT`
                }
                if form.starts_with("${") && rest.starts_with(":+") {
                    continue;
                }
                found.push(format!("expands the value of {var}"));
            }
        }
    }
    found
}

/// Every finding in `text`, as `line N: what`.
fn scan(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let mut found = key_shaped_assignments(line);
        found.extend(secret_flags(line));
        found.extend(secret_values(line));
        found.extend(credential_expansions(line));
        out.extend(found.into_iter().map(|f| format!("line {}: {f}", n + 1)));
    }
    out
}

#[test]
fn store_proofs_script_has_no_secret() {
    let root = repo_root();
    let text = std::fs::read_to_string(root.join(SCRIPT))
        .unwrap_or_else(|err| panic!("{SCRIPT} must exist (ADR-11314): {err}"));
    let mut scanned = vec![(SCRIPT, text.clone())];
    if let Ok(delegate) = std::fs::read_to_string(root.join(DELEGATE)) {
        scanned.push((DELEGATE, delegate));
    }
    for (script, body) in &scanned {
        let findings = scan(body);
        assert!(
            findings.is_empty(),
            "{script} carries credential-shaped text:\n{}",
            findings.join("\n")
        );
    }
    assert!(
        text.contains(DELEGATE),
        "the script delegates the session legs to {DELEGATE}"
    );
    // The upload proof stops before the send and says so; a send needs the owner at the prompt.
    assert!(text.contains("not sent"), "the dry run records `not sent`");
    assert!(
        text.contains("--dry-run"),
        "the dry run uses `regia steam upload --dry-run`"
    );
    // A declared-and-skipped soak profile and GOG are never reported as passed by the script.
    assert!(
        text.contains("relay-path"),
        "the relay soak says the skipped net-soak profile relay-path stays skipped"
    );
    assert!(
        text.contains("o_gog_absent"),
        "GOG reports NOT RUN (o_gog_absent) until O-GOG"
    );
}

#[test]
fn the_secret_scanner_finds_key_shaped_assignments() {
    let positives = [
        "STEAM_PASSWORD=hunter2",
        "export STEAM_PASSWORD=\"hunter2\"",
        "  steam_totp=ABCDE ",
        "GITHUB_TOKEN: abcdef",
        "steamcmd +login builder \"$pw\"",
        "regia publish --token abc123",
        "tool --api-key=xyz",
        "owner=76561197960287930",
        "key ghp_0123456789abcdefABCDEF",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "blob 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        "echo \"$STEAM_PASSWORD\"",
        "printf '%s' \"${STEAM_USERNAME}\"",
        "x=${STEAM_TOTP:-none}",
    ];
    for line in positives {
        assert!(!scan(line).is_empty(), "the scanner missed: {line}");
    }
    let negatives = [
        "export STEAM_APP_ID=\"${STEAM_APP_ID:-480}\"",
        "[ -n \"${STEAM_PASSWORD:+set}\" ] && echo set",
        "STEAM_PASSWORD=\"$1\"",
        "env -u STEAM_USERNAME -u STEAM_PASSWORD -u STEAM_TOTP regia steam upload --dry-run",
        "TOKEN_COUNT=",
        "case \"$x\" in a) ;; esac",
        "if [ \"$a\" == \"b\" ]; then :; fi",
        "# the steamcmd line prints +login [STEAM_USERNAME unset]",
        "REGIA_STEAM_LOBBY_ID=\"$3\"",
        "commit 22909f29dc",
    ];
    for line in negatives {
        assert!(
            scan(line).is_empty(),
            "false positive on {line}: {:?}",
            scan(line)
        );
    }
}

#[cfg(unix)]
mod execution {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Output, Stdio};

    use regia_test_utils::{TempDir, write_atomic};

    use super::{SCRIPT, repo_root};

    /// Whether these checks skip: the script is an operator's bash script, and a host (a stock FreeBSD
    /// install) may have no bash.
    fn bash_missing() -> bool {
        let missing = !regia_test_utils::process::installed("bash");
        if missing {
            eprintln!("skipped: {SCRIPT} is a bash script and bash is not installed");
        }
        missing
    }

    // Run only the script under test. Cargo is a failing stub, so these failure-path checks
    // cannot build anything, contact a store or inherit a real upload login.
    fn run(args: &[&str], rounds: Option<&str>) -> (TempDir, Output) {
        let dir = TempDir::new("store-proof-script");
        let cargo = dir.join("cargo");
        write_atomic(
            &cargo,
            b"#!/bin/sh\n: > \"$REGIA_SESSION_DIR/cargo-called\"\nexit 23\n",
        )
        .expect("write cargo stub");
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o700))
            .expect("make cargo stub executable");
        write_atomic(&dir.join("Regia.toml"), b"[project]\nname = 'proof'\n").expect("write guard fixture");
        let mut paths = vec![dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut command = Command::new("bash");
        command
            .arg(repo_root().join(SCRIPT))
            .args(args)
            .current_dir(repo_root())
            .env("PATH", std::env::join_paths(paths).expect("join PATH"))
            .env("REGIA_SESSION_DIR", dir.path())
            .env_remove("STEAM_USERNAME")
            .env_remove("STEAM_PASSWORD")
            .env_remove("STEAM_TOTP")
            .stdin(Stdio::null());
        if args.first() == Some(&"upload-send") {
            command.arg(dir.path()).arg("beta");
        }
        if let Some(rounds) = rounds {
            command.env("REGIA_RELAY_SOAK_ROUNDS", rounds);
        } else {
            command.env_remove("REGIA_RELAY_SOAK_ROUNDS");
        }
        let output = command.output().expect("run store-proof script");
        (dir, output)
    }

    #[test]
    fn gog_hook_failure_is_a_failed_check_with_an_explicit_status() {
        if bash_missing() {
            return;
        }
        let (dir, output) = run(&["gog"], None);
        let status = std::fs::read_to_string(dir.join("gog.txt")).expect("read GOG status");
        assert!(status.contains("NOT RUN (o_gog_absent)"));
        assert!(status.contains("store_neutral FAILED (exit 23"));
        assert!(
            !output.status.success(),
            "a failed hooks test must fail the command"
        );
    }

    #[test]
    fn relay_verdict_rejects_invalid_round_counts_and_missing_evidence() {
        if bash_missing() {
            return;
        }
        for rounds in ["0", "-1", "abc", "01"] {
            let (dir, output) = run(&["relay-soak", "verdict"], Some(rounds));
            assert!(!output.status.success(), "invalid rounds: {rounds}");
            assert!(
                !dir.join("relay-soak.txt").exists(),
                "invalid configuration wrote a verdict"
            );
        }
        let (dir, output) = run(&["relay-soak", "verdict"], None);
        assert!(!output.status.success(), "no logs cannot pass the soak");
        let status = std::fs::read_to_string(dir.join("relay-soak.txt")).expect("read soak status");
        assert!(status.contains("NOT PASSED (0/0 rounds passed, 5 needed)"));
    }

    #[test]
    fn upload_send_without_a_terminal_never_reaches_cargo() {
        if bash_missing() {
            return;
        }
        let (dir, output) = run(&["upload-send"], None);
        assert!(!output.status.success());
        let status = std::fs::read_to_string(dir.join("upload.txt")).expect("read upload status");
        assert!(status.contains("not sent (no terminal"));
        assert!(!dir.join("cargo-called").exists());
    }

    const ECHO_HOST_OK: &str = "\
regia_steam_real_run version=1
endpoint role=host app_id=480 commit=a1b2c3d me=acct-0000000000000001
lobby_created lobby=7001
member_joined join=1 member=acct-0000000000000002
server_set server=acct-0000000000000001
datagram_in round=1 from=acct-0000000000000002 payload=ping.1.7001
member_left member=acct-0000000000000002
member_joined join=2 member=acct-0000000000000002
datagram_in round=2 from=acct-0000000000000002 payload=ping.2.7001
guest_done
cloud_round_trip file=saves/regia_real_run_host.frts bytes=10 wrote=deadbeef read=deadbeef deleted=true
result status=complete
";

    const ECHO_GUEST_OK: &str = "\
regia_steam_real_run version=1
endpoint role=guest app_id=480 commit=a1b2c3d me=acct-0000000000000002
lobby_entered round=1 lobby=7001 owner=acct-0000000000000001
content_checked status=match
server_seen round=1 server=acct-0000000000000001
datagram_in round=1 from=acct-0000000000000001 payload=pong.1.7001
rejoin
lobby_entered round=2 lobby=7001 owner=acct-0000000000000001
datagram_in round=2 from=acct-0000000000000001 payload=pong.2.7001
done_sent to=acct-0000000000000001
cloud_round_trip file=saves/regia_real_run_guest.frts bytes=10 wrote=cafebabe read=cafebabe deleted=true
result status=complete
";

    const NET_HOST_OK: &str = "\
regia_steam_net_leg version=1
endpoint role=host app_id=480 commit=a1b2c3d me=acct-0000000000000001
agent method=lobby.create lobby=8001
member_joined member=acct-0000000000000002
launch server=acct-0000000000000001
net_status endpoint=server peers=1
netstats role=server datagrams_in=600
result status=complete
";

    const NET_GUEST_OK: &str = "\
regia_steam_net_leg version=1
endpoint role=guest app_id=480 commit=a1b2c3d me=acct-0000000000000002
agent method=lobby.join lobby=8001
lobby_entered lobby=8001 owner=acct-0000000000000001
content_checked status=match
net_status endpoint=client state=connected server=acct-0000000000000001
netstats role=client state=connected corrections=0 resyncs=0 verify_failures=0
result status=complete
";

    const NET_HOST_TIMEOUT: &str = "\
regia_steam_net_leg version=1
endpoint role=host app_id=480 commit=a1b2c3d me=acct-0000000000000001
agent method=lobby.create lobby=8002
result status=failed code=timeout
";

    /// A stub `cargo` that mirrors `steam_real_run_verdict` (accepting complete pairs of either
    /// header, just like `verify_leg_files`) and records `steam_leg_real` invocations.
    const FIXTURE_CARGO_STUB: &str = r#"#!/bin/sh
: > "$REGIA_SESSION_DIR/cargo-called"
case " $* " in
    *" steam_real_run_verdict "*)
        while [ "$#" -gt 0 ]; do
            if [ "$1" = "--" ]; then shift; break; fi
            shift
        done
        host="$1"
        guest="$2"
        if [ ! -f "$host" ] && [ ! -f "$guest" ]; then
            echo "NOT RUN (setup_absent)"
            exit 2
        fi
        if [ ! -f "$host" ]; then
            echo "NOT RUN (missing_host_log)"
            exit 2
        fi
        if [ ! -f "$guest" ]; then
            echo "NOT RUN (missing_guest_log)"
            exit 2
        fi
        h1="$(head -n 1 "$host")"
        g1="$(head -n 1 "$guest")"
        if [ "$h1" = "$g1" ] && grep -qx 'result status=complete' "$host" && grep -qx 'result status=complete' "$guest"; then
            echo "PASS"
            exit 0
        fi
        echo "FAIL (endpoint_failed): fixture did not complete"
        exit 1
        ;;
    *" steam_leg_real "*)
        printf 'leg=%s\nlog=%s\nlobby=%s\ncommit=%s\n' \
            "${REGIA_STEAM_NET_LEG:-}" \
            "${REGIA_STEAM_NET_LOG:-}" \
            "${REGIA_STEAM_LOBBY_ID:-}" \
            "${REGIA_STEAM_RUN_COMMIT:-}" \
            > "$REGIA_SESSION_DIR/last-net-call.txt"
        if [ -n "${REGIA_STEAM_NET_LOG:-}" ]; then
            printf 'regia_steam_net_leg version=1\nresult status=complete\n' > "$REGIA_STEAM_NET_LOG"
        fi
        exit 0
        ;;
esac
exit 23
"#;

    /// The commit the stub `git` reports, so relay-soak runs do not depend on the test tree being
    /// a git checkout (a `git archive` or source-tarball tree has no `.git`).
    const FIXTURE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    /// A stub `git` whose `rev-parse HEAD` prints `@COMMIT@` (replaced by `FIXTURE_COMMIT`);
    /// anything else fails like git outside a repository.
    const FIXTURE_GIT_STUB: &str = r#"#!/bin/sh
if [ "$1" = "rev-parse" ] && [ "$2" = "HEAD" ]; then
    echo @COMMIT@
    exit 0
fi
exit 128
"#;

    fn write_exec(path: &std::path::Path, body: &str) {
        write_atomic(path, body.as_bytes()).expect("write stub");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod stub");
    }

    fn run_with_bins(
        session: &std::path::Path,
        bin_dir: &std::path::Path,
        args: &[&str],
        rounds: Option<&str>,
    ) -> Output {
        let mut paths = vec![bin_dir.to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut command = Command::new("bash");
        command
            .arg(repo_root().join(SCRIPT))
            .args(args)
            .current_dir(repo_root())
            .env("PATH", std::env::join_paths(paths).expect("join PATH"))
            .env("REGIA_SESSION_DIR", session)
            .env_remove("STEAM_USERNAME")
            .env_remove("STEAM_PASSWORD")
            .env_remove("STEAM_TOTP")
            .stdin(Stdio::null());
        if let Some(rounds) = rounds {
            command.env("REGIA_RELAY_SOAK_ROUNDS", rounds);
        } else {
            command.env_remove("REGIA_RELAY_SOAK_ROUNDS");
        }
        command.output().expect("run store-proof script")
    }

    #[test]
    fn relay_soak_explicit_rounds_overwrite_and_judge_requested_window() {
        if bash_missing() {
            return;
        }
        use regia_steam::real_run::RealRunVerdict;
        use regia_steam::real_run_net::verify_leg;

        // Sanity-check the fixtures against the real library verifier first.
        assert_eq!(
            verify_leg(Some(NET_HOST_OK), Some(NET_GUEST_OK)),
            RealRunVerdict::Pass
        );
        assert!(
            !verify_leg(Some(NET_HOST_TIMEOUT), Some(NET_GUEST_OK)).is_pass(),
            "timed-out host fixture must not pass"
        );

        let dir = TempDir::new("store-proof-relay-window");
        let bin = dir.join("bin");
        let session = dir.join("session");
        std::fs::create_dir_all(&bin).expect("mkdir bin");
        std::fs::create_dir_all(&session).expect("mkdir session");
        write_exec(&bin.join("cargo"), FIXTURE_CARGO_STUB);
        write_exec(
            &bin.join("git"),
            &FIXTURE_GIT_STUB.replace("@COMMIT@", FIXTURE_COMMIT),
        );

        // Missing or invalid explicit round numbers must fail before cargo runs.
        for bad in [
            &["relay-soak", "host"][..],
            &["relay-soak", "host", "0"][..],
            &["relay-soak", "host", "01"][..],
            &["relay-soak", "guest", "1"][..],
            &["relay-soak", "guest", "0", "42"][..],
        ] {
            let out = run_with_bins(&session, &bin, bad, Some("2"));
            assert!(!out.status.success(), "expected usage/round failure for {bad:?}");
            assert!(
                !session.join("cargo-called").exists(),
                "invalid args {bad:?} must not invoke cargo"
            );
        }

        // Retry overwrites the named round instead of advancing to r2 and clears stale guest log.
        write_atomic(&session.join("net-host-r1.log"), NET_HOST_TIMEOUT.as_bytes())
            .expect("seed timed-out host r1");
        write_atomic(&session.join("net-guest-r1.log"), b"stale guest log\n").expect("seed stale guest r1");

        let out = run_with_bins(&session, &bin, &["relay-soak", "host", "1"], Some("2"));
        assert!(
            out.status.success(),
            "relay-soak host 1 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !session.join("net-host-r2.log").exists(),
            "retrying round 1 must overwrite r1, not create r2"
        );
        assert!(
            !session.join("net-guest-r1.log").exists(),
            "retrying host round 1 must clear any stale guest log for r1"
        );
        let call = std::fs::read_to_string(session.join("last-net-call.txt")).expect("read call");
        assert!(call.contains("net-host-r1.log"), "{call}");
        assert!(
            call.contains(&format!("commit={FIXTURE_COMMIT}")),
            "the round must carry git rev-parse HEAD as REGIA_STEAM_RUN_COMMIT: {call}"
        );

        let out = run_with_bins(&session, &bin, &["relay-soak", "guest", "1", "424242"], Some("2"));
        assert!(
            out.status.success(),
            "relay-soak guest 1 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let call = std::fs::read_to_string(session.join("last-net-call.txt")).expect("read call");
        assert!(call.contains("net-guest-r1.log"), "{call}");
        assert!(call.contains("lobby=424242"), "{call}");

        // Window check 1: good round 1 + incomplete round 2 passes window=1, fails window=2.
        let win1 = dir.join("win1");
        std::fs::create_dir_all(&win1).expect("mkdir win1");
        write_atomic(&win1.join("net-host-r1.log"), NET_HOST_OK.as_bytes()).expect("r1 host");
        write_atomic(&win1.join("net-guest-r1.log"), NET_GUEST_OK.as_bytes()).expect("r1 guest");
        write_atomic(&win1.join("net-host-r2.log"), NET_HOST_TIMEOUT.as_bytes()).expect("r2 host");

        let pass1 = run_with_bins(&win1, &bin, &["relay-soak", "verdict"], Some("1"));
        assert!(
            pass1.status.success(),
            "window 1..=1 must PASS even with an incomplete r2 outside the window:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&pass1.stdout),
            String::from_utf8_lossy(&pass1.stderr)
        );
        let verdict1 = std::fs::read_to_string(win1.join("relay-soak.txt")).expect("read verdict");
        assert!(verdict1.contains("relay soak: PASS (1/1 rounds"), "{verdict1}");

        let fail2 = run_with_bins(&win1, &bin, &["relay-soak", "verdict"], Some("2"));
        assert!(
            !fail2.status.success(),
            "window 1..=2 must NOT pass when r2 is incomplete"
        );

        // Window check 2: incomplete round 1 + good round 2 fails both window=1 and window=2,
        // then overwriting round 1 with a good pair passes window=2.
        let win2 = dir.join("win2");
        std::fs::create_dir_all(&win2).expect("mkdir win2");
        write_atomic(&win2.join("net-host-r1.log"), NET_HOST_TIMEOUT.as_bytes()).expect("r1 bad");
        write_atomic(&win2.join("net-host-r2.log"), NET_HOST_OK.as_bytes()).expect("r2 host");
        write_atomic(&win2.join("net-guest-r2.log"), NET_GUEST_OK.as_bytes()).expect("r2 guest");

        assert!(
            !run_with_bins(&win2, &bin, &["relay-soak", "verdict"], Some("1"))
                .status
                .success(),
            "good r2 must not satisfy window 1..=1 when r1 is incomplete"
        );
        assert!(
            !run_with_bins(&win2, &bin, &["relay-soak", "verdict"], Some("2"))
                .status
                .success(),
            "incomplete r1 must fail window 1..=2"
        );

        write_atomic(&win2.join("net-host-r1.log"), NET_HOST_OK.as_bytes()).expect("r1 fixed host");
        write_atomic(&win2.join("net-guest-r1.log"), NET_GUEST_OK.as_bytes()).expect("r1 fixed guest");
        let pass2 = run_with_bins(&win2, &bin, &["relay-soak", "verdict"], Some("2"));
        assert!(
            pass2.status.success(),
            "overwritten r1 plus good r2 must PASS window 1..=2:\n{}",
            String::from_utf8_lossy(&pass2.stdout)
        );
    }

    #[test]
    fn relay_soak_verdict_rejects_echo_leg_logs() {
        if bash_missing() {
            return;
        }
        use regia_steam::real_run::RealRunVerdict;
        use regia_steam::real_run_net::verify_leg;

        // Prove the echo fixtures genuinely pass the dual-leg verifier (why the script must check
        // the net-leg header itself).
        assert_eq!(
            verify_leg(Some(ECHO_HOST_OK), Some(ECHO_GUEST_OK)),
            RealRunVerdict::Pass
        );

        let dir = TempDir::new("store-proof-relay-echo-reject");
        let bin = dir.join("bin");
        let session = dir.join("session");
        std::fs::create_dir_all(&bin).expect("mkdir bin");
        std::fs::create_dir_all(&session).expect("mkdir session");
        write_exec(&bin.join("cargo"), FIXTURE_CARGO_STUB);

        write_atomic(&session.join("net-host-r1.log"), ECHO_HOST_OK.as_bytes()).expect("echo host");
        write_atomic(&session.join("net-guest-r1.log"), ECHO_GUEST_OK.as_bytes()).expect("echo guest");

        let out = run_with_bins(&session, &bin, &["relay-soak", "verdict"], Some("1"));
        assert!(
            !out.status.success(),
            "section-2 echo logs must never pass relay-soak verdict:\nstdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let status = std::fs::read_to_string(session.join("relay-soak.txt")).expect("read verdict");
        assert!(
            status.contains("NOT PASSED (0/1 rounds passed, 1 needed)"),
            "{status}"
        );
        assert!(!status.contains("relay soak: PASS"), "{status}");

        // A net-leg host paired with an echo-leg guest must also be rejected.
        write_atomic(&session.join("net-host-r1.log"), NET_HOST_OK.as_bytes()).expect("net host");
        let mixed = run_with_bins(&session, &bin, &["relay-soak", "verdict"], Some("1"));
        assert!(!mixed.status.success(), "mixed headers must not pass");
    }

    #[test]
    fn relay_soak_dies_when_git_commit_is_unavailable() {
        if bash_missing() {
            return;
        }
        let dir = TempDir::new("store-proof-no-git");
        let bin = dir.join("bin");
        let session = dir.join("session");
        std::fs::create_dir_all(&bin).expect("mkdir bin");
        std::fs::create_dir_all(&session).expect("mkdir session");
        write_exec(&bin.join("cargo"), FIXTURE_CARGO_STUB);
        write_exec(&bin.join("git"), "#!/bin/sh\nexit 128\n");

        for args in [
            &["relay-soak", "host", "1"][..],
            &["relay-soak", "guest", "1", "777"][..],
        ] {
            let out = run_with_bins(&session, &bin, args, Some("1"));
            assert!(
                !out.status.success(),
                "{args:?} must die when git rev-parse HEAD fails"
            );
            assert!(
                !session.join("cargo-called").exists(),
                "{args:?} must not invoke cargo with an unknown commit"
            );
        }
    }
}
