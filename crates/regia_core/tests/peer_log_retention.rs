// SPDX-License-Identifier: MPL-2.0
//! Peer-log retention (ADR-8552): caps, evidence, rotation, scan budget, and interleaving.
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use regia_core::log::session::{
    PeerLog, PruneReport, RetentionObserver, RetentionPolicy, SessionOptions, check_previous,
    effective_policy, inject_metadata_failures, ordered_hash, ordered_human, prune, prune_observed,
    prune_preview, scan_previous, tree_bytes,
};
use regia_test_utils::unique_temp_dir;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        Self(unique_temp_dir(tag))
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn finished(root: &Path, name: &str) -> PathBuf {
    let log = PeerLog::create(root, name, 0, SessionOptions::default()).expect("test operation");
    log.finish().expect("test operation");
    log.directory().to_owned()
}

fn tight(max_sessions: u64, max_total_bytes: u64) -> RetentionPolicy {
    RetentionPolicy {
        max_sessions,
        max_total_bytes,
        ..RetentionPolicy::default()
    }
}

#[test]
fn storage_cap_deletes_only_eligible_sessions_in_order() {
    let root = Scratch::new("retention-order");
    let oldest = finished(&root, "001");
    let middle = finished(&root, "002");
    let newest = finished(&root, "003");
    let oldest_bytes = tree_bytes(&oldest).expect("test operation");
    let middle_bytes = tree_bytes(&middle).expect("test operation");
    let preview = prune_preview(&root, tight(1, u64::MAX)).expect("test operation");
    assert!(oldest.exists(), "preview does not delete");
    assert_eq!(
        preview.deleted_names,
        vec!["001-peer0".to_owned(), "002-peer0".to_owned()]
    );
    assert_eq!(preview.eligible_order.len(), 3);
    assert!(preview.scan_complete);
    assert!(!preview.refused);
    let report = prune(&root, tight(1, u64::MAX)).expect("test operation");
    assert_eq!(report.deleted, 2);
    assert_eq!(report.deleted_names, preview.deleted_names);
    assert_eq!(report.deleted_bytes, oldest_bytes + middle_bytes);
    assert_eq!(report.eligible_order, preview.eligible_order);
    assert_eq!(report.entries_visited, 3);
    assert_eq!(report.names_retained, report.entries_visited);
    assert_eq!(report.skipped_live, 0);
    assert_eq!(report.skipped_unclean, 0);
    assert_eq!(report.skipped_export, 0);
    assert_eq!(report.skipped_unknown, 0);
    assert!(report.scan_complete);
    assert!(!report.refused);
    assert!(!oldest.exists());
    assert!(!middle.exists());
    assert!(newest.exists());
}

#[test]
fn live_unclean_export_and_unknown_files_are_never_deleted() {
    let root = Scratch::new("retention-keep");
    let first = finished(&root, "001");
    let second = finished(&root, "002");
    let third = finished(&root, "003");
    let unclean = {
        let log = PeerLog::create(&root, "040", 0, SessionOptions::default()).expect("test operation");
        log.line(tracing::Level::INFO, "net", format_args!("still open"))
            .expect("test operation");
        log.directory().to_owned()
    };
    let export = finished(&root, "050");
    fs::write(export.join("export"), b"hold").expect("test operation");
    let live = PeerLog::create(&root, "090", 0, SessionOptions::default()).expect("test operation");
    fs::write(root.join("notes.txt"), b"keep").expect("test operation");
    fs::create_dir(root.join("pending-keep")).expect("test operation");
    let report = prune(&root, tight(4, u64::MAX)).expect("test operation");
    assert_eq!(
        report.deleted_names,
        vec!["001-peer0".to_owned(), "002-peer0".to_owned()]
    );
    assert_eq!(report.skipped_live, 1);
    assert_eq!(report.skipped_unclean, 1);
    assert_eq!(report.skipped_export, 1);
    assert_eq!(report.skipped_unknown, 1);
    // Six session directories, notes.txt, pending-keep, and the unclean-* marker
    // published when 050 was created after 040 was dropped without finish.
    assert_eq!(report.entries_visited, 9);
    assert_eq!(report.names_retained, 9);
    assert!(report.scan_complete);
    assert!(!report.refused);
    assert!(!first.exists());
    assert!(!second.exists());
    assert!(third.exists());
    assert!(unclean.exists());
    assert!(export.exists());
    assert!(live.directory().exists());
    assert!(root.join("notes.txt").is_file());
    assert!(root.join("pending-keep").is_dir());
    assert!(
        fs::read_dir(&root)
            .expect("test operation")
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("unclean-"))
    );
}

