// SPDX-License-Identifier: MPL-2.0
//! Overlay pass hook: lets an engine crate (the runtime UI, `specs/18` § 3) draw on top of every
//! window frame, after the scene draw / clear and before screenshot readback and present.
//!
//! The renderer itself stays UI-agnostic: it only knows "someone may want to append draw commands
//! to this frame". `regia_ui` installs its overlay renderer through [`WindowOverlay::set`] when
//! its plugin is built; other passes (the quick draw layer, `regia_quick`; the 2D toolkit's
//! sprite/tilemap pass, `regia_2d`) add ordered layers with [`WindowOverlay::insert`] or
//! [`WindowOverlay::insert_shared`]. Layers draw in ascending order; the UI is order
//! [`WindowOverlay::UI_ORDER`].

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use regia_app::prelude::*;

use crate::RenderDevice;

/// Draws over a window frame. `view` is the frame's texture view (`format`, `width`×`height`).
pub trait OverlayDraw: Send {
    /// Records draw commands into `encoder`.
    fn draw(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    );

    /// [`Self::draw`] with the texture behind `view`, for passes that read the frame drawn so
    /// far (the UI's backdrop blur copies from it). Only called when the target is known; the
    /// texture's usage may lack `COPY_SRC` (then such passes fall back). The default ignores
    /// the texture.
    #[allow(clippy::too_many_arguments)]
    fn draw_with_target(
        &mut self,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        target: &wgpu::Texture,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        let _ = target;
        self.draw(device, encoder, view, format, width, height);
    }

    /// Builds whatever [`Self::draw`] would compile for `format` (pipelines, bind groups), so the
    /// first frame that draws this layer creates nothing. Called on a warm worker by the boot
    /// tier ([`crate::PipelineWarmQueue`]); the default does nothing.
    fn warm(&mut self, device: &RenderDevice, format: wgpu::TextureFormat) {
        let _ = (device, format);
    }

    /// [`Self::draw`] for one window (ADR-10470).
    ///
    /// The default ignores `window` and calls [`Self::draw`]. A layer that keeps a list per
    /// window overrides this and draws only that window's list.
    #[allow(clippy::too_many_arguments)]
    fn draw_for_window(
        &mut self,
        window: crate::draw2d_windows::Draw2dWindowId,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        let _ = window;
        self.draw(device, encoder, view, format, width, height);
    }

    /// [`Self::draw_for_window`] with the optional frame target texture and whether `window` is
    /// the primary window (ADR-13679).
    ///
    /// The default ignores `is_primary` and `target` and calls [`Self::draw_for_window`], so any
    /// layer that overrides [`Self::draw_for_window`] receives the window id automatically.
    /// Layers that read `target` (the runtime UI backdrop blur) or also paint an unscoped list on
    /// the primary window (`Draw2dPass`) override this method.
    #[allow(clippy::too_many_arguments)]
    fn draw_for_window_with_target(
        &mut self,
        window: crate::draw2d_windows::Draw2dWindowId,
        is_primary: bool,
        device: &RenderDevice,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        target: Option<&wgpu::Texture>,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) {
        let _ = (is_primary, target);
        self.draw_for_window(window, device, encoder, view, format, width, height);
    }

    /// When true, this layer always receives the window view. The default is false: if a virtual
    /// target redirect is set, the layer draws into that target instead, at the redirect's size.
    /// The sprite pass and its letterbox blit return true so the window blit is not redirected
    /// into itself.
    fn draws_on_window(&self) -> bool {
        false
    }
}

/// A color target later overlay layers should draw into, instead of the window.
///
/// The 2D pass sets this when UI is drawn into the virtual pixel target. The recorder clones it
/// and drops the cell before `draw`, because that draw may replace the redirect.
#[derive(Clone)]
pub struct OverlayRedirect {
    /// The virtual color view.
    pub view: Arc<wgpu::TextureView>,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The view's format. A mismatch with the window keeps the window view.
    pub format: wgpu::TextureFormat,
}

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static OVERLAY_REDIRECT: RefCell<Option<OverlayRedirect>> = const { RefCell::new(None) };
}

