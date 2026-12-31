// SPDX-License-Identifier: MPL-2.0
//! Log-sharing tests (spec 28 § 10). Every network test talks to a loopback mock relay; none
//! contacts the real one.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::bundle::{self, BundleInput};
use super::consent::{self, Answer, Consent};
use super::multipart::{self, RelayManifest};
use super::outbox::{self, HttpRelay};
use super::scrub::Scrubber;
use super::send::{LogSharing, SendResult};
use super::{MAX_ZIP_BYTES, Reason};
use crate::transport::TransportTimeouts;

/// One request the mock relay received.
#[derive(Debug, Clone)]
struct Received {
    head: String,
    body: Vec<u8>,
}

/// A loopback HTTP server that answers each request with the next status of `statuses`.
struct MockRelay {
    url: String,
    received: Arc<Mutex<Vec<Received>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MockRelay {
    fn start(statuses: &[u16]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let url = format!(
            "http://127.0.0.1:{}/api/logs",
            listener.local_addr().expect("addr").port()
        );
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let statuses = statuses.to_vec();
        let thread = std::thread::spawn(move || {
            for status in statuses {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let length = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                log.lock().expect("log").push(Received { head, body });
                let mut stream = reader.into_inner();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.flush();
            }
        });
        Self {
            url,
            received,
            thread: Some(thread),
        }
    }

    fn poster(&self) -> HttpRelay {
        HttpRelay {
            url: self.url.clone(),
            timeouts: TransportTimeouts::default(),
        }
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().expect("log").clone()
    }
}

impl Drop for MockRelay {
    fn drop(&mut self) {
        // Unblock a pending accept with a connection that sends nothing.
        if let Some(addr) = self.url.strip_prefix("http://").and_then(|r| r.split('/').next()) {
            let _ = std::net::TcpStream::connect(addr);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn temp(label: &str) -> PathBuf {
    let dir = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn scrubber() -> Scrubber {
    let mut scrubber = Scrubber {
        homes: regia_core::privacy::home_spellings("/home/alice"),
        login: Some("alice".into()),
        host: Some("workbox".into()),
        secrets: Vec::new(),
    };
    scrubber.add_secret("agentsecret-7f3a91c2d4");
    scrubber
}

/// A sharing setup in a fresh folder: config, relay dir and two log folders.
fn sharing(label: &str) -> (PathBuf, LogSharing) {
    let root = temp(label);
    let cli_logs = root.join("data/regia/logs");
    let editor_logs = root.join("data/regia-editor/logs");
    std::fs::create_dir_all(&cli_logs).expect("cli logs");
    std::fs::create_dir_all(&editor_logs).expect("editor logs");
    let sharing = LogSharing {
        consent_path: root.join("config/regia").join(consent::FILE_NAME),
        relay_dir: root.join("data/log-relay"),
        log_dirs: vec![cli_logs, editor_logs],
    };
    (root, sharing)
}

const SECRET_LOG: &str = include_str!("../../tests/fixtures/secret-session.log");

/// Every secret, path, address and name planted in `tests/fixtures/secret-session.log`.
const PLANTED: [&str; 24] = [
    "/home/alice",
    "alice",
    "/home/bob",
    "bob",
    "Jane Doe",
    "C:\\Users\\carol",
    "carol",
    "/Users/dave",
    "workbox",
    "192.0.2.75",
    "10.0.0.5",
    "fe80::1ff:fe23:4567:890a",
    "2001:db8::8a2e:370:7334",
    "hunter2",
    "s3cr3t-pass",
    "sk-ant-api03-abcdefghijklmnop",
    "ghp_ABCDEFGHIJKLMNOPQRSTuvwx",
    "AKIAIOSFODNN7EXAMPLE",
    "eyJhbGciOiJIUzI1NiJ9",
    "agentsecret-7f3a91c2d4",
    "ann@example.com",
    "discord.com/api/webhooks",
    "dXNlcjpwYXNzd29yZA",
    "xai-ABCDEFGHIJKLMNOPQR",
];

#[test]
fn a_webhook_address_right_after_a_letter_outside_ascii_is_hidden() {
    for before in ["é", "日本", "ß", "🎮"] {
        let text = format!("log {before}https://discord.com/api/webhooks/123/AbCd end");
        assert_eq!(scrubber().scrub(&text), format!("log {before}<token> end"));
    }
}

#[test]
fn a_fixture_log_full_of_secrets_paths_and_addresses_comes_out_clean() {
    let (_root, sharing) = sharing("relay-scrub-fixture");
    std::fs::write(sharing.log_dirs[0].join("2026-11-23_20-00-00.log"), SECRET_LOG).expect("log");
    let built = bundle::build(&BundleInput {
        log_dirs: &sharing.log_dirs,
        extras: &[(
            "doctor.txt".into(),
            "home /home/alice/.cargo on workbox at 10.0.0.5".into(),
        )],
        reason: Reason::Manual,
        max_bytes: MAX_ZIP_BYTES,
        scrubber: &scrubber(),
    });
    let entries = bundle::report_entries(&built.zip).expect("a readable zip");
    assert!(
        entries.iter().any(|(n, _)| n == "regia/2026-11-23_20-00-00.log"),
        "{entries:?}"
    );
    for (name, data) in &entries {
        let text = String::from_utf8_lossy(data);
        for planted in PLANTED {
            assert!(!text.contains(planted), "{name} still holds {planted:?}:\n{text}");
        }
    }
    let log = &entries.iter().find(|(n, _)| n.ends_with(".log")).expect("log").1;
    let log = String::from_utf8_lossy(log);
    for mark in [
        "~/",
        "<home>/<user>",
        "<user>",
        "<host>",
        "<ip>",
        "<token>",
        "[redacted]",
        "[email]",
        "<credentials>@",
    ] {
        assert!(log.contains(mark), "expected {mark} in:\n{log}");
    }
    // Lines that carry nothing private are kept as they were, and no line was added or removed.
    assert!(
        log.contains("regia_render::frame: frame 120 took 16.6 ms"),
        "{log}"
    );
    assert_eq!(log.lines().count(), SECRET_LOG.lines().count());
}

#[test]
fn scrubbing_twice_changes_nothing() {
    let scrubber = scrubber();
    let once = scrubber.scrub(SECRET_LOG);
    assert_eq!(scrubber.scrub(&once), once);
}

#[test]
fn a_report_never_holds_a_file_outside_the_allowlist() {
    let (_root, sharing) = sharing("relay-allowlist");
    let dir = &sharing.log_dirs[0];
    for (name, body) in [
        ("2026-11-23_19-00-00.log", "session"),
        ("2026-11-23_19-00-00_2.log", "second session"),
        ("crash-2026-11-23_19-05-00.txt", "Regia Engine crash report"),
        ("feedback-2026-11-23.zip", "PK screenshot inside"),
        ("screenshot.png", "\u{89}PNG"),
        ("save.sav", "save game"),
        ("level.scene.ron", "(project asset)"),
        ("main.rs", "fn main() {}"),
        ("build.log", "another program's log"),
        ("secrets.env", "TOKEN=x"),
        ("crash-.txt", "empty stem"),
        ("crash-a b.txt", "space in name"),
    ] {
        std::fs::write(dir.join(name), body).expect("file");
    }
    std::fs::create_dir_all(dir.join("sub")).expect("sub");
    std::fs::write(dir.join("sub/crash-2026-11-23_19-06-00.txt"), "nested").expect("nested");
    #[cfg(unix)]
    {
        let outside = dir.parent().expect("parent").join("outside.txt");
        std::fs::write(&outside, "outside the log folder").expect("outside");
        std::os::unix::fs::symlink(&outside, dir.join("2026-11-23_19-10-00.log")).expect("symlink");
    }
    let built = bundle::build(&BundleInput {
        log_dirs: &sharing.log_dirs,
        extras: &[
            ("doctor.txt".into(), "doctor".into()),
            ("secrets.env".into(), "TOKEN=x".into()),
            ("../escape.txt".into(), "x".into()),
        ],
        reason: Reason::Manual,
        max_bytes: MAX_ZIP_BYTES,
        scrubber: &Scrubber::default(),
    });
    let names: BTreeSet<String> = bundle::report_entries(&built.zip)
        .expect("zip")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let expected: BTreeSet<String> = [
        "regia/2026-11-23_19-00-00.log",
        "regia/2026-11-23_19-00-00_2.log",
        "regia/crash-2026-11-23_19-05-00.txt",
        "doctor.txt",
        "manifest.json",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(names, expected);
    for (_, data) in bundle::report_entries(&built.zip).expect("zip") {
        let text = String::from_utf8_lossy(&data);
        assert!(
            !text.contains("outside the log folder")
                && !text.contains("nested")
                && !text.contains("PK screenshot")
        );
    }
    assert!(built.skipped >= 10, "skipped {}", built.skipped);
}

#[test]
fn an_oversized_set_loses_its_oldest_lines_first_and_fits() {
    let (_root, sharing) = sharing("relay-trim");
    let dir = &sharing.log_dirs[0];
    let old_path = dir.join("2026-11-20_10-00-00.log");
    let new_path = dir.join("2026-11-23_10-00-00.log");
    let old: String = (0..4000)
        .map(|i| format!("old line {i:05} padding padding padding\n"))
        .collect();
    let new: String = (0..1000)
        .map(|i| format!("new line {i:05} padding padding padding\n"))
        .collect();
    std::fs::write(&old_path, &old).expect("old");
    std::fs::write(&new_path, &new).expect("new");
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&old_path)
        .and_then(|f| f.set_modified(past))
        .expect("age the old log");
    let max = 64 * 1024 + 120 * 1024;
    let built = bundle::build(&BundleInput {
        log_dirs: &sharing.log_dirs,
        extras: &[],
        reason: Reason::Manual,
        max_bytes: max,
        scrubber: &Scrubber::default(),
    });
    assert!(built.zip.len() as u64 <= max, "{} > {max}", built.zip.len());
    let entries = bundle::report_entries(&built.zip).expect("zip");
    let get = |suffix: &str| {
        entries
            .iter()
            .find(|(n, _)| n.ends_with(suffix))
            .map(|(_, d)| String::from_utf8_lossy(d).into_owned())
    };
    assert_eq!(
        get("2026-11-23_10-00-00.log").as_deref(),
        Some(new.as_str()),
        "the newest file is whole"
    );
    let kept_old = get("2026-11-20_10-00-00.log").expect("the old file keeps its newest lines");
    assert!(kept_old.ends_with("old line 03999 padding padding padding\n"));
    assert!(!kept_old.contains("old line 00000"));
    assert!(
        kept_old.starts_with("old line "),
        "cut on a line boundary: {}",
        &kept_old[..40]
    );
    assert!(built.trimmed_bytes > 0);
    assert!(built.files.iter().any(|f| f.trimmed));
}

#[test]
fn consent_reads_fail_closed() {
    for text in [
        "",
        "send_logs = YES",
        "send_logs=maybe",
        "send_logs = yes please",
        "garbage\0\u{1}",
        "# send_logs = yes",
    ] {
        let consent = Consent::parse(text);
        assert_ne!(consent.answer, Answer::Yes, "{text:?}");
        assert!(!consent.enabled());
    }
    assert_eq!(Consent::parse("send_logs = yes").answer, Answer::Yes);
    let missing = consent::load(Path::new("/nonexistent/regia/log-sharing.txt"));
    assert_eq!(missing.answer, Answer::NotAnswered);
    // An install id survives only beside a yes.
    let off = Consent::parse("send_logs = no\ninstall = 0123abcd-0000-4000-8000-000000000000\n");
    assert_eq!(off.install, None);
}

#[test]
fn turning_on_makes_an_install_id_and_off_deletes_it_with_the_outbox() {
    let (_root, sharing) = sharing("relay-consent");
    assert_eq!(sharing.status().setting(), "not_answered");
    let on = sharing.turn_on(Some("octo-cat")).expect("on");
    let id = on.install.clone().expect("an install id");
    assert!(consent::is_install_id(&id), "{id}");
    assert_eq!(&id[14..15], "4", "v4 layout");
    assert_eq!(on.tester.as_deref(), Some("octo-cat"));
    // Saved, round trip, and the id is stable across `on` again.
    assert_eq!(sharing.consent(), on);
    assert_eq!(sharing.turn_on(None).expect("on again").install, Some(id.clone()));
    // Something queued, and a sent ledger.
    let prepared = sharing
        .prepare(Reason::Manual, Some("x"), &[], &Scrubber::default())
        .expect("prepare");
    sharing.enqueue(&prepared).expect("queued");
    outbox::record_sent(&sharing.relay_dir, &["regia/crash-a.txt".into()]).expect("sent");
    assert_eq!(sharing.status().outbox.len(), 1);
    let off = sharing.turn_off().expect("off");
    assert_eq!(off.answer, Answer::No);
    assert_eq!(off.install, None);
    assert_eq!(off.tester, None);
    let text = std::fs::read_to_string(&sharing.consent_path).expect("file");
    assert!(!text.contains(&id), "{text}");
    assert!(sharing.status().outbox.is_empty());
    assert!(!sharing.relay_dir.join(outbox::SENT_FILE).exists());
    assert!(consent::new_install_id() != consent::new_install_id());
}

#[test]
fn a_202_sends_one_multipart_report_with_the_relay_manifest() {
    let (_root, sharing) = sharing("relay-202");
    std::fs::write(
        sharing.log_dirs[1].join("crash-2026-11-23_18-00-00.txt"),
        "panic: boom at /home/alice/p",
    )
    .expect("crash");
    sharing.turn_on(Some("octo-cat")).expect("on");
    let relay = MockRelay::start(&[202]);
    let prepared = sharing
        .prepare(
            Reason::Manual,
            Some("editor froze\nwhen saving at 10.0.0.5"),
            &[],
            &scrubber(),
        )
        .expect("prepare");
    assert_eq!(
        sharing.send(&prepared, &relay.poster()).expect("send"),
        SendResult::Sent
    );
    let got = relay.received();
    assert_eq!(got.len(), 1);
    let head = got[0].head.to_ascii_lowercase();
    assert!(head.starts_with("post /api/logs http/1.1"), "{head}");
    assert!(
        head.contains(&format!("user-agent: regia/{}", super::version()).to_ascii_lowercase()),
        "{head}"
    );
    assert!(
        head.contains("content-type: multipart/form-data; boundary="),
        "{head}"
    );
    assert!(
        !head.contains("x-regia-report-name"),
        "no machine-naming headers: {head}"
    );
    let body = String::from_utf8_lossy(&got[0].body);
    assert!(body.contains("name=\"manifest\""));
    assert!(body.contains("name=\"file\"; filename=\"regia-logs.zip\""));
    assert!(body.contains("Content-Type: application/zip"));
    let manifest_start = body.find("{\"app\"").expect("manifest json");
    let manifest_end = body[manifest_start..].find("\r\n").expect("end") + manifest_start;
    let manifest = RelayManifest::from_json(&body[manifest_start..manifest_end]).expect("parse");
    assert_eq!(manifest.app, "regia");
    assert_eq!(manifest.reason, Reason::Manual);
    assert_eq!(manifest.platform, super::platform().expect("desktop test host"));
    assert_eq!(manifest.tester.as_deref(), Some("octo-cat"));
    assert_eq!(manifest.install.as_deref().map(str::len), Some(36));
    assert_eq!(
        manifest.summary.as_deref(),
        Some("editor froze when saving at <ip>")
    );
    assert!(
        body.contains("panic: boom at <home>/<user>/p") || body.contains("panic: boom at ~/p"),
        "{body}"
    );
    assert!(sharing.status().outbox.is_empty());
}

#[test]
fn a_manual_report_without_consent_carries_no_install_id() {
    let (_root, sharing) = sharing("relay-manual-off");
    let prepared = sharing
        .prepare(Reason::Manual, None, &[], &Scrubber::default())
        .expect("prepare");
    assert_eq!(prepared.manifest.install, None);
    assert_eq!(prepared.manifest.tester, None);
    assert!(!prepared.manifest.to_json().contains("install"));
}

#[test]
fn statuses_drop_keep_and_retry_with_backoff() {
    let (_root, sharing) = sharing("relay-statuses");
    let outbox = sharing.outbox();
    let prepared = sharing
        .prepare(Reason::Crash, None, &[], &Scrubber::default())
        .expect("prepare");
    for _ in 0..4 {
        outbox
            .enqueue(&prepared.manifest, &prepared.bundle.zip, 1_000)
            .expect("queued");
    }
    assert_eq!(outbox.list().len(), 4);
    let relay = MockRelay::start(&[400, 413, 429, 503]);
    let first = outbox.flush(&relay.poster(), 1_000);
    assert_eq!(first.dropped.len(), 2, "{first:?}");
    assert_eq!(first.kept.len(), 2, "{first:?}");
    let left = outbox.list();
    assert_eq!(left.len(), 2);
    assert!(
        left.iter().all(|q| q.attempts == 1 && q.next_due_unix == 1_060),
        "{left:?}"
    );
    drop(relay);
    // Not due yet: nothing is posted.
    let quiet = MockRelay::start(&[]);
    assert_eq!(outbox.flush(&quiet.poster(), 1_059).waiting, 2);
    drop(quiet);
    // Due: one more failure moves to 5 minutes, then a 202 empties it.
    let relay = MockRelay::start(&[500, 202]);
    let second = outbox.flush(&relay.poster(), 1_060);
    assert_eq!((second.kept.len(), second.sent.len()), (1, 1), "{second:?}");
    let last = outbox.list();
    assert_eq!(last.len(), 1);
    assert_eq!((last[0].attempts, last[0].next_due_unix), (2, 1_060 + 300));
    assert_eq!(outbox::backoff_secs(3), 1800);
    assert_eq!(outbox::backoff_secs(9), 3600);
}

#[test]
fn no_network_keeps_the_report_in_the_outbox() {
    let (_root, sharing) = sharing("relay-no-network");
    // A port nothing listens on: bind, read the port, close.
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    let poster = HttpRelay {
        url: format!("http://127.0.0.1:{port}/api/logs"),
        timeouts: TransportTimeouts::default(),
    };
    let prepared = sharing
        .prepare(Reason::Manual, None, &[], &Scrubber::default())
        .expect("prepare");
    match sharing.send(&prepared, &poster).expect("send") {
        SendResult::Queued { id, .. } => assert!(sharing.outbox().list().iter().any(|q| q.id == id)),
        other => panic!("expected a queued report, got {other:?}"),
    }
}

#[test]
fn a_remote_cleartext_relay_is_refused_before_anything_is_sent() {
    let poster = HttpRelay {
        url: "http://relay.example.invalid/api/logs".into(),
        timeouts: TransportTimeouts::default(),
    };
    let result = super::outbox::RelayPoster::post(&poster, b"x", "text/plain");
    assert!(
        matches!(result, Err(crate::transport::TransportError::RemoteCleartext)),
        "{result:?}"
    );
}

#[test]
fn the_outbox_keeps_at_most_its_report_limit_dropping_the_oldest() {
    let (_root, sharing) = sharing("relay-outbox-cap");
    let outbox = sharing.outbox();
    let prepared = sharing
        .prepare(Reason::Crash, None, &[], &Scrubber::default())
        .expect("prepare");
    for i in 0..(outbox::MAX_REPORTS as u64 + 3) {
        outbox
            .enqueue(&prepared.manifest, &prepared.bundle.zip, 2_000 + i)
            .expect("queued");
    }
    let list = outbox.list();
    assert_eq!(list.len(), outbox::MAX_REPORTS);
    assert!(list[0].id.starts_with("2003-"), "{:?}", list[0]);
}

#[test]
fn the_launch_check_sends_nothing_while_sharing_is_off() {
    let (_root, sharing) = sharing("relay-launch-off");
    std::fs::write(
        sharing.log_dirs[1].join("crash-2026-11-23_18-00-00.txt"),
        "panic: boom",
    )
    .expect("crash");
    let relay = MockRelay::start(&[]);
    let summary = sharing.on_launch(true, &Scrubber::default(), &relay.poster());
    assert_eq!(summary.queued, None);
    assert!(sharing.outbox().list().is_empty());
    assert!(relay.received().is_empty());
    sharing.turn_off().expect("off");
    let summary = sharing.on_launch(true, &Scrubber::default(), &relay.poster());
    assert_eq!(summary.queued, None);
    assert!(relay.received().is_empty());
}

#[test]
fn the_launch_check_sends_each_new_crash_once_then_stalls_and_unclean_runs() {
    let (_root, sharing) = sharing("relay-launch-on");
    sharing.turn_on(None).expect("on");
    std::fs::write(
        sharing.log_dirs[1].join("crash-2026-11-23_18-00-00.txt"),
        "Regia Engine crash report\n====\nunix_ms: 1\n\npanic: boom\n",
    )
    .expect("crash");
    let relay = MockRelay::start(&[202, 202, 202]);
    let first = sharing.on_launch(false, &Scrubber::default(), &relay.poster());
    assert_eq!(first.queued.as_ref().map(|q| q.1), Some(Reason::Crash));
    assert_eq!(first.flush.sent.len(), 1);
    // The same report is not sent again.
    let second = sharing.on_launch(false, &Scrubber::default(), &relay.poster());
    assert_eq!(second.queued, None);
    // A hang report alone is a stall.
    std::fs::write(
        sharing.log_dirs[1].join("crash-2026-11-23_19-00-00.txt"),
        "Regia Engine crash report\n====\nunix_ms: 2\n\nhang: main thread stuck\n",
    )
    .expect("hang");
    let third = sharing.on_launch(false, &Scrubber::default(), &relay.poster());
    assert_eq!(third.queued.as_ref().map(|q| q.1), Some(Reason::Stall));
    // No new report, but the previous run did not finish.
    let fourth = sharing.on_launch(true, &Scrubber::default(), &relay.poster());
    assert_eq!(fourth.queued.as_ref().map(|q| q.1), Some(Reason::Unclean));
    let reasons: Vec<String> = relay
        .received()
        .iter()
        .filter_map(|r| {
            let body = String::from_utf8_lossy(&r.body);
            let start = body.find("{\"app\"")?;
            let end = body[start..].find("\r\n")? + start;
            RelayManifest::from_json(&body[start..end]).map(|m| m.reason.as_str().to_owned())
        })
        .collect();
    assert_eq!(reasons, ["crash", "stall", "unclean"]);
}

#[test]
fn manifests_round_trip_and_versions_are_relay_safe() {
    let manifest = RelayManifest::new(
        Reason::FailedJob,
        None,
        Some("a".repeat(60)),
        Some(&"é\"\\\n".repeat(200)),
    )
    .expect("desktop");
    let back = RelayManifest::from_json(&manifest.to_json()).expect("round trip");
    assert_eq!(back, manifest);
    assert_eq!(back.tester.as_deref().map(str::len), Some(40));
    assert!(
        back.summary
            .as_deref()
            .is_some_and(|s| s.chars().count() <= 300 && !s.contains('\n'))
    );
    assert_eq!(super::relay_version("0.8.0-dev (abc)"), "0.8.0-dev__abc_");
    assert_eq!(super::relay_version(&"9".repeat(50)).len(), 40);
    for reason in Reason::ALL {
        assert_eq!(Reason::parse(reason.as_str()), Some(reason));
    }
    let request = multipart::build(&manifest, b"--regia-log-zip", "a b.zip");
    assert!(
        request
            .content_type
            .starts_with("multipart/form-data; boundary=regia-log-")
    );
    assert!(String::from_utf8_lossy(&request.body).contains("filename=\"a_b.zip\""));
}

#[test]
fn config_dir_follows_the_editor_rules() {
    use std::ffi::OsString;
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(*v))
        }
    };
    let dir = |pairs, windows| super::paths::config_dir_from(env(pairs), windows);
    assert_eq!(
        dir(&[("REGIA_CONFIG_DIR", "/x")], false),
        Some(PathBuf::from("/x"))
    );
    assert_eq!(
        dir(&[("HOME", "/h")], false),
        Some(PathBuf::from("/h/.config/regia"))
    );
    assert_eq!(
        dir(&[("XDG_CONFIG_HOME", "/c"), ("HOME", "/h")], false),
        Some(PathBuf::from("/c/regia"))
    );
    assert_eq!(
        dir(&[("APPDATA", "C:/A"), ("HOME", "/h")], true),
        Some(PathBuf::from("C:/A/regia"))
    );
    assert_eq!(dir(&[("HOME", "")], false), None);
}

/// A network, device or verbatim path is no settings folder, whichever variable names it, and the
/// next variable does not stand in for it: sharing stays off.
#[test]
fn a_remote_or_device_config_dir_keeps_sharing_off() {
    use regia_test_utils::path_escapes::CONFIG_PATH_ESCAPES;
    for case in CONFIG_PATH_ESCAPES {
        for (variable, windows) in [
            ("REGIA_CONFIG_DIR", false),
            ("REGIA_EDITOR_CONFIG_DIR", false),
            ("XDG_CONFIG_HOME", false),
            ("HOME", false),
            ("APPDATA", true),
            ("USERPROFILE", true),
        ] {
            // Every later variable names a folder that would be accepted.
            let env = |key: &str| match key {
                _ if key == variable => Some(case.path.into()),
                "HOME" | "USERPROFILE" => Some("/h".into()),
                _ => None,
            };
            let dir = super::paths::config_dir_from(env, windows);
            assert_eq!(dir, None, "{} in {variable}", case.name);
        }
    }
}

/// Spec 28 § 10.4: only 202 means the relay took the report. 200, 201 and 204 are
/// "anything else" and must be dropped and logged. Counting them as sent deletes the only outbox copy.
#[test]
fn only_a_202_is_sent_and_other_success_statuses_are_dropped() {
    assert_eq!(outbox::classify(&Ok(202)), outbox::Outcome::Sent);
    for status in [200u16, 201, 204] {
        assert_eq!(
            outbox::classify(&Ok(status)),
            outbox::Outcome::Dropped { status },
            "HTTP {status} is not 202; dropping it is the only way the outbox copy survives a proxy 200"
        );
    }
    assert!(matches!(
        outbox::classify(&Ok(404)),
        outbox::Outcome::Dropped { status: 404 }
    ));
    assert!(matches!(
        outbox::classify(&Ok(429)),
        outbox::Outcome::Kept {
            status: Some(429),
            ..
        }
    ));
}

/// Spec 28 § 10.5 and § 10.6: once the consent file reads as no, a crash report
/// that was queued while sharing was on must not be posted. `logs off` is supposed to delete the
/// outbox, but the answer is saved before that delete; a failed delete, or a hand edit of
/// `send_logs`, must still stop the launch check. A manual report (`regia logs send`) is the
/// exception and is not what this test queues.
#[test]
fn the_launch_check_does_not_post_a_queued_crash_once_consent_reads_no() {
    let (_root, sharing) = sharing("relay-launch-revoked");
    sharing.turn_on(None).expect("on");
    std::fs::write(
        sharing.log_dirs[1].join("crash-2026-11-23_18-00-00.txt"),
        "panic: queued while sharing was on\n",
    )
    .expect("crash");
    let prepared = sharing
        .prepare(Reason::Crash, Some("queued crash"), &[], &Scrubber::default())
        .expect("prepare");
    sharing.enqueue(&prepared).expect("queued");
    // Not `turn_off`: that deletes the outbox. This is the file reading as no with the report still there.
    std::fs::write(&sharing.consent_path, "send_logs = no\n").expect("revoke");
    assert!(!sharing.consent().enabled());
    assert!(
        sharing.outbox().list().iter().any(|q| q.reason == Reason::Crash),
        "the queued crash is still on disk"
    );
    let relay = MockRelay::start(&[202]);
    let summary = sharing.on_launch(false, &Scrubber::default(), &relay.poster());
    let posted_crash = relay
        .received()
        .iter()
        .any(|r| String::from_utf8_lossy(&r.body).contains("\"reason\":\"crash\""));
    assert!(
        !posted_crash,
        "spec 28 § 10.5: automatic reports leave only while sharing is on; flush {:?}",
        summary.flush
    );
    assert!(
        sharing.outbox().list().iter().any(|q| q.reason == Reason::Crash),
        "the crash report stays queued after the user said no"
    );
}

/// Spec 28 § 10.3: the tester login goes through the same scrubber as the summary.
/// A token-shaped login is a legal tester string, and the relay manifest must not carry it raw.
#[test]
fn a_token_shaped_tester_login_is_scrubbed_in_the_relay_manifest() {
    // `sk-` plus 20 token bytes: accepted by `is_tester_login`, replaced by the scrubber.
    let token = "sk-abcdefghijklmnopqrst";
    assert!(consent::is_tester_login(token), "{token}");
    assert_eq!(
        Scrubber::default().scrub_line(token),
        super::scrub::TOKEN_MARK,
        "the scrubber knows this shape"
    );
    let (_root, sharing) = sharing("relay-tester-scrub");
    sharing.turn_on(Some(token)).expect("on");
    let prepared = sharing
        .prepare(Reason::Manual, Some("editor froze"), &[], &Scrubber::default())
        .expect("prepare");
    let json = prepared.manifest.to_json();
    assert!(
        !json.contains(token),
        "spec 28 § 10.3: tester is scrubbed before it is sent: {json}"
    );
    assert_eq!(
        prepared.manifest.tester.as_deref(),
        Some(super::scrub::TOKEN_MARK)
    );
}

/// Spec 28 § 10.2: when the set is over the limit, the oldest lines go first and every crash
/// report's end stays. A crash report smaller than the excess is not deleted whole: its last line
/// stays, and the newer session log is kept.
#[test]
fn trimming_keeps_the_end_of_an_oldest_crash_report() {
    let (_root, sharing) = sharing("relay-trim-crash-end");
    let dir = &sharing.log_dirs[0];
    let end_line = "CRASH-END-MARKER must stay\n";
    let crash = format!("old crash line that may go\n{end_line}");
    let session_line = "new session line padding padding padding\n";
    let session = session_line.repeat(4_000);
    let scrubber = Scrubber::default();
    assert_eq!(scrubber.scrub(&crash), crash);
    assert_eq!(scrubber.scrub(&session), session);
    let crash_path = dir.join("crash-2026-11-20_10-00-00.txt");
    let session_path = dir.join("2026-11-23_10-00-00.log");
    std::fs::write(&crash_path, &crash).expect("crash");
    std::fs::write(&session_path, &session).expect("session");
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&crash_path)
        .and_then(|f| f.set_modified(past))
        .expect("age the crash report");
    // The same reserve `bundle::fit` uses (64 KiB for manifest.json, stored-entry headers, EOCD).
    let names = [
        "regia/crash-2026-11-20_10-00-00.txt",
        "regia/2026-11-23_10-00-00.log",
    ];
    let overhead: u64 = names
        .iter()
        .map(|name| super::zip::entry_overhead(name.len()))
        .sum::<u64>()
        + super::zip::entry_overhead("manifest.json".len())
        + super::zip::END_BYTES
        + 64 * 1024;
    // Excess equals the crash report, so today's fit clears that file and keeps the session log.
    let max = session.len() as u64 + overhead;
    let built = bundle::build(&BundleInput {
        log_dirs: &sharing.log_dirs,
        extras: &[],
        reason: Reason::Crash,
        max_bytes: max,
        scrubber: &scrubber,
    });
    assert!(built.zip.len() as u64 <= max, "{} > {max}", built.zip.len());
    let entries = bundle::report_entries(&built.zip).expect("zip");
    let crash_text = entries
        .iter()
        .find(|(n, _)| n.ends_with("crash-2026-11-20_10-00-00.txt"));
    let crash_text = crash_text.map(|(_, data)| String::from_utf8_lossy(data).into_owned());
    assert!(
        crash_text.as_deref().is_some_and(|t| t.contains(end_line)),
        "the crash report's end must stay, got {crash_text:?}"
    );
    let session_text = entries
        .iter()
        .find(|(n, _)| n.ends_with("2026-11-23_10-00-00.log"))
        .map(|(_, data)| String::from_utf8_lossy(data).into_owned())
        .unwrap_or_default();
    assert!(
        session_text.contains(session_line),
        "the newer session log keeps its newest lines"
    );
}

/// Spec 28 § 10.5: every flush re-reads the consent. While the file reads no, a report
/// the user sent by hand (`manual`) still leaves and automatic ones are held, not deleted; once
/// sharing is on again, the held report leaves on the next flush.
#[test]
fn a_flush_while_sharing_is_off_sends_only_manual_reports_and_holds_the_rest() {
    let (_root, sharing) = sharing("relay-flush-held");
    sharing.turn_on(None).expect("on");
    let crash = sharing
        .prepare(Reason::Crash, Some("queued crash"), &[], &Scrubber::default())
        .expect("prepare crash");
    sharing.enqueue(&crash).expect("crash queued");
    std::fs::write(&sharing.consent_path, "send_logs = no\n").expect("revoke");
    let manual = sharing
        .prepare(Reason::Manual, Some("by hand"), &[], &Scrubber::default())
        .expect("prepare manual");
    sharing.enqueue(&manual).expect("manual queued");
    assert_eq!(sharing.outbox().list().len(), 2);

    let relay = MockRelay::start(&[202]);
    let off = sharing.flush(&relay.poster());
    assert_eq!((off.sent.len(), off.held), (1, 1), "{off:?}");
    assert!(off.sent[0].ends_with("-manual"), "{off:?}");
    let posted = relay.received();
    assert_eq!(posted.len(), 1);
    assert!(String::from_utf8_lossy(&posted[0].body).contains("\"reason\":\"manual\""));
    drop(relay);
    let left = sharing.outbox().list();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].reason, Reason::Crash);
    assert_eq!(
        left[0].attempts, 0,
        "a held report is not counted as a failed try"
    );

    sharing.turn_on(None).expect("on again");
    let relay = MockRelay::start(&[202]);
    let on = sharing.flush(&relay.poster());
    assert_eq!((on.sent.len(), on.held), (1, 0), "{on:?}");
    assert!(sharing.outbox().list().is_empty());
}

