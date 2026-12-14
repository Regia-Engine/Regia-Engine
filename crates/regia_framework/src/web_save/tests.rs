// SPDX-License-Identifier: MPL-2.0
//! Browser save protocol tests (spec 141 § 8, plan W06). Every backend future here is ready on
//! first poll, so the tests drive them with a no-op waker: fixed steps, no sleeps, no clocks.

use std::cell::RefCell;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use super::*;

/// Polls a future that must be ready on the first poll (the memory backend never waits).
fn ready<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("memory backend futures must be ready on the first poll"),
    }
}

fn ns() -> WebSaveNamespace {
    WebSaveNamespace::new("regia-test.game").expect("valid game id")
}

fn store(backend: &MemoryWebSaveBackend, tab: &str) -> WebSaveStore<MemoryWebSaveBackend> {
    WebSaveStore::new(backend.clone(), ns(), tab, "build-a", WebSaveLimits::default()).expect("valid tab")
}

fn loaded(store: &WebSaveStore<MemoryWebSaveBackend>, slot: &str) -> Option<(Vec<u8>, LoadedFrom)> {
    ready(store.load(slot)).expect("load").map(|s| (s.bytes, s.from))
}

/// A backend that runs a hook just before each pointer swap: the moment between "blob written"
/// and "pointer committed" that readers and other tabs may observe.
struct HookBackend {
    inner: MemoryWebSaveBackend,
    before_pointer_swap: Box<dyn Fn(&MemoryWebSaveBackend)>,
}

impl WebSaveBackend for HookBackend {
    fn kind(&self) -> WebSaveBackendKind {
        self.inner.kind()
    }
    async fn put_blob(&self, key: &str, bytes: &[u8]) -> Result<(), WebStorageError> {
        self.inner.put_blob(key, bytes).await
    }
    async fn get_blob(&self, key: &str) -> Result<Option<Vec<u8>>, WebStorageError> {
        self.inner.get_blob(key).await
    }
    async fn delete_blob(&self, key: &str) -> Result<bool, WebStorageError> {
        self.inner.delete_blob(key).await
    }
    async fn list_blobs(&self) -> Result<Vec<String>, WebStorageError> {
        self.inner.list_blobs().await
    }
    async fn read_record(&self, key: &str) -> Result<Option<Vec<u8>>, WebStorageError> {
        self.inner.read_record(key).await
    }
    async fn swap_record(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new: Option<&[u8]>,
    ) -> Result<bool, WebStorageError> {
        if key.starts_with("ptr.") {
            (self.before_pointer_swap)(&self.inner);
        }
        self.inner.swap_record(key, expected, new).await
    }
    async fn list_records(&self) -> Result<Vec<String>, WebStorageError> {
        self.inner.list_records().await
    }
}

