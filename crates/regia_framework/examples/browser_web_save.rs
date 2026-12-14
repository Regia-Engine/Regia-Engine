// SPDX-License-Identifier: MPL-2.0
//! Browser save fixture (spec 141 § 8, ADR-11335): runs the save commit protocol against the
//! page's real OPFS and IndexedDB (or IndexedDB alone) and reports one result string. Driven by
//! `tests/browser_web_save.rs` in headless Chrome; no GPU, no golden.

#[cfg(target_arch = "wasm32")]
mod probe {
    use regia_framework::web_save::browser::{BrowserSaveBackend, random_tab_id};
    use regia_framework::web_save::{
        LoadedFrom, WebSaveBackend, WebSaveBackendKind, WebSaveError, WebSaveLimits, WebSaveNamespace,
        WebSaveStore, blob_key,
    };
    use wasm_bindgen::prelude::*;

    fn fail(step: &str, detail: impl std::fmt::Debug) -> JsValue {
        JsValue::from_str(&format!("{step}: {detail:?}"))
    }

    async fn open(
        ns: &WebSaveNamespace,
        idb: bool,
        tab: &str,
    ) -> Result<WebSaveStore<BrowserSaveBackend>, JsValue> {
        let backend = BrowserSaveBackend::open(ns, idb)
            .await
            .map_err(|e| fail("open", e))?;
        WebSaveStore::new(backend, ns.clone(), tab, "probe-build", WebSaveLimits::default())
            .map_err(|e| fail("store", e))
    }

    /// Runs the probe; `idb` forces the IndexedDB-only backend. Returns `kind:steps`.
    #[wasm_bindgen]
    pub async fn run_web_save_probe(idb: bool) -> Result<String, JsValue> {
        let ns =
            WebSaveNamespace::new(&format!("regia-probe.{}", random_tab_id())).map_err(|e| fail("ns", e))?;
        let a = open(&ns, idb, "taba").await?;
        let kind = a.backend().kind();
        let expected = if idb {
            WebSaveBackendKind::IndexedDb
        } else {
            WebSaveBackendKind::Opfs
        };
        if kind != expected {
            return Err(fail("kind", kind));
        }
        let mut steps = 0u32;

        // Two commits, then a load of the current generation.
        a.commit("slot1", b"one", 0)
            .await
            .map_err(|e| fail("commit1", e))?;
        let second = a
            .commit("slot1", b"two", 1)
            .await
            .map_err(|e| fail("commit2", e))?;
        let save = a
            .load("slot1")
            .await
            .map_err(|e| fail("load", e))?
            .ok_or_else(|| fail("load", "none"))?;
        if save.bytes != b"two" || save.from != LoadedFrom::Current {
            return Err(fail("load", save.from));
        }
        steps += 1;

        // Damage the current blob in real storage: the previous generation loads.
        a.backend()
            .put_blob(&second.key, b"tw0")
            .await
            .map_err(|e| fail("damage", e))?;
        let save = a
            .load("slot1")
            .await
            .map_err(|e| fail("load-prev", e))?
            .ok_or_else(|| fail("load-prev", "none"))?;
        if save.bytes != b"one" || save.from != LoadedFrom::Previous {
            return Err(fail("load-prev", save.from));
        }
        steps += 1;

        // 20 orphan blobs are collected in bounded passes (16 then 4).
        for i in 0..20 {
            a.backend()
                .put_blob(&blob_key("slot1", 1, &format!("ghost{i}")), b"x")
                .await
                .map_err(|e| fail("orphan-put", e))?;
        }
        let first = a.collect_orphans().await.map_err(|e| fail("collect", e))?;
        let rest = a.collect_orphans().await.map_err(|e| fail("collect", e))?;
        if (first.deleted, first.remaining, rest.deleted, rest.remaining) != (16, 4, 4, 0) {
            return Err(fail("collect", (first, rest)));
        }
        steps += 1;

        // A second tab (its own database connection) waits for the writer lease.
        let b = open(&ns, idb, "tabb").await?;
        match b.commit("slot1", b"from-b", 2).await {
            Err(WebSaveError::WriterBusy { holder }) if holder == "taba" => {}
            other => return Err(fail("lease", other)),
        }
        a.release_lease().await.map_err(|e| fail("release", e))?;
        let committed = b
            .commit("slot1", b"from-b", 3)
            .await
            .map_err(|e| fail("commit-b", e))?;
        // Tab A's next commit, based on a pointer it no longer holds, cannot overwrite tab B's:
        // it is refused by the lease, and a stale pointer swap is refused by the transaction.
        if !matches!(
            a.commit("slot1", b"stale", 4).await,
            Err(WebSaveError::WriterBusy { .. })
        ) {
            return Err(fail("stale", "tab A committed over tab B"));
        }
        let stale = a
            .backend()
            .swap_record("ptr.slot1", Some(b"not the pointer"), Some(b"x"))
            .await
            .map_err(|e| fail("swap", e))?;
        if stale {
            return Err(fail("swap", "stale swap applied"));
        }
        steps += 1;

        // A fresh connection (a reloaded page) reads tab B's committed save.
        let c = open(&ns, idb, "tabc").await?;
        let save = c
            .load("slot1")
            .await
            .map_err(|e| fail("reload", e))?
            .ok_or_else(|| fail("reload", "none"))?;
        if save.bytes != b"from-b"
            || save.generation != committed.generation
            || save.previous.as_deref() != Some(&b"one"[..])
        {
            return Err(fail("reload", (save.generation, save.previous)));
        }
        steps += 1;
        Ok(format!("{}:{steps}", kind.storage_kind()))
    }