/// Spec 28 § 10.4 and § 10.5: redirects are never followed, so a 3xx is "anything else"
/// and dropped; 408 and 5xx are kept.
#[test]
fn redirect_statuses_are_dropped_and_timeouts_are_kept() {
    for status in [301u16, 302, 307, 308] {
        assert_eq!(outbox::classify(&Ok(status)), outbox::Outcome::Dropped { status });
    }
    for status in [408u16, 500, 502, 599] {
        assert!(
            matches!(
                outbox::classify(&Ok(status)),
                outbox::Outcome::Kept { status: Some(s), .. } if s == status
            ),
            "HTTP {status}"
        );
    }
}

/// Spec 28 § 10.3: a real GitHub login passes the scrubber unchanged and is sent as given.
#[test]
fn a_plain_tester_login_is_sent_as_given() {
    let (_root, sharing) = sharing("relay-tester-plain");
    sharing.turn_on(Some("octo-cat42")).expect("on");
    let prepared = sharing
        .prepare(Reason::Manual, None, &[], &Scrubber::default())
        .expect("prepare");
    assert_eq!(prepared.manifest.tester.as_deref(), Some("octo-cat42"));
    assert!(prepared.manifest.to_json().contains("\"tester\":\"octo-cat42\""));
}

/// Builds a report of `dir`'s files at `max` bytes and returns `(zip length, entries)`.
fn build_capped(sharing: &LogSharing, max: u64) -> (u64, Vec<(String, String)>) {
    let built = bundle::build(&BundleInput {
        log_dirs: &sharing.log_dirs,
        extras: &[],
        reason: Reason::Crash,
        max_bytes: max,
        scrubber: &Scrubber::default(),
    });
    let entries = bundle::report_entries(&built.zip)
        .expect("zip")
        .into_iter()
        .map(|(n, d)| (n, String::from_utf8_lossy(&d).into_owned()))
        .collect();
    (built.zip.len() as u64, entries)
}