#[test]
fn web_save_commit_recovers() {
    let backend = MemoryWebSaveBackend::new(WebSaveBackendKind::Opfs);
    let a = store(&backend, "tabA");

    // Two clean commits: the pointer keeps the previous generation.
    assert_eq!(
        ready(a.commit("slot1", b"save-one", 0))
            .expect("commit 1")
            .generation,
        1
    );
    let second = ready(a.commit("slot1", b"save-two", 1)).expect("commit 2");
    assert_eq!(second.generation, 2);
    let save = ready(a.load("slot1")).expect("load").expect("committed");
    assert_eq!(save.bytes, b"save-two");
    assert_eq!(save.from, LoadedFrom::Current);
    assert_eq!(save.previous.as_deref(), Some(&b"save-one"[..]));

    // Readers see the old generation until the pointer swap, then the new one, never a mix.
    let observed = std::rc::Rc::new(RefCell::new(Vec::new()));
    let reader = store(&backend, "reader");
    let seen = std::rc::Rc::clone(&observed);
    let hooked = WebSaveStore::new(
        HookBackend {
            inner: backend.clone(),
            before_pointer_swap: Box::new(move |_| {
                seen.borrow_mut().push(loaded(&reader, "slot1").map(|(b, _)| b));
            }),
        },
        ns(),
        "tabA",
        "build-a",
        WebSaveLimits::default(),
    )
    .expect("valid tab");
    let third = ready(hooked.commit("slot1", b"save-three", 2)).expect("commit 3");
    assert_eq!(observed.borrow().as_slice(), &[Some(b"save-two".to_vec())]);
    assert_eq!(
        loaded(&a, "slot1"),
        Some((b"save-three".to_vec(), LoadedFrom::Current))
    );
    // The generation that fell out of the pointer (save-one) was deleted.
    assert_eq!(third.deleted, 1);
    assert_eq!(
        backend.state().blobs.len(),
        2,
        "only current and previous blobs remain"
    );

    // Every injected failure keeps the last committed generation and leaves no stray blob.
    let failures: [(WebStorageFault, &str); 5] = [
        (
            WebStorageFault::FailPut(WebStorageError::Interrupted("tab closed".into())),
            "web_storage_interrupted",
        ),
        (WebStorageFault::TornPut, "web_storage_interrupted"),
        (WebStorageFault::SilentCorruptPut, "web_save_write_unverified"),
        (
            WebStorageFault::FailPut(WebStorageError::Quota),
            "web_storage_quota",
        ),
        (
            WebStorageFault::FailSwap(WebStorageError::Interrupted("transaction aborted".into())),
            "web_storage_interrupted",
        ),
    ];
    for (i, (fault, code)) in failures.into_iter().enumerate() {
        backend.state().faults.push_back(fault.clone());
        let err = ready(a.commit("slot1", b"never-committed", 10 + i as u64))
            .expect_err("fault must fail the commit");
        assert_eq!(err.code(), code, "{fault:?}");
        assert_eq!(
            loaded(&a, "slot1"),
            Some((b"save-three".to_vec(), LoadedFrom::Current)),
            "{fault:?} must keep the committed save"
        );
        assert_eq!(backend.state().blobs.len(), 2, "{fault:?} left a blob");
        assert!(backend.state().faults.is_empty());
    }

    // A real quota (not an injected fault) is refused the same way.
    backend.state().quota_bytes = Some(24);
    let err = ready(a.commit("slot1", b"a save larger than the remaining quota", 20)).expect_err("quota");
    assert_eq!(err, WebSaveError::Storage(WebStorageError::Quota));
    assert_eq!(
        loaded(&a, "slot1"),
        Some((b"save-three".to_vec(), LoadedFrom::Current))
    );
    backend.state().quota_bytes = None;

    // Another tab committing between our blob write and our pointer swap: the swap refuses,
    // our blob is removed, the other tab's save stands.
    let other =
        WebSaveStore::new(backend.clone(), ns(), "tabB", "build-a", WebSaveLimits::default()).expect("tab");
    let racer = WebSaveStore::new(
        HookBackend {
            inner: backend.clone(),
            before_pointer_swap: Box::new(move |inner| {
                // The other tab's commit lands first (its lease check is skipped: a frozen tab
                // may have lost the lease without knowing).
                let raw = ready(inner.read_record("ptr.slot1"))
                    .expect("read")
                    .expect("pointer");
                let mut p = GenerationPointer::decode(&raw).expect("pointer decodes");
                p.generation += 1;
                p.writer = "tabB".into();
                let bytes = p.encode().expect("encode");
                assert!(ready(inner.swap_record("ptr.slot1", Some(&raw), Some(&bytes))).expect("swap"));
            }),
        },
        ns(),
        "tabA",
        "build-a",
        WebSaveLimits::default(),
    )
    .expect("valid tab");
    let err = ready(racer.commit("slot1", b"lost-race", 30)).expect_err("stale pointer must not commit");
    assert_eq!(err.code(), "web_save_conflict");
    assert!(
        backend
            .state()
            .blobs
            .keys()
            .all(|k| !k.contains(&format!("{:020}", 4)))
    );
    assert!(loaded(&other, "slot1").is_some());

    // Damage after commit: the current blob fails its hash, the previous generation loads.
    let current_key = {
        let raw = ready(backend.read_record("ptr.slot1"))
            .expect("read")
            .expect("pointer");
        GenerationPointer::decode(&raw)
            .expect("decode")
            .current
            .expect("current")
            .key
    };
    if let Some(bytes) = backend.state().blobs.get_mut(&current_key) {
        bytes[0] ^= 0xFF;
    }
    assert_eq!(
        loaded(&a, "slot1"),
        Some((b"save-two".to_vec(), LoadedFrom::Previous))
    );
    // Committing after a fallback load must keep the intact fallback generation as `previous`
    // and delete the damaged current blob instead of rotating the damaged blob into `previous`.
    let after_fallback = ready(a.commit("slot1", b"save-four", 40)).expect("commit after fallback");
    assert_eq!(after_fallback.deleted, 1);
    let reloaded = ready(a.load("slot1")).expect("load").expect("committed");
    assert_eq!(reloaded.bytes, b"save-four");
    assert_eq!(reloaded.from, LoadedFrom::Current);
    assert_eq!(
        reloaded.previous.as_deref(),
        Some(&b"save-two"[..]),
        "intact fallback generation must remain previous after the next commit"
    );
    assert!(
        !backend.state().blobs.contains_key(&current_key),
        "damaged current blob must be deleted"
    );
    assert_eq!(
        backend.state().blobs.len(),
        2,
        "only new current and intact previous blobs remain"
    );
    // Losing the new current blob still falls back to the intact previous generation.
    if let Some(bytes) = backend.state().blobs.get_mut(&after_fallback.key) {
        bytes[0] ^= 0xFF;
    }
    assert_eq!(
        loaded(&a, "slot1"),
        Some((b"save-two".to_vec(), LoadedFrom::Previous))
    );
    // Both copies damaged: a readable error, never wrong bytes.
    for bytes in backend.state().blobs.values_mut() {
        bytes[0] ^= 0x5A;
    }
    let err = ready(a.load("slot1")).expect_err("both damaged");
    assert_eq!(err.code(), "web_save_corrupt");
    // A damaged pointer record is refused too.
    backend
        .state()
        .records
        .insert("ptr.slot2".into(), b"RWSP\x01\x00garbage".to_vec());
    assert_eq!(
        ready(a.load("slot2")).expect_err("damaged pointer").code(),
        "web_save_corrupt"
    );

    // A delete leaves a tombstone: the slot is gone and its old generation numbers stay used.
    let fresh = MemoryWebSaveBackend::new(WebSaveBackendKind::Opfs);
    let s = store(&fresh, "tabA");
    ready(s.commit("keep", b"k1", 0)).expect("commit");
    ready(s.commit("gone", b"g1", 0)).expect("commit");
    assert!(ready(s.delete("gone", 1)).expect("delete"));
    assert!(!ready(s.delete("gone", 1)).expect("second delete is a no-op"));
    assert_eq!(ready(s.load("gone")).expect("load"), None);
    assert_eq!(ready(s.list_slots()).expect("list"), vec!["keep".to_owned()]);
    assert_eq!(ready(s.commit("gone", b"g2", 2)).expect("recommit").generation, 3);

    // Session and disk agree on `read_previous` after a fallback load followed by a commit.
    let mirror_backend = MemoryWebSaveBackend::new(WebSaveBackendKind::Opfs);
    let seed = store(&mirror_backend, "tabA");
    ready(seed.commit("slot1", b"intact-v1", 0)).expect("v1");
    let v2 = ready(seed.commit("slot1", b"v2-damaged", 1)).expect("v2");
    if let Some(bytes) = mirror_backend.state().blobs.get_mut(&v2.key) {
        bytes[0] ^= 0xFF;
    }
    let (driver_live, storage_live) = WebSaveDriver::new(store(&mirror_backend, "tabA"));
    ready(driver_live.start());
    assert_eq!(
        storage_live.read("slot1").expect("read"),
        Some(b"intact-v1".to_vec())
    );
    storage_live.write("slot1", b"v3-after-fallback").expect("write");
    assert_eq!(ready(driver_live.pump(|| 2)), 1);
    assert_eq!(
        storage_live.read_previous("slot1").expect("live previous"),
        Some(b"intact-v1".to_vec())
    );
    let (driver_reloaded, storage_reloaded) = WebSaveDriver::new(store(&mirror_backend, "tabB"));
    ready(driver_reloaded.start());
    assert_eq!(
        storage_reloaded.read("slot1").expect("reloaded current"),
        Some(b"v3-after-fallback".to_vec())
    );
    assert_eq!(
        storage_reloaded
            .read_previous("slot1")
            .expect("reloaded previous"),
        Some(b"intact-v1".to_vec()),
        "reloaded previous generation must match the live session"
    );
}