/// Points later overlay layers at `redirect` until [`clear_overlay_redirect`].
pub fn set_overlay_redirect(redirect: OverlayRedirect) {
    OVERLAY_REDIRECT.with(|cell| *cell.borrow_mut() = Some(redirect));
}

/// Drops the virtual-target redirect. Later layers draw into the window.
pub fn clear_overlay_redirect() {
    OVERLAY_REDIRECT.with(|cell| *cell.borrow_mut() = None);
}

fn cloned_redirect() -> Option<OverlayRedirect> {
    OVERLAY_REDIRECT.with(|cell| cell.borrow().clone())
}

/// Pixel size UI layout should use when the 2D pass draws UI into the virtual target.
///
/// `size` of `None` keeps the window size. Layout reads this in `PreUpdate`; the overlay redirect
/// is only known later, at draw time.
#[derive(Resource, Clone, Debug, Default)]
pub struct VirtualUiPixels {
    /// Virtual width and height, or `None` to follow the window.
    pub size: Option<[u32; 2]>,
}

/// A shared overlay pass.
pub type SharedOverlay = Arc<Mutex<Box<dyn OverlayDraw>>>;

/// One installed overlay layer.
struct OverlayLayer {
    order: i32,
    name: &'static str,
    draw: SharedOverlay,
}

/// The registered overlay passes, run by `render_windows` for every window, every frame, in
/// ascending order.
///
/// Shared (not `ResMut`-owned) so the owner crate can keep a handle to the same state.
#[derive(Resource, Default)]
pub struct WindowOverlay {
    layers: Vec<OverlayLayer>,
}

impl WindowOverlay {
    /// Order of the runtime UI layer ([`Self::set`]). Lower orders draw first (underneath).
    pub const UI_ORDER: i32 = 0;

    /// Installs `overlay` as the UI overlay pass (name `"ui"`, [`Self::UI_ORDER`]), replacing any
    /// previous one.
    pub fn set(&mut self, overlay: Box<dyn OverlayDraw>) {
        self.insert(Self::UI_ORDER, "ui", overlay);
    }

    /// Installs `overlay` as layer `name` drawn at `order` (replacing a layer of the same name).
    /// Returns the shared handle.
    pub fn insert(&mut self, order: i32, name: &'static str, overlay: Box<dyn OverlayDraw>) -> SharedOverlay {
        let draw: SharedOverlay = Arc::new(Mutex::new(overlay));
        self.insert_shared(order, name, draw.clone());
        draw
    }

    /// Installs an already shared pass as layer `name` at `order` (replacing a layer of the same
    /// name); the owner keeps its own handle to the same state (the 2D toolkit's sprite pass).
    pub fn insert_shared(&mut self, order: i32, name: &'static str, draw: SharedOverlay) {
        self.layers.retain(|layer| layer.name != name);
        let at = self.layers.partition_point(|layer| layer.order <= order);
        self.layers.insert(at, OverlayLayer { order, name, draw });
    }

    /// Removes layer `name`; true when it was installed.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.layers.len();
        self.layers.retain(|layer| layer.name != name);
        self.layers.len() != before
    }

    /// True when any overlay pass is installed.
    pub fn is_set(&self) -> bool {
        !self.layers.is_empty()
    }

    /// The installed layers' shared handles in draw order (warm jobs hold them on a worker).
    pub fn shared_layers(&self) -> Vec<SharedOverlay> {
        self.layers.iter().map(|layer| layer.draw.clone()).collect()
    }

    /// The installed layer names in draw order.
    pub fn layer_names(&self) -> Vec<&'static str> {
        self.layers.iter().map(|layer| layer.name).collect()
    }

    /// The installed layers' names and shared handles in draw order, without collecting them.
    pub(crate) fn layers(&self) -> impl Iterator<Item = (&'static str, &SharedOverlay)> {
        self.layers.iter().map(|layer| (layer.name, &layer.draw))
    }
}

