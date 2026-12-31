// SPDX-License-Identifier: MPL-2.0
//! Pictures that are not project assets, decoded on a background thread (ADR-16857): the samples
//! window's previews and the project browser's thumbnails.
//!
//! [`picture`] answers at once with the texture, or `None` while the file is on its way and for a
//! file that cannot be shown; the panel draws its letter tile then. Each file is read once per egui
//! context: the texture (or the failure) stays until the context goes. Project assets go through
//! [`crate::thumb_cache::ThumbCache`] instead, which caches on disk and follows edits.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Edge of a loaded picture, in pixels.
pub const PICTURE_PX: u32 = 128;

enum Picture {
    Loading,
    Ready(egui::TextureHandle),
    /// Not readable or not a picture.
    Failed,
}

#[derive(Default)]
struct State {
    pictures: HashMap<PathBuf, Picture>,
    /// Files not decoded yet, in the order they were asked for.
    queue: VecDeque<PathBuf>,
    /// Whether a thread is working through `queue`.
    running: bool,
}

/// The loader of one egui context, kept in its memory.
#[derive(Clone, Default)]
struct Loader(Arc<Mutex<State>>);

impl Loader {
    fn of(ctx: &egui::Context) -> Self {
        ctx.data_mut(|data| {
            data.get_temp_mut_or_default::<Self>(egui::Id::new("picture_loader"))
                .clone()
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next file to decode. With none left the thread is no longer `running`, decided under
    /// the lock [`picture`] queues under, so a file is never queued behind a thread that leaves.
    fn next(&self) -> Option<PathBuf> {
        let mut state = self.lock();
        let next = state.queue.pop_front();
        state.running = next.is_some();
        next
    }

    fn work(&self, ctx: &egui::Context) {
        while let Some(path) = self.next() {
            let _span = tracing::info_span!(target: "regia_editor", "picture_load").entered();
            let picture = match crate::thumb_cache::make_texture_thumb(&path, PICTURE_PX) {
                Ok(rgba) => {
                    let side = PICTURE_PX as usize;
                    Picture::Ready(ctx.load_texture(
                        format!("picture:{}", path.display()),
                        egui::ColorImage::from_rgba_unmultiplied([side, side], &rgba),
                        egui::TextureOptions::LINEAR,
                    ))
                }
                Err(err) => {
                    tracing::debug!(target: "regia_editor", "picture: {err}");
                    Picture::Failed
                }
            };
            self.lock().pictures.insert(path, picture);
            ctx.request_repaint();
        }
    }
}

/// The picture at `source` (an absolute path), shrunk to fit [`PICTURE_PX`]. Never blocks: the
/// first call starts loading it and `ctx` repaints when it is there.
pub fn picture(ctx: &egui::Context, source: &Path) -> Option<egui::TextureHandle> {
    let loader = Loader::of(ctx);
    let mut state = loader.lock();
    match state.pictures.get(source) {
        Some(Picture::Ready(texture)) => return Some(texture.clone()),
        Some(Picture::Loading | Picture::Failed) => return None,
        None => {}
    }
    state.pictures.insert(source.to_path_buf(), Picture::Loading);
    state.queue.push_back(source.to_path_buf());
    if state.running {
        return None;
    }
    let worker = loader.clone();
    let worker_ctx = ctx.clone();
    match std::thread::Builder::new()
        .name("regia-pictures".to_string())
        .spawn(move || worker.work(&worker_ctx))
    {
        Ok(_) => state.running = true,
        Err(err) => {
            tracing::warn!(target: "regia_editor", "picture thread: {err}; {} is not shown", source.display());
            state.queue.clear();
            state.pictures.insert(source.to_path_buf(), Picture::Failed);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Waits until `source` is no longer loading.
    fn settle(ctx: &egui::Context, source: &Path) {
        let end = Instant::now() + Duration::from_secs(60);
        while matches!(
            Loader::of(ctx).lock().pictures.get(source),
            Some(Picture::Loading)
        ) {
            assert!(Instant::now() < end, "{} never settled", source.display());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn pictures_decode_on_the_background_thread_and_only_once() {
        let dir = regia_test_utils::unique_temp_dir("picture_loader");
        let files: Vec<PathBuf> = (0..12).map(|i| dir.join(format!("{i}.png"))).collect();
        for file in &files {
            image::RgbaImage::from_pixel(8, 4, image::Rgba([255, 0, 0, 255]))
                .save(file)
                .expect("picture");
        }
        let ctx = egui::Context::default();
        let before = crate::thumb_cache::decodes_on_this_thread();
        for file in &files {
            let _ = picture(&ctx, file);
        }
        for file in &files {
            settle(&ctx, file);
            let texture = picture(&ctx, file).expect("loaded");
            assert_eq!(texture.size(), [PICTURE_PX as usize; 2]);
        }
        assert_eq!(
            crate::thumb_cache::decodes_on_this_thread(),
            before,
            "nothing decoded on the calling thread"
        );
        // Read once: the texture outlives the file.
        std::fs::remove_file(&files[0]).expect("remove");
        assert!(picture(&ctx, &files[0]).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_is_no_picture_is_none_and_the_next_one_still_loads() {
        let dir = regia_test_utils::unique_temp_dir("picture_loader_bad");
        let (bad, good) = (dir.join("bad.png"), dir.join("good.png"));
        std::fs::write(&bad, b"not a picture").expect("bad file");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 255, 0, 255]))
            .save(&good)
            .expect("picture");
        let ctx = egui::Context::default();
        assert!(picture(&ctx, &bad).is_none());
        settle(&ctx, &bad);
        assert!(picture(&ctx, &bad).is_none());
        // The first thread may have left by now: the next file starts another.
        assert!(picture(&ctx, &good).is_none());
        settle(&ctx, &good);
        assert!(picture(&ctx, &good).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