#[test]
fn web_save_orphan_cleanup_is_bounded() {
    let backend = MemoryWebSaveBackend::new(WebSaveBackendKind::Opfs);
    let a = store(&backend, "tabA");
    for (g, bytes) in [&b"one"[..], b"two", b"three"].into_iter().enumerate() {
        assert_eq!(
            ready(a.commit("slot1", bytes, g as u64))
                .expect("commit")
                .generation,
            g as u64 + 1
        );
    }
    {
        let mut state = backend.state();
        // 40 blobs that can never become current: generation not above the pointer's (3).
        for i in 0..40 {
            state
                .blobs
                .insert(blob_key("slot1", 1 + i % 3, &format!("ghost{i}")), b"x".to_vec());
        }
        // Kept: newer than the pointer (a commit in flight in another tab), a slot without a
        // pointer, and a name this version does not know.
        state
            .blobs
            .insert(blob_key("slot1", 4, "tabB"), b"in-flight".to_vec());
        state
            .blobs
            .insert(blob_key("nopointer", 1, "tabB"), b"first".to_vec());
        state.blobs.insert("future-format.bin".into(), b"?".to_vec());
    }
    let limits = a.limits();
    let mut total = 0;
    let mut passes = Vec::new();
    loop {
        let report = ready(a.collect_orphans()).expect("collect");
        assert!(report.deleted <= limits.orphan_batch, "a pass is bounded");
        assert_eq!(report.kept, 3);
        total += report.deleted;
        passes.push(report);
        if report.remaining == 0 {
            break;
        }
        assert!(passes.len() < 10, "collection must converge");
    }
    assert_eq!(total, 40);
    assert_eq!(
        passes.iter().map(|r| r.deleted).collect::<Vec<_>>(),
        vec![16, 16, 8]
    );
    assert_eq!(
        ready(a.collect_orphans()).expect("collect"),
        OrphanReport {
            deleted: 0,
            remaining: 0,
            kept: 3
        }
    );
    assert_eq!(
        loaded(&a, "slot1"),
        Some((b"three".to_vec(), LoadedFrom::Current))
    );
    // A later commit moves the pointer past the in-flight blob, which then becomes collectable.
    ready(a.commit("slot1", b"four", 5)).expect("commit");
    let report = ready(a.collect_orphans()).expect("collect");
    assert_eq!((report.deleted, report.kept), (1, 2));
}

