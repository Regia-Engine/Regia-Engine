// SPDX-License-Identifier: MPL-2.0
//! The browser [`WebSaveBackend`]: OPFS blobs with IndexedDB records, or IndexedDB for both when
//! the page has no OPFS (spec 141 § 8, ADR-11335). Main-thread APIs only: OPFS files are written
//! through `createWritable()` streams (closed before the pointer commits), never synchronous
//! access handles; IndexedDB readwrite transactions are the only atomic step.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use js_sys::{Promise, Uint8Array};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{IdbDatabase, IdbObjectStore, IdbRequest, IdbTransaction, IdbTransactionMode};

use super::{
    WebSaveBackend, WebSaveBackendKind, WebSaveDriver, WebSaveLimits, WebSaveNamespace, WebSaveStorage,
    WebSaveStore, WebStorageCaps, WebStorageError, select_backend,
};

const BLOBS: &str = "blobs";
const RECORDS: &str = "records";
const DB_VERSION: u32 = 1;

/// Maps a browser exception to a storage error by its `DOMException` name.
fn storage_error(context: &str, error: &JsValue) -> WebStorageError {
    let name = error
        .dyn_ref::<web_sys::DomException>()
        .map(web_sys::DomException::name)
        .unwrap_or_default();
    let message = format!("{context}: {name} {error:?}");
    match name.as_str() {
        "QuotaExceededError" => WebStorageError::Quota,
        "AbortError" | "InvalidStateError" | "TransactionInactiveError" => {
            WebStorageError::Interrupted(message)
        }
        "SecurityError" | "NotAllowedError" | "InvalidAccessError" | "UnknownError" => {
            WebStorageError::Unavailable(message)
        }
        _ => WebStorageError::Backend(message),
    }
}

fn is_not_found(error: &JsValue) -> bool {
    error
        .dyn_ref::<web_sys::DomException>()
        .is_some_and(|e| matches!(e.name().as_str(), "NotFoundError" | "TypeMismatchError"))
}

async fn wait(context: &str, promise: Promise) -> Result<JsValue, WebStorageError> {
    JsFuture::from(promise)
        .await
        .map_err(|e| storage_error(context, &e))
}

/// A promise settled by an IndexedDB request's `success` or `error` event.
fn request_promise(request: &IdbRequest) -> Promise {
    Promise::new(&mut |resolve, reject| {
        let ok = request.clone();
        let failed = request.clone();
        let on_success = Closure::once_into_js(move |_: web_sys::Event| {
            let _ = resolve.call1(&JsValue::NULL, &ok.result().unwrap_or(JsValue::UNDEFINED));
        });
        let on_error = Closure::once_into_js(move |_: web_sys::Event| {
            let error = failed
                .error()
                .ok()
                .flatten()
                .map_or(JsValue::UNDEFINED, JsValue::from);
            let _ = reject.call1(&JsValue::NULL, &error);
        });
        request.set_onsuccess(Some(on_success.unchecked_ref()));
        request.set_onerror(Some(on_error.unchecked_ref()));
    })
}

/// A promise settled when a transaction commits (`complete`) or fails (`abort`, `error`).
fn transaction_promise(tx: &IdbTransaction) -> Promise {
    Promise::new(&mut |resolve, reject| {
        let failed = tx.clone();
        let on_complete = Closure::once_into_js(move |_: web_sys::Event| {
            let _ = resolve.call0(&JsValue::NULL);
        });
        let reject_abort = reject.clone();
        let aborted = tx.clone();
        let on_abort = Closure::once_into_js(move |_: web_sys::Event| {
            let error = aborted.error().map_or(JsValue::UNDEFINED, JsValue::from);
            let _ = reject_abort.call1(&JsValue::NULL, &error);
        });
        let on_error = Closure::once_into_js(move |_: web_sys::Event| {
            let error = failed.error().map_or(JsValue::UNDEFINED, JsValue::from);
            let _ = reject.call1(&JsValue::NULL, &error);
        });
        tx.set_oncomplete(Some(on_complete.unchecked_ref()));
        tx.set_onabort(Some(on_abort.unchecked_ref()));
        tx.set_onerror(Some(on_error.unchecked_ref()));
    })
}

async fn request(context: &str, request: Result<IdbRequest, JsValue>) -> Result<JsValue, WebStorageError> {
    let request = request.map_err(|e| storage_error(context, &e))?;
    wait(context, request_promise(&request)).await
}

fn bytes_of(value: &JsValue) -> Option<Vec<u8>> {
    if value.is_undefined() || value.is_null() {
        return None;
    }
    value.dyn_ref::<Uint8Array>().map(Uint8Array::to_vec)
}