#[test]
fn host_overlay_prunes_on_create_and_refuses_to_drop_unclean_evidence() {
    let root = Scratch::new("retention-overlay");
    fs::write(
        root.join("log-retention.project.ron"),
        "(max_sessions: Some(8),)\n",
    )
    .expect("test operation");
    let (policy, layer) = effective_policy(&root, RetentionPolicy::default()).expect("test operation");
    assert_eq!(layer, "project");
    assert_eq!(policy.max_sessions, 8);
    fs::write(root.join("log-retention.host.ron"), "(max_sessions: Some(1),)\n").expect("test operation");
    let (policy, layer) = effective_policy(&root, RetentionPolicy::default()).expect("test operation");
    assert_eq!(layer, "host");
    assert_eq!(policy.max_sessions, 1);
    fs::write(root.join("log-retention.host.ron"), "not-ron\n").expect("test operation");
    assert!(effective_policy(&root, RetentionPolicy::default()).is_err());
    fs::write(root.join("log-retention.host.ron"), "(max_sessions: Some(1),)\n").expect("test operation");

    let kept = Scratch::new("retention-refuse");
    fs::write(kept.join("log-retention.host.ron"), "(max_sessions: Some(1),)\n").expect("test operation");
    let unclean = PeerLog::create(&kept, "001", 0, SessionOptions::default()).expect("test operation");
    let unclean_dir = unclean.directory().to_owned();
    drop(unclean);
    let refused = PeerLog::create(&kept, "002", 0, SessionOptions::default());
    let message = match refused {
        Err(error) => error.to_string(),
        Ok(_) => panic!("create must refuse while unclean evidence remains"),
    };
    assert!(message.contains("retention_refused"), "{message}");
    assert!(unclean_dir.exists());
    assert!(!kept.join("002-peer0").exists());

    let rotated = Scratch::new("retention-autocap");
    fs::write(
        rotated.join("log-retention.host.ron"),
        "(max_sessions: Some(1),)\n",
    )
    .expect("test operation");
    let old = finished(&rotated, "001");
    let next = PeerLog::create(&rotated, "002", 0, SessionOptions::default()).expect("test operation");
    assert!(!old.exists());
    assert!(next.directory().exists());
}

#[test]
fn scan_budget_reports_incomplete_instead_of_no_unclean_session() {
    let root = Scratch::new("retention-scan");
    let old = PeerLog::create(&root, "099", 0, SessionOptions::default()).expect("test operation");
    old.line(tracing::Level::INFO, "net", format_args!("evidence"))
        .expect("test operation");
    drop(old);
    for index in 0..8 {
        fs::create_dir(root.join(format!("extra-{index}"))).expect("test operation");
    }
    let mut options = SessionOptions::default();
    options.retention.max_scan_entries = 3;
    let error = check_previous(&root, "100", 0, options).expect_err("test operation");
    assert_eq!(error.kind(), ErrorKind::QuotaExceeded);
    assert!(error.to_string().contains("incomplete"), "{error}");
    let scan = scan_previous(&root, "100", 0, options).expect("test operation");
    assert!(!scan.complete);
    assert!(scan.found.is_none());
    assert_eq!(scan.entries_visited, 3);
    assert_eq!(scan.names_retained, 3);
    assert_eq!(scan.entries_budget, 3);
    assert!(
        fs::read_dir(&root)
            .expect("test operation")
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().starts_with("unclean-"))
    );
    options.retention.max_scan_entries = 4096;
    let found = check_previous(&root, "100", 0, options)
        .expect("test operation")
        .expect("test operation");
    assert_eq!(found.session, "099-peer0");
    assert!(found.directory.join("report.txt").is_file());
}