#[test]
fn web_save_idb_fallback() {
    // Backend choice: OPFS needs IndexedDB for the pointer transaction.
    let caps = |opfs, indexed_db| WebStorageCaps { opfs, indexed_db };
    assert_eq!(select_backend(caps(true, true)), WebSaveBackendKind::Opfs);
    assert_eq!(select_backend(caps(false, true)), WebSaveBackendKind::IndexedDb);
    assert_eq!(select_backend(caps(true, false)), WebSaveBackendKind::Memory);
    assert_eq!(select_backend(caps(false, false)), WebSaveBackendKind::Memory);

    // Stable ids: the namespace has no build hash, and a new build loads the old build's save.
    let n = ns();
    assert_eq!(n.database_name(), "regia-save-v1.regia-test.game");
    assert_eq!(n.opfs_directory(), n.database_name());
    for bad in ["", "Upper", "a/b", "a b", &"x".repeat(MAX_GAME_ID_LEN + 1)] {
        assert_eq!(
            WebSaveNamespace::new(bad).expect_err(bad).code(),
            "web_save_invalid_id"
        );
    }
    let idb = MemoryWebSaveBackend::new(WebSaveBackendKind::IndexedDb);
    let old_build =
        WebSaveStore::new(idb.clone(), ns(), "tabA", "build-a", WebSaveLimits::default()).expect("tab");
    ready(old_build.commit("slot1", b"from-build-a", 0)).expect("commit");
    let new_build =
        WebSaveStore::new(idb.clone(), ns(), "tabA", "build-b", WebSaveLimits::default()).expect("tab");
    assert_eq!(
        loaded(&new_build, "slot1"),
        Some((b"from-build-a".to_vec(), LoadedFrom::Current))
    );
    ready(new_build.commit("slot1", b"from-build-b", 1)).expect("commit");
    let raw = ready(idb.read_record("ptr.slot1"))
        .expect("read")
        .expect("pointer");
    let pointer = GenerationPointer::decode(&raw).expect("decode");
    assert_eq!((pointer.generation, pointer.build_id.as_str()), (2, "build-b"));

    // The save-flow adapter over IndexedDB: honest pending/committed state.
    let backend = MemoryWebSaveBackend::new(WebSaveBackendKind::IndexedDb);
    let tab_a =
        WebSaveStore::new(backend.clone(), ns(), "tabA", "build-a", WebSaveLimits::default()).expect("tab");
    let (driver_a, storage_a) = WebSaveDriver::new(tab_a);
    assert_eq!(storage_a.status().availability, WebSaveAvailability::Loading);
    assert_eq!(ready(driver_a.start()).availability, WebSaveAvailability::Durable);
    assert_eq!(storage_a.kind(), "browser_indexeddb");
    storage_a.write("slot1", b"a-1").expect("accepted");
    let status = storage_a.status();
    assert_eq!(status.slots.get("slot1"), Some(&SlotDurability::Pending));
    assert!(!status.all_committed(), "a queued save is not reported as saved");
    // Two writes before a pump: only the latest bytes are committed.
    storage_a.write("slot1", b"a-2").expect("accepted");
    assert_eq!(storage_a.status().pending, 1);
    assert_eq!(ready(driver_a.pump(|| 0)), 1);
    assert_eq!(
        storage_a.status().slots.get("slot1"),
        Some(&SlotDurability::Committed { generation: 1 })
    );
    assert!(storage_a.status().all_committed());
    assert_eq!(storage_a.read("slot1").expect("read"), Some(b"a-2".to_vec()));

    // A second tab of the same game: it starts, sees tab A's save, but cannot commit while
    // tab A's writer lease is live. Its bytes stay in memory and the slot says unsaved.
    let tab_b =
        WebSaveStore::new(backend.clone(), ns(), "tabB", "build-a", WebSaveLimits::default()).expect("tab");
    let (driver_b, storage_b) = WebSaveDriver::new(tab_b);
    ready(driver_b.start());
    assert_eq!(storage_b.read("slot1").expect("read"), Some(b"a-2".to_vec()));
    storage_b.write("slot1", b"b-1").expect("accepted");
    ready(driver_b.pump(|| 1_000));
    assert_eq!(
        storage_b.status().slots.get("slot1"),
        Some(&SlotDurability::Unsaved {
            code: "web_save_writer_busy".into()
        })
    );
    assert_eq!(
        storage_b.read("slot1").expect("read"),
        Some(b"b-1".to_vec()),
        "play continues in memory"
    );
    assert_eq!(
        loaded(driver_a.store(), "slot1"),
        Some((b"a-2".to_vec(), LoadedFrom::Current))
    );
    // Tab A gives the lease up (pagehide): tab B commits on its next save.
    assert!(ready(driver_a.store().release_lease()).expect("release"));
    storage_b.write("slot1", b"b-2").expect("accepted");
    ready(driver_b.pump(|| 1_001));
    assert_eq!(
        storage_b.status().slots.get("slot1"),
        Some(&SlotDurability::Committed { generation: 2 })
    );
    assert_eq!(
        storage_b.read_previous("slot1").expect("previous"),
        Some(b"a-2".to_vec())
    );
    // Tab A now waits for tab B's lease to expire (a frozen tab B cannot renew it).
    storage_a.write("slot1", b"a-3").expect("accepted");
    ready(driver_a.pump(|| 2_000));
    assert!(matches!(
        storage_a.status().slots.get("slot1"),
        Some(SlotDurability::Unsaved { .. })
    ));
    storage_a.write("slot1", b"a-3").expect("accepted");
    ready(driver_a.pump(|| 1_001 + WebSaveLimits::default().lease_ms + 1));
    assert_eq!(
        storage_a.status().slots.get("slot1"),
        Some(&SlotDurability::Committed { generation: 3 })
    );

    // Quota while saving: the commit fails, the committed save is kept, the slot says unsaved.
    backend.state().quota_bytes = Some(8);
    storage_a
        .write("slot1", b"too big for the quota")
        .expect("accepted");
    ready(driver_a.pump(|| 40_000));
    assert_eq!(
        storage_a.status().slots.get("slot1"),
        Some(&SlotDurability::Unsaved {
            code: "web_storage_quota".into()
        })
    );
    assert_eq!(
        loaded(driver_a.store(), "slot1"),
        Some((b"a-3".to_vec(), LoadedFrom::Current))
    );
    assert!(storage_a.status().failures >= 2);
    backend.state().quota_bytes = None;

    // All storage denied (private mode, blocked storage): start-up reports unsaved, the game
    // keeps playing in memory, and a save is refused as unsaved rather than claimed.
    let denied = MemoryWebSaveBackend::new(WebSaveBackendKind::IndexedDb);
    denied.state().denied = true;
    let tab = WebSaveStore::new(denied, ns(), "tabC", "build-a", WebSaveLimits::default()).expect("tab");
    let (driver, storage) = WebSaveDriver::new(tab);
    let status = ready(driver.start());
    assert_eq!(
        status.availability,
        WebSaveAvailability::Unsaved {
            code: "web_storage_unavailable".into()
        }
    );
    assert_eq!(storage.kind(), "browser_memory");
    let err = storage
        .write("slot1", b"memory-only")
        .expect_err("unsaved write is refused");
    assert!(err.to_string().contains("web_save_unsaved"), "{err}");
    assert_eq!(
        storage.read("slot1").expect("read"),
        Some(b"memory-only".to_vec())
    );
    assert_eq!(
        storage.status().slots.get("slot1"),
        Some(&SlotDurability::Unsaved {
            code: "web_storage_unavailable".into()
        })
    );
    assert_eq!(
        ready(driver.pump(|| 0)),
        0,
        "nothing is queued against denied storage"
    );
    let fallback = WebSaveStorage::unsaved("web_storage_unavailable");
    assert!(fallback.write("s", b"x").is_err());
    assert!(!fallback.status().all_committed());

    // Export and import are explicit and bounded.
    assert_eq!(
        storage_a.export_slot("slot1"),
        Some(b"too big for the quota".to_vec())
    );
    assert_eq!(
        storage_a
            .import_slot("slot1", b"not a save")
            .expect_err("junk")
            .code(),
        "web_save_not_a_save"
    );
    let big = vec![0u8; (WebSaveLimits::default().max_save_bytes + 1) as usize];
    assert_eq!(
        storage_a.import_slot("slot1", &big).expect_err("cap").code(),
        "web_save_too_large"
    );
    assert_eq!(
        storage_a.import_slot("../x", b"x").expect_err("id").code(),
        "web_save_invalid_id"
    );
    // An import in unsaved mode must fail honestly (web_save_unsaved), never report Ok(()),
    // while keeping the imported bytes in memory for the current session.
    let mut app = save_app(&storage_a);
    app.world_mut().insert_resource(Level(3));
    crate::save_flow::save_to_store(app.world_mut(), "valid_export").expect("save");
    let valid_save = storage_a.export_slot("valid_export").expect("exported");
    for unsaved in [&storage, &fallback] {
        let err = unsaved
            .import_slot("imported", &valid_save)
            .expect_err("unsaved import must fail");
        assert_eq!(err.code(), "web_save_unsaved", "{err}");
        assert_eq!(
            unsaved.read("imported").expect("read"),
            Some(valid_save.clone()),
            "imported bytes stay in memory"
        );
        assert_eq!(
            unsaved.status().slots.get("imported"),
            Some(&SlotDurability::Unsaved {
                code: "web_storage_unavailable".into()
            })
        );
    }
}