fn age(path: &Path, days: u64) {
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(past))
        .expect("age the file");
}

/// The fixed part of a report of `names` (log-folder entries) that `bundle::fit` reserves.
fn reserve(names: &[&str]) -> u64 {
    names
        .iter()
        .map(|name| super::zip::entry_overhead(name.len()))
        .sum::<u64>()
        + super::zip::entry_overhead("manifest.json".len())
        + super::zip::END_BYTES
        + 64 * 1024
}

/// Spec 28 § 10.2: a long old crash report loses lines from its top first (it is the
/// oldest file), but its last lines stay, and the newer session log stays whole.
#[test]
fn a_long_old_crash_report_loses_its_top_and_keeps_its_end() {
    let (_root, sharing) = sharing("relay-trim-long-crash");
    let dir = &sharing.log_dirs[0];
    let crash: String = (0..400)
        .map(|i| format!("crash frame {i:04} padding padding\n"))
        .collect();
    let session = "session line padding padding padding\n".repeat(1_000);
    let crash_path = dir.join("crash-2026-11-20_10-00-00.txt");
    std::fs::write(&crash_path, &crash).expect("crash");
    std::fs::write(dir.join("2026-11-23_10-00-00.log"), &session).expect("session");
    age(&crash_path, 3);
    let excess = 8 * 1024;
    let max = (crash.len() + session.len()) as u64 - excess
        + reserve(&[
            "regia/crash-2026-11-20_10-00-00.txt",
            "regia/2026-11-23_10-00-00.log",
        ]);
    let (len, entries) = build_capped(&sharing, max);
    assert!(len <= max, "{len} > {max}");
    let get = |suffix: &str| {
        entries
            .iter()
            .find(|(n, _)| n.ends_with(suffix))
            .map(|(_, t)| t.clone())
    };
    let kept = get("crash-2026-11-20_10-00-00.txt").expect("crash report kept");
    assert!(!kept.contains("crash frame 0000"), "its top went first");
    assert!(kept.ends_with("crash frame 0399 padding padding\n"));
    assert!(kept.starts_with("crash frame "), "cut on a line start");
    assert_eq!(get("2026-11-23_10-00-00.log").as_deref(), Some(session.as_str()));
}

