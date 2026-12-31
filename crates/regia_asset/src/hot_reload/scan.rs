// SPDX-License-Identifier: MPL-2.0
//! A file watcher that compares directory listings, for systems whose notification interface
//! works on open files rather than on paths (kqueue; ADR-16025).
//!
//! kqueue reports on descriptors, so watching a tree through it keeps every file of the tree open,
//! a deleted file stays open until the watcher goes, and a directory event does not name what
//! changed in it. [`ScanWatcher`] holds no descriptor between scans and finds every change by
//! comparing two listings. It implements [`notify::Watcher`], so callers do not differ by system.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind};
use notify::{Config, Error, Event, EventHandler, EventKind, RecursiveMode, Watcher, WatcherKind};
use parking_lot::Mutex;

/// Shortest pause between two scans of a quiet tree.
const IDLE_WAIT: Duration = Duration::from_millis(100);

/// Pause after a scan that found a change. Shorter than
/// [`ASSET_DEBOUNCE`](super::ASSET_DEBOUNCE), so a file still being written keeps restarting its
/// quiet timer and is not reloaded half written.
const BUSY_WAIT: Duration = Duration::from_millis(50);

/// Longest pause between two scans, for trees on a slow disk.
const MAX_WAIT: Duration = Duration::from_secs(2);

/// A quiet tree is scanned for at most one part in this many of the time.
const IDLE_SHARE: u32 = 20;

/// The file that marks a directory as a cache, at the top of cargo's `target/` among others
/// (<https://bford.info/cachedir/>).
const CACHE_TAG: &str = "CACHEDIR.TAG";

/// What a scan remembers of one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stamp {
    /// A directory. Its own times are not compared: they change with its entries.
    Directory,
    /// Anything else.
    File { modified: Option<SystemTime>, len: u64 },
}

/// One listing of a watched tree.
#[derive(Debug, Default)]
struct Listing {
    seen: HashMap<PathBuf, Stamp>,
    /// Directories that exist but could not be read: their contents are unknown, not gone.
    unreadable: Vec<PathBuf>,
}

/// One watched path and its last listing.
#[derive(Debug)]
struct Root {
    path: PathBuf,
    recursive: bool,
    seen: HashMap<PathBuf, Stamp>,
}

impl Root {
    /// Lists the tree again and returns what changed since the last listing, ordered by path.
    fn rescan(&mut self) -> Vec<Event> {
        let mut now = list(&self.path, self.recursive);
        let events = changes(&self.seen, &mut now);
        self.seen = now.seen;
        events
    }
}

/// Lists `root`, and everything below it when `recursive`.
///
/// Below the root, the contents of `.git` and of directories tagged as caches are left out.
/// Symbolic links are followed, except one that leads back to a directory containing it.
fn list(root: &Path, recursive: bool) -> Listing {
    let mut listing = Listing::default();
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(meta) => {
            listing.seen.insert(root.to_path_buf(), file_stamp(&meta));
            return listing;
        }
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                listing.unreadable.push(root.to_path_buf());
            }
            return listing;
        }
    }
    listing.seen.insert(root.to_path_buf(), Stamp::Directory);
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries =
            match std::fs::read_dir(&dir).and_then(Iterator::collect::<Result<Vec<_>, std::io::Error>>) {
                Ok(entries) => entries,
                Err(err) => {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        listing.unreadable.push(dir);
                    }
                    continue;
                }
            };
        if dir != root && entries.iter().any(|entry| entry.file_name() == CACHE_TAG) {
            continue;
        }
        for entry in entries {
            let path = entry.path();
            let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
            // An entry that went away between the two calls, or a dangling link, is not listed.
            let Ok(meta) = (if is_link {
                std::fs::metadata(&path)
            } else {
                entry.metadata()
            }) else {
                continue;
            };
            if !meta.is_dir() {
                listing.seen.insert(path, file_stamp(&meta));
                continue;
            }
            if recursive
                && path.file_name() != Some(OsStr::new(".git"))
                && !(is_link && leads_back(&path, &dir))
            {
                pending.push(path.clone());
            }
            listing.seen.insert(path, Stamp::Directory);
        }
    }
    listing
}

fn file_stamp(meta: &std::fs::Metadata) -> Stamp {
    Stamp::File {
        modified: meta.modified().ok(),
        len: meta.len(),
    }
}

/// True when the link `path` in `dir` resolves to `dir` or to a directory above it.
fn leads_back(path: &Path, dir: &Path) -> bool {
    match (std::fs::canonicalize(path), std::fs::canonicalize(dir)) {
        (Ok(target), Ok(dir)) => dir.starts_with(target),
        _ => true,
    }
}

