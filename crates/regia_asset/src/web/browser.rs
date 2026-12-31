// SPDX-License-Identifier: MPL-2.0
//! The browser host of the web content loader (ADR-17446): [`WebIo`] over `fetch` and the Cache API,
//! and [`WebPagePack`], which opens a published page pack. `regia_platform::web` owns the browser
//! calls; this file only turns them into loader events.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use regia_platform::VfsMount;
use regia_platform::web::{
    WebContentEvent, WebContentFailure, WebContentSink, WebContentStore, WebFetchAbort, WebFetchError,
    preload_web_assets, web_fetch_content, web_page_origin, web_same_origin_dir,
};

use super::{
    VerifiedAsset, WEB_PACKAGE_MANIFEST_FILE, WEB_SCENE_FILE, WEB_SCENE_PACK_DIR, WebAssetError,
    WebAssetLoader, WebAssetState, WebIo, WebIoEvent, WebIoId, WebIoOp, WebIoTable, WebLoaderPhase,
    WebPageScene, WebPointer, WebRequestHandle, WebSceneError, parse_content_range,
};

/// Cache API bucket of every game on the origin; entries are kept apart by their request path.
const BUCKET: &str = "regia-web-v1";
/// Most bytes of the package manifest and the scene index together.
const INDEX_BYTES_MAX: usize = 32 << 20;
/// Priority of an awaited load: above the default, below the startup closure.
const AWAITED_PRIORITY: u8 = 200;

type Table = Rc<RefCell<WebIoTable>>;

/// [`WebIo`] over the page's `fetch`, Cache API and Web Locks. The browser needs a secure page (HTTPS
/// or localhost) for the last two.
#[derive(Debug)]
pub struct BrowserWebIo {
    table: Table,
    store: WebContentStore,
    fetches: BTreeMap<WebIoId, WebFetchAbort>,
}

impl Default for BrowserWebIo {
    fn default() -> Self {
        Self {
            table: Table::default(),
            store: WebContentStore::new(BUCKET),
            fetches: BTreeMap::new(),
        }
    }
}

fn failed(failure: WebContentFailure) -> WebIoEvent {
    WebIoEvent::Failed {
        offline: failure.offline,
        reason: failure.reason,
    }
}

fn sink(table: &Table, id: WebIoId) -> WebContentSink {
    let table = table.clone();
    Box::new(move |event| {
        let event = match event {
            WebContentEvent::Head {
                status,
                content_length,
                content_range,
            } => WebIoEvent::Head {
                status,
                content_length,
                content_range: content_range.as_deref().and_then(parse_content_range),
            },
            WebContentEvent::Data(bytes) => WebIoEvent::Data(bytes),
            WebContentEvent::Done => WebIoEvent::Done,
            WebContentEvent::Miss => WebIoEvent::Miss,
            WebContentEvent::Failed(failure) => failed(failure),
        };
        table.borrow_mut().push(id, event)
    })
}

/// Reports the end of a write.
fn ended(table: &Table, id: WebIoId) -> impl FnOnce(Result<(), WebContentFailure>) + 'static {
    let table = table.clone();
    move |result| {
        let event = result.map_or_else(failed, |()| WebIoEvent::Done);
        table.borrow_mut().push(id, event);
    }
}

impl BrowserWebIo {
    /// Resolves once an operation has something for [`WebIo::poll`].
    async fn activity(&self) {
        std::future::poll_fn(|cx| self.table.borrow_mut().poll_ready(cx)).await;
    }

    fn read_pointer(&self, id: WebIoId, game_id: &str) {
        let table = self.table.clone();
        let mut body = Vec::new();
        self.store.get(
            WebPointer::request_path(game_id),
            Box::new(move |event| {
                let event = match event {
                    WebContentEvent::Data(bytes) => {
                        body.extend(bytes);
                        return true;
                    }
                    WebContentEvent::Head { .. } => return true,
                    WebContentEvent::Done => WebIoEvent::Pointer(WebPointer::from_stored(&body)),
                    WebContentEvent::Miss => WebIoEvent::Pointer(None),
                    WebContentEvent::Failed(failure) => failed(failure),
                };
                table.borrow_mut().push(id, event)
            }),
        );
    }