#[test]
fn file_rotation_preserves_human_and_checkpoint_order() {
    let root = Scratch::new("retention-rotate");
    let mut options = SessionOptions::default();
    options.retention.max_file_bytes = 40;
    let log = PeerLog::create(&root, "rot", 0, options).expect("test operation");
    log.line(tracing::Level::INFO, "mark", format_args!("alpha"))
        .expect("test operation");
    log.line(tracing::Level::INFO, "mark", format_args!("beta"))
        .expect("test operation");
    log.flush().expect("test operation");
    let human = ordered_human(log.directory()).expect("test operation");
    let alpha = human.find("alpha").expect("alpha");
    let beta = human.find("beta").expect("beta");
    assert!(alpha < beta, "{human}");
    assert!(human.lines().next().unwrap_or("").ends_with('~'));
    assert_eq!(log.retention_counters().rotations, 2);
    assert_eq!(log.retention_counters().truncated_lines, 1);
    drop(log);

    let hashed = PeerLog::create(&root, "hash", 0, options).expect("test operation");
    hashed.hash_trace("world", 1, 1).expect("test operation");
    hashed.hash_trace("world", 2, 2).expect("test operation");
    hashed.hash_trace("world", 3, 3).expect("test operation");
    hashed.flush().expect("test operation");
    assert_eq!(
        ordered_hash(hashed.directory(), "world").expect("test operation"),
        "1 0000000000000001\n2 0000000000000002\n3 0000000000000003\n"
    );
    assert_eq!(hashed.retention_counters().rotations, 4);
    for entry in fs::read_dir(hashed.directory())
        .expect("test operation")
        .flatten()
    {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".hash") && !name.ends_with(".meta") {
            let bytes = fs::read(entry.path()).expect("test operation");
            assert!(
                !bytes.windows(5).any(|window| window == b"REGIA"),
                "{name} gained a header"
            );
        }
    }
}

#[test]
fn a_long_human_line_stays_one_record() {
    let root = Scratch::new("retention-line");
    let mut options = SessionOptions::default();
    options.retention.max_line_bytes = 96;
    let log = PeerLog::create(&root, "line", 0, options).expect("test operation");
    log.line(
        tracing::Level::INFO,
        "mark",
        format_args!("{}", "LONG".repeat(80)),
    )
    .expect("test operation");
    log.flush().expect("test operation");
    let text = fs::read_to_string(log.directory().join("session.log")).expect("test operation");
    let long: Vec<_> = text.lines().filter(|line| line.contains("LONG")).collect();
    assert_eq!(long.len(), 1);
    assert!(long[0].starts_with("t=0 "));
    assert!(long[0].ends_with('~'));
    assert_eq!(log.retention_counters().truncated_lines, 1);
}

#[test]
fn metadata_failure_does_not_mark_clean() {
    let root = Scratch::new("retention-full");
    let log = PeerLog::create(&root, "full", 0, SessionOptions::default()).expect("test operation");
    let _guard = inject_metadata_failures(1);
    let error = log.finish().expect_err("test operation");
    assert_eq!(error.kind(), ErrorKind::StorageFull);
    assert!(!log.directory().join("clean").exists());
    assert!(log.finish().is_err());
    drop(_guard);

    let root = Scratch::new("retention-manifest");
    let mut options = SessionOptions::default();
    options.retention.max_file_bytes = 40;
    let log = PeerLog::create(&root, "seg", 0, options).expect("test operation");
    let _guard = inject_metadata_failures(1);
    assert!(
        log.line(tracing::Level::INFO, "mark", format_args!("next"))
            .is_err()
    );
    assert!(log.finish().is_err());
    assert!(!log.directory().join("clean").exists());
}

#[test]
fn cleanup_and_session_creation_interleave_without_losing_the_new_session() {
    let root = Scratch::new("retention-race");
    let _old = finished(&root, "001");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let observer = RetentionObserver {
        before_unlink: Some(Arc::new(move |name: &str| {
            assert_eq!(name, "001-peer0");
            let _ = entered_tx.send(());
            let _ = release_rx.lock().expect("test operation").recv();
        })),
        after_session_dir: None,
    };
    let root_prune = root.0.clone();
    let prune_thread = thread::spawn(move || {
        prune_observed(&root_prune, tight(0, u64::MAX), &observer).expect("test operation")
    });
    entered_rx.recv().expect("test operation");
    let root_create = root.0.clone();
    let release = release_tx.clone();
    let create_observer = RetentionObserver {
        before_unlink: None,
        after_session_dir: Some(Arc::new(move |_| {
            let _ = release.send(());
        })),
    };
    let create_thread = thread::spawn(move || {
        let created = PeerLog::create_observed(
            &root_create,
            "009",
            0,
            SessionOptions::default(),
            &create_observer,
        );
        let _ = release_tx.send(());
        created.expect("test operation")
    });
    let created = create_thread.join().expect("test operation");
    let report: PruneReport = prune_thread.join().expect("test operation");
    assert_eq!(report.deleted_names, vec!["001-peer0".to_owned()]);
    assert!(!report.deleted_names.iter().any(|name| name == "009-peer0"));
    assert!(!root.join("001-peer0").exists());
    assert!(created.directory().exists());
    assert_eq!(report.skipped_live, 0);
    assert!(report.scan_complete);
}