    /// Page lifecycle probe: the engine's real listeners receive browser-constructed events
    /// (`PageTransitionEvent.persisted` included), the queue keeps their order, and the
    /// coordinator folds 50 back/forward-cache style cycles into one suspend and one resume
    /// each. Removing the listeners stops the queue. Returns `page_lifecycle:<cycles>`.
    #[wasm_bindgen]
    pub fn run_page_lifecycle_probe() -> Result<String, JsValue> {
        use regia_platform::web::{
            install_web_page_listeners, remove_web_page_listeners, take_web_page_events, web_page_hidden,
        };
        use regia_platform::web_lifecycle::{WebLifecycleCommand, WebLifecycleCoordinator, WebPageEvent};

        const CYCLES: u64 = 50;
        let window = web_sys::window().ok_or_else(|| fail("window", "none"))?;
        let document = window.document().ok_or_else(|| fail("document", "none"))?;
        if web_page_hidden() {
            return Err(fail("hidden", "the probe page starts hidden"));
        }
        if !install_web_page_listeners().map_err(|e| fail("install", e))? {
            return Err(fail("install", "listeners were already installed"));
        }
        if install_web_page_listeners().map_err(|e| fail("install-again", e))? {
            return Err(fail("install-again", "listeners installed twice"));
        }
        let fire_document = |name: &str| -> Result<(), JsValue> {
            document.dispatch_event(&web_sys::Event::new(name)?)?;
            Ok(())
        };
        let fire_window = |name: &str| -> Result<(), JsValue> {
            window.dispatch_event(&web_sys::Event::new(name)?)?;
            Ok(())
        };
        let fire_transition = |name: &str, persisted: bool| -> Result<(), JsValue> {
            let init = web_sys::PageTransitionEventInit::new();
            init.set_persisted(persisted);
            let event = web_sys::PageTransitionEvent::new_with_event_init_dict(name, &init)?;
            window.dispatch_event(&event)?;
            Ok(())
        };

        let mut coordinator = WebLifecycleCoordinator::new(false);
        let (mut suspends, mut resumes) = (0u64, 0u64);
        for cycle in 0..CYCLES {
            let persisted = cycle.is_multiple_of(2);
            fire_transition("pagehide", persisted)?;
            fire_document("freeze")?;
            fire_document("freeze")?;
            fire_document("resume")?;
            fire_transition("pageshow", persisted)?;
            // The probe page is visible, so the listener reports the state it reads: Visible.
            fire_document("visibilitychange")?;
            fire_window("blur")?;
            let events = take_web_page_events();
            let expected = [
                WebPageEvent::PageHide { persisted },
                WebPageEvent::Freeze,
                WebPageEvent::Freeze,
                WebPageEvent::Resume,
                WebPageEvent::PageShow {
                    persisted,
                    hidden: false,
                },
                WebPageEvent::Visible,
                WebPageEvent::Blur,
            ];
            if events != expected {
                return Err(fail("events", (cycle, events)));
            }
            for event in events {
                let commands = coordinator.handle(event);
                suspends += commands
                    .iter()
                    .filter(|c| **c == WebLifecycleCommand::StopTicks)
                    .count() as u64;
                resumes += commands
                    .iter()
                    .filter(|c| **c == WebLifecycleCommand::ResumeTicks)
                    .count() as u64;
            }
            if !coordinator.runnable() {
                return Err(fail("runnable", cycle));
            }
        }
        let counters = coordinator.counters();
        if (suspends, resumes) != (CYCLES, CYCLES)
            || (counters.suspends, counters.resumes) != (CYCLES, CYCLES)
            || counters.bfcache_restores != CYCLES / 2
            || counters.device_reuses != CYCLES
            || counters.input_releases != 2 * CYCLES
        {
            return Err(fail("counters", (suspends, resumes, counters)));
        }

        remove_web_page_listeners();
        fire_transition("pagehide", true)?;
        fire_document("freeze")?;
        fire_window("blur")?;
        let after = take_web_page_events();
        if !after.is_empty() {
            return Err(fail("removed", after));
        }
        Ok(format!("page_lifecycle:{CYCLES}"))
    }

