// SPDX-License-Identifier: MPL-2.0
//! File drops from the OS file manager that the windowing layer does not deliver (ADR-14937).
//!
//! winit hands X11, Windows and macOS drops to the app as `WindowEvent::DroppedFile`; on Wayland it
//! delivers none, because it creates no `wl_data_device`. `OsDropListener::attach` fills that gap:
//! on a Wayland window it binds a data device of its own on the window's connection and turns drag
//! sessions into [`OsDropEvent`]s; everywhere else it reports [`OsDropBackend::Windowing`] and stays
//! idle, since the windowing layer already delivers drops there.
//!
//! The listener only reports where the drag is and which paths were dropped; the app decides what
//! a drop means (the editor imports into the Content Browser folder under the pointer).

use std::path::PathBuf;

/// The MIME type a file manager offers a list of dropped files under (RFC 2483).
pub const URI_LIST_MIME: &str = "text/uri-list";

/// One step of an OS drag session over the app's window.
///
/// Coordinates are surface-local logical pixels (the window's scale factor not applied), the
/// space Wayland reports drag positions in.
#[derive(Clone, Debug, PartialEq)]
pub enum OsDropEvent {
    /// A drag carrying files is over the window at (`x`, `y`): it entered or moved.
    Hover {
        /// Horizontal position, logical pixels from the window's left edge.
        x: f64,
        /// Vertical position, logical pixels from the window's top edge.
        y: f64,
    },
    /// The drag left the window without dropping.
    Leave,
    /// Files were dropped at (`x`, `y`).
    Drop {
        /// Horizontal position, logical pixels from the window's left edge.
        x: f64,
        /// Vertical position, logical pixels from the window's top edge.
        y: f64,
        /// The dropped local paths, in the order the source listed them.
        paths: Vec<PathBuf>,
    },
}

/// Which mechanism delivers OS file drops to the app's window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OsDropBackend {
    /// The windowing layer delivers drops itself (X11, Windows, macOS).
    Windowing,
    /// Wayland: the listener's own data device on the window's connection.
    WaylandDataDevice,
    /// Wayland, but the data device could not be set up; drops do not arrive.
    Unavailable {
        /// Why the data device is missing.
        reason: String,
    },
}

impl OsDropBackend {
    /// A stable lowercase name: `windowing`, `wayland_data_device` or `unavailable`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Windowing => "windowing",
            Self::WaylandDataDevice => "wayland_data_device",
            Self::Unavailable { .. } => "unavailable",
        }
    }

    /// Whether drops reach the app through this backend.
    pub fn delivers_drops(&self) -> bool {
        !matches!(self, Self::Unavailable { .. })
    }
}

/// The local paths in a `text/uri-list` payload (RFC 2483): one URI per line, CRLF or LF line
/// ends, `#` lines are comments. Only `file:` URIs with an empty or `localhost` host are kept;
/// percent escapes are decoded to raw bytes, so non-UTF-8 file names survive on Unix.
pub fn parse_uri_list(bytes: &[u8]) -> Vec<PathBuf> {
    bytes
        .split(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .map(<[u8]>::trim_ascii)
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .filter_map(file_uri_path)
        .collect()
}

/// The path of one `file:` URI, or `None` for another scheme, a remote host or an empty path.
fn file_uri_path(uri: &[u8]) -> Option<PathBuf> {
    let scheme_end = uri.iter().position(|&b| b == b':')?;
    if !uri[..scheme_end].eq_ignore_ascii_case(b"file") {
        return None;
    }
    let rest = &uri[scheme_end + 1..];
    let path = match rest.strip_prefix(b"//") {
        Some(authority_and_path) => {
            let slash = authority_and_path.iter().position(|&b| b == b'/')?;
            let host = &authority_and_path[..slash];
            if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") {
                return None;
            }
            &authority_and_path[slash..]
        }
        // `file:/path` (no authority) is also a local path.
        None if rest.starts_with(b"/") => rest,
        None => return None,
    };
    // A query or fragment is not part of the file name.
    let end = path
        .iter()
        .position(|&b| b == b'?' || b == b'#')
        .unwrap_or(path.len());
    let decoded = percent_decode(&path[..end]);
    if decoded.is_empty() {
        return None;
    }
    Some(path_from_bytes(decoded))
}

/// Decodes `%XX` escapes; a malformed escape is kept as written.
fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                input.get(i + 1).and_then(|&b| hex_value(b)),
                input.get(i + 2).and_then(|&b| hex_value(b)),
            )
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
}

