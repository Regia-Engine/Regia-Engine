// SPDX-License-Identifier: MPL-2.0
//! Wayland file drops through a data device of our own (ADR-14937).
//!
//! A drag-and-drop session is addressed to a Wayland *client*, so a second connection would be a
//! different client and never see drags over the window winit created. The worker therefore wraps
//! winit's own `wl_display` (`Backend::from_foreign_display`) and runs a private event queue on it
//! from a background thread; libwayland's prepare/read protocol lets that thread and winit's loop
//! read the one socket side by side. winit binds no `wl_data_device`, so the compositor's drag
//! events for the seat reach only this one.
//!
//! The session: on enter the offer's `text/uri-list` is accepted with a copy action; motion is
//! forwarded as hover; on drop the list is received over a pipe (polled with the socket, so the
//! thread never blocks on a slow source), the offer is finished and destroyed, and the parsed
//! paths are sent as one [`OsDropEvent::Drop`].

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use smithay_client_toolkit::data_device_manager::data_source::DataSourceHandler;
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, ReadPipe, WritePipe};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::{delegate_data_device, delegate_registry, delegate_seat, registry_handlers};
use wayland_client::backend::Backend;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_data_device::WlDataDevice;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, EventQueue, Proxy, QueueHandle};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use winit::window::Window;

use crate::os_drop::{OsDropEvent, URI_LIST_MIME, parse_uri_list};

/// How long a dropped list may take to arrive before the drop is abandoned.
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on a dropped list; a longer payload is cut there (and parsed as far as it got).
const RECEIVE_LIMIT: usize = 4 << 20;

/// The running listener thread; dropping it stops the thread and waits for it.
pub(crate) struct WaylandDropWorker {
    stop: Arc<AtomicBool>,
    /// Write end of the thread's wake-up socket: a byte ends its `poll` at once.
    wake_thread: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Drop for WaylandDropWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.wake_thread.write_all(&[1]);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!(target: "regia_platform", "the Wayland drop listener thread panicked");
        }
    }
}

/// Starts the listener on `window`'s Wayland connection. `None` when the window is not a Wayland
/// window (X11: winit delivers drops itself); `Some(Err)` when Wayland lacks what the listener needs.
pub(crate) fn start_wayland_drop(
    window: Arc<Window>,
    sender: Sender<OsDropEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Option<Result<WaylandDropWorker, String>> {
    let display = match window.display_handle().map(|handle| handle.as_raw()) {
        Ok(RawDisplayHandle::Wayland(handle)) => handle.display,
        Ok(_) => return None,
        Err(err) => return Some(Err(format!("no display handle: {err}"))),
    };
    let surface = match window.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Wayland(handle)) => handle.surface.as_ptr() as usize,
        Ok(_) => return Some(Err("a Wayland display with a non-Wayland window".into())),
        Err(err) => return Some(Err(format!("no window handle: {err}"))),
    };
    // SAFETY: `display` is the live `wl_display` winit connected for `window`. winit's window
    // state keeps that connection open for as long as the window exists, and the worker thread
    // holds an `Arc` of the window until after it dropped this backend and every proxy made from
    // it (see `run`), so the display outlives the backend. A foreign backend never disconnects
    // the display on drop.
    let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
    let conn = Connection::from_backend(backend);
    Some(setup(conn, window, surface, sender, wake))
}

