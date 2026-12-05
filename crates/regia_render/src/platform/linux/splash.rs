// SPDX-License-Identifier: MPL-2.0
//! Software submission to the same X11 drawable or Wayland surface as the swapchain.

use std::borrow::Cow;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd};
use std::sync::Arc;

use crate::boot::native::{Frame, PresentResult};
use regia_platform::OsWindow;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wgpu::rwh::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

/// A Wayland compositor can import the buffer on repaint, after acknowledging the commit.
#[derive(Default)]
pub(crate) enum NativeSubmission {
    #[default]
    Copied,
    Wayland {
        buffer: wl_buffer::WlBuffer,
        connection: Connection,
        /// The foreign display and surface remain valid until the buffer is destroyed.
        _window: Arc<OsWindow>,
    },
}

impl Drop for NativeSubmission {
    fn drop(&mut self) {
        if let Self::Wayland {
            buffer, connection, ..
        } = self
        {
            buffer.destroy();
            let _ = connection.flush();
        }
    }
}

#[allow(unsafe_code)]
pub(crate) fn present_native_splash(
    window: &Arc<OsWindow>,
    frame: &Frame,
) -> PresentResult<NativeSubmission> {
    let display = window.display_handle()?;
    let handle = window.window_handle()?;
    match (display.as_raw(), handle.as_raw()) {
        (RawDisplayHandle::Xlib(d), RawWindowHandle::Xlib(w)) => {
            let lib = x11_dl::xlib_xcb::Xlib_xcb::open()?;
            let display = d.display.ok_or("missing X11 display")?;
            // SAFETY: the borrowed window keeps its Display and XCB connection alive through the
            // checked requests. false leaves ownership and event processing with the event loop.
            let conn = unsafe {
                let ptr = (lib.XGetXCBConnection)(display.as_ptr().cast());
                if ptr.is_null() {
                    return Err("missing XCB connection".into());
                }
                x11rb::xcb_ffi::XCBConnection::from_raw_xcb_connection(ptr.cast(), false)?
            };
            x11_present(&conn, w.window.try_into()?, frame)?;
            Ok(NativeSubmission::Copied)
        }
        (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => {
            // SAFETY: winit owns this wl_display and wl_surface on the event thread. Both handle
            // borrows last through the roundtrip; this backend neither disconnects nor takes
            // ownership of the window surface.
            let (backend, id) = unsafe {
                (
                    wayland_client::backend::Backend::from_foreign_display(d.display.as_ptr().cast()),
                    wayland_client::backend::ObjectId::from_ptr(
                        wl_surface::WlSurface::interface(),
                        w.surface.as_ptr().cast(),
                    )?,
                )
            };
            let connection = Connection::from_backend(backend);
            let surface = wl_surface::WlSurface::from_id(&connection, id)?;
            wayland_present(window, &connection, &surface, frame)
        }
        _ => Err("unsupported native window handle".into()),
    }
}

fn x11_present(conn: &x11rb::xcb_ffi::XCBConnection, window: u32, frame: &Frame) -> PresentResult<()> {
    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::image::{BitsPerPixel, Image, ImageOrder, ScanlinePad};
    use x11rb::protocol::xproto::{ConnectionExt, CreateGCAux, GcontextWrapper, MapState, VisualClass};

    let attrs = conn.get_window_attributes(window)?.reply()?;
    let (depth, visual) = conn
        .setup()
        .roots
        .iter()
        .flat_map(|screen| &screen.allowed_depths)
        .find_map(|depth| {
            depth
                .visuals
                .iter()
                .find(|v| v.visual_id == attrs.visual)
                .map(|v| (depth.depth, v))
        })
        .ok_or("unknown X11 window visual")?;
    if attrs.map_state != MapState::VIEWABLE
        || visual.class != VisualClass::TRUE_COLOR
        || (visual.red_mask, visual.green_mask, visual.blue_mask) != (0xff0000, 0xff00, 0xff)
        || !matches!(depth, 24 | 32)
    {
        return Err("X11 window is unmapped or has an unsupported visual".into());
    }
    let order = if cfg!(target_endian = "little") {
        ImageOrder::LsbFirst
    } else {
        ImageOrder::MsbFirst
    };
    let image = Image::new(
        frame.width.try_into()?,
        frame.height.try_into()?,
        ScanlinePad::Pad32,
        depth,
        BitsPerPixel::B32,
        order,
        Cow::Borrowed(bytemuck::cast_slice(&frame.pixels)),
    )?;
    if frame.width as usize * 4 + 28 > conn.maximum_request_bytes() {
        return Err("X11 scanline exceeds the connection request limit".into());
    }
    let (gc, created) = GcontextWrapper::create_gc_and_get_cookie(conn, window, &CreateGCAux::new())?;
    created.check()?;
    // Image::put splits the upload to the server's maximum request size. Check all pieces before
    // recording the native present so a refused or partially delivered image gets the GPU fallback.
    for request in image.put(conn, window, gc.gcontext(), 0, 0)? {
        request.check()?;
    }
    Ok(())
}

struct ShmState;
wayland_client::delegate_noop!(ShmState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(ShmState: wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(ShmState: ignore wl_buffer::WlBuffer);
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ShmState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Creates anonymous backing storage whose descriptor the compositor can receive over its socket.
#[allow(unsafe_code)]
fn shm_file() -> std::io::Result<std::fs::File> {
    // SAFETY: the name is NUL-terminated. A successful call returns a new, owned file
    // descriptor that is transferred exactly once to File. A failed call returns no descriptor.
    unsafe {
        let fd = libc::memfd_create(c"regia-splash".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(std::fs::File::from_raw_fd(fd))
    }
}

fn wayland_present(
    window: &Arc<OsWindow>,
    conn: &Connection,
    surface: &wl_surface::WlSurface,
    frame: &Frame,
) -> PresentResult<NativeSubmission> {
    let mut storage = shm_file()?;
    let bytes = bytemuck::cast_slice(&frame.pixels);
    storage.write_all(bytes)?;
    let (globals, queue) = registry_queue_init::<ShmState>(conn)?;
    let qh = queue.handle();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=2, ())?;
    let pool = shm.create_pool(storage.as_fd(), bytes.len().try_into()?, &qh, ());
    let buffer = pool.create_buffer(
        0,
        frame.width as i32,
        frame.height as i32,
        (frame.width * 4) as i32,
        wl_shm::Format::Xrgb8888,
        &qh,
        (),
    );
    pool.destroy();
    surface.attach(Some(&buffer), 0, 0);
    if surface.version() >= 4 {
        surface.damage_buffer(0, 0, frame.width as i32, frame.height as i32);
    } else {
        surface.damage(0, 0, i32::MAX, i32::MAX);
    }
    // The frame's rule (ADR-8170) before any swapchain exists, so with the default vsync mode; never on
    // macOS (ADR-8784).
    if crate::swapchain::PRE_PRESENT_NOTIFY
        && crate::swapchain::wants_frame_callback(
            crate::swapchain::present_focus(window.has_focus()),
            wgpu::PresentMode::Fifo,
        )
    {
        window.pre_present_notify();
    }
    surface.commit();
    let submitted = NativeSubmission::Wayland {
        buffer,
        connection: conn.clone(),
        _window: window.clone(),
    };
    if shm.version() >= 2 {
        shm.release();
    }
    globals.destroy();
    conn.roundtrip()?;
    Ok(submitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::connection::Connection as _;
    use x11rb::image::Image;
    use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, WindowClass, WindowWrapper};

    #[test]
    #[ignore = "requires a private X11 display with a 24-bit TrueColor visual"]
    fn x11_window_contains_native_pixels_before_gpu_creation() -> PresentResult<()> {
        let (conn, screen) = x11rb::xcb_ffi::XCBConnection::connect(None)?;
        let root = &conn.setup().roots[screen];
        let (window, created) = WindowWrapper::create_window_and_get_cookie(
            &conn,
            root.root_depth,
            root.root,
            0,
            0,
            2,
            2,
            0,
            WindowClass::INPUT_OUTPUT,
            root.root_visual,
            &CreateWindowAux::new().override_redirect(1),
        )?;
        created.check()?;
        let frame = Frame {
            width: 2,
            height: 2,
            pixels: vec![0xffff0000, 0xff00ff00, 0xff0000ff, 0xff789abc],
        };
        assert!(x11_present(&conn, window.window(), &frame).is_err());
        conn.map_window(window.window())?.check()?;
        x11_present(&conn, window.window(), &frame)?;
        let (image, _) = Image::get(&conn, window.window(), 0, 0, 2, 2)?;
        for (index, pixel) in frame.pixels.iter().enumerate() {
            let (x, y) = ((index % 2) as u16, (index / 2) as u16);
            assert_eq!(image.get_pixel(x, y) & 0xffffff, pixel & 0xffffff);
        }
        Ok(())
    }
}