/// The events between two listings, ordered by path. Paths below a directory that could not be
/// read this time are carried over into `new`.
fn changes(old: &HashMap<PathBuf, Stamp>, new: &mut Listing) -> Vec<Event> {
    let mut found: Vec<(PathBuf, EventKind)> = Vec::new();
    for (path, stamp) in &new.seen {
        let kind = match (old.get(path), stamp) {
            (Some(before), _) if before == stamp => continue,
            (Some(Stamp::File { .. }), Stamp::File { .. }) => {
                EventKind::Modify(ModifyKind::Data(DataChange::Any))
            }
            (_, Stamp::File { .. }) => EventKind::Create(CreateKind::File),
            (_, Stamp::Directory) => EventKind::Create(CreateKind::Folder),
        };
        found.push((path.clone(), kind));
    }
    for (path, stamp) in old {
        if new.seen.contains_key(path) {
            continue;
        }
        if new.unreadable.iter().any(|dir| path.starts_with(dir)) {
            new.seen.insert(path.clone(), *stamp);
        } else {
            found.push((path.clone(), EventKind::Remove(RemoveKind::Any)));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
        .into_iter()
        .map(|(path, kind)| Event::new(kind).add_path(path))
        .collect()
}

/// The pause before the next scan, from what the last one cost and whether it found anything.
fn next_wait(spent: Duration, changed: bool) -> Duration {
    if changed {
        BUSY_WAIT
    } else {
        spent.saturating_mul(IDLE_SHARE).clamp(IDLE_WAIT, MAX_WAIT)
    }
}

/// A [`notify::Watcher`] that lists the watched trees again and again on its own thread.
///
/// The thread stops, within one scan, when the watcher is dropped. The poll interval of
/// [`Config`] is not used: the pause follows from the cost of a scan.
#[derive(Debug)]
pub struct ScanWatcher {
    roots: Arc<Mutex<Vec<Root>>>,
    /// Closing this channel ends the scan thread.
    _stop: Sender<()>,
}

impl Watcher for ScanWatcher {
    fn new<F: EventHandler>(event_handler: F, _config: Config) -> notify::Result<Self> {
        let roots = Arc::new(Mutex::new(Vec::new()));
        let (stop, stopped) = std::sync::mpsc::channel();
        let shared = Arc::clone(&roots);
        std::thread::Builder::new()
            .name("regia-file-scan".into())
            .spawn(move || scan_until_stopped(&shared, &stopped, event_handler))
            .map_err(Error::io)?;
        Ok(Self { roots, _stop: stop })
    }

    /// Lists `path` before returning, so every later change is reported.
    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> notify::Result<()> {
        let with_path = |err| Error::io(err).add_path(path.to_path_buf());
        let path = std::path::absolute(path).map_err(with_path)?;
        std::fs::metadata(&path).map_err(with_path)?;
        let recursive = recursive_mode == RecursiveMode::Recursive;
        let seen = list(&path, recursive).seen;
        let mut roots = self.roots.lock();
        roots.retain(|root| root.path != path);
        roots.push(Root {
            path,
            recursive,
            seen,
        });
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        let path = std::path::absolute(path).map_err(Error::io)?;
        let mut roots = self.roots.lock();
        let before = roots.len();
        roots.retain(|root| root.path != path);
        if roots.len() == before {
            return Err(Error::watch_not_found());
        }
        Ok(())
    }

    fn kind() -> WatcherKind {
        WatcherKind::PollWatcher
    }
}

fn scan_until_stopped(roots: &Mutex<Vec<Root>>, stopped: &Receiver<()>, mut handler: impl EventHandler) {
    let mut wait = IDLE_WAIT;
    while stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
        let started = Instant::now();
        let events: Vec<Event> = roots.lock().iter_mut().flat_map(Root::rescan).collect();
        wait = next_wait(started.elapsed(), !events.is_empty());
        for event in events {
            handler.handle_event(Ok(event));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(path: &Path) -> Root {
        Root {
            path: path.to_path_buf(),
            recursive: true,
            seen: list(path, true).seen,
        }
    }

    /// `(path below dir, kind)` of each event.
    fn named(dir: &Path, events: &[Event]) -> Vec<(String, EventKind)> {
        events
            .iter()
            .map(|event| {
                let path = event.paths[0].strip_prefix(dir).expect("below the root");
                let name = path.to_string_lossy().replace('\\', "/");
                (name, event.kind)
            })
            .collect()
    }

    /// Every file of one burst is reported, also those in a directory made by the same burst.
    #[test]
    fn files_created_together_are_all_reported() {
        let dir = regia_test_utils::unique_temp_dir("file-scan-burst");
        let mut watched = root(&dir);
        std::fs::create_dir(dir.join("sub")).expect("dir");
        for name in ["a.ron", "b.ron", "sub/c.ron"] {
            std::fs::write(dir.join(name), "x").expect("write");
        }
        let file = EventKind::Create(CreateKind::File);
        assert_eq!(
            named(&dir, &watched.rescan()),
            [
                ("a.ron".to_owned(), file),
                ("b.ron".to_owned(), file),
                ("sub".to_owned(), EventKind::Create(CreateKind::Folder)),
                ("sub/c.ron".to_owned(), file),
            ]
        );
        assert!(watched.rescan().is_empty(), "a quiet tree has no events");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two saves of the same length within one second differ, and so does a file replaced by an
    /// older one.
    #[test]
    fn a_rewrite_in_the_same_second_is_a_change() {
        let dir = regia_test_utils::unique_temp_dir("file-scan-second");
        let path = dir.join("a.rs");
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let touch = |time: SystemTime| {
            std::fs::write(&path, "same").expect("write");
            std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(time))
                .expect("set the time");
        };
        touch(at);
        let mut watched = root(&dir);
        let modified = EventKind::Modify(ModifyKind::Data(DataChange::Any));
        for time in [at + Duration::from_millis(5), at - Duration::from_secs(60)] {
            touch(time);
            assert_eq!(named(&dir, &watched.rescan()), [("a.rs".to_owned(), modified)]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Build output and the git database are not walked; the watched folder itself is, whatever
    /// it holds.
    #[test]
    fn caches_and_git_are_skipped_below_the_root() {
        let dir = regia_test_utils::unique_temp_dir("file-scan-skip");
        for sub in ["target/debug", ".git", "src"] {
            std::fs::create_dir_all(dir.join(sub)).expect("dir");
        }
        std::fs::write(dir.join("target").join(CACHE_TAG), "").expect("tag");
        std::fs::write(dir.join(CACHE_TAG), "").expect("tag");
        let mut watched = root(&dir);
        for name in ["target/debug/a.o", "target/b.o", ".git/index", "src/lib.rs"] {
            std::fs::write(dir.join(name), "x").expect("write");
        }
        assert_eq!(
            named(&dir, &watched.rescan()),
            [("src/lib.rs".to_owned(), EventKind::Create(CreateKind::File))]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_file_is_reported_and_an_unreadable_folder_is_not() {
        let file = Stamp::File {
            modified: None,
            len: 1,
        };
        let old = HashMap::from([
            (PathBuf::from("/p/gone.ron"), file),
            (PathBuf::from("/p/locked/kept.ron"), file),
        ]);
        let mut new = Listing {
            seen: HashMap::new(),
            unreadable: vec![PathBuf::from("/p/locked")],
        };
        let events = changes(&old, &mut new);
        assert_eq!(
            named(Path::new("/p"), &events),
            [("gone.ron".to_owned(), EventKind::Remove(RemoveKind::Any))]
        );
        assert!(new.seen.contains_key(Path::new("/p/locked/kept.ron")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_folder_above_it_ends() {
        let dir = regia_test_utils::unique_temp_dir("file-scan-loop");
        std::fs::create_dir(dir.join("sub")).expect("dir");
        std::os::unix::fs::symlink(&dir, dir.join("sub/up")).expect("link");
        let seen = list(&dir, true).seen;
        assert_eq!(seen.len(), 3, "the root, sub and the link: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_pause_follows_the_cost_of_a_scan() {
        let ms = Duration::from_millis;
        assert_eq!(next_wait(ms(1), false), IDLE_WAIT);
        assert_eq!(next_wait(ms(20), false), ms(400));
        assert_eq!(next_wait(Duration::from_secs(5), false), MAX_WAIT);
        assert_eq!(next_wait(ms(20), true), BUSY_WAIT);
        assert!(BUSY_WAIT < crate::hot_reload::ASSET_DEBOUNCE);
    }

    /// Prints what one scan of 10,000 files in 500 folders costs. A measurement, not a check.
    #[test]
    #[ignore = "measurement: run in release with --nocapture"]
    fn perf_micro_file_scan() {
        let dir = regia_test_utils::unique_temp_dir("file-scan-perf");
        for folder in 0..500 {
            let folder = dir.join(format!("d{folder}"));
            std::fs::create_dir(&folder).expect("dir");
            for file in 0..20 {
                std::fs::write(folder.join(format!("f{file}.ron")), "x").expect("write");
            }
        }
        let mut watched = root(&dir);
        let mut times: Vec<Duration> = (0..20)
            .map(|_| {
                let started = Instant::now();
                assert!(watched.rescan().is_empty());
                started.elapsed()
            })
            .collect();
        times.sort();
        println!(
            "file scan: {} paths, median {:?}, slowest {:?}, next pause {:?}",
            watched.seen.len(),
            times[10],
            times[19],
            next_wait(times[10], false)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The thread delivers a change and ends with the watcher: the handler's channel closes.
    #[test]
    fn the_watcher_delivers_changes_until_it_is_dropped() {
        let dir = regia_test_utils::unique_temp_dir("file-scan-thread");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = ScanWatcher::new(tx, Config::default()).expect("watcher");
        assert!(
            watcher
                .watch(&dir.join("missing"), RecursiveMode::Recursive)
                .is_err()
        );
        watcher.watch(&dir, RecursiveMode::Recursive).expect("watch");
        std::fs::write(dir.join("a.ron"), "x").expect("write");
        let event = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("an event")
            .expect("no error");
        assert_eq!(event.paths, [dir.join("a.ron")]);
        watcher.unwatch(&dir).expect("unwatch");
        assert!(watcher.unwatch(&dir).is_err());
        drop(watcher);
        while rx.recv_timeout(Duration::from_secs(60)).is_ok() {}
        assert_eq!(
            rx.try_recv().err(),
            Some(std::sync::mpsc::TryRecvError::Disconnected)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