/// Opens (creating on first use) the namespace's database with its two object stores.
async fn open_database(namespace: &WebSaveNamespace) -> Result<IdbDatabase, WebStorageError> {
    let window = web_sys::window().ok_or_else(|| WebStorageError::Unavailable("no browser window".into()))?;
    let factory = window
        .indexed_db()
        .map_err(|e| storage_error("indexedDB", &e))?
        .ok_or_else(|| WebStorageError::Unavailable("indexedDB is not available".into()))?;
    let open = factory
        .open_with_u32(&namespace.database_name(), DB_VERSION)
        .map_err(|e| storage_error("indexedDB.open", &e))?;
    let upgrade_request = open.clone();
    let upgrade = Closure::<dyn FnMut(web_sys::Event)>::new(move |_: web_sys::Event| {
        let Ok(result) = upgrade_request.result() else {
            return;
        };
        let Ok(db) = result.dyn_into::<IdbDatabase>() else {
            return;
        };
        let names = db.object_store_names();
        for store in [BLOBS, RECORDS] {
            if !names.contains(store) {
                // A failure here aborts the version change, and the open request reports it.
                let _ = db.create_object_store(store);
            }
        }
    });
    open.set_onupgradeneeded(Some(upgrade.as_ref().unchecked_ref()));
    let result = wait("indexedDB.open", request_promise(&open)).await;
    open.set_onupgradeneeded(None);
    drop(upgrade);
    result?
        .dyn_into::<IdbDatabase>()
        .map_err(|_| WebStorageError::Backend("indexedDB.open returned no database".into()))
}

/// Opens the namespace's OPFS directory; `None` when the page has no OPFS or refuses it.
async fn open_opfs(namespace: &WebSaveNamespace) -> Option<web_sys::FileSystemDirectoryHandle> {
    let window = web_sys::window()?;
    let storage = window.navigator().storage();
    let root = JsFuture::from(storage.get_directory()).await.ok()?;
    let root = root.dyn_into::<web_sys::FileSystemDirectoryHandle>().ok()?;
    let options = web_sys::FileSystemGetDirectoryOptions::new();
    options.set_create(true);
    let dir = JsFuture::from(root.get_directory_handle_with_options(&namespace.opfs_directory(), &options))
        .await
        .ok()?;
    dir.dyn_into().ok()
}

/// Browser storage for one game's saves.
#[derive(Debug, Clone)]
pub struct BrowserSaveBackend {
    db: IdbDatabase,
    opfs: Option<web_sys::FileSystemDirectoryHandle>,
}

impl BrowserSaveBackend {
    /// Opens the backend for `namespace`: OPFS blobs when available (and not `force_indexed_db`),
    /// IndexedDB otherwise.
    ///
    /// # Errors
    /// [`WebStorageError::Unavailable`] when IndexedDB is absent or denied (private mode,
    /// blocked storage): the game then plays unsaved.
    pub async fn open(namespace: &WebSaveNamespace, force_indexed_db: bool) -> Result<Self, WebStorageError> {
        let db = open_database(namespace).await?;
        let opfs = if force_indexed_db {
            None
        } else {
            open_opfs(namespace).await
        };
        let caps = WebStorageCaps {
            opfs: opfs.is_some(),
            indexed_db: true,
        };
        debug_assert_ne!(select_backend(caps), WebSaveBackendKind::Memory);
        Ok(Self { db, opfs })
    }

    fn store(
        &self,
        name: &str,
        mode: IdbTransactionMode,
    ) -> Result<(IdbTransaction, IdbObjectStore), WebStorageError> {
        let tx = self
            .db
            .transaction_with_str_and_mode(name, mode)
            .map_err(|e| storage_error("transaction", &e))?;
        let store = tx
            .object_store(name)
            .map_err(|e| storage_error("objectStore", &e))?;
        Ok((tx, store))
    }

    async fn idb_put(&self, name: &str, key: &str, bytes: &[u8]) -> Result<(), WebStorageError> {
        let (tx, store) = self.store(name, IdbTransactionMode::Readwrite)?;
        let done = transaction_promise(&tx);
        store
            .put_with_key(&Uint8Array::from(bytes), &JsValue::from_str(key))
            .map_err(|e| storage_error("put", &e))?;
        wait("put commit", done).await.map(drop)
    }

    async fn idb_get(&self, name: &str, key: &str) -> Result<Option<Vec<u8>>, WebStorageError> {
        let (_tx, store) = self.store(name, IdbTransactionMode::Readonly)?;
        Ok(bytes_of(
            &request("get", store.get(&JsValue::from_str(key))).await?,
        ))
    }

