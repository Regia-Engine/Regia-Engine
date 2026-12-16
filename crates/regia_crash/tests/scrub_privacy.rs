// SPDX-License-Identifier: MPL-2.0
//! Black-box privacy tests for [`regia_crash::relay::scrub::Scrubber`].
//!
//! Covers home directories on Linux (`/home/`), macOS (`/Users/`) and Windows
//! (`\Users\`, JSON-escaped `\\Users\\`, and forward-slash `/Users/`), the OS
//! login in settings lines and prose, email addresses whose local part matches
//! the login, private and public IPv4 handling, and the scrubber's own prefix
//! list quoted as prose.
//!
//! Every username and login in these fixtures is synthetic; no real person's
//! name appears here. Tests never mutate environment variables so they remain
//! safe under parallel execution.

use regia_crash::relay::scrub::{HOME_MARK, IP_MARK, Scrubber, USER_MARK};

fn scrubber_with_login(login: &str) -> Scrubber {
    Scrubber {
        homes: Vec::new(),
        login: Some(login.to_owned()),
        host: Some("workstation-07".to_owned()),
        secrets: Vec::new(),
    }
}

fn synthetic_usernames() -> Vec<String> {
    let mut names = vec![
        "acct_alpha".to_owned(),
        "acct-beta".to_owned(),
        "acct.gamma".to_owned(),
        "MixedCase99".to_owned(),
        "Sample Guest".to_owned(),
        "x9".to_owned(),
    ];
    for i in 0..12 {
        names.push(format!("synth_user_{i:02}"));
    }
    names
}

#[test]
fn scrub_linux_home_paths_hide_the_user() {
    let scrubber = Scrubber::default();
    for user in ["acct_alpha", "acct_beta", "acct_gamma"] {
        let input = format!("open /home/{user}/.config/app/logs/run.log");
        let out = scrubber.scrub(&input);
        assert!(!out.contains(user), "Linux home path leaked {user}: {out}");
        assert_eq!(
            out,
            format!("open {HOME_MARK}/{USER_MARK}/.config/app/logs/run.log"),
            "Linux home path not redacted to <home>/<user>: {out}"
        );
    }
}

#[test]
fn scrub_macos_home_paths_hide_the_user() {
    let scrubber = Scrubber::default();
    for user in ["acct_delta", "acct_epsilon"] {
        let input = format!("open /Users/{user}/Library/Logs/run.log");
        let out = scrubber.scrub(&input);
        assert!(!out.contains(user), "macOS home path leaked {user}: {out}");
        assert_eq!(
            out,
            format!("open {HOME_MARK}/{USER_MARK}/Library/Logs/run.log"),
            "macOS home path not redacted to <home>/<user>: {out}"
        );
    }
}