/// Spec 28 § 10.2: the size cap still wins. When only crash report ends are left, they
/// are cut too (oldest first), the newest crash report keeps its last line, and the zip fits.
#[test]
fn when_only_crash_ends_are_left_they_are_cut_too_and_the_zip_fits() {
    let (_root, sharing) = sharing("relay-trim-crash-ends");
    let dir = &sharing.log_dirs[0];
    let report = |tag: &str| -> String {
        (0..300)
            .map(|i| format!("{tag} frame {i:04} padding padding\n"))
            .collect()
    };
    let (old, new) = (report("old"), report("new"));
    let old_path = dir.join("crash-2026-11-20_10-00-00.txt");
    std::fs::write(&old_path, &old).expect("old");
    std::fs::write(dir.join("crash-2026-11-23_10-00-00.txt"), &new).expect("new");
    age(&old_path, 3);
    let max = 3_000
        + reserve(&[
            "regia/crash-2026-11-20_10-00-00.txt",
            "regia/crash-2026-11-23_10-00-00.txt",
        ]);
    let (len, entries) = build_capped(&sharing, max);
    assert!(len <= max, "{len} > {max}");
    assert!(
        !entries
            .iter()
            .any(|(n, _)| n.ends_with("crash-2026-11-20_10-00-00.txt")),
        "the oldest end goes first when nothing else is left"
    );
    let kept = entries
        .iter()
        .find(|(n, _)| n.ends_with("crash-2026-11-23_10-00-00.txt"))
        .map(|(_, t)| t.as_str())
        .expect("newest crash report");
    assert!(kept.ends_with("new frame 0299 padding padding\n"), "{kept}");
}

