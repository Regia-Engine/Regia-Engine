// SPDX-License-Identifier: MPL-2.0
//! Asynchronous source/storage seams and error-code coverage for `regia_web_game`
//! (spec 141 §§ 5, 8, 10; plan W01 core proof; ADR-11334).
//!
//! Exercises [`MemorySource`] and [`MemoryStorage`] through the cooperative [`TaskQueue`] (including
//! failure injection, quota preservation, offline/unavailable recovery and cancellation), validates
//! [`SaveSlot`] boundaries, and verifies every error code in [`regia_web_game::ERROR_CODES`] is
//! lowercase ASCII/digits/`_`, matches every error variant, and is documented in
//! `book/agents/web-games.md`.

use std::collections::BTreeSet;
use std::path::Path;

use regia_web_game::ERROR_CODES;
use regia_web_game::seams::{
    ByteSource, MemorySource, MemoryStorage, SaveSlot, SaveStorage, SourceError, SourceRequest, StorageError,
};
use regia_web_game::tasks::{CancelToken, TaskQueue};

/// Runs one seam future to completion on a cooperative [`TaskQueue`] without blocking.
fn run_on_queue<T: 'static>(future: regia_web_game::seams::LocalFuture<T>) -> T {
    let mut queue = TaskQueue::<Option<T>>::default();
    let spawned = queue.spawn(CancelToken::new(), future, |slot, value| {
        *slot = Some(value);
    });
    assert!(spawned.is_ok(), "spawn failed: {spawned:?}");
    let mut out = None;
    let report = queue.turn(&mut out, 4);
    assert_eq!((report.polled, report.installed, report.pending), (1, 1, 0));
    match out {
        Some(value) => value,
        None => panic!("seam future completed without installing a value"),
    }
}

#[test]
fn memory_source_enforces_paths_limits_offline_and_cancellation() {
    let source = MemorySource::new();
    source.insert("packs/startup.pack", b"hello-web".to_vec());

    // Exact byte-limit boundary succeeds; one byte smaller fails with TooLarge.
    let exact = run_on_queue(source.fetch(SourceRequest {
        path: "packs/startup.pack".to_owned(),
        max_bytes: 9,
    }));
    assert_eq!(exact, Ok(b"hello-web".to_vec()));

    let too_large = run_on_queue(source.fetch(SourceRequest {
        path: "packs/startup.pack".to_owned(),
        max_bytes: 8,
    }));
    assert_eq!(
        too_large,
        Err(SourceError::TooLarge {
            path: "packs/startup.pack".to_owned(),
            max_bytes: 8,
        })
    );

    let missing = run_on_queue(source.fetch(SourceRequest {
        path: "packs/missing.pack".to_owned(),
        max_bytes: 1024,
    }));
    assert_eq!(
        missing,
        Err(SourceError::NotFound("packs/missing.pack".to_owned()))
    );

    let denied = run_on_queue(source.fetch(SourceRequest {
        path: "../secret.pack".to_owned(),
        max_bytes: 1024,
    }));
    assert_eq!(denied, Err(SourceError::Denied("../secret.pack".to_owned())));

    // Offline switch fails fetches cleanly and recovers when turned back off.
    source.set_offline(true);
    let offline = run_on_queue(source.fetch(SourceRequest {
        path: "packs/startup.pack".to_owned(),
        max_bytes: 1024,
    }));
    assert_eq!(
        offline,
        Err(SourceError::Offline("packs/startup.pack".to_owned()))
    );

    source.set_offline(false);
    let recovered = run_on_queue(source.fetch(SourceRequest {
        path: "packs/startup.pack".to_owned(),
        max_bytes: 1024,
    }));
    assert_eq!(recovered, Ok(b"hello-web".to_vec()));

    // Cancellation on TaskQueue prevents installation of a fetched payload.
    let mut queue = TaskQueue::<Vec<Vec<u8>>>::default();
    let cancel = CancelToken::new();
    let spawned = queue.spawn(
        cancel.clone(),
        source.fetch(SourceRequest {
            path: "packs/startup.pack".to_owned(),
            max_bytes: 1024,
        }),
        |installed, res| {
            if let Ok(bytes) = res {
                installed.push(bytes);
            }
        },
    );
    assert!(spawned.is_ok());
    cancel.cancel();
    let mut installed = Vec::new();
    let report = queue.turn(&mut installed, 4);
    assert_eq!((report.polled, report.installed, report.cancelled), (0, 0, 1));
    assert!(installed.is_empty());
}

