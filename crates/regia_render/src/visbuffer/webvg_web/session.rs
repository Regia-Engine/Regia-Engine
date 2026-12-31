// SPDX-License-Identifier: MPL-2.0
//! One open pack on the web visibility path: the stream pipeline, the cluster records of the
//! resident pages, and the residency floor the selection draws at.
//!
//! The session owns no GPU object. [`WebvgSession::step`] returns the pages a turn made resident
//! as [`WebvgPageUpload`]s, each with the byte offset the arena gave it; the caller writes them
//! into its arena buffer and cluster table.
//!
//! # Refinement and the arena
//!
//! The floor only moves finer. [`WebvgSession::refine`] asks for the pages of the level below the
//! floor, a bounded number per call in directory order, and only when the whole level fits beside
//! the pages the floor already protects. A level that does not fit leaves the floor where it is
//! and reports `webvg_arena_exhausted`: the frame keeps the coarser cut (spec 147 § 4.3).

use std::collections::{BTreeMap, BTreeSet};

use super::super::meshlet::Meshlet;
use super::super::webvg_stream::{
    WEBVG_CODE_ARENA_EXHAUSTED, WebvgArenaStats, WebvgProtectedSet, WebvgRangeSource,
    WebvgStreamDirectoryEntry, WebvgStreamError, WebvgStreamPackHeader, WebvgStreamPipeline,
    slots_for_decoded_bytes,
};
use super::draw::web_cluster_capacity;
use super::page::{WebvgArenaPageDecoder, relocate_arena_page};
use super::select::{
    WebvgInstance, WebvgSelection, WebvgView, floor_error, residency_floor, select_clusters,
};
use super::status::WebvgPackSession;

/// Pages [`WebvgSession::refine`] requests per call at most.
pub const WEBVG_REFINE_PAGES: usize = 16;

/// A page a decode turn made resident, ready for the GPU.
#[derive(Clone, Debug, PartialEq)]
pub struct WebvgPageUpload {
    /// The page.
    pub page_id: u32,
    /// Byte offset of the page in the arena buffer.
    pub byte_offset: u64,
    /// The page's words, their offsets relocated to the arena.
    pub words: Vec<u32>,
    /// Index of the page's first cluster in the pack's cluster table.
    pub cluster_begin: u32,
    /// The page's cluster records, relocated: written to the cluster table from
    /// `cluster_begin`.
    pub records: Vec<Meshlet>,
}

#[derive(Clone, Debug)]
struct ResidentPage {
    cluster_begin: u32,
    records: Vec<Meshlet>,
}

/// One open pack.
#[derive(Debug)]
pub struct WebvgSession<S: WebvgRangeSource> {
    pipeline: WebvgStreamPipeline<S>,
    pages: BTreeMap<u32, ResidentPage>,
    /// Pack cluster index and record of every resident cluster, page by page.
    table: Vec<(u32, Meshlet)>,
    /// Pages requested and not yet resident. A page whose turn failed stays here until the
    /// decode queue is empty.
    requested: BTreeSet<u32>,
    floor: Option<u32>,
    floor_error: f32,
    frame: u64,
    /// The level below the floor does not fit the arena.
    arena_full: bool,
    /// A decode turn ran out of arena room: refinement has stopped.
    refine_stopped: bool,
    error: Option<&'static str>,
}

impl<S: WebvgRangeSource> WebvgSession<S> {
    /// Opens the pack behind `source`: fetches its header and directory, and makes an arena of
    /// `arena_slots` 4 KiB slots. `isolated` is the page's `crossOriginIsolated`.
    ///
    /// # Errors
    ///
    /// The source refused a range request, or the header or directory is not a version 1 pack.
    pub fn open(source: S, isolated: bool, arena_slots: u32) -> Result<Self, WebvgStreamError> {
        Ok(Self {
            pipeline: WebvgStreamPipeline::open(source, isolated, arena_slots)?,
            pages: BTreeMap::new(),
            table: Vec::new(),
            requested: BTreeSet::new(),
            floor: None,
            floor_error: f32::NEG_INFINITY,
            frame: 0,
            arena_full: false,
            refine_stopped: false,
            error: None,
        })
    }

    /// The pack's header.
    #[must_use]
    pub const fn header(&self) -> &WebvgStreamPackHeader {
        self.pipeline.header()
    }

    /// The pack's directory, in streaming order.
    #[must_use]
    pub fn directory(&self) -> &[WebvgStreamDirectoryEntry] {
        self.pipeline.directory()
    }

    /// The stream pipeline.
    #[must_use]
    pub const fn pipeline(&self) -> &WebvgStreamPipeline<S> {
        &self.pipeline
    }

    /// Hardware list room the pack needs (`web_cluster_capacity` of its cluster count).
    #[must_use]
    pub const fn cluster_capacity(&self) -> u32 {
        web_cluster_capacity(self.pipeline.header().cluster_count)
    }

    /// The residency floor: `None` until every root page is resident.
    #[must_use]
    pub const fn floor(&self) -> Option<u32> {
        self.floor
    }