    fn swap_pointer(&self, id: WebIoId, game_id: &str, expected: Option<WebPointer>, new: WebPointer) {
        let table = self.table.clone();
        let conflict = Rc::new(RefCell::new(None));
        let found = conflict.clone();
        self.store.update(
            WebPointer::request_path(game_id),
            move |stored| {
                new.swap(stored.as_deref(), expected.as_ref())
                    .map_err(|current| *found.borrow_mut() = Some(current))
                    .ok()
            },
            move |result| {
                let event = match (result, conflict.borrow_mut().take()) {
                    (Err(failure), _) => failed(failure),
                    (Ok(()), Some(current)) => WebIoEvent::Conflict(current),
                    (Ok(()), None) => WebIoEvent::Done,
                };
                table.borrow_mut().push(id, event);
            },
        );
    }
}

impl WebIo for BrowserWebIo {
    fn start(&mut self, op: WebIoOp) -> WebIoId {
        let id = self.table.borrow_mut().open();
        // The page's storage is per origin: another origin's entries cannot be reached from here.
        let origin = match &op {
            WebIoOp::Fetch { .. } => None,
            WebIoOp::CacheGet { key } | WebIoOp::CachePut { key, .. } | WebIoOp::CacheDelete { key } => {
                Some(&key.origin)
            }
            WebIoOp::ReadPointer { origin, .. } | WebIoOp::SwapPointer { origin, .. } => Some(origin),
        };
        if let Some(origin) = origin
            && web_page_origin().as_ref() != Some(origin)
        {
            let reason = format!("{origin} is not this page's origin");
            self.table.borrow_mut().push(
                id,
                WebIoEvent::Failed {
                    offline: false,
                    reason,
                },
            );
            return id;
        }
        match op {
            WebIoOp::Fetch {
                url,
                range,
                max_bytes,
            } => {
                if let Some(abort) = web_fetch_content(url, range, max_bytes, sink(&self.table, id)) {
                    self.fetches.insert(id, abort);
                }
            }
            WebIoOp::CacheGet { key } => self.store.get(key.request_path(), sink(&self.table, id)),
            WebIoOp::CachePut { key, bytes } => {
                self.store.put(key.request_path(), bytes, ended(&self.table, id));
            }
            WebIoOp::CacheDelete { key } => {
                self.store.delete(key.request_path(), ended(&self.table, id));
            }
            WebIoOp::ReadPointer { game_id, .. } => self.read_pointer(id, &game_id),
            WebIoOp::SwapPointer {
                game_id,
                expected,
                new,
                ..
            } => self.swap_pointer(id, &game_id, expected, new),
        }
        id
    }

    fn poll(&mut self, id: WebIoId) -> WebIoEvent {
        let event = self.table.borrow_mut().poll(id);
        if event.is_terminal() {
            self.fetches.remove(&id);
        }
        event
    }

    fn abort(&mut self, id: WebIoId) {
        self.table.borrow_mut().close(id);
        if let Some(fetch) = self.fetches.remove(&id) {
            fetch.abort();
        }
    }
}

/// A published page pack (`regia package --target web` with `[web.page]`) opened by the page that
/// serves it. Await [`Self::install`] once, then read assets or whole cooked files.
#[derive(Debug)]
pub struct WebPagePack {
    scene: WebPageScene,
    loader: WebAssetLoader,
    io: BrowserWebIo,
}

fn fetch_failed(url: &str, error: &WebFetchError) -> WebAssetError {
    WebAssetError::FetchFailed {
        url: url.to_owned(),
        reason: error.to_string(),
    }
}

