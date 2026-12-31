// SPDX-License-Identifier: MPL-2.0
//! Keeping the catalog of an open project up to date (`dev-assets`, desktop only).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use super::scan_project_until;
use super::{ASSETS, MEDIA_CATALOG_PATH, MediaCatalog, MediaCatalogError, ScanReport, is_media};
use crate::hot_reload::{ASSET_DEBOUNCE, SourceWatcher};

/// How long one wait for file events lasts; also how soon a new root folder is noticed.
const POLL: Duration = Duration::from_millis(250);

/// What a [`MediaWatcher`] did.
#[derive(Debug)]
pub enum MediaWatchEvent {
    /// A scan finished; the catalog file is up to date.
    Scanned {
        /// What changed.
        report: ScanReport,
        /// How many files the catalog lists as missing.
        missing: usize,
    },
    /// The catalog does not load or save. The next change of a file tries again.
    Failed(MediaCatalogError),
}

/// Scans a project at the start and again after each change of a media file, a folder under
/// `assets/`, or the catalog file. It does nothing while the project has no catalog. It never
/// relinks. Dropping it stops the thread, a running scan included.
pub struct MediaWatcher {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MediaWatcher {
    /// Starts watching `project_root`; `events` hears about each scan. The thread ends when the
    /// watcher is dropped or the receiver is gone.
    ///
    /// # Errors
    /// The thread or the platform's file watcher did not start.
    pub fn spawn(project_root: &Path, events: Sender<MediaWatchEvent>) -> Result<Self, notify::Error> {
        let root = project_root.to_path_buf();
        let mut watcher = open(&root)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("regia-media-watch".into())
            .spawn(move || run(&root, &mut watcher, &stopped, &events))
            .map_err(notify::Error::io)?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for MediaWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The folders to watch that exist: `assets/` and the catalog's folder.
fn roots(project_root: &Path) -> Vec<PathBuf> {
    let catalog = MediaCatalog::path_in(project_root);
    [
        Some(project_root.join(ASSETS)),
        catalog.parent().map(Path::to_path_buf),
    ]
    .into_iter()
    .flatten()
    .filter(|dir| dir.is_dir())
    .collect()
}

fn open(project_root: &Path) -> Result<SourceWatcher, notify::Error> {
    SourceWatcher::open(&roots(project_root), ASSET_DEBOUNCE)
}

fn run(root: &Path, watcher: &mut SourceWatcher, stop: &AtomicBool, events: &Sender<MediaWatchEvent>) {
    let catalog = root.join(MEDIA_CATALOG_PATH);
    let mut due = true;
    while !stop.load(Ordering::Acquire) {
        if due && catalog.exists() {
            let event = match scan_project_until(root, None, stop) {
                Ok((catalog, report)) => Some(MediaWatchEvent::Scanned {
                    report,
                    missing: catalog.missing().count(),
                }),
                Err(MediaCatalogError::Stopped) => return,
                // Another call holds the project; this one tries again after the next wait.
                Err(MediaCatalogError::Busy) => None,
                Err(e) => Some(MediaWatchEvent::Failed(e)),
            };
            if let Some(event) = event {
                due = false;
                if events.send(event).is_err() {
                    return;
                }
            }
        }
        let Ok(batch) = watcher.wait(POLL) else {
            return;
        };
        // A path that is gone may have been a folder of media.
        due |= batch
            .iter()
            .any(|(path, _)| *path == catalog || is_media(path) || !path.exists());
        due |= watcher.take_folder_change();
        if watcher.roots() != roots(root) {
            match open(root) {
                Ok(new) => {
                    *watcher = new;
                    due = true;
                }
                Err(e) => tracing::debug!(error = %e, "media watcher: new folder not watched yet"),
            }
        }
    }
}