/// A crash report of multi-byte text whose protected-end boundary falls inside a
/// character neither panics nor loses its last line.
#[test]
fn trimming_a_multibyte_crash_report_keeps_its_end() {
    for pad in 0..3 {
        let (_root, sharing) = sharing(&format!("relay-trim-utf8-{pad}"));
        let dir = &sharing.log_dirs[0];
        let mut crash = "a".repeat(pad);
        for i in 0..400 {
            crash.push_str(&format!("{i:04} {}\n", "é".repeat(20)));
        }
        crash.push_str("LAST é line\n");
        let path = dir.join("crash-2026-11-20_10-00-00.txt");
        std::fs::write(&path, &crash).expect("crash");
        let max = crash.len() as u64 - 6_000 + reserve(&["regia/crash-2026-11-20_10-00-00.txt"]);
        let (len, entries) = build_capped(&sharing, max);
        assert!(len <= max, "pad {pad}: {len} > {max}");
        let kept = &entries
            .iter()
            .find(|(n, _)| n.ends_with(".txt"))
            .expect("crash kept")
            .1;
        assert!(kept.ends_with("LAST é line\n"), "pad {pad}");
        assert!(!kept.starts_with('a'), "pad {pad}: the top went");
    }
}

/// The relay scrubber hides what the game registered with `regia_core::privacy::add_secret`.
#[test]
fn detect_hides_the_secrets_the_game_registered() {
    const SECRET: &str = "relay-seeded-secret-41";
    regia_core::privacy::add_secret(SECRET);
    let scrubber = Scrubber::detect();
    assert!(scrubber.secrets.iter().any(|s| s == SECRET));
    let out = scrubber.scrub(&format!("sent {SECRET} ok"));
    assert!(!out.contains(SECRET), "{out}");
}