#[test]
fn web_save_blob_names_round_trip() {
    let key = blob_key("Auto_1", 42, "tab7");
    assert_eq!(key, "Auto_1.00000000000000000042.tab7.save");
    assert_eq!(
        parse_blob_key(&key),
        Some(BlobName {
            slot: "Auto_1".into(),
            generation: 42,
            tab: "tab7".into()
        })
    );
    for bad in [
        "x.42.tab.save",
        "x.00000000000000000042.tab.bin",
        "x.00000000000000000042.t-b.save",
        "a.b",
    ] {
        assert_eq!(parse_blob_key(bad), None, "{bad}");
    }
    let pointer = GenerationPointer {
        generation: 9,
        current: Some(BlobRef::of(key, b"bytes")),
        previous: None,
        writer: "tab7".into(),
        build_id: "b".into(),
    };
    let bytes = pointer.encode().expect("encode");
    assert_eq!(&bytes[..6], b"RWSP\x01\x00");
    assert_eq!(GenerationPointer::decode(&bytes), Some(pointer));
    let mut other_version = bytes.clone();
    other_version[4] = 2;
    assert_eq!(GenerationPointer::decode(&other_version), None);
    assert!(!is_valid_tab_id("tab-1") && is_valid_tab_id("Tab1") && !is_valid_tab_id(""));
}

