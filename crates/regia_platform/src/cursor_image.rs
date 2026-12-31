// SPDX-License-Identifier: MPL-2.0
//! Custom OS cursor images ([`Window::cursor_image`](crate::Window::cursor_image)), the OS half.
//!
//! `apply_window_changes` queues each window's image change in [`PendingCursorImages`]; the
//! runner applies the queue after the frame's update, because creating an OS cursor needs the
//! active event loop, which systems never see. Created cursors are cached by image content, so a
//! game that switches between a few images (a crosshair and a hand) uploads each once.

use std::collections::HashMap;

use regia_app::prelude::*;

use crate::window::{CursorCalls, CursorImage};

/// Cursor image changes `apply_window_changes` found this frame, applied by the runner: the window
/// and its new image (`None`: back to the default arrow).
#[derive(Resource, Default)]
pub(crate) struct PendingCursorImages(pub(crate) Vec<(Entity, Option<CursorImage>)>);

/// Distinct images kept as created OS cursors. Past this the cache starts over: a game animating
/// its cursor through many frames would otherwise hold every frame's OS cursor forever.
pub(crate) const CURSOR_CACHE_CAP: usize = 16;

/// Created OS cursors by image content.
pub(crate) struct CursorImageCache<C> {
    cursors: HashMap<CursorImage, C>,
}

impl<C> Default for CursorImageCache<C> {
    fn default() -> Self {
        Self {
            cursors: HashMap::new(),
        }
    }
}

impl<C> CursorImageCache<C> {
    /// Cached images.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.cursors.len()
    }
}

/// What applying a cursor image needs from the OS, so the cache and call counting are tested
/// without a display.
pub(crate) trait CursorBackend<W> {
    /// The OS cursor handle a created image becomes.
    type Cursor: Clone;
    /// Creates an OS cursor from `image`.
    ///
    /// # Errors
    /// The OS's reason when it refuses the image.
    fn create(&mut self, image: &CursorImage) -> Result<Self::Cursor, String>;
    /// Shows `cursor` over `window`.
    fn set_custom(&mut self, window: &W, cursor: Self::Cursor);
    /// Shows the default arrow over `window`.
    fn set_default(&mut self, window: &W);
}

/// Applies queued image changes in order: a custom image is created once per distinct image
/// (cached) and set on its window; `None`, or an image the OS refuses, sets the default arrow.
/// Counts the calls in `calls`.
pub(crate) fn apply_cursor_images<W, B: CursorBackend<W>>(
    requests: Vec<(W, Option<CursorImage>)>,
    cache: &mut CursorImageCache<B::Cursor>,
    backend: &mut B,
    calls: &mut CursorCalls,
) {
    for (window, image) in requests {
        let cursor = match image {
            None => None,
            Some(image) => match cache.cursors.get(&image) {
                Some(cursor) => Some(cursor.clone()),
                None => match backend.create(&image) {
                    Ok(cursor) => {
                        calls.image_creates += 1;
                        if cache.cursors.len() >= CURSOR_CACHE_CAP {
                            cache.cursors.clear();
                        }
                        cache.cursors.insert(image, cursor.clone());
                        Some(cursor)
                    }
                    Err(reason) => {
                        tracing::warn!(
                            target: "regia_platform",
                            code = "cursor_image_refused",
                            "the OS refused a {:?} cursor image: {reason}",
                            image.size()
                        );
                        None
                    }
                },
            },
        };
        calls.image_calls += 1;
        calls.last_image_custom = cursor.is_some();
        match cursor {
            Some(cursor) => backend.set_custom(&window, cursor),
            None => backend.set_default(&window),
        }
    }
}

/// The real backend: winit's custom cursors on the active event loop.
pub(crate) struct WinitCursors<'a> {
    pub(crate) event_loop: &'a winit::event_loop::ActiveEventLoop,
}