    async fn idb_delete(&self, name: &str, key: &str) -> Result<bool, WebStorageError> {
        let (tx, store) = self.store(name, IdbTransactionMode::Readwrite)?;
        let done = transaction_promise(&tx);
        let existed = !request("get", store.get(&JsValue::from_str(key)))
            .await?
            .is_undefined();
        if existed {
            store
                .delete(&JsValue::from_str(key))
                .map_err(|e| storage_error("delete", &e))?;
        }
        wait("delete commit", done).await?;
        Ok(existed)
    }

    async fn idb_keys(&self, name: &str) -> Result<Vec<String>, WebStorageError> {
        let (_tx, store) = self.store(name, IdbTransactionMode::Readonly)?;
        let keys = request("getAllKeys", store.get_all_keys()).await?;
        let keys = keys
            .dyn_into::<js_sys::Array>()
            .map_err(|_| WebStorageError::Backend("getAllKeys returned no array".into()))?;
        Ok(keys.iter().filter_map(|k| k.as_string()).collect())
    }
}

impl WebSaveBackend for BrowserSaveBackend {
    fn kind(&self) -> WebSaveBackendKind {
        if self.opfs.is_some() {
            WebSaveBackendKind::Opfs
        } else {
            WebSaveBackendKind::IndexedDb
        }
    }

    async fn put_blob(&self, key: &str, bytes: &[u8]) -> Result<(), WebStorageError> {
        let Some(dir) = &self.opfs else {
            return self.idb_put(BLOBS, key, bytes).await;
        };
        let options = web_sys::FileSystemGetFileOptions::new();
        options.set_create(true);
        let file = wait("getFileHandle", dir.get_file_handle_with_options(key, &options)).await?;
        let file: web_sys::FileSystemFileHandle = file
            .dyn_into()
            .map_err(|_| WebStorageError::Backend("getFileHandle returned no file".into()))?;
        let stream: web_sys::FileSystemWritableFileStream = wait("createWritable", file.create_writable())
            .await?
            .dyn_into()
            .map_err(|_| WebStorageError::Backend("createWritable returned no stream".into()))?;
        let written = match stream.write_with_u8_array(bytes) {
            Ok(promise) => wait("write", promise).await,
            Err(e) => Err(storage_error("write", &e)),
        };
        if let Err(error) = written {
            // An aborted stream discards its temporary data; the old file content is untouched.
            let _ = JsFuture::from(stream.abort()).await;
            return Err(error);
        }
        // The data is only in the file once the stream closes.
        wait("close", stream.close()).await.map(drop)
    }

    async fn get_blob(&self, key: &str) -> Result<Option<Vec<u8>>, WebStorageError> {
        let Some(dir) = &self.opfs else {
            return self.idb_get(BLOBS, key).await;
        };
        let file = match JsFuture::from(dir.get_file_handle(key)).await {
            Ok(file) => file,
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(storage_error("getFileHandle", &e)),
        };
        let file: web_sys::FileSystemFileHandle = file
            .dyn_into()
            .map_err(|_| WebStorageError::Backend("getFileHandle returned no file".into()))?;
        let blob: web_sys::Blob = wait("getFile", file.get_file())
            .await?
            .dyn_into()
            .map_err(|_| WebStorageError::Backend("getFile returned no file".into()))?;
        let buffer = wait("arrayBuffer", blob.array_buffer()).await?;
        Ok(Some(Uint8Array::new(&buffer).to_vec()))
    }

    async fn delete_blob(&self, key: &str) -> Result<bool, WebStorageError> {
        let Some(dir) = &self.opfs else {
            return self.idb_delete(BLOBS, key).await;
        };
        match JsFuture::from(dir.remove_entry(key)).await {
            Ok(_) => Ok(true),
            Err(e) if is_not_found(&e) => Ok(false),
            Err(e) => Err(storage_error("removeEntry", &e)),
        }
    }

    async fn list_blobs(&self) -> Result<Vec<String>, WebStorageError> {
        let Some(dir) = &self.opfs else {
            return self.idb_keys(BLOBS).await;
        };
        let iterator = dir.keys();
        let mut names = Vec::new();
        loop {
            let next = iterator.next().map_err(|e| storage_error("keys", &e))?;
            let step = wait("keys.next", next).await?;
            let done = js_sys::Reflect::get(&step, &JsValue::from_str("done"))
                .map_err(|e| storage_error("keys.next", &e))?
                .is_truthy();
            if done {
                return Ok(names);
            }
            if let Some(name) = js_sys::Reflect::get(&step, &JsValue::from_str("value"))
                .ok()
                .and_then(|v| v.as_string())
            {
                names.push(name);
            }
        }
    }