#[test]
fn web_save_write_during_commit_is_kept() {
    // A save made while an earlier commit of the same slot awaits the browser (the page thread
    // runs game frames between storage callbacks) must be committed after it, not dropped.
    let backend = MemoryWebSaveBackend::new(WebSaveBackendKind::IndexedDb);
    let storage = WebSaveStorage::with_status(
        WebSaveBackendKind::IndexedDb,
        WebSaveAvailability::Loading,
        WebSaveLimits::default().max_save_bytes,
    );
    let during = storage.clone();
    let fired = std::rc::Rc::new(std::cell::Cell::new(false));
    let once = std::rc::Rc::clone(&fired);
    let hooked = WebSaveStore::new(
        HookBackend {
            inner: backend.clone(),
            before_pointer_swap: Box::new(move |_| {
                if !once.replace(true) {
                    during.write("slot1", b"newer").expect("accepted");
                }
            }),
        },
        ns(),
        "tabA",
        "build-a",
        WebSaveLimits::default(),
    )
    .expect("valid tab");
    let driver = WebSaveDriver::attach(hooked, storage.clone());
    ready(driver.start());
    storage.write("slot1", b"older").expect("accepted");
    assert_eq!(
        ready(driver.pump(|| 0)),
        2,
        "the write made mid-commit runs as its own job"
    );
    assert!(fired.get());
    assert!(!driver.has_queued());
    assert_eq!(
        storage.status().slots.get("slot1"),
        Some(&SlotDurability::Committed { generation: 2 })
    );
    let reader = store(&backend, "reader");
    assert_eq!(
        loaded(&reader, "slot1"),
        Some((b"newer".to_vec(), LoadedFrom::Current))
    );
    assert_eq!(
        storage.read_previous("slot1").expect("previous"),
        Some(b"older".to_vec())
    );
}