#[test]
fn memory_storage_preserves_prior_save_on_quota_and_handles_unavailable() {
    let storage = MemoryStorage::new();
    let Ok(slot_a) = SaveSlot::new("slot_a") else {
        panic!("valid slot_a rejected");
    };
    let Ok(slot_b) = SaveSlot::new("slot_b") else {
        panic!("valid slot_b rejected");
    };

    assert_eq!(run_on_queue(storage.read(&slot_a)), Ok(None));

    storage.set_quota(Some(10));
    assert_eq!(run_on_queue(storage.write(&slot_a, b"v1-save".to_vec())), Ok(()));
    assert_eq!(run_on_queue(storage.read(&slot_a)), Ok(Some(b"v1-save".to_vec())));

    // Overwriting the same slot within quota succeeds (its old bytes are replaced, not double-counted).
    assert_eq!(
        run_on_queue(storage.write(&slot_a, b"v2-save-ok".to_vec())),
        Ok(())
    );
    assert_eq!(
        run_on_queue(storage.read(&slot_a)),
        Ok(Some(b"v2-save-ok".to_vec()))
    );

    // Overwriting beyond quota fails and keeps the previously committed save intact.
    assert_eq!(
        run_on_queue(storage.write(&slot_a, b"too-big-for-quota".to_vec())),
        Err(StorageError::Quota)
    );
    assert_eq!(
        run_on_queue(storage.read(&slot_a)),
        Ok(Some(b"v2-save-ok".to_vec()))
    );

    // Writing a second slot that pushes the combined total past quota also fails cleanly.
    assert_eq!(
        run_on_queue(storage.write(&slot_b, b"x".to_vec())),
        Err(StorageError::Quota)
    );
    assert_eq!(run_on_queue(storage.read(&slot_b)), Ok(None));

    // Unavailable mode refuses both reads and writes without corrupting stored bytes.
    storage.set_unavailable(true);
    assert_eq!(
        run_on_queue(storage.read(&slot_a)),
        Err(StorageError::Unavailable)
    );
    assert_eq!(
        run_on_queue(storage.write(&slot_a, b"new".to_vec())),
        Err(StorageError::Unavailable)
    );
    storage.set_unavailable(false);
    assert_eq!(
        run_on_queue(storage.read(&slot_a)),
        Ok(Some(b"v2-save-ok".to_vec()))
    );
}

#[test]
fn save_slot_enforces_length_bounds() {
    let min_ok = "a";
    let max_ok = "a".repeat(64);
    let too_long = "a".repeat(65);
    assert_eq!(
        SaveSlot::new(min_ok).map(|s| s.as_str().to_owned()),
        Ok(min_ok.to_owned())
    );
    assert_eq!(SaveSlot::new(&max_ok).map(|s| s.as_str().to_owned()), Ok(max_ok));
    assert_eq!(SaveSlot::new(&too_long), Err(StorageError::InvalidSlot(too_long)));
}

#[test]
fn error_codes_are_well_formed_complete_and_documented() {
    let mut seen = BTreeSet::new();
    for &code in ERROR_CODES {
        assert!(!code.is_empty());
        assert!(code.starts_with("web_"), "unexpected prefix: {code}");
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "invalid agent error code characters: {code}"
        );
        assert!(seen.insert(code), "duplicate error code: {code}");
    }

    // Every error variant code must appear in ERROR_CODES.
    let source_codes = [
        SourceError::NotFound(String::new()).code(),
        SourceError::TooLarge {
            path: String::new(),
            max_bytes: 0,
        }
        .code(),
        SourceError::Integrity(String::new()).code(),
        SourceError::Offline(String::new()).code(),
        SourceError::Denied(String::new()).code(),
    ];
    let storage_codes = [
        StorageError::Quota.code(),
        StorageError::Unavailable.code(),
        StorageError::Corrupt(String::new()).code(),
        StorageError::InvalidSlot(String::new()).code(),
    ];
    let mut covered = BTreeSet::from(["web_unsupported"]);
    for code in source_codes.into_iter().chain(storage_codes) {
        assert!(seen.contains(code), "missing `{code}` in ERROR_CODES");
        covered.insert(code);
    }
    assert_eq!(seen, covered, "ERROR_CODES drifted from error enums");

    // Every code in ERROR_CODES must be documented in book/agents/web-games.md.
    let page_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../book/agents/web-games.md");
    let page = match std::fs::read_to_string(&page_path) {
        Ok(text) => text,
        Err(error) => panic!("read {}: {error}", page_path.display()),
    };
    for &code in ERROR_CODES {
        assert!(
            page.contains(&format!("`{code}`")),
            "`{code}` is missing from book/agents/web-games.md"
        );
    }
}