/// Records the installed overlay (if any) into `encoder`. Callers must submit the encoder after the
/// clear/scene pass in the **same** submission so the surface texture stays writable across passes
/// (a separate submit after clear was observed to leave screenshots showing only the clear colour
/// on some Vulkan drivers). `target` is the texture behind `view` when it is known: passes that read
/// the frame so far (the UI backdrop blur) copy from it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_overlay_on(
    overlay: &WindowOverlay,
    device: &RenderDevice,
    encoder: &mut wgpu::CommandEncoder,
    target: Option<&wgpu::Texture>,
    view: &wgpu::TextureView,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) {
    record_overlay_filtered(
        overlay,
        device,
        encoder,
        view,
        target,
        format,
        width,
        height,
        |_| true,
    );
}

/// Records the installed overlay (if any) for `window` into `encoder`, passing `window` and
/// `is_primary` to [`OverlayDraw::draw_for_window_with_target`] (ADR-13679).
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_overlay_for_window(
    overlay: &WindowOverlay,
    window: crate::draw2d_windows::Draw2dWindowId,
    is_primary: bool,
    device: &RenderDevice,
    encoder: &mut wgpu::CommandEncoder,
    target: Option<&wgpu::Texture>,
    view: &wgpu::TextureView,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) {
    record_overlay_filtered_for_window(
        overlay,
        Some((window, is_primary)),
        device,
        encoder,
        view,
        target,
        format,
        width,
        height,
        |_| true,
    );
}

/// [`record_overlay_on`] for the layers whose name `keep` accepts (render-out draws only the UI).
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_overlay_filtered(
    overlay: &WindowOverlay,
    device: &RenderDevice,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    target: Option<&wgpu::Texture>,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    keep: impl Fn(&str) -> bool,
) {
    record_overlay_filtered_for_window(
        overlay, None, device, encoder, view, target, format, width, height, keep,
    );
}

