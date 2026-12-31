// SPDX-License-Identifier: MPL-2.0
//! Confined image reads and a bounded background thumbnail cache (ADR-15397).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, mpsc};
use std::time::SystemTime;

const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SIDE: u32 = 4096;
const THUMB_SIDE: u32 = 1024;
const MAX_CACHED: usize = 32;
const MAX_PENDING: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
}

/// Uses the shared cross-platform path rules before probing a caller-supplied path.
pub(super) fn resolve(roots: &[PathBuf], path: &str) -> Result<PathBuf, String> {
    regia_core::project_path::resolve_in_roots(roots, path).map_err(|e| e.to_string())
}

fn key(roots: &[PathBuf], path: &str) -> Result<Key, String> {
    let path = resolve(roots, path)?.canonicalize().map_err(|e| e.to_string())?;
    let meta = path.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Err("image must be a regular file of at most 32 MiB".into());
    }
    Ok(Key {
        path,
        modified: meta.modified().map_err(|e| e.to_string())?,
        len: meta.len(),
    })
}

fn decode(roots: &[PathBuf], key: &Key) -> Result<egui::ColorImage, String> {
    let _span = tracing::debug_span!(target: "regia_editor", "tool_image_decode").entered();
    // Revalidate after queueing: an image may have been replaced while another decoded.
    let current = self::key(roots, &key.path.to_string_lossy())?;
    if current != *key {
        return Err("image changed while waiting to decode".into());
    }
    let bytes = regia_core::project_path::read_regular_capped(&current.path, MAX_FILE_BYTES)
        .map_err(|e| e.to_string())?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    if reader.format().is_none() {
        reader.set_format(image::ImageFormat::from_path(&current.path).map_err(|e| e.to_string())?);
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|e| e.to_string())?;
    let image = if image.width() > THUMB_SIDE || image.height() > THUMB_SIDE {
        image.thumbnail(THUMB_SIDE, THUMB_SIDE)
    } else {
        image
    }
    .into_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    if size.contains(&0) {
        return Err("image has an empty dimension".into());
    }
    Ok(egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw()))
}

struct Job {
    key: Key,
    roots: Vec<PathBuf>,
    ctx: egui::Context,
}
struct Decoded {
    key: Key,
    result: Result<egui::ColorImage, String>,
    #[cfg(test)]
    thread: std::thread::ThreadId,
}
struct Worker {
    send: mpsc::SyncSender<Job>,
    receive: Mutex<mpsc::Receiver<Decoded>>,
}
struct Entry {
    texture: Result<egui::TextureHandle, String>,
    used: u64,
}

#[derive(Default)]
pub(super) struct ImageCache {
    entries: BTreeMap<Key, Entry>,
    pending: BTreeSet<Key>,
    worker: Option<Worker>,
    clock: u64,
}

impl ImageCache {
    fn start(&mut self) -> Result<(), String> {
        if self.worker.is_some() {
            return Ok(());
        }
        let (send, jobs) = mpsc::sync_channel::<Job>(MAX_PENDING);
        let (finished, receive) = mpsc::channel();
        std::thread::Builder::new()
            .name("tool-images".into())
            .spawn(move || {
                for job in jobs {
                    let result = decode(&job.roots, &job.key);
                    if finished
                        .send(Decoded {
                            key: job.key,
                            result,
                            #[cfg(test)]
                            thread: std::thread::current().id(),
                        })
                        .is_err()
                    {
                        break;
                    }
                    job.ctx.request_repaint();
                }
            })
            .map_err(|e| format!("cannot start image worker: {e}"))?;
        self.worker = Some(Worker {
            send,
            receive: Mutex::new(receive),
        });
        Ok(())
    }

    fn install(&mut self, ctx: &egui::Context, decoded: Decoded) {
        self.pending.remove(&decoded.key);
        let texture = decoded
            .result
            .map(|image| ctx.load_texture("tool-image", image, egui::TextureOptions::LINEAR));
        self.entries.retain(|key, _| key.path != decoded.key.path);
        if self.entries.len() >= MAX_CACHED
            && let Some(old) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
        {
            self.entries.remove(&old);
        }
        self.entries.insert(
            decoded.key,
            Entry {
                texture,
                used: self.clock,
            },
        );
    }