impl CursorBackend<std::sync::Arc<winit::window::Window>> for WinitCursors<'_> {
    type Cursor = winit::window::CustomCursor;

    fn create(&mut self, image: &CursorImage) -> Result<Self::Cursor, String> {
        // `CursorImage::new` caps each side at 256, so every value fits in u16.
        let narrow = |v: u32| u16::try_from(v).map_err(|_| format!("{v} does not fit in u16"));
        let (w, h) = image.size();
        let (x, y) = image.hotspot();
        let source = winit::window::CustomCursor::from_rgba(
            image.rgba().to_vec(),
            narrow(w)?,
            narrow(h)?,
            narrow(x)?,
            narrow(y)?,
        )
        .map_err(|err| err.to_string())?;
        Ok(self.event_loop.create_custom_cursor(source))
    }

    fn set_custom(&mut self, window: &std::sync::Arc<winit::window::Window>, cursor: Self::Cursor) {
        window.set_cursor(cursor);
    }

    fn set_default(&mut self, window: &std::sync::Arc<winit::window::Window>) {
        window.set_cursor(winit::window::CursorIcon::Default);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records the OS calls; cursors are numbered in creation order.
    #[derive(Default)]
    struct FakeOs {
        created: Vec<(u32, u32)>,
        refuse: bool,
        // (window, Some(cursor) | None for default)
        sets: Vec<(u8, Option<usize>)>,
    }

    impl CursorBackend<u8> for FakeOs {
        type Cursor = usize;
        fn create(&mut self, image: &CursorImage) -> Result<usize, String> {
            if self.refuse {
                return Err("refused".into());
            }
            self.created.push(image.size());
            Ok(self.created.len() - 1)
        }
        fn set_custom(&mut self, window: &u8, cursor: usize) {
            self.sets.push((*window, Some(cursor)));
        }
        fn set_default(&mut self, window: &u8) {
            self.sets.push((*window, None));
        }
    }

    fn image(side: u32, shade: u8) -> CursorImage {
        let bytes = vec![shade; (side * side * 4) as usize];
        CursorImage::new(bytes, (side, side), (side / 2, side / 2)).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn a_32x32_image_creates_one_os_cursor_and_clearing_restores_the_default() {
        let mut os = FakeOs::default();
        let mut cache = CursorImageCache::default();
        let mut calls = CursorCalls::default();
        let crosshair = image(32, 200);
        apply_cursor_images(
            vec![(1u8, Some(crosshair.clone()))],
            &mut cache,
            &mut os,
            &mut calls,
        );
        assert_eq!(os.created, vec![(32, 32)], "one platform custom cursor");
        assert_eq!(os.sets, vec![(1, Some(0))]);
        assert_eq!(
            (calls.image_creates, calls.image_calls, calls.last_image_custom),
            (1, 1, true)
        );

        apply_cursor_images(vec![(1u8, None)], &mut cache, &mut os, &mut calls);
        assert_eq!(os.sets.last(), Some(&(1, None)), "the default arrow is back");
        assert_eq!(
            (calls.image_creates, calls.image_calls, calls.last_image_custom),
            (1, 2, false)
        );

        // The same pixels again, even in a fresh allocation, reuse the created cursor.
        let again = image(32, 200);
        apply_cursor_images(
            vec![(1u8, Some(again)), (2u8, Some(crosshair))],
            &mut cache,
            &mut os,
            &mut calls,
        );
        assert_eq!(os.created.len(), 1, "no second create for the same image");
        assert_eq!(&os.sets[2..], &[(1, Some(0)), (2, Some(0))]);
    }

    #[test]
    fn a_refused_image_falls_back_to_the_default_arrow() {
        let mut os = FakeOs {
            refuse: true,
            ..FakeOs::default()
        };
        let mut cache = CursorImageCache::default();
        let mut calls = CursorCalls::default();
        apply_cursor_images(vec![(3u8, Some(image(16, 9)))], &mut cache, &mut os, &mut calls);
        assert_eq!(os.sets, vec![(3, None)]);
        assert_eq!(cache.len(), 0, "a refusal is not cached");
        assert_eq!((calls.image_creates, calls.last_image_custom), (0, false));
    }

    #[test]
    fn the_cache_starts_over_past_its_cap() {
        let mut os = FakeOs::default();
        let mut cache = CursorImageCache::default();
        let mut calls = CursorCalls::default();
        let frames: Vec<_> = (0..=CURSOR_CACHE_CAP as u8)
            .map(|shade| (0u8, Some(image(8, shade))))
            .collect();
        apply_cursor_images(frames, &mut cache, &mut os, &mut calls);
        assert_eq!(os.created.len(), CURSOR_CACHE_CAP + 1);
        assert_eq!(cache.len(), 1, "the cache was cleared when full");
    }
}