/// Delivers OS file drops the windowing layer misses (Wayland) for one window.
///
/// Events queue on a channel the app drains once per frame with [`OsDropListener::drain`]; each one
/// also calls the `wake` callback given to `OsDropListener::attach`, so an idle event loop draws
/// the frame that reads it. Dropping the listener stops its thread and releases its Wayland
/// objects before the window it holds can close the connection.
pub struct OsDropListener {
    backend: OsDropBackend,
    events: Option<std::sync::mpsc::Receiver<OsDropEvent>>,
    /// Held for its `Drop`, which stops the listener thread and releases its Wayland objects.
    #[cfg(all(target_os = "linux", has_window))]
    _worker: Option<crate::platform::WaylandDropWorker>,
}

impl std::fmt::Debug for OsDropListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OsDropListener")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl OsDropListener {
    /// A listener that never delivers anything, reporting `backend`: the windowing layer's own
    /// drops, or a missing data device.
    pub fn idle(backend: OsDropBackend) -> Self {
        Self {
            backend,
            events: None,
            #[cfg(all(target_os = "linux", has_window))]
            _worker: None,
        }
    }

    /// Starts listening for drops on `window` where the windowing layer delivers none (Wayland).
    ///
    /// Elsewhere it returns an idle listener reporting [`OsDropBackend::Windowing`]. On Wayland a
    /// setup failure (no data device manager, a protocol error) is reported as
    /// [`OsDropBackend::Unavailable`] and logged; the app keeps running without drops.
    #[cfg(has_window)]
    pub fn attach(
        window: std::sync::Arc<winit::window::Window>,
        wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        #[cfg(target_os = "linux")]
        {
            let (sender, receiver) = std::sync::mpsc::channel();
            match crate::platform::start_wayland_drop(window, sender, wake) {
                None => Self::idle(OsDropBackend::Windowing),
                Some(Ok(worker)) => Self {
                    backend: OsDropBackend::WaylandDataDevice,
                    events: Some(receiver),
                    _worker: Some(worker),
                },
                Some(Err(reason)) => {
                    tracing::warn!(target: "regia_platform", "OS file drops unavailable on Wayland: {reason}");
                    Self::idle(OsDropBackend::Unavailable { reason })
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (window, wake);
            Self::idle(OsDropBackend::Windowing)
        }
    }

    /// The mechanism that delivers drops to this window.
    pub fn backend(&self) -> &OsDropBackend {
        &self.backend
    }

    /// Takes every event that arrived since the last call, oldest first.
    pub fn drain(&mut self) -> Vec<OsDropEvent> {
        self.events
            .as_ref()
            .map(|events| events.try_iter().collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list_keeps_local_files_and_skips_comments_and_remote_hosts() {
        let payload = b"# dragged from a file manager\r\nfile:///home/user/models/crate.glb\r\nfile://localhost/home/user/wall%20tile.png\r\nhttps://example.com/x.png\r\nfile://otherhost/share/a.png\r\n\r\nfile:/tmp/notes.txt\n";
        assert_eq!(
            parse_uri_list(payload),
            vec![
                PathBuf::from("/home/user/models/crate.glb"),
                PathBuf::from("/home/user/wall tile.png"),
                PathBuf::from("/tmp/notes.txt"),
            ]
        );
    }

    #[test]
    fn uri_list_decodes_escapes_and_keeps_malformed_ones() {
        assert_eq!(
            parse_uri_list(b"FILE:///a/%E2%9C%93%2Fb%zz%4"),
            vec![PathBuf::from("/a/\u{2713}/b%zz%4")]
        );
        assert_eq!(
            parse_uri_list(b"file:///a/b.png#frag"),
            vec![PathBuf::from("/a/b.png")]
        );
        assert!(parse_uri_list(b"file://").is_empty());
        assert!(parse_uri_list(b"file:relative/path").is_empty());
        assert!(parse_uri_list(b"").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn uri_list_keeps_non_utf8_names() {
        use std::os::unix::ffi::OsStrExt;
        let paths = parse_uri_list(b"file:///a/%FF.png");
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].as_os_str().as_bytes(), b"/a/\xFF.png");
    }

    #[test]
    fn backend_names_are_stable() {
        assert_eq!(OsDropBackend::Windowing.name(), "windowing");
        assert_eq!(OsDropBackend::WaylandDataDevice.name(), "wayland_data_device");
        let missing = OsDropBackend::Unavailable { reason: "x".into() };
        assert_eq!(missing.name(), "unavailable");
        assert!(!missing.delivers_drops());
        assert!(OsDropBackend::Windowing.delivers_drops());
    }

    #[test]
    fn an_idle_listener_drains_nothing() {
        let mut listener = OsDropListener::idle(OsDropBackend::Windowing);
        assert!(listener.drain().is_empty());
        assert_eq!(listener.backend(), &OsDropBackend::Windowing);
    }
}