#[test]
fn web_save_pump_renews_lease_per_job() {
    // A slow first commit (> lease_ms) followed by a queued second commit must sample a fresh
    // timestamp for the second job so the writer lease is renewed in the future, not in the past.
    let backend = MemoryWebSaveBackend::new(WebSaveBackendKind::Opfs);
    let limits = WebSaveLimits::default();
    let clock = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let storage = WebSaveStorage::with_status(
        WebSaveBackendKind::Opfs,
        WebSaveAvailability::Loading,
        limits.max_save_bytes,
    );
    let during_storage = storage.clone();
    let during_clock = std::rc::Rc::clone(&clock);
    let advanced = std::rc::Rc::new(std::cell::Cell::new(false));
    let once = std::rc::Rc::clone(&advanced);
    let lease_ms = limits.lease_ms;
    let hooked = WebSaveStore::new(
        HookBackend {
            inner: backend.clone(),
            before_pointer_swap: Box::new(move |_| {
                if !once.replace(true) {
                    during_clock.set(lease_ms + 5_000);
                    during_storage.write("slot2", b"second").expect("accepted");
                }
            }),
        },
        ns(),
        "tabA",
        "build-a",
        limits,
    )
    .expect("valid tab");
    let driver = WebSaveDriver::attach(hooked, storage.clone());
    ready(driver.start());
    storage.write("slot1", b"first").expect("accepted");
    assert_eq!(ready(driver.pump(|| clock.get())), 2);
    assert!(advanced.get());
    assert_eq!(clock.get(), lease_ms + 5_000);
    // Tab A just finished slot2 at `clock.get()`, so its lease must still be live against tab B.
    let tab_b = store(&backend, "tabB");
    let err = ready(tab_b.commit("slot2", b"intruder", clock.get()))
        .expect_err("tab A's lease renewed by slot2 must still block tab B");
    assert_eq!(err.code(), "web_save_writer_busy", "{err}");
}