#[allow(clippy::too_many_arguments)]
fn record_overlay_filtered_for_window(
    overlay: &WindowOverlay,
    window: Option<(crate::draw2d_windows::Draw2dWindowId, bool)>,
    device: &RenderDevice,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    target: Option<&wgpu::Texture>,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    keep: impl Fn(&str) -> bool,
) {
    for layer in overlay.layers.iter().filter(|layer| keep(layer.name)) {
        // Spec 54: the layer's name (`ui` for the runtime UI) is its breadcrumb pass name.
        let _crumb = crate::breadcrumbs::frame_pass(layer.name);
        let Ok(mut draw) = layer.draw.lock() else {
            tracing::warn!(target: "regia_render", "overlay {} lock poisoned; skipping it", layer.name);
            continue;
        };
        // Clone the redirect and drop the cell before `draw`: the sprite pass sets the redirect
        // from inside its own draw, and a borrowed cell would deadlock that write.
        let redirected = if draw.draws_on_window() {
            None
        } else {
            cloned_redirect().filter(|redirect| redirect.format == format)
        };
        let (width, height) = match redirected.as_ref() {
            Some(redirect) => (redirect.width, redirect.height),
            None => (width, height),
        };
        let redirected_view = redirected.as_ref().map(|redirect| redirect.view.as_ref());
        let view = redirected_view.unwrap_or(view);
        // `target` is always the texture behind `view`: the window's has another size, and the
        // virtual image is not in it yet.
        let target = redirected_view.map(wgpu::TextureView::texture).or(target);
        match window {
            Some((window_id, is_primary)) => draw.draw_for_window_with_target(
                window_id, is_primary, device, encoder, view, target, format, width, height,
            ),
            None => match target {
                Some(texture) => draw.draw_with_target(device, encoder, view, texture, format, width, height),
                None => draw.draw(device, encoder, view, format, width, height),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Noop;
    impl OverlayDraw for Noop {
        fn draw(
            &mut self,
            _: &RenderDevice,
            _: &mut wgpu::CommandEncoder,
            _: &wgpu::TextureView,
            _: wgpu::TextureFormat,
            _: u32,
            _: u32,
        ) {
        }
    }

    #[test]
    fn layers_draw_in_order_and_replace_by_name() {
        let mut overlay = WindowOverlay::default();
        assert!(!overlay.is_set());
        overlay.set(Box::new(Noop));
        overlay.insert(-10, "quick", Box::new(Noop));
        overlay.insert(10, "stats", Box::new(Noop));
        overlay.set(Box::new(Noop));
        assert_eq!(overlay.layer_names(), ["quick", "ui", "stats"]);
        assert!(overlay.remove("stats"));
        assert!(!overlay.remove("stats"));
        assert_eq!(overlay.layer_names(), ["quick", "ui"]);
    }

    #[test]
    fn record_overlay_for_window_routes_window_id_primary_and_target() {
        use crate::draw2d_windows::Draw2dWindowId;

        #[derive(Debug, PartialEq, Eq)]
        enum Call {
            Draw,
            DrawWithTarget,
            DrawForWindow(Draw2dWindowId),
            DrawForWindowWithTarget(Draw2dWindowId, bool, bool),
        }

        struct WindowOnlyLayer(Arc<Mutex<Vec<Call>>>);
        impl OverlayDraw for WindowOnlyLayer {
            fn draw(
                &mut self,
                _: &RenderDevice,
                _: &mut wgpu::CommandEncoder,
                _: &wgpu::TextureView,
                _: wgpu::TextureFormat,
                _: u32,
                _: u32,
            ) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Call::Draw);
            }

            fn draw_with_target(
                &mut self,
                _: &RenderDevice,
                _: &mut wgpu::CommandEncoder,
                _: &wgpu::TextureView,
                _: &wgpu::Texture,
                _: wgpu::TextureFormat,
                _: u32,
                _: u32,
            ) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Call::DrawWithTarget);
            }

            fn draw_for_window(
                &mut self,
                window: Draw2dWindowId,
                _: &RenderDevice,
                _: &mut wgpu::CommandEncoder,
                _: &wgpu::TextureView,
                _: wgpu::TextureFormat,
                _: u32,
                _: u32,
            ) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Call::DrawForWindow(window));
            }
        }

        struct FullWindowLayer(Arc<Mutex<Vec<Call>>>);
        impl OverlayDraw for FullWindowLayer {
            fn draw(
                &mut self,
                _: &RenderDevice,
                _: &mut wgpu::CommandEncoder,
                _: &wgpu::TextureView,
                _: wgpu::TextureFormat,
                _: u32,
                _: u32,
            ) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Call::Draw);
            }

            fn draw_for_window_with_target(
                &mut self,
                window: Draw2dWindowId,
                is_primary: bool,
                _: &RenderDevice,
                _: &mut wgpu::CommandEncoder,
                _: &wgpu::TextureView,
                target: Option<&wgpu::Texture>,
                _: wgpu::TextureFormat,
                _: u32,
                _: u32,
            ) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Call::DrawForWindowWithTarget(
                        window,
                        is_primary,
                        target.is_some(),
                    ));
            }
        }

        let device = crate::test_device();
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let tex = device.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("overlay window routing test"),
            size: wgpu::Extent3d {
                width: 8,
                height: 8,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());

        let log_win = Arc::new(Mutex::new(Vec::new()));
        let log_full = Arc::new(Mutex::new(Vec::new()));
        let mut overlay = WindowOverlay::default();
        overlay.insert(-10, "window_only", Box::new(WindowOnlyLayer(log_win.clone())));
        overlay.insert(0, "full", Box::new(FullWindowLayer(log_full.clone())));

        let win_a = Draw2dWindowId::from_raw(101);
        let win_b = Draw2dWindowId::from_raw(202);
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("overlay routing test"),
            });
        record_overlay_for_window(
            &overlay,
            win_a,
            true,
            &device,
            &mut encoder,
            Some(&tex),
            &view,
            format,
            8,
            8,
        );
        record_overlay_for_window(
            &overlay,
            win_b,
            false,
            &device,
            &mut encoder,
            None,
            &view,
            format,
            8,
            8,
        );
        record_overlay_on(&overlay, &device, &mut encoder, Some(&tex), &view, format, 8, 8);
        let _ = encoder.finish();

        assert_eq!(
            *log_win.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![
                Call::DrawForWindow(win_a),
                Call::DrawForWindow(win_b),
                Call::DrawWithTarget,
            ]
        );
        assert_eq!(
            *log_full.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![
                Call::DrawForWindowWithTarget(win_a, true, true),
                Call::DrawForWindowWithTarget(win_b, false, false),
                Call::Draw,
            ]
        );
    }

    /// A layer that draws into the virtual target reads the frame so far from that target. The
    /// window's texture has another size and does not hold the virtual image yet.
    #[test]
    fn a_redirected_layer_reads_the_target_it_draws_into() {
        use crate::draw2d_windows::Draw2dWindowId;

        /// The size of the texture a layer may read, and of the target it draws into.
        type Sizes = ([u32; 2], [u32; 2]);
        /// Notes the [`Sizes`] of each draw; the flag keeps the layer on the window.
        struct Reader(Arc<Mutex<Vec<Sizes>>>, bool);
        impl OverlayDraw for Reader {
            fn draw(
                &mut self,
                _: &RenderDevice,
                _: &mut wgpu::CommandEncoder,
                _: &wgpu::TextureView,
                _: wgpu::TextureFormat,
                _: u32,
                _: u32,
            ) {
                panic!("the texture behind the view is known");
            }

            fn draw_with_target(
                &mut self,
                _: &RenderDevice,
                _: &mut wgpu::CommandEncoder,
                view: &wgpu::TextureView,
                target: &wgpu::Texture,
                _: wgpu::TextureFormat,
                width: u32,
                height: u32,
            ) {
                assert_eq!(view.texture(), target, "the texture behind the view");
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(([target.width(), target.height()], [width, height]));
            }

            fn draw_for_window_with_target(
                &mut self,
                _: Draw2dWindowId,
                _: bool,
                device: &RenderDevice,
                encoder: &mut wgpu::CommandEncoder,
                view: &wgpu::TextureView,
                target: Option<&wgpu::Texture>,
                format: wgpu::TextureFormat,
                width: u32,
                height: u32,
            ) {
                let target = target.expect("the texture behind the view is known");
                self.draw_with_target(device, encoder, view, target, format, width, height);
            }

            fn draws_on_window(&self) -> bool {
                self.1
            }
        }

        let device = crate::test_device();
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let texture = |width, height| {
            device.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("overlay redirect test"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let (window, screen) = (texture(64, 32), texture(16, 8));
        let window_view = window.create_view(&wgpu::TextureViewDescriptor::default());
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let mut overlay = WindowOverlay::default();
        overlay.insert(-10, "sprites", Box::new(Reader(sizes.clone(), true)));
        overlay.set(Box::new(Reader(sizes.clone(), false)));
        set_overlay_redirect(OverlayRedirect {
            view: Arc::new(screen.create_view(&wgpu::TextureViewDescriptor::default())),
            width: 16,
            height: 8,
            format,
        });
        let mut encoder = device.device.create_command_encoder(&Default::default());
        record_overlay_for_window(
            &overlay,
            Draw2dWindowId::from_raw(7),
            true,
            &device,
            &mut encoder,
            Some(&window),
            &window_view,
            format,
            64,
            32,
        );
        record_overlay_on(
            &overlay,
            &device,
            &mut encoder,
            Some(&window),
            &window_view,
            format,
            64,
            32,
        );
        clear_overlay_redirect();
        let (on_window, on_screen) = (([64, 32], [64, 32]), ([16, 8], [16, 8]));
        assert_eq!(
            *sizes.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            [on_window, on_screen, on_window, on_screen]
        );
    }
}