fn setup(
    conn: Connection,
    window: Arc<Window>,
    surface: usize,
    sender: Sender<OsDropEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<WaylandDropWorker, String> {
    let (globals, queue) =
        registry_queue_init::<DropState>(&conn).map_err(|err| format!("registry: {err}"))?;
    let qh = queue.handle();
    let manager = DataDeviceManagerState::bind(&globals, &qh)
        .map_err(|err| format!("no wl_data_device_manager: {err}"))?;
    let state = DropState {
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        manager,
        devices: Vec::new(),
        surface,
        session: Session::default(),
        receiving: None,
        sender,
        wake,
    };
    let (wake_thread, wake_read) = UnixStream::pair().map_err(|err| format!("wake socket: {err}"))?;
    wake_read
        .set_nonblocking(true)
        .map_err(|err| format!("wake socket: {err}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("regia-wayland-drop".into())
        .spawn(move || run(conn, queue, state, wake_read, &thread_stop, window))
        .map_err(|err| format!("thread: {err}"))?;
    Ok(WaylandDropWorker {
        stop,
        wake_thread,
        thread: Some(thread),
    })
}

/// The listener loop: dispatch, flush, then poll the socket, the wake socket and any pending
/// receive pipe together.
fn run(
    conn: Connection,
    mut queue: EventQueue<DropState>,
    mut state: DropState,
    mut wake_read: UnixStream,
    stop: &AtomicBool,
    window: Arc<Window>,
) {
    let _span = tracing::info_span!(target: "regia_platform", "wayland_drop_listener").entered();
    while !stop.load(Ordering::Acquire) {
        if let Err(err) = queue.dispatch_pending(&mut state) {
            tracing::warn!(target: "regia_platform", "Wayland drop listener stopped: {err}");
            break;
        }
        state.expire_receive();
        if let Err(err) = conn.flush()
            && !is_would_block(&err)
        {
            tracing::warn!(target: "regia_platform", "Wayland drop listener stopped: {err}");
            break;
        }
        let Some(guard) = queue.prepare_read() else {
            // Events are already queued for us: dispatch them first.
            continue;
        };
        let mut fds = [
            poll_in(guard.connection_fd().as_raw_fd()),
            poll_in(wake_read.as_raw_fd()),
            poll_in(
                state
                    .receiving
                    .as_ref()
                    .map_or(-1, |r| r.pipe.as_fd().as_raw_fd()),
            ),
        ];
        // SAFETY: `fds` is a valid array of `pollfd` for its whole length; a negative fd is
        // ignored by `poll`.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 1000) };
        if ready > 0 && fds[0].revents != 0 {
            if let Err(err) = guard.read()
                && !is_would_block(&err)
            {
                tracing::warn!(target: "regia_platform", "Wayland drop listener stopped: {err}");
                break;
            }
        } else {
            // Cancels this thread's read so winit's loop is not left waiting on it.
            drop(guard);
        }
        if ready > 0 && fds[1].revents != 0 {
            let mut sink = [0u8; 16];
            let _ = wake_read.read(&mut sink);
        }
        if ready > 0 && fds[2].revents != 0 {
            state.pump_receive();
        }
    }
    // Release our objects while winit's connection is still open: the data devices, any offer
    // still in flight, then the queue and the foreign backend. Only then may the window go.
    state.abandon_receive();
    state.devices.clear();
    let _ = conn.flush();
    drop(state);
    drop(queue);
    drop(conn);
    drop(window);
}

fn poll_in(fd: libc::c_int) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn is_would_block(err: &wayland_client::backend::WaylandError) -> bool {
    matches!(err, wayland_client::backend::WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
}

/// Where the current drag is, in session terms.
#[derive(Debug, Default)]
struct Session {
    /// The drag is over the window and offers a file list.
    active: bool,
    /// Last known position, surface-local logical pixels.
    x: f64,
    y: f64,
}

/// A dropped list being read from its pipe.
struct Receiving {
    offer: DragOffer,
    pipe: ReadPipe,
    bytes: Vec<u8>,
    x: f64,
    y: f64,
    started: Instant,
}

struct DropState {
    registry: RegistryState,
    seats: SeatState,
    manager: DataDeviceManagerState,
    devices: Vec<(WlSeat, DataDevice)>,
    /// The window's `wl_surface` (`wl_proxy` address); drags over other surfaces are refused.
    surface: usize,
    session: Session,
    receiving: Option<Receiving>,
    sender: Sender<OsDropEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl DropState {
    fn send(&self, event: OsDropEvent) {
        if self.sender.send(event).is_ok() {
            (self.wake)();
        }
    }

    fn offer_for(&self, device: &WlDataDevice) -> Option<DragOffer> {
        self.devices
            .iter()
            .find(|(_, d)| d.inner() == device)
            .and_then(|(_, d)| d.data().drag_offer())
    }

    /// Reads what the pipe has; at end of stream the drop completes.
    fn pump_receive(&mut self) {
        let Some(receiving) = &mut self.receiving else {
            return;
        };
        let mut chunk = [0u8; 8192];
        match receiving.pipe.read(&mut chunk) {
            Ok(0) => self.complete_receive(),
            Ok(n) => {
                receiving.bytes.extend_from_slice(&chunk[..n]);
                if receiving.bytes.len() >= RECEIVE_LIMIT {
                    receiving.bytes.truncate(RECEIVE_LIMIT);
                    self.complete_receive();
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                tracing::warn!(target: "regia_platform", "reading a dropped file list failed: {err}");
                self.abandon_receive();
            }
        }
    }

    fn complete_receive(&mut self) {
        let Some(receiving) = self.receiving.take() else {
            return;
        };
        receiving.offer.finish();
        receiving.offer.destroy();
        let paths = parse_uri_list(&receiving.bytes);
        if !paths.is_empty() {
            self.send(OsDropEvent::Drop {
                x: receiving.x,
                y: receiving.y,
                paths,
            });
        }
    }

    fn abandon_receive(&mut self) {
        if let Some(receiving) = self.receiving.take() {
            receiving.offer.destroy();
        }
    }

    fn expire_receive(&mut self) {
        if self
            .receiving
            .as_ref()
            .is_some_and(|r| r.started.elapsed() > RECEIVE_TIMEOUT)
        {
            tracing::warn!(target: "regia_platform", "a dropped file list did not arrive in time");
            self.abandon_receive();
        }
    }
}

impl DataDeviceHandler for DropState {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        device: &WlDataDevice,
        x: f64,
        y: f64,
        surface: &WlSurface,
    ) {
        let Some(offer) = self.offer_for(device) else {
            return;
        };
        let ours = surface.id().as_ptr() as usize == self.surface;
        let files = offer.with_mime_types(|mimes| mimes.iter().any(|m| m == URI_LIST_MIME));
        if ours && files {
            offer.accept_mime_type(offer.serial, Some(URI_LIST_MIME.to_string()));
            offer.set_actions(DndAction::Copy, DndAction::Copy);
            self.session = Session { active: true, x, y };
            self.send(OsDropEvent::Hover { x, y });
        } else {
            offer.accept_mime_type(offer.serial, None);
            offer.set_actions(DndAction::empty(), DndAction::empty());
            self.session = Session::default();
        }
    }

    fn leave(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _device: &WlDataDevice) {
        // After a drop the session already ended; a leave then is only the compositor's cleanup.
        if std::mem::take(&mut self.session.active) {
            self.send(OsDropEvent::Leave);
        }
    }

    fn motion(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _device: &WlDataDevice,
        x: f64,
        y: f64,
    ) {
        if self.session.active {
            self.session.x = x;
            self.session.y = y;
            self.send(OsDropEvent::Hover { x, y });
        }
    }

    fn selection(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _device: &WlDataDevice) {}

    fn drop_performed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, device: &WlDataDevice) {
        let session = std::mem::take(&mut self.session);
        let Some(offer) = self.offer_for(device) else {
            return;
        };
        if !session.active {
            offer.destroy();
            return;
        }
        // One drop at a time: a list still arriving from an earlier drop is abandoned.
        self.abandon_receive();
        match offer.receive(URI_LIST_MIME.to_string()) {
            Ok(pipe) => {
                self.receiving = Some(Receiving {
                    offer,
                    pipe,
                    bytes: Vec::new(),
                    x: session.x,
                    y: session.y,
                    started: Instant::now(),
                });
            }
            Err(err) => {
                tracing::warn!(target: "regia_platform", "receiving a dropped file list failed: {err}");
                offer.destroy();
            }
        }
    }
}

impl DataOfferHandler for DropState {
    fn source_actions(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        offer: &mut DragOffer,
        _actions: DndAction,
    ) {
        if self.session.active {
            offer.set_actions(DndAction::Copy, DndAction::Copy);
        }
    }

    fn selected_action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _offer: &mut DragOffer,
        _actions: DndAction,
    ) {
    }
}

/// The listener creates no data sources; the handler exists because the data device dispatch
/// covers all four data-device interfaces.
impl DataSourceHandler for DropState {
    fn accept_mime(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &WlDataSource,
        _mime: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &WlDataSource,
        _mime: String,
        _fd: WritePipe,
    ) {
    }

    fn cancelled(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _source: &WlDataSource) {}

    fn dnd_dropped(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _source: &WlDataSource) {}

    fn dnd_finished(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _source: &WlDataSource) {}

    fn action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &WlDataSource,
        _action: DndAction,
    ) {
    }
}

impl SeatHandler for DropState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _conn: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        self.ensure_device(qh, &seat);
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        _capability: Capability,
    ) {
        // Seats present at startup are announced through their capabilities only.
        self.ensure_device(qh, &seat);
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: WlSeat,
        _capability: Capability,
    ) {
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, seat: WlSeat) {
        self.devices.retain(|(s, _)| *s != seat);
    }
}

impl DropState {
    fn ensure_device(&mut self, qh: &QueueHandle<Self>, seat: &WlSeat) {
        if !self.devices.iter().any(|(s, _)| s == seat) {
            let device = self.manager.get_data_device(qh, seat);
            self.devices.push((seat.clone(), device));
        }
    }
}

impl ProvidesRegistryState for DropState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    registry_handlers![SeatState];
}

delegate_registry!(DropState);
delegate_seat!(DropState);
delegate_data_device!(DropState);