use level::Level;
use regia_app::prelude::{App, MinimalPlugins};

/// The derives need the whole prelude in scope (they name `bevy_ecs`/`bevy_reflect` paths), so the
/// saved resource lives in its own module, away from `super::*`.
mod level {
    use regia_app::prelude::*;

    /// A saved resource for the save-flow round trip.
    #[derive(Resource, Reflect, Default, Clone, Debug, PartialEq)]
    #[reflect(Resource, Default)]
    pub(super) struct Level(pub(super) u32);

    impl crate::save_game::SaveableResource for Level {}
}

fn save_app(storage: &WebSaveStorage) -> App {
    use crate::save_game::RegisterSaveableExt;
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        crate::save_game::SavePlugin::default(),
        crate::save_flow::SaveFlowPlugin,
    ))
    .register_saveable_resource::<Level>()
    .insert_resource(crate::save_flow::SaveStore::new(storage.clone()));
    app
}

#[test]
fn web_save_flow_round_trip() {
    use crate::save_flow::{list_store, load_from_store, save_to_store};
    let backend = MemoryWebSaveBackend::new(WebSaveBackendKind::Opfs);
    let (driver, storage) = WebSaveDriver::new(store(&backend, "tabA"));
    ready(driver.start());
    let mut app = save_app(&storage);
    app.world_mut().insert_resource(Level(7));
    let result = save_to_store(app.world_mut(), "slot1").expect("save accepted");
    assert_eq!(
        storage.status().slots.get("slot1"),
        Some(&SlotDurability::Pending)
    );
    ready(driver.pump(|| 0));
    assert_eq!(
        storage.status().slots.get("slot1"),
        Some(&SlotDurability::Committed { generation: 1 })
    );
    // The committed blob is exactly the SaveGame container the file storage would write.
    let exported = storage.export_slot("slot1").expect("exported");
    assert_eq!(exported.len(), result.bytes_written);
    assert_eq!(&exported[..4], crate::save_game::SAVE_MAGIC);
    assert!(header_from_bytes(&exported).is_some());
    storage
        .import_slot("copy", &exported)
        .expect("an exported save imports");
    ready(driver.pump(|| 1));
    assert_eq!(list_store(app.world()).expect("list").len(), 2);

    // A reloaded page of a newer build, in another tab, loads the save.
    let reloaded =
        WebSaveStore::new(backend.clone(), ns(), "tabB", "build-b", WebSaveLimits::default()).expect("tab");
    let (driver_b, storage_b) = WebSaveDriver::new(reloaded);
    ready(driver_b.start());
    let mut app_b = save_app(&storage_b);
    app_b.world_mut().insert_resource(Level(0));
    load_from_store(app_b.world_mut(), "slot1").expect("load");
    assert_eq!(app_b.world().resource::<Level>(), &Level(7));
    assert_eq!(
        storage_b.list().expect("list"),
        vec!["copy".to_owned(), "slot1".to_owned()]
    );
    assert_eq!(storage_b.kind(), "browser_opfs");
}