/// Two secrets that overlap, and a secret that spans a line break, are hidden whole, and the
/// scrubber's `Debug` output counts its secrets and machine facts without printing them.
#[test]
fn overlapping_and_multi_line_secrets_hide_whole_and_debug_never_prints_one() {
    let mut scrubber = scrubber();
    scrubber.add_secret("relay-tok-abcd");
    scrubber.add_secret("abcd-relay-key");
    scrubber.add_secret("line-one-x\nline-two-y");
    assert_eq!(
        scrubber.scrub("sent relay-tok-abcd-relay-key ok"),
        "sent <token> ok"
    );
    assert_eq!(scrubber.scrub("a line-one-x\nline-two-y b"), "a <token> b");
    let debug = format!("{scrubber:?}");
    for fact in ["relay-tok-abcd", "agentsecret-7f3a91c2d4", "alice", "workbox"] {
        assert!(!debug.contains(fact), "{debug}");
    }
}

/// The body lines of a private key say nothing of what they are, so the block goes as one, also
/// after a key name that takes the BEGIN marker for its value.
#[test]
fn a_multi_line_private_key_never_reaches_a_report() {
    let body = "MIIEvQIBADANBgkqSECRETSECRETSECRET\n".repeat(4);
    for lead in ["", "private_key=", "2026-11-17 INFO tls: private_key: "] {
        let log =
            format!("before\n{lead}-----BEGIN PRIVATE KEY-----\n{body}-----END PRIVATE KEY-----\nafter\n");
        let out = Scrubber::default().scrub(&log);
        assert!(!out.contains("SECRET"), "{lead}: {out}");
        assert!(!out.contains("PRIVATE KEY"), "{lead}: {out}");
        assert!(out.contains("[redacted]"), "{lead}: {out}");
        assert!(
            out.starts_with("before\n") && out.ends_with("\nafter\n"),
            "{lead}: {out}"
        );
        assert_eq!(Scrubber::default().scrub(&out), out, "{lead}: idempotent");
    }
    // A public certificate is not a secret.
    let cert = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
    assert!(Scrubber::default().scrub(cert).contains("MIIB"));
}