#[test]
fn scrub_windows_backslash_home_paths_hide_the_user() {
    let scrubber = Scrubber::default();
    for user in ["acct_zeta", "acct_eta", "Sample Guest"] {
        let native = format!(r"open C:\Users\{user}\AppData\Local\run.log");
        let out = scrubber.scrub(&native);
        assert!(!out.contains(user), "Windows path leaked {user}: {out}");
        assert_eq!(
            out,
            format!(r"open {HOME_MARK}\{USER_MARK}\AppData\Local\run.log"),
            "Windows path not redacted to <home>\\<user>: {out}"
        );
    }
    let escaped = r#"path="C:\\Users\\acct_theta\\AppData\\run.log""#;
    let out = scrubber.scrub(escaped);
    assert!(!out.contains("acct_theta"), "JSON Windows path leaked: {out}");
    assert_eq!(
        out,
        format!(r#"path="{HOME_MARK}\\{USER_MARK}\\AppData\\run.log""#),
        "JSON Windows path not redacted: {out}"
    );
}

#[test]
fn scrub_windows_forward_slash_users() {
    let scrubber = Scrubber::default();
    for user in ["acct_iota", "acct_kappa", "Sample Guest"] {
        let slashed = format!("open C:/Users/{user}/AppData/Local/run.log");
        let out = scrubber.scrub(&slashed);
        assert!(
            !out.contains(user),
            "forward-slash Windows path leaked {user}: {out}"
        );
        assert_eq!(
            out,
            format!("open {HOME_MARK}/{USER_MARK}/AppData/Local/run.log"),
            "forward-slash Windows path must strip the drive letter like backslash paths: {out}"
        );

        let lower = format!("open d:/users/{user}/run.log");
        let out = scrubber.scrub(&lower);
        assert!(
            !out.contains(user),
            "lowercase forward-slash Windows path leaked: {out}"
        );
        assert_eq!(
            out,
            format!("open {HOME_MARK}/{USER_MARK}/run.log"),
            "lowercase forward-slash Windows path not redacted: {out}"
        );
    }
}

#[test]
fn scrub_generated_usernames_in_all_home_forms() {
    let scrubber = Scrubber::default();
    for raw in synthetic_usernames() {
        for input in [
            format!("open /home/{raw}/.local/share/app/logs/run.log"),
            format!("open /Users/{raw}/Library/run.log"),
            format!(r"open C:\Users\{raw}\run.log"),
            format!("open C:/Users/{raw}/run.log"),
        ] {
            let out = scrubber.scrub(&input);
            assert!(
                !out.contains(raw.as_str()),
                "generated username {raw:?} leaked in {input:?} -> {out:?}"
            );
            assert!(
                out.contains(HOME_MARK) && out.contains(USER_MARK),
                "expected <home> and <user> marks for {input:?} -> {out:?}"
            );
        }
    }
}

#[test]
fn scrub_settings_lines_and_prose_hide_os_login() {
    let login = "fixture_login_42";
    let scrubber = scrubber_with_login(login);

    let settings = format!("[player]\nname = \"{login}\"\nplayer_name = '{login}'\n");
    let out = scrubber.scrub(&settings);
    assert!(!out.contains(login), "settings line leaked login: {out}");
    assert!(
        out.contains(&format!("name = \"{USER_MARK}\"")),
        "double-quoted settings value not redacted: {out}"
    );
    assert!(
        out.contains(&format!("player_name = '{USER_MARK}'")),
        "single-quoted settings value not redacted: {out}"
    );

    let prose = format!("host {login} joined the lobby");
    let out = scrubber.scrub(&prose);
    assert_eq!(out, format!("host {USER_MARK} joined the lobby"));
    assert_eq!(scrubber.scrub(&out), out, "idempotent");
}

#[test]
fn scrub_email_local_part_equal_to_login() {
    let login = "fixture_login_42";
    let scrubber = scrubber_with_login(login);

    // Full email address with a dot-bearing domain becomes `[email]`.
    let full = format!("contact {login}@example.com for details");
    let out = scrubber.scrub(&full);
    assert!(
        !out.contains(login),
        "email local part matching login leaked: {out}"
    );
    assert_eq!(out, "contact [email] for details");
    assert_eq!(scrubber.scrub(&out), out, "idempotent");

    // Domainless address (`login@peerhost`) is not matched by `redact_emails`, so the login word
    // pass still redacts the local part to `<user>`; `localhost` is also redacted to `[network]`.
    let local = format!("contact {login}@peerhost for details");
    let out = scrubber.scrub(&local);
    assert!(
        !out.contains(login),
        "domainless email local part matching login leaked: {out}"
    );
    assert_eq!(out, format!("contact {USER_MARK}@peerhost for details"));
    assert_eq!(scrubber.scrub(&out), out, "idempotent");

    let loopback_mail = format!("contact {login}@localhost for details");
    let out = scrubber.scrub(&loopback_mail);
    assert!(!out.contains(login), "localhost email local part leaked: {out}");
    assert_eq!(out, format!("contact {USER_MARK}@[network] for details"));
    assert_eq!(scrubber.scrub(&out), out, "idempotent");

    // Even when the login collides with a marker word (`email`), `[email]` stays intact.
    let colliding = scrubber_with_login("email");
    assert_eq!(
        colliding.scrub("contact email@example.com now"),
        "contact [email] now"
    );
}

#[test]
fn scrub_private_and_public_ipv4_addresses() {
    let scrubber = Scrubber::default();
    const PRIVATE: [&str; 5] = [
        "10.20.30.40",
        "192.168.1.50",
        "172.16.4.9",
        "172.31.255.254",
        "169.254.10.20",
    ];
    const PUBLIC: [&str; 4] = ["8.8.8.8", "1.1.1.1", "172.15.0.1", "172.32.0.1"];
    const KEYS: [&str; 5] = ["addr=", "host=", "from ", "listening on ", "peer_addr="];

    // Every IPv4 literal, private range or public, becomes `<ip>` (spec 28 § 10.3): the relay
    // address pass runs before `regia_core::privacy::redact_network`, whose `[network]` marker
    // is left for host names and fields that are not address literals.
    for ip in PRIVATE {
        let out = scrubber.scrub(&format!("peer {ip} ok"));
        assert!(!out.contains(ip), "private IPv4 address {ip} leaked: {out}");
        assert_eq!(out, format!("peer {IP_MARK} ok"));
    }
    for ip in PUBLIC {
        let out = scrubber.scrub(&format!("peer {ip} ok"));
        assert!(!out.contains(ip), "public IPv4 address {ip} leaked: {out}");
        assert_eq!(out, format!("peer {IP_MARK} ok"));
    }
    for key in KEYS {
        let out = scrubber.scrub(&format!("peer {key}10.9.8.7:7777 ok"));
        assert!(!out.contains("10.9.8.7"), "endpoint after {key:?} leaked: {out}");
        assert!(
            out.contains("[network]:7777") || out.contains(&format!("{IP_MARK}:7777")),
            "endpoint after {key:?} not redacted: {out}"
        );
    }
    // Non-IP version strings stay untouched.
    assert_eq!(
        scrubber.scrub("version 1.2.3 and 1.2.3.4.5"),
        "version 1.2.3 and 1.2.3.4.5"
    );
}

#[test]
fn scrub_prefix_list_quoted_as_prose_passes_through() {
    let scrubber = Scrubber::default();

    // Bare prefix catalog quoted as documentation carries no username and must stay verbatim.
    let catalog = r"/home/ /Users/ /users/ \Users\";
    assert_eq!(
        scrubber.scrub(catalog),
        catalog,
        "bare prefixes must pass through untouched"
    );
    for bare in ["/home/", "/Users/", "/users/", r"\Users\"] {
        assert_eq!(
            scrubber.scrub(bare),
            bare,
            "bare prefix {bare:?} must pass through untouched"
        );
    }

    // Bare prefixes inside punctuation or followed by prose containing a slash must not be
    // mistaken for a space-bearing username.
    let punctuated = r"home prefixes (/home/, /Users/, /users/, \Users\) are scrubbed";
    assert_eq!(
        scrubber.scrub(punctuated),
        punctuated,
        "punctuated prefix list must pass through untouched"
    );
    let prose_with_slash = "bare /home/ prefix before relative/path/file.log";
    assert_eq!(
        scrubber.scrub(prose_with_slash),
        prose_with_slash,
        "bare prefix followed by prose and a relative path must pass through untouched"
    );

    // Already scrubbed output is stable (idempotent).
    let clean = format!(r"{HOME_MARK}/{USER_MARK}/x {HOME_MARK}\{USER_MARK}\y");
    assert_eq!(scrubber.scrub(&clean), clean, "scrubbed output must be stable");
}