#[cfg(unix)]
#[test]
fn a_symlink_is_not_treated_as_a_session_directory() {
    let root = Scratch::new("retention-link");
    let real = finished(&root, "001");
    std::os::unix::fs::symlink(&real, root.join("002-peer0")).expect("test operation");
    let report = prune(&root, tight(0, u64::MAX)).expect("test operation");
    assert_eq!(report.deleted_names, vec!["001-peer0".to_owned()]);
    assert!(
        root.join("002-peer0")
            .symlink_metadata()
            .expect("test operation")
            .file_type()
            .is_symlink()
    );
}

fn session_bytes(path: &Path) -> u64 {
    tree_bytes(path).expect("test operation")
}

/// Count and byte caps keep a directory that is exactly at the limit and remove only the
/// oldest owned session when the census is one session or one byte over.
#[test]
fn count_and_byte_caps_hold_exactly_at_the_boundary() {
    let root = Scratch::new("retention-boundary");
    let oldest = finished(&root, "001");
    let middle = finished(&root, "002");
    let newest = finished(&root, "003");
    let oldest_bytes = session_bytes(&oldest);
    let middle_bytes = session_bytes(&middle);
    let newest_bytes = session_bytes(&newest);
    let total = oldest_bytes + middle_bytes + newest_bytes;
    assert!(oldest_bytes > 0 && middle_bytes > 0 && newest_bytes > 0);

    let at_count = prune(&root, tight(3, u64::MAX)).expect("test operation");
    assert_eq!(at_count.deleted, 0, "{at_count:?}");
    assert!(oldest.exists() && middle.exists() && newest.exists());

    let one_over_count = prune_preview(&root, tight(2, u64::MAX)).expect("test operation");
    assert_eq!(one_over_count.deleted_names, vec!["001-peer0".to_owned()]);
    assert!(oldest.exists(), "preview must not delete");

    let at_bytes = prune_preview(&root, tight(u64::MAX, total)).expect("test operation");
    assert_eq!(at_bytes.deleted, 0, "total {total} at the cap: {at_bytes:?}");

    let one_byte_over = prune_preview(&root, tight(u64::MAX, total - 1)).expect("test operation");
    assert_eq!(
        one_byte_over.deleted_names,
        vec!["001-peer0".to_owned()],
        "one byte over must remove only the oldest session: {one_byte_over:?}"
    );

    let applied = prune(&root, tight(u64::MAX, total - 1)).expect("test operation");
    assert_eq!(applied.deleted_names, vec!["001-peer0".to_owned()]);
    assert!(!oldest.exists());
    assert!(middle.exists() && newest.exists());
    let left = session_bytes(&middle) + session_bytes(&newest);
    assert!(left < total, "left {left} cap {}", total - 1);
}

/// Sets a file's or directory's modification time. Windows needs a handle with
/// `FILE_WRITE_ATTRIBUTES` (0x100) and, for a directory, `FILE_FLAG_BACKUP_SEMANTICS`
/// (0x0200_0000); a read-only `File::open` handle is refused there with `Access is denied`.
fn set_mtime(path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .access_mode(0x100)
            .custom_flags(0x0200_0000)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = fs::File::open(path)?;
    file.set_modified(time)
}

/// A far-future or epoch mtime does not change which session is eligible or wipe the root.
#[test]
fn mtime_does_not_choose_victims_or_wipe_the_root() {
    let root = Scratch::new("retention-mtime");
    let oldest = finished(&root, "001");
    let newest = finished(&root, "002");
    let notes = root.join("notes.txt");
    fs::write(&notes, b"keep").expect("test operation");
    let future = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_799);
    set_mtime(&oldest, future).expect("test operation");
    set_mtime(&oldest.join("session.log"), future).expect("test operation");
    set_mtime(&newest, std::time::SystemTime::UNIX_EPOCH).expect("test operation");
    let at_cap = prune(&root, tight(2, u64::MAX)).expect("test operation");
    assert_eq!(at_cap.deleted, 0, "{at_cap:?}");
    assert!(oldest.exists() && newest.exists() && notes.is_file());
    let report = prune(&root, tight(1, u64::MAX)).expect("test operation");
    assert_eq!(report.deleted_names, vec!["001-peer0".to_owned()]);
    assert!(!oldest.exists());
    assert!(
        newest.exists(),
        "epoch mtime must not make the newer name the victim"
    );
    assert!(notes.is_file(), "a clock stamp must not wipe unknown files");
}

