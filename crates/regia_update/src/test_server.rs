// SPDX-License-Identifier: MPL-2.0
//! A loopback HTTP/1.1 server for update tests (feature `test-support`): canned bodies with a chosen
//! `Content-Type`, redirects, `Range` that can be ignored, a connection cut after a byte count, a host that
//! never answers, and a log of each request with whether it carried a credential.
//!
//! [`regia_asset::content::serve_dir_loopback`] serves real files with `Range`; this server adds what update
//! tests need on top of that and is not for production.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};

/// How the server answers. Set with [`TestServer::set`].
#[derive(Clone, Debug, Default)]
pub struct Behaviour {
    /// Answer `200` with the whole body even when a `Range` was asked for.
    pub ignore_range: bool,
    /// Cut the next body answer after this many bytes (once), keeping the full `Content-Length`.
    pub cut_next_at: Option<u64>,
    /// Answer `404` unless the request carries `Authorization: Bearer <this>`.
    pub require_token: Option<String>,
    /// Read the request and never answer.
    pub never_answer: bool,
    /// Answer every request with `200` and this `(content type, body)`, as a captive portal does.
    pub answer_all: Option<(String, Vec<u8>)>,
}

enum Route {
    Body { content_type: String, bytes: Vec<u8> },
    Redirect(String),
}

#[derive(Default)]
struct State {
    routes: HashMap<String, Route>,
    behaviour: Behaviour,
    log: Vec<String>,
}

/// A server on `127.0.0.1` with a free port, for as long as the process runs.
#[derive(Clone)]
pub struct TestServer {
    port: u16,
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for TestServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestServer")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl TestServer {
    /// Binds a free loopback port and starts serving on a thread.
    ///
    /// # Errors
    /// The bind failed.
    pub fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        std::thread::Builder::new()
            .name("update-test-server".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    let state = Arc::clone(&shared);
                    let _ = std::thread::Builder::new()
                        .name("update-test-conn".into())
                        .spawn(move || answer(stream, &state));
                }
            })?;
        Ok(Self { port, state })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `http://127.0.0.1:<port><path>`.
    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Serves `bytes` at `path` (with its query) as `application/octet-stream`.
    pub fn put(&self, path: &str, bytes: Vec<u8>) {
        self.put_typed(path, "application/octet-stream", bytes);
    }

    /// Serves `bytes` at `path` with `content_type`.
    pub fn put_typed(&self, path: &str, content_type: &str, bytes: Vec<u8>) {
        self.state().routes.insert(
            path.to_owned(),
            Route::Body {
                content_type: content_type.to_owned(),
                bytes,
            },
        );
    }

    /// Answers `path` with `302 Found` to `location`.
    pub fn redirect(&self, path: &str, location: &str) {
        self.state()
            .routes
            .insert(path.to_owned(), Route::Redirect(location.to_owned()));
    }

    /// Replaces the behaviour.
    pub fn set(&self, behaviour: Behaviour) {
        self.state().behaviour = behaviour;
    }

    /// One line per request so far: `GET <path> auth=yes|no range=<first byte>|-`.
    #[must_use]
    pub fn requests(&self) -> Vec<String> {
        self.state().log.clone()
    }
}

/// Reads one request head; `None` on a malformed or oversized one.
fn read_head(stream: &TcpStream) -> Option<(String, Option<String>, Option<u64>)> {
    let mut reader = BufReader::new(stream.try_clone().ok()?).take(16 * 1024);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let path = line.split_whitespace().nth(1)?.to_owned();
    let mut auth = None;
    let mut range = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("authorization") {
            auth = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("range") {
            range = value
                .strip_prefix("bytes=")
                .and_then(|r| r.split_once('-'))
                .and_then(|(first, _)| first.trim().parse().ok());
        }
    }
    Some((path, auth, range))
}

fn answer(mut stream: TcpStream, state: &Mutex<State>) {
    let Some((path, auth, range)) = read_head(&stream) else {
        return;
    };
    let lock = || state.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut behaviour, route) = {
        let mut state = lock();
        let range_text = range.map_or_else(|| "-".to_owned(), |r: u64| r.to_string());
        let auth_text = if auth.is_some() { "yes" } else { "no" };
        state
            .log
            .push(format!("GET {path} auth={auth_text} range={range_text}"));
        let behaviour = state.behaviour.clone();
        if behaviour.cut_next_at.is_some() {
            state.behaviour.cut_next_at = None;
        }
        let route = match state.routes.get(&path) {
            Some(Route::Body { content_type, bytes }) => Some(Route::Body {
                content_type: content_type.clone(),
                bytes: bytes.clone(),
            }),
            Some(Route::Redirect(to)) => Some(Route::Redirect(to.clone())),
            None => None,
        };
        (behaviour, route)
    };
    if behaviour.never_answer {
        // Hold the connection open until the client gives up.
        let _ = std::io::copy(&mut stream, &mut std::io::sink());
        return;
    }
    let authorized = behaviour
        .require_token
        .as_ref()
        .is_none_or(|token| auth.as_deref() == Some(format!("Bearer {token}").as_str()));
    // A captive portal answers every request with its page, whatever range was asked for.
    let portal = behaviour.answer_all.take();
    let range = if portal.is_some() { None } else { range };
    let route = if let Some((content_type, bytes)) = portal {
        Some(Route::Body { content_type, bytes })
    } else if authorized {
        route
    } else {
        None
    };
    let _ = match route {
        None => stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
        Some(Route::Redirect(to)) => stream.write_all(
            format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        ),
        Some(Route::Body { content_type, bytes }) => {
            send_body(&mut stream, &content_type, &bytes, range, &behaviour)
        }
    };
}

fn send_body(
    stream: &mut TcpStream,
    content_type: &str,
    bytes: &[u8],
    range: Option<u64>,
    behaviour: &Behaviour,
) -> std::io::Result<()> {
    let total = bytes.len() as u64;
    let (status, first, extra) = match range {
        Some(first) if !behaviour.ignore_range && first >= total => {
            let head = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\n\
                 Connection: close\r\n\r\n"
            );
            return stream.write_all(head.as_bytes());
        }
        Some(first) if !behaviour.ignore_range => (
            "206 Partial Content",
            first,
            format!("Content-Range: bytes {first}-{}/{total}\r\n", total - 1),
        ),
        _ => ("200 OK", 0, String::new()),
    };
    let body = &bytes[usize::try_from(first).unwrap_or(bytes.len())..];
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    let send = behaviour.cut_next_at.map_or(body.len(), |cut| {
        usize::try_from(cut).unwrap_or(body.len()).min(body.len())
    });
    stream.write_all(&body[..send])?;
    stream.flush()
}