/// A long log is read from its newest end, which can start inside a key block: the lines up to its
/// END marker are key lines.
#[test]
fn a_log_tail_that_starts_inside_a_private_key_drops_the_key_lines() {
    let dir = temp("key-tail");
    std::fs::create_dir_all(&dir).expect("logs");
    let path = dir.join("2026-11-17_10-00-00.log");
    let key = "MIIEvQIBADANBgkqSECRETSECRETSECRET\n".repeat(6);
    let log = format!("before\n-----BEGIN PRIVATE KEY-----\n{key}-----END PRIVATE KEY-----\nafter the key\n");
    std::fs::write(&path, &log).expect("log");
    let whole = log.len() as u64;
    for cap in 1..=whole {
        let text = Scrubber::default().scrub(&bundle::read_tail(&path, cap).expect("tail"));
        assert!(!text.contains("SECRET"), "cap {cap}: {text}");
        assert!(cap < 40 || text.ends_with("after the key\n"), "cap {cap}: {text}");
    }
    // Without a key block a tail loses only its cut first line.
    std::fs::write(&path, "one\ntwo\nthree\n").expect("log");
    assert_eq!(bundle::read_tail(&path, 11).as_deref(), Some("two\nthree\n"));
    assert_eq!(bundle::read_tail(&path, 9).as_deref(), Some("three\n"));
}