/// `..` in a session name cannot be created, and a root path with `..` stays inside that root.
#[test]
fn dotdot_in_a_name_or_root_does_not_escape() {
    let parent = Scratch::new("retention-dotdot");
    let root = parent.join("logs");
    fs::create_dir(&root).expect("test operation");
    let precious = parent.join("precious.txt");
    fs::write(&precious, b"keep").expect("test operation");
    fs::write(parent.join("Cargo.toml"), b"[package]\nname=\"keep\"\n").expect("test operation");
    fs::create_dir(parent.join("src")).expect("test operation");
    fs::write(parent.join("src/lib.rs"), b"pub fn keep() {}\n").expect("test operation");
    let rejected = PeerLog::create(&root, "../escape", 0, SessionOptions::default());
    assert!(rejected.is_err(), "a session name with a slash must be rejected");
    assert!(!parent.join("escape-peer0").exists());
    let kept = finished(&root, "001");
    let via_dotdot = root.join("..").join("logs");
    let report = prune(&via_dotdot, tight(0, u64::MAX)).expect("test operation");
    assert_eq!(report.deleted_names, vec!["001-peer0".to_owned()]);
    assert!(!kept.exists());
    assert_eq!(fs::read(&precious).expect("test operation"), b"keep");
    assert_eq!(
        fs::read(parent.join("Cargo.toml")).expect("test operation"),
        b"[package]\nname=\"keep\"\n"
    );
    assert_eq!(
        fs::read(parent.join("src/lib.rs")).expect("test operation"),
        b"pub fn keep() {}\n"
    );
}

/// A policy file cannot name a path. An unknown field is ignored and nothing outside is removed.
#[test]
fn policy_text_cannot_point_deletion_outside_the_root() {
    let parent = Scratch::new("retention-policy-path");
    let root = parent.join("logs");
    fs::create_dir(&root).expect("test operation");
    let precious = parent.join("precious.txt");
    fs::write(&precious, b"keep").expect("test operation");
    fs::write(root.join("Cargo.toml"), b"[package]\nname=\"keep\"\n").expect("test operation");
    fs::create_dir(root.join("src")).expect("test operation");
    fs::write(root.join("src/lib.rs"), b"pub fn keep() {}\n").expect("test operation");
    let kept = finished(&root, "001");
    fs::write(
        root.join("log-retention.host.ron"),
        "(max_sessions: Some(0), log_dir: Some(\"../precious.txt\"))\n",
    )
    .expect("test operation");
    let (policy, layer) = effective_policy(&root, RetentionPolicy::default()).expect("test operation");
    assert_eq!(layer, "host");
    assert_eq!(policy.max_sessions, 0);
    let report = prune(&root, policy).expect("test operation");
    assert_eq!(report.deleted_names, vec!["001-peer0".to_owned()], "{report:?}");
    assert!(!kept.exists());
    assert_eq!(fs::read(&precious).expect("test operation"), b"keep");
    assert_eq!(
        fs::read(root.join("Cargo.toml")).expect("test operation"),
        b"[package]\nname=\"keep\"\n"
    );
    assert_eq!(
        fs::read(root.join("src/lib.rs")).expect("test operation"),
        b"pub fn keep() {}\n"
    );
    assert!(root.join("log-retention.host.ron").is_file());
}