    /// Real back/forward-cache probe, first half: installs the engine's page listeners and drops
    /// anything queued so far. The page then navigates away and calls `history.back()`, so the
    /// browser itself fires every lifecycle event that follows.
    #[wasm_bindgen]
    pub fn start_bfcache_probe() -> Result<(), JsValue> {
        use regia_platform::web::{install_web_page_listeners, take_web_page_events, web_page_hidden};

        if web_page_hidden() {
            return Err(fail("hidden", "the probe page starts hidden"));
        }
        install_web_page_listeners().map_err(|e| fail("install", e))?;
        take_web_page_events();
        Ok(())
    }

    /// Second half, run after a `pageshow` with `persisted`: the browser's events must hold a
    /// persisted `pagehide` before a persisted `pageshow` and fold into exactly one suspend, one
    /// resume and one back/forward-cache restore that reuses the device, ending runnable.
    /// Returns `page_bfcache:1:<the events in browser order>`.
    #[wasm_bindgen]
    pub fn finish_bfcache_probe() -> Result<String, JsValue> {
        use regia_platform::web::{remove_web_page_listeners, take_web_page_events};
        use regia_platform::web_lifecycle::{WebLifecycleCoordinator, WebPageEvent};

        let events = take_web_page_events();
        remove_web_page_listeners();
        let hide = events
            .iter()
            .position(|e| *e == WebPageEvent::PageHide { persisted: true });
        let show = events.iter().rposition(|e| {
            *e == WebPageEvent::PageShow {
                persisted: true,
                hidden: false,
            }
        });
        if !matches!((hide, show), (Some(h), Some(s)) if h < s) {
            return Err(fail("events", &events));
        }
        let mut coordinator = WebLifecycleCoordinator::new(false);
        for event in &events {
            coordinator.handle(*event);
        }
        let c = coordinator.counters();
        if !coordinator.runnable()
            || (c.suspends, c.resumes, c.bfcache_restores, c.device_reuses) != (1, 1, 1, 1)
        {
            return Err(fail("counters", (&events, c)));
        }
        let names: Vec<String> = events.iter().map(|e| format!("{e:?}")).collect();
        Ok(format!("page_bfcache:1:{}", names.join(",")))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("browser_web_save is a wasm32 browser fixture; run tests/browser_web_save.rs");
}

#[cfg(target_arch = "wasm32")]
fn main() {}