    async fn read_record(&self, key: &str) -> Result<Option<Vec<u8>>, WebStorageError> {
        self.idb_get(RECORDS, key).await
    }

    async fn swap_record(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new: Option<&[u8]>,
    ) -> Result<bool, WebStorageError> {
        // Read, compare and write inside one readwrite transaction: IndexedDB serializes
        // overlapping readwrite transactions, so no other tab can interleave.
        let (tx, store) = self.store(RECORDS, IdbTransactionMode::Readwrite)?;
        let done = transaction_promise(&tx);
        let current = bytes_of(&request("get", store.get(&JsValue::from_str(key))).await?);
        let matches = current.as_deref() == expected;
        if matches {
            let issued = match new {
                Some(bytes) => store.put_with_key(&Uint8Array::from(bytes), &JsValue::from_str(key)),
                None => store.delete(&JsValue::from_str(key)),
            };
            issued.map_err(|e| storage_error("swap", &e))?;
        }
        wait("swap commit", done).await?;
        Ok(matches)
    }

    async fn list_records(&self) -> Result<Vec<String>, WebStorageError> {
        self.idb_keys(RECORDS).await
    }
}

/// A random tab id for this page (10 base-36 digits from `Math.random`; uniqueness, not secrecy).
pub fn random_tab_id() -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    (0..10)
        .map(|_| {
            let index = (js_sys::Math::random() * 36.0) as usize;
            char::from(DIGITS[index.min(35)])
        })
        .collect()
}

/// The page clock in milliseconds since the epoch, for writer leases.
pub fn page_now_ms() -> u64 {
    js_sys::Date::now() as u64
}

/// Asks the browser to keep this origin's storage (a user-visible choice; the answer is recorded
/// in the status, never assumed).
pub async fn request_persistent_storage(storage: &WebSaveStorage) -> bool {
    let granted = match web_sys::window().map(|w| w.navigator().storage().persist()) {
        Some(Ok(promise)) => JsFuture::from(promise).await.ok().is_some_and(|v| v.is_truthy()),
        _ => false,
    };
    storage.set_persisted(granted);
    granted
}

thread_local! {
    static DRIVER: RefCell<Option<Rc<WebSaveDriver<BrowserSaveBackend>>>> = const { RefCell::new(None) };
    static PUMPING: Cell<bool> = const { Cell::new(false) };
}

/// Commits queued saves now (the storage calls it whenever it queues work).
fn kick_pump() {
    let Some(driver) = DRIVER.with_borrow(Clone::clone) else {
        return;
    };
    if PUMPING.replace(true) {
        // The running pump picks the new job up before it stops.
        return;
    }
    wasm_bindgen_futures::spawn_local(async move {
        loop {
            driver.pump(page_now_ms).await;
            if !driver.has_queued() {
                break;
            }
        }
        PUMPING.set(false);
    });
}

/// Starts browser saves for `namespace`: returns the [`WebSaveStorage`] to install as the game's
/// `SaveStore` right away (it reports `Loading` until committed saves are read), then opens the
/// storage, loads committed slots and commits every later write in the background. Without usable
/// storage the returned storage switches to `unsaved` and play continues in memory.
pub fn start_browser_saves(
    namespace: WebSaveNamespace,
    build_id: &str,
    force_indexed_db: bool,
) -> WebSaveStorage {
    let storage = WebSaveStorage::with_status(
        if force_indexed_db {
            WebSaveBackendKind::IndexedDb
        } else {
            WebSaveBackendKind::Opfs
        },
        super::WebSaveAvailability::Loading,
        WebSaveLimits::default().max_save_bytes,
    );
    let result = storage.clone();
    let build_id = build_id.to_owned();
    wasm_bindgen_futures::spawn_local(async move {
        let backend = match BrowserSaveBackend::open(&namespace, force_indexed_db).await {
            Ok(backend) => backend,
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "browser saves unavailable, playing unsaved: {error}"
                );
                storage.become_unsaved(error.code());
                return;
            }
        };
        let store = match WebSaveStore::new(
            backend,
            namespace,
            &random_tab_id(),
            &build_id,
            WebSaveLimits::default(),
        ) {
            Ok(store) => store,
            Err(error) => {
                storage.become_unsaved(error.code());
                return;
            }
        };
        let driver = Rc::new(WebSaveDriver::attach(store, storage.clone()));
        driver.start().await;
        DRIVER.with_borrow_mut(|slot| *slot = Some(Rc::clone(&driver)));
        storage.set_on_queue(kick_pump);
        kick_pump();
    });
    result
}