/// The writer that holds `active.lock` is not removed.
#[test]
fn a_held_lease_is_not_removed_while_the_writer_has_the_log_open() {
    let root = Scratch::new("retention-lease");
    let dir = finished(&root, "001");
    let lock_path = dir.join("active.lock");
    let log_path = dir.join("session.log");
    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let lock_for_writer = lock_path.clone();
    let log_for_writer = log_path.clone();
    let writer = thread::spawn(move || {
        let lease = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_for_writer)
            .expect("test operation");
        lease.lock().expect("test operation");
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(&log_for_writer)
            .expect("test operation");
        use std::io::Write;
        log.write_all(b"mid-write\n").expect("test operation");
        ready_tx.send(()).expect("test operation");
        let _ = release_rx.recv();
        drop(log);
        drop(lease);
    });
    ready_rx.recv().expect("test operation");
    let report = prune(&root, tight(0, u64::MAX)).expect("test operation");
    assert!(
        log_path.is_file(),
        "open session log was removed while the lease was held: {report:?}"
    );
    assert_eq!(report.deleted, 0, "{report:?}");
    assert_eq!(report.skipped_live, 1, "{report:?}");
    let _ = release_tx.send(());
    writer.join().expect("test operation");
}

#[cfg(unix)]
#[test]
fn a_symlink_inside_a_session_does_not_delete_its_target() {
    let root = Scratch::new("retention-inner-link");
    let outside = Scratch::new("retention-inner-target");
    let precious = outside.join("precious.txt");
    fs::write(&precious, b"keep").expect("test operation");
    let nested = outside.join("nested");
    fs::create_dir(&nested).expect("test operation");
    fs::write(nested.join("inner.txt"), b"keep").expect("test operation");
    let session = finished(&root, "001");
    std::os::unix::fs::symlink(&precious, session.join("out-file")).expect("test operation");
    std::os::unix::fs::symlink(&nested, session.join("out-dir")).expect("test operation");
    let report = prune(&root, tight(0, u64::MAX)).expect("test operation");
    assert_eq!(report.deleted_names, vec!["001-peer0".to_owned()]);
    assert!(!session.exists());
    assert_eq!(fs::read(&precious).expect("test operation"), b"keep");
    assert_eq!(
        fs::read(nested.join("inner.txt")).expect("test operation"),
        b"keep"
    );
}

#[cfg(unix)]
#[test]
fn swapping_the_session_directory_for_a_symlink_does_not_delete_the_target() {
    let root = Scratch::new("retention-swap");
    let outside = Scratch::new("retention-swap-target");
    let precious = outside.join("precious.txt");
    fs::write(&precious, b"keep").expect("test operation");
    fs::write(outside.join("active.lock"), b"").expect("test operation");
    let session = finished(&root, "001");
    let parked = root.join("parked-001");
    let session_for_hook = session.clone();
    let outside_for_hook = outside.0.clone();
    let parked_for_hook = parked.clone();
    let observer = RetentionObserver {
        before_unlink: Some(Arc::new(move |_| {
            fs::rename(&session_for_hook, &parked_for_hook).expect("test operation");
            std::os::unix::fs::symlink(&outside_for_hook, &session_for_hook).expect("test operation");
        })),
        after_session_dir: None,
    };
    let result = prune_observed(&root, tight(0, u64::MAX), &observer);
    assert_eq!(fs::read(&precious).expect("target wiped"), b"keep", "{result:?}");
    assert!(
        outside.join("active.lock").is_file(),
        "symlink target was removed: {result:?}"
    );
}

/// A directory that looks like a home keeps files the logger did not create.
#[test]
fn a_home_shaped_directory_keeps_files_the_logger_did_not_create() {
    let home = Scratch::new("retention-home");
    fs::write(home.join(".profile"), b"keep\n").expect("test operation");
    fs::create_dir(home.join("Documents")).expect("test operation");
    fs::write(home.join("Documents/notes.txt"), b"keep\n").expect("test operation");
    let empty = prune(&home, tight(0, u64::MAX)).expect("test operation");
    assert_eq!(empty.deleted, 0, "{empty:?}");
    let session = finished(&home, "001");
    let report = prune(&home, tight(0, u64::MAX)).expect("test operation");
    assert_eq!(report.deleted_names, vec!["001-peer0".to_owned()], "{report:?}");
    assert!(!session.exists());
    assert_eq!(
        fs::read(home.join(".profile")).expect("test operation"),
        b"keep\n"
    );
    assert_eq!(
        fs::read(home.join("Documents/notes.txt")).expect("test operation"),
        b"keep\n"
    );
}