impl WebPagePack {
    /// Fetches the manifest and the scene index of the package at `base` (a same-origin folder ending
    /// in `/`; `./` is the page's own) and starts loading the startup set. `game_id` names the game in
    /// the origin's storage. `generation` must grow with every package you publish.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::FetchFailed`] when a file does not load, and what
    /// [`WebPageScene::parse_published`] and [`WebPageScene::to_plan`] refuse.
    pub async fn open(base: &str, game_id: &str, generation: u64) -> Result<Self, WebSceneError> {
        let folder = web_same_origin_dir(base).map_err(|e| fetch_failed(base, &e))?;
        let names = [WEB_PACKAGE_MANIFEST_FILE, WEB_SCENE_FILE].map(str::to_owned);
        let files = preload_web_assets(&folder, &names, INDEX_BYTES_MAX)
            .await
            .map_err(|e| fetch_failed(&folder, &e))?;
        let read = |name: &str| {
            files.read(name).map_err(|e| WebAssetError::FetchFailed {
                url: format!("{folder}{name}"),
                reason: e.to_string(),
            })
        };
        let (build, scene) =
            WebPageScene::parse_published(&read(WEB_PACKAGE_MANIFEST_FILE)?, &read(WEB_SCENE_FILE)?)?;
        let origin = web_page_origin()
            .ok_or_else(|| WebAssetError::PlanInvalid("the page has no origin".to_owned()))?;
        let packs = format!("{folder}{WEB_SCENE_PACK_DIR}");
        let plan = scene.to_plan(game_id, &origin, &build, generation, &packs)?;
        let mut io = BrowserWebIo::default();
        let loader = WebAssetLoader::new(plan, &mut io)?;
        Ok(Self { scene, loader, io })
    }

    /// The scene index.
    #[must_use]
    pub fn scene(&self) -> &WebPageScene {
        &self.scene
    }

    /// The loader: its state, counters and [`WebAssetLoader::status`] report.
    #[must_use]
    pub fn loader(&self) -> &WebAssetLoader {
        &self.loader
    }

    /// One loader step ([`WebAssetLoader::step`]), for a game that streams from its frame loop.
    pub fn step(&mut self) {
        self.loader.step(&mut self.io);
    }

    /// Requests assets by path without waiting ([`WebAssetLoader::request`]).
    ///
    /// # Errors
    ///
    /// [`WebAssetError::UnknownAsset`] for a path not in the scene.
    pub fn request(&mut self, paths: &[&str], priority: u8) -> Result<WebRequestHandle, WebAssetError> {
        self.loader.request(paths, priority)
    }

    /// Releases a request ([`WebAssetLoader::cancel`]).
    pub fn cancel(&mut self, handle: WebRequestHandle) {
        self.loader.cancel(handle, &mut self.io);
    }

    /// Waits until the startup set is verified, cached and installed.
    ///
    /// # Errors
    ///
    /// Why the install failed. An earlier installed generation stays as it was.
    pub async fn install(&mut self) -> Result<(), WebAssetError> {
        loop {
            self.step();
            match self.loader.phase() {
                WebLoaderPhase::Playable => return Ok(()),
                WebLoaderPhase::Failed(error) => return Err(error.clone()),
                _ => self.io.activity().await,
            }
        }
    }

    /// Waits for the asset at `path` and returns its verified stored bytes
    /// ([`super::decode_verified_pak_entry`] decodes them).
    ///
    /// # Errors
    ///
    /// [`WebAssetError::UnknownAsset`], a failed install, or why a chunk could not be loaded.
    pub async fn load(&mut self, path: &str) -> Result<VerifiedAsset, WebAssetError> {
        self.install().await?;
        let handle = self.loader.request(&[path], AWAITED_PRIORITY)?;
        let state = self.settled(|loader| loader.asset_state(path)).await;
        let result = state.and_then(|()| self.loader.take_verified(path));
        self.cancel(handle);
        result
    }

    /// Waits for every chunk of the cooked file `file` ([`super::WebChunkIndex::file`]) and returns the
    /// joined file.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::UnknownAsset`], a failed install, or why a chunk could not be loaded.
    pub async fn load_pack(&mut self, file: &str) -> Result<VerifiedAsset, WebAssetError> {
        self.install().await?;
        let handle = self.loader.request_pack(file, AWAITED_PRIORITY)?;
        let state = self.settled(|loader| loader.pack_state(file)).await;
        let result = state.and_then(|()| self.loader.take_verified_pack(file));
        self.cancel(handle);
        result
    }

    async fn settled(
        &mut self,
        state: impl Fn(&WebAssetLoader) -> WebAssetState,
    ) -> Result<(), WebAssetError> {
        loop {
            self.step();
            match state(&self.loader) {
                WebAssetState::Ready => return Ok(()),
                WebAssetState::Failed(error) => return Err(error),
                _ => self.io.activity().await,
            }
        }
    }
}