    fn collect(&mut self, ctx: &egui::Context) {
        let decoded: Vec<_> = self
            .worker
            .as_ref()
            .and_then(|w| w.receive.lock().ok())
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for item in decoded {
            self.install(ctx, item);
        }
    }

    fn texture(
        &mut self,
        ctx: &egui::Context,
        roots: &[PathBuf],
        path: &str,
    ) -> Result<Option<egui::TextureHandle>, String> {
        self.clock = self.clock.wrapping_add(1);
        self.collect(ctx);
        key(roots, path).and_then(|key| {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.used = self.clock;
                return entry.texture.clone().map(Some);
            }
            if !self.pending.contains(&key) && self.pending.len() < MAX_PENDING {
                self.start()?;
                if let Some(worker) = &self.worker {
                    let job = Job {
                        key: key.clone(),
                        roots: roots.to_vec(),
                        ctx: ctx.clone(),
                    };
                    match worker.send.try_send(job) {
                        Ok(()) => {
                            self.pending.insert(key);
                        }
                        Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => return Err("image worker stopped".into()),
                    }
                }
            }
            Ok(None)
        })
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, roots: &[PathBuf], path: &str, width: Option<f32>) {
        let _span = tracing::trace_span!(target: "regia_editor", "tool_image").entered();
        match self.texture(ui.ctx(), roots, path) {
            Ok(Some(texture)) => {
                let max_width = width.unwrap_or(256.0).min(ui.available_width()).max(1.0);
                let size = texture.size_vec2();
                let desired = egui::vec2(max_width, max_width * size.y / size.x);
                ui.add(
                    egui::Image::new(&texture)
                        .fit_to_exact_size(desired)
                        .alt_text(path),
                );
            }
            Ok(None) => {
                ui.weak(tr!("ed-tools-image-loading", "Loading image…"));
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
            Err(error) => {
                ui.weak(tr!(
                    "ed-tools-image-unavailable",
                    "Image unavailable: { $error }",
                    error = error
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::TempDir;

    #[test]
    fn cached_textures_are_reused_until_the_file_mtime_changes() {
        let root = TempDir::new("tool-view-cache");
        let file = root.path().join("image.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]))
            .save(&file)
            .expect("png");
        let roots = [root.path().to_path_buf()];
        let ctx = egui::Context::default();
        let mut cache = ImageCache::default();
        assert!(
            cache
                .texture(&ctx, &roots, "image.png")
                .expect("queued")
                .is_none()
        );
        let decoded = cache
            .worker
            .as_ref()
            .expect("worker")
            .receive
            .lock()
            .expect("rx")
            .recv()
            .expect("decoded");
        cache.install(&ctx, decoded);
        let texture = cache
            .texture(&ctx, &roots, "image.png")
            .expect("cached")
            .expect("texture");
        for _ in 0..4 {
            assert_eq!(
                cache
                    .texture(&ctx, &roots, "image.png")
                    .expect("cached")
                    .expect("texture")
                    .id(),
                texture.id()
            );
            assert!(cache.pending.is_empty());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&file, root.path().join("alias.png")).expect("alias");
            assert_eq!(
                cache
                    .texture(&ctx, &roots, "alias.png")
                    .expect("alias")
                    .expect("cached")
                    .id(),
                texture.id()
            );
            assert!(cache.pending.is_empty());
        }
        let old = key(&roots, "image.png").expect("key");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("file")
            .set_times(
                std::fs::FileTimes::new().set_modified(old.modified + std::time::Duration::from_secs(2)),
            )
            .expect("mtime");
        assert!(
            cache
                .texture(&ctx, &roots, "image.png")
                .expect("queued")
                .is_none()
        );
        let decoded = cache
            .worker
            .as_ref()
            .expect("worker")
            .receive
            .lock()
            .expect("rx")
            .recv()
            .expect("decoded");
        cache.install(&ctx, decoded);
        let replacement = cache
            .texture(&ctx, &roots, "image.png")
            .expect("cached")
            .expect("texture");
        assert_ne!(texture.id(), replacement.id());
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn decode_jobs_run_on_a_worker_and_complete_without_ui_polling() {
        let root = TempDir::new("tool-view-worker");
        let file = root.path().join("image.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]))
            .save(&file)
            .expect("png");
        let roots = vec![root.path().to_path_buf()];
        let key = key(&roots, "image.png").expect("key");
        let mut cache = ImageCache::default();
        cache.start().expect("worker");
        let worker = cache.worker.as_ref().expect("worker");
        worker
            .send
            .send(Job {
                key: key.clone(),
                roots,
                ctx: egui::Context::default(),
            })
            .expect("job");
        let decoded = worker.receive.lock().expect("receiver").recv().expect("decoded");
        assert_ne!(decoded.thread, std::thread::current().id());
        assert_eq!(decoded.key, key);
        assert_eq!(decoded.result.expect("pixels").size, [1, 1]);
    }

    #[test]
    fn image_paths_confine_to_project_or_own_tool_folder() {
        let project = TempDir::new("tool-view-project");
        let tool = TempDir::new("tool-view-own");
        let other = TempDir::new("tool-view-other");
        let roots = [project.path().to_path_buf(), tool.path().to_path_buf()];
        std::fs::write(project.path().join("a.png"), b"image").expect("project image");
        std::fs::write(tool.path().join("a.png"), b"image").expect("own image");
        std::fs::write(other.path().join("secret"), b"secret").expect("other image");
        assert!(resolve(&roots, "a.png").is_ok());
        assert!(resolve(&roots, &tool.path().join("a.png").to_string_lossy()).is_ok());
        for path in [
            "../secret",
            "a/../../secret",
            r"..\secret",
            r"C:\outside\x",
            r"\\server\share\x",
            "a.png:stream",
            "NUL.png",
        ] {
            assert!(resolve(&roots, path).is_err(), "{path}");
        }
        assert!(resolve(&roots, &other.path().join("secret").to_string_lossy()).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(other.path(), project.path().join("escape")).expect("symlink");
            assert!(resolve(&roots, "escape/secret").is_err());
        }
    }

    #[test]
    fn image_decoding_handles_extensionless_files_and_enforces_dimension_limits() {
        let root = TempDir::new("tool-view-image-limits");
        let small = root.path().join("small.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]))
            .save(&small)
            .expect("png");
        std::fs::rename(&small, root.path().join("extensionless")).expect("rename");
        let roots = [root.path().to_path_buf()];
        assert!(decode(&roots, &key(&roots, "extensionless").expect("key")).is_ok());
        let thumbnail = root.path().join("thumbnail.png");
        image::RgbaImage::from_pixel(THUMB_SIDE * 2, 2, image::Rgba([0, 0, 0, 255]))
            .save(&thumbnail)
            .expect("png");
        assert_eq!(
            decode(&roots, &key(&roots, "thumbnail.png").expect("key"))
                .expect("thumbnail")
                .size,
            [THUMB_SIDE as usize, 1]
        );
        let large = root.path().join("large.png");
        image::RgbaImage::from_pixel(MAX_SIDE + 1, 1, image::Rgba([0, 0, 0, 255]))
            .save(&large)
            .expect("png");
        assert!(decode(&roots, &key(&roots, "large.png").expect("key")).is_err());
    }

    #[test]
    fn worker_decode_is_keyed_by_path_and_mtime_and_rechecks_symlinks() {
        let root = TempDir::new("tool-view-decode");
        let file = root.path().join("image.png");
        image::RgbaImage::from_pixel(2, 1, image::Rgba([1, 2, 3, 255]))
            .save(&file)
            .expect("png");
        let roots = [root.path().to_path_buf()];
        let first = key(&roots, "image.png").expect("key");
        let pixels = decode(&roots, &first).expect("decoded");
        assert_eq!(pixels.size, [2, 1]);
        let metadata = std::fs::File::options().write(true).open(&file).expect("file");
        let later = first.modified + std::time::Duration::from_secs(2);
        metadata
            .set_times(std::fs::FileTimes::new().set_modified(later))
            .expect("mtime");
        let second = key(&roots, "image.png").expect("new key");
        assert_ne!(first, second);
        assert!(decode(&roots, &first).is_err(), "stale job refused");
        assert!(decode(&roots, &second).is_ok());
        #[cfg(unix)]
        {
            let outside = TempDir::new("tool-view-decode-outside");
            std::fs::rename(&file, outside.path().join("secret.png")).expect("move");
            std::os::unix::fs::symlink(outside.path().join("secret.png"), &file).expect("swap");
            assert!(decode(&roots, &second).is_err(), "replaced path refused");
        }
    }
}