#[cfg(unix)]
#[test]
fn a_symlink_log_root_deletes_only_the_owned_session_inside_the_target() {
    let parent = Scratch::new("retention-link-root");
    let real = parent.join("logs");
    fs::create_dir(&real).expect("test operation");
    fs::write(real.join("Cargo.toml"), b"keep-project\n").expect("test operation");
    let session = finished(&real, "001");
    let link = parent.join("link");
    std::os::unix::fs::symlink(&real, &link).expect("test operation");
    let outside = parent.join("precious.txt");
    fs::write(&outside, b"keep").expect("test operation");
    let report = prune(&link, tight(0, u64::MAX)).expect("test operation");
    assert_eq!(report.deleted_names, vec!["001-peer0".to_owned()], "{report:?}");
    assert!(!session.exists());
    assert_eq!(
        fs::read(real.join("Cargo.toml")).expect("test operation"),
        b"keep-project\n"
    );
    assert_eq!(fs::read(&outside).expect("test operation"), b"keep");
}

/// A `segments.manifest` name that is relative-escaping or absolute is refused
/// and the secret beside the log root is never read.
#[test]
fn a_manifest_name_cannot_read_outside_the_session() {
    let parent = Scratch::new("retention-manifest");
    let root = parent.join("logs");
    fs::create_dir(&root).expect("test operation");
    let secret = parent.join("secret.txt");
    fs::write(&secret, b"SECRET-BYTES").expect("test operation");
    let session = finished(&root, "001");
    let listed = secret.display().to_string();
    assert!(
        Path::new(&listed).is_absolute(),
        "this proof needs an absolute secret path"
    );
    fs::write(
        session.join("segments.manifest"),
        format!("human 1 ../../secret.txt\nhuman 2 {listed}\n"),
    )
    .expect("test operation");
    let text = ordered_human(&session).unwrap_or_default();
    assert!(
        !text.contains("SECRET-BYTES"),
        "manifest path escaped the session directory: {text}"
    );
}

/// Every escaping shape is `InvalidData` for both readers, one name per manifest, while a plain
/// segment name in the same session still reads.
#[test]
fn escaping_segment_names_are_refused_for_human_and_hash_rows() {
    let parent = Scratch::new("retention-manifest-shapes");
    let root = parent.join("logs");
    fs::create_dir(&root).expect("test operation");
    fs::write(parent.join("secret.txt"), b"SECRET-BYTES").expect("test operation");
    let session = finished(&root, "001");
    fs::write(session.join("plain.seg"), b"PLAIN\n").expect("test operation");
    fs::create_dir(session.join("sub")).expect("test operation");
    fs::write(session.join("sub").join("inner.seg"), b"INNER\n").expect("test operation");
    let absolute = parent.join("secret.txt").display().to_string();
    let refused = [
        "../../secret.txt",
        "..",
        ".",
        "sub/inner.seg",
        "sub\\inner.seg",
        "sub",
        "C:secret.txt",
        absolute.as_str(),
    ];
    for name in refused {
        fs::write(
            session.join("segments.manifest"),
            format!("human 1 plain.seg\nhuman 2 {name}\nhash world 1 {name}\n"),
        )
        .expect("test operation");
        let human = ordered_human(&session);
        assert!(
            human
                .as_ref()
                .is_err_and(|error| error.kind() == ErrorKind::InvalidData),
            "{name}: {human:?}"
        );
        let hash = ordered_hash(&session, "world");
        assert!(
            hash.as_ref()
                .is_err_and(|error| error.kind() == ErrorKind::InvalidData),
            "{name}: {hash:?}"
        );
    }
    fs::write(session.join("segments.manifest"), "human 1 plain.seg\n").expect("test operation");
    assert_eq!(ordered_human(&session).expect("plain segment"), "PLAIN\n");
}

/// A segment name that is a symlink inside the session is refused, not followed.
#[cfg(unix)]
#[test]
fn a_symlinked_segment_is_not_followed() {
    let parent = Scratch::new("retention-manifest-link");
    let root = parent.join("logs");
    fs::create_dir(&root).expect("test operation");
    let secret = parent.join("secret.txt");
    fs::write(&secret, b"SECRET-BYTES").expect("test operation");
    let session = finished(&root, "001");
    std::os::unix::fs::symlink(secret, session.join("link.seg")).expect("test operation");
    fs::write(
        session.join("segments.manifest"),
        "human 1 link.seg\nhash world 1 link.seg\n",
    )
    .expect("test operation");
    let human = ordered_human(&session);
    assert!(
        human
            .as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::InvalidData),
        "{human:?}"
    );
    let hash = ordered_hash(&session, "world");
    assert!(
        hash.as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::InvalidData),
        "{hash:?}"
    );
}