    /// Decode turns taken so far; the frame counter the arena's LRU order uses.
    #[must_use]
    pub const fn frame(&self) -> u64 {
        self.frame
    }

    /// Pack cluster index and record of every resident cluster.
    #[must_use]
    pub fn resident_clusters(&self) -> &[(u32, Meshlet)] {
        &self.table
    }

    /// Pages fetched and waiting for a decode turn.
    #[must_use]
    pub fn pending_pages(&self) -> usize {
        self.pipeline.scheduler().pending_count()
    }

    /// The code of the last request or decode failure, until a later turn succeeds.
    #[must_use]
    pub const fn last_error(&self) -> Option<&'static str> {
        self.error
    }

    fn fail<T>(&mut self, error: WebvgStreamError) -> Result<T, WebvgStreamError> {
        self.error = Some(error.code());
        Err(error)
    }

    fn request(&mut self, wanted: Vec<u32>) -> Result<usize, WebvgStreamError> {
        if wanted.is_empty() {
            return Ok(0);
        }
        match self.pipeline.request_pages(&wanted, &[]) {
            Ok(count) => {
                self.requested.extend(wanted);
                Ok(count)
            }
            Err(error) => self.fail(error),
        }
    }

    /// Forgets the requests of failed turns once nothing is queued, so their pages can be asked
    /// for again.
    fn settle(&mut self) {
        if self.pipeline.scheduler().pending_count() == 0 {
            self.requested.clear();
        }
    }

    /// Pages `page` may not evict at `floor`: the roots and every level from `finest` up.
    fn protected(&self, finest: u32) -> WebvgProtectedSet {
        WebvgProtectedSet::from_pages(
            self.directory()
                .iter()
                .filter(|entry| entry.is_root() || entry.lod_band >= finest)
                .map(|entry| entry.page_id),
        )
    }

    /// The level being streamed in: the one below the floor, or the floor itself at level 0.
    fn finest_protected(&self) -> u32 {
        match self.floor {
            Some(floor) => floor.saturating_sub(1),
            None => self.header().lod_band_count,
        }
    }

    /// Requests the root pages and the pack's first-view pages that are neither resident nor
    /// already requested. Returns how many pages were fetched.
    ///
    /// # Errors
    ///
    /// The source refused a range request; the code is kept for [`WebvgPackSession`].
    pub fn request_first_view(&mut self) -> Result<usize, WebvgStreamError> {
        self.settle();
        let first_view = self.header().first_view_pages as usize;
        let wanted: Vec<u32> = self
            .directory()
            .iter()
            .enumerate()
            .filter(|(index, entry)| entry.is_root() || *index < first_view)
            .map(|(_, entry)| entry.page_id)
            .filter(|&id| !self.pipeline.arena().contains(id) && !self.requested.contains(&id))
            .collect();
        self.request(wanted)
    }

    /// Requests pages of the level below the floor, [`WEBVG_REFINE_PAGES`] at most, in directory
    /// order. Before any root page is resident it requests the first view instead. Returns how
    /// many pages were fetched: 0 at level 0, while fetched pages are still queued, and when the
    /// level does not fit the arena (`webvg_arena_exhausted` is then reported). After a decode
    /// turn has run out of arena room it requests nothing more: the arena only fills, so the
    /// same pages would be fetched and dropped again every call.
    ///
    /// # Errors
    ///
    /// The source refused a range request; the code is kept for [`WebvgPackSession`].
    pub fn refine(&mut self) -> Result<usize, WebvgStreamError> {
        if self.refine_stopped || self.pending_pages() > 0 {
            return Ok(0);
        }
        let Some(floor) = self.floor else {
            return self.request_first_view();
        };
        if floor == 0 {
            return Ok(0);
        }
        self.settle();
        let target = floor - 1;
        let arena = self.pipeline.arena();
        let missing: Vec<WebvgStreamDirectoryEntry> = self
            .directory()
            .iter()
            .filter(|entry| !entry.is_root() && entry.lod_band == target)
            .filter(|entry| !arena.contains(entry.page_id))
            .copied()
            .collect();
        let needed: u64 = missing
            .iter()
            .map(|entry| u64::from(slots_for_decoded_bytes(entry.decoded_bytes)))
            .sum();
        // Room the level can take: free slots, and the slots of resident pages finer than it.
        let evictable: u64 = self
            .directory()
            .iter()
            .filter(|entry| !entry.is_root() && entry.lod_band < target)
            .filter_map(|entry| arena.get(entry.page_id))
            .map(|allocation| u64::from(allocation.slot_count))
            .sum();
        let fits = needed <= u64::from(arena.stats().free_slots) + evictable;
        let wanted: Vec<u32> = missing
            .iter()
            .take(WEBVG_REFINE_PAGES)
            .map(|entry| entry.page_id)
            .collect();
        self.arena_full = !fits;
        if fits { self.request(wanted) } else { Ok(0) }
    }

    /// Takes one decode turn: decodes queued pages, places them in the arena, and returns the
    /// ones that became resident. Records of evicted pages leave the cluster table.
    ///
    /// A page whose offsets do not fit the arena's 32-bit word range is left out and its code kept
    /// for [`WebvgPackSession`]; the turn's other pages are returned.
    ///
    /// # Errors
    ///
    /// A page failed to decode, or the arena had no room for the turn's pages. The turn's pages
    /// are dropped and may be requested again; the code is kept for [`WebvgPackSession`].
    pub fn step(&mut self) -> Result<Vec<WebvgPageUpload>, WebvgStreamError> {
        let _span = tracing::trace_span!("webvg_session_step").entered();
        self.frame += 1;
        let protected = self.protected(self.finest_protected());
        let (turn, inserts) =
            match self
                .pipeline
                .step_decode_and_commit(&WebvgArenaPageDecoder, self.frame, &protected)
            {
                Ok(done) => done,
                Err(error) => {
                    // The scheduler dropped the failed turn's pages; pages behind them stay queued.
                    if error.code() == WEBVG_CODE_ARENA_EXHAUSTED {
                        self.arena_full = true;
                        self.refine_stopped = true;
                    }
                    return self.fail(error);
                }
            };
        let mut uploads = Vec::with_capacity(turn.decoded.len());
        let mut changed = false;
        let mut failed = None;
        for (decoded, insert) in turn.decoded.into_iter().zip(inserts) {
            self.requested.remove(&decoded.page_id);
            for evicted in &insert.evicted {
                changed |= self.pages.remove(evicted).is_some();
            }
            if insert.already_resident && self.pages.contains_key(&decoded.page_id) {
                continue;
            }
            let mut words: Vec<u32> = decoded
                .bytes
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes)
                .collect();
            let relocated = u32::try_from(insert.allocation.byte_offset / 4)
                .map_err(|_| "arena offset leaves the 32-bit word range".to_owned())
                .and_then(|base| relocate_arena_page(&mut words, decoded.entry.cluster_count, base));
            let records = match relocated {
                Ok(records) => records,
                Err(detail) => {
                    // The page leaves the arena again; the turn's other pages stand.
                    self.pipeline.arena_mut().remove(decoded.page_id);
                    failed = Some(WebvgStreamError::Decode {
                        page_id: decoded.page_id,
                        detail,
                    });
                    continue;
                }
            };
            self.pages.insert(
                decoded.page_id,
                ResidentPage {
                    cluster_begin: decoded.entry.cluster_begin,
                    records: records.clone(),
                },
            );
            changed = true;
            uploads.push(WebvgPageUpload {
                page_id: decoded.page_id,
                byte_offset: insert.allocation.byte_offset,
                words,
                cluster_begin: decoded.entry.cluster_begin,
                records,
            });
        }
        if changed {
            self.rebuild();
        }
        self.error = failed.as_ref().map(WebvgStreamError::code);
        Ok(uploads)
    }

    /// Rebuilds the flat cluster table and the floor from the resident pages.
    fn rebuild(&mut self) {
        self.table.clear();
        for page in self.pages.values() {
            self.table.extend(
                page.records
                    .iter()
                    .zip(page.cluster_begin..)
                    .map(|(record, index)| (index, *record)),
            );
        }
        let floor = residency_floor(
            self.pipeline.directory(),
            self.pipeline.header().lod_band_count,
            |page| self.pages.contains_key(&page),
        );
        // The floor only moves finer: an evicted finer page never takes it back, as every level
        // from the floor up is protected.
        self.floor = match (self.floor, floor) {
            (Some(old), Some(new)) => Some(old.min(new)),
            (old, new) => new.or(old),
        };
        self.floor_error = self.floor.map_or(f32::NEG_INFINITY, |floor| {
            floor_error(self.table.iter().map(|(_, record)| record), floor)
        });
    }

    /// The object-space error of the floor's cut ([`floor_error`]).
    #[must_use]
    pub const fn floor_error(&self) -> f32 {
        self.floor_error
    }

    /// Selects what `view` draws of the pack placed by `instance`, and marks the pages the floor
    /// reads as used this frame. Empty until every root page is resident.
    pub fn select(&mut self, instance: &WebvgInstance, view: &WebvgView) -> WebvgSelection {
        let Some(floor) = self.floor else {
            return WebvgSelection::default();
        };
        let frame = self.frame;
        let used: Vec<u32> = self.protected(floor).iter().collect();
        self.pipeline.arena_mut().touch_many(used, frame);
        select_clusters(&self.table, floor, instance, view)
    }
}

impl<S: WebvgRangeSource + Send + Sync> WebvgPackSession for WebvgSession<S> {
    fn arena_stats(&self) -> WebvgArenaStats {
        self.pipeline.arena().stats()
    }

    fn session_codes(&self) -> Vec<&'static str> {
        let mut codes = self.pipeline.status_codes();
        if self.arena_full {
            codes.push(WEBVG_CODE_ARENA_EXHAUSTED);
        }
        codes.extend(self.error);
        codes
    }
}
