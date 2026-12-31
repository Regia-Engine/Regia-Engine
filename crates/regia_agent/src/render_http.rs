// SPDX-License-Identifier: MPL-2.0
//! The URL of the headless scene render service (`regia render --serve`, ADR-16819,
//! `book/agents/scene-render.md`): a small HTTP/1.1 API over a [`RenderBoard`].
//!
//! | Request | Answer |
//! |---|---|
//! | `POST /v1/renders` | `202` with the queued render |
//! | `GET /v1/renders` | every render the board remembers |
//! | `GET /v1/renders/<id>` | one render's status, with its files once done |
//! | `GET /v1/renders/<id>/files/<name>` | the bytes of one of those files |
//! | `DELETE /v1/renders/<id>` | cancels it |
//!
//! The caller rules are those of MCP over HTTP ([`crate::mcp_http`]): Origin, Host, bearer token,
//! body size. The deadlines and the connection cap are [`TransportLimits`]. A connection carries one
//! request, and the listener never renders: the thread that owns the board's worker side does.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::mcp_http::{
    HttpRefusal, MAX_HEAD_BYTES, RequestHead, admit_body, admit_caller, head_end, parse_head, status_text,
};
use crate::render_out::confine_out_dir;
use crate::safety::AgentPermissions;
use crate::scene_render::{BoardError, RenderBoard, RenderedFile, SceneRenderRequest};
use crate::schema::Permission;
use crate::server::DeadlineStream;
use crate::transport::{
    Expired, FAREWELL_TIMEOUT, ListenerRules, ListenerStats, REQUEST_READ_TIMEOUT, TOO_MANY_CONNECTIONS,
    TransportLimits, deadline_after, is_timeout, time_left,
};

/// The path every request starts with.
pub const RENDERS_PATH: &str = "/v1/renders";

/// The file under `.regia/agent/` that names the running service: `url`, `token_file`, `pid` and
/// `loopback`.
pub const ADVERT_FILE: &str = "render_http.json";

/// The file under `.regia/agent/` that holds the token of this launch.
pub const TOKEN_FILE: &str = "render_http_token";

/// Default cap on a request body. A camera move of thousands of keys fits.
pub const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;

/// Default number of renders that may wait beside the running one.
pub const DEFAULT_MAX_QUEUED: usize = 16;

/// Bytes of a file sent under one reply deadline, so a large video needs a steady client and not a
/// fast one.
const FILE_CHUNK: usize = 1024 * 1024;

/// How the service listens.
#[derive(Clone)]
pub struct RenderHttpConfig {
    /// The project requests are resolved in.
    pub project_dir: PathBuf,
    /// Address to bind; port 0 takes any free one.
    pub addr: SocketAddr,
    /// Allows an address that is not loopback.
    pub allow_remote: bool,
    /// The bearer token. An empty token admits nobody.
    pub token: String,
    /// Browser origins allowed beside loopback ones, lowercase, without a trailing `/`.
    pub allowed_origins: Vec<String>,
    /// Most bytes of a request body.
    pub max_body: usize,
    /// Renders that may wait beside the running one.
    pub max_queued: usize,
    /// Deadlines and the connection cap.
    pub limits: TransportLimits,
}

impl RenderHttpConfig {
    /// A loopback service on any free port, with the default limits.
    #[must_use]
    pub fn new(project_dir: PathBuf, token: String) -> Self {
        Self {
            project_dir,
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            allow_remote: false,
            token,
            allowed_origins: Vec::new(),
            max_body: DEFAULT_MAX_BODY_BYTES,
            max_queued: DEFAULT_MAX_QUEUED,
            limits: TransportLimits::default(),
        }
    }
}

/// Why the service does not start.
#[derive(Debug, thiserror::Error)]
pub enum RenderHttpError {
    /// The address is reachable from the network and nobody allowed that.
    #[error(
        "refusing to listen on {0} (not a loopback address) without --allow-remote; the bearer token then \
         guards the service, so put it behind TLS"
    )]
    NotLoopback(SocketAddr),
    /// The bind failed.
    #[error("cannot listen on {0}: {1}")]
    Bind(SocketAddr, #[source] io::Error),
}

struct Service {
    config: RenderHttpConfig,
    loopback: bool,
    board: RenderBoard,
    rules: ListenerRules,
}

/// A running listener. Dropping it closes the listener and the board.
pub struct RenderHttpServer {
    addr: SocketAddr,
    board: RenderBoard,
    stats: ListenerStats,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl RenderHttpServer {
    /// Binds the address and starts answering.
    ///
    /// # Errors
    /// A non-loopback address without [`RenderHttpConfig::allow_remote`], or a failed bind.
    pub fn bind(config: RenderHttpConfig) -> Result<Self, RenderHttpError> {
        let wanted = config.addr;
        if !wanted.ip().is_loopback() && !config.allow_remote {
            return Err(RenderHttpError::NotLoopback(wanted));
        }
        let bind_error = |e| RenderHttpError::Bind(wanted, e);
        let listener = TcpListener::bind(wanted).map_err(bind_error)?;
        let addr = listener.local_addr().map_err(bind_error)?;
        let board = RenderBoard::new(config.max_queued);
        let rules = ListenerRules::new(config.limits, false);
        let stats = rules.stats.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let service = Arc::new(Service {
            loopback: addr.ip().is_loopback(),
            config,
            board: board.clone(),
            rules,
        });
        let stopping = Arc::clone(&stop);
        let accept = std::thread::Builder::new()
            .name("regia-render-http".into())
            .spawn(move || accept_loop(&listener, &service, &stopping))
            .map_err(bind_error)?;
        Ok(Self {
            addr,
            board,
            stats,
            stop,
            accept: Some(accept),
        })
    }

    /// The bound address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The URL requests go to.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}{RENDERS_PATH}", self.addr)
    }

    /// The renders; the worker takes them with [`RenderBoard::next`].
    #[must_use]
    pub fn board(&self) -> &RenderBoard {
        &self.board
    }

    /// Connection counters.
    #[must_use]
    pub fn stats(&self) -> &ListenerStats {
        &self.stats
    }
}

impl Drop for RenderHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.board.close();
        // A connection wakes the blocking accept. The unspecified address is not one to connect to.
        let mut wake = self.addr;
        if wake.ip().is_unspecified() {
            wake.set_ip(match wake.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            });
        }
        if TcpStream::connect_timeout(&wake, FAREWELL_TIMEOUT).is_ok()
            && let Some(accept) = self.accept.take()
        {
            let _ = accept.join();
        }
    }
}

fn accept_loop(listener: &TcpListener, service: &Arc<Service>, stop: &AtomicBool) {
    loop {
        let accepted = listener.accept();
        if stop.load(Ordering::Acquire) {
            return;
        }
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(err) => {
                tracing::warn!(target: "regia_agent", "render service accept failed: {err}");
                // Out of descriptors is the usual cause; do not spin on it.
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let Some(slot) = service.rules.admit("render service") else {
            service.rules.refuse(move |why| {
                let refusal = HttpRefusal::new(503, TOO_MANY_CONNECTIONS, why);
                let deadline = deadline_after(Instant::now(), FAREWELL_TIMEOUT);
                let mut stream = stream;
                if write_all_by(&mut stream, &refusal_bytes(&refusal, None), deadline).is_ok() {
                    farewell(stream);
                }
            });
            continue;
        };
        let service = Arc::clone(service);
        let spawned = std::thread::Builder::new()
            .name("regia-render-client".into())
            .spawn(move || {
                let _slot = slot;
                connection(stream, &service);
            });
        if let Err(err) = spawned {
            tracing::warn!(target: "regia_agent", "cannot start a render service connection: {err}");
        }
    }
}

/// What a request is answered with.
enum Answer {
    Json(u16, Value),
    File(RenderedFile),
}

/// Why a request got no answer of its own.
enum Broken {
    Refused(HttpRefusal, Option<&'static str>),
    /// The read deadline passed.
    TooSlow,
    /// The client went away.
    Gone,
}

impl From<HttpRefusal> for Broken {
    fn from(refusal: HttpRefusal) -> Self {
        Self::Refused(refusal, None)
    }
}

impl From<io::Error> for Broken {
    fn from(err: io::Error) -> Self {
        if is_timeout(&err) {
            Self::TooSlow
        } else {
            Self::Gone
        }
    }
}

fn connection(stream: TcpStream, service: &Service) {
    let peer = stream
        .peer_addr()
        .map_or_else(|_| "unknown peer".to_string(), |addr| addr.to_string());
    let deadline = deadline_after(Instant::now(), service.config.limits.handshake);
    let mut socket = DeadlineStream::uncapped(stream, deadline);
    let answer = answer(&mut socket, service);
    let mut stream = socket.into_socket();
    let reply_limit = service.config.limits.reply_write;
    let deadline = deadline_after(Instant::now(), reply_limit);
    let sent = match answer {
        Ok(Answer::Json(status, body)) => write_all_by(
            &mut stream,
            &json_bytes(status, &body.to_string(), None),
            deadline,
        ),
        Ok(Answer::File(file)) => send_file(&mut stream, &file, reply_limit),
        Err(Broken::Refused(refusal, allow)) => {
            write_all_by(&mut stream, &refusal_bytes(&refusal, allow), deadline)
        }
        Err(Broken::TooSlow) => {
            service.rules.stats.expired(Expired::Request, &peer);
            let refusal = HttpRefusal::new(408, REQUEST_READ_TIMEOUT, Expired::Request.why());
            let deadline = deadline_after(Instant::now(), FAREWELL_TIMEOUT.min(reply_limit));
            write_all_by(&mut stream, &refusal_bytes(&refusal, None), deadline)
        }
        Err(Broken::Gone) => return,
    };
    match sent {
        Ok(()) => farewell(stream),
        Err(err) if is_timeout(&err) => service.rules.stats.expired(Expired::Reply, &peer),
        Err(_) => {}
    }
}

/// Reads one request, checks the caller before the route and the route before the body, and runs it.
fn answer(socket: &mut DeadlineStream, service: &Service) -> Result<Answer, Broken> {
    let config = &service.config;
    let mut buffer = Vec::with_capacity(1024);
    let head_len = loop {
        if let Some(end) = head_end(&buffer) {
            break end;
        }
        if buffer.len() > MAX_HEAD_BYTES {
            break buffer.len();
        }
        read_some(socket, &mut buffer, 4096)?;
    };
    let head = parse_head(&buffer[..head_len])?;
    admit_caller(
        &config.token,
        service.loopback,
        &config.allowed_origins,
        &head,
        ADVERT_FILE,
    )?;
    let route = Route::of(head.path())
        .ok_or_else(|| HttpRefusal::new(404, "not_found", format!("the API is {RENDERS_PATH}")))?;
    let (needs, allow) = route.rule(&head.method);
    let Some(needs) = needs else {
        return Err(Broken::Refused(
            HttpRefusal::new(405, "method_not_allowed", format!("allowed here: {allow}")),
            Some(allow),
        ));
    };
    let permissions = AgentPermissions::load(&config.project_dir);
    if !permissions.allows(needs) {
        return Err(
            HttpRefusal::new(403, "permission_denied", permissions.denied_error(needs).message).into(),
        );
    }
    let unknown = |id: &str| HttpRefusal::new(404, "render_not_found", format!("no render {id}"));
    let board = &service.board;
    match (route, head.method.as_str()) {
        (Route::All, "POST") => {
            let body = read_body(socket, service, &head, buffer.split_off(head_len))?;
            submit(service, &permissions, &body)
        }
        (Route::All, _) => {
            let renders: Vec<Value> = board.list().into_iter().map(with_urls).collect();
            Ok(Answer::Json(200, json!({ "renders": renders })))
        }
        (Route::One(id), method) => {
            let render = id.parse().ok().and_then(|number| {
                if method == "DELETE" {
                    board.cancel(number)
                } else {
                    board.status(number)
                }
            });
            Ok(Answer::Json(200, with_urls(render.ok_or_else(|| unknown(id))?)))
        }
        (Route::File(id, name), _) => {
            let file = id
                .parse()
                .ok()
                .and_then(|number| board.file(number, name))
                .ok_or_else(|| {
                    HttpRefusal::new(404, "file_not_found", format!("render {id} lists no file {name}"))
                })?;
            confined(service, &permissions, &file)?;
            Ok(Answer::File(file))
        }
    }
}

/// The roots may have changed since the file was written, and a link may stand in its place.
fn confined(
    service: &Service,
    permissions: &AgentPermissions,
    file: &RenderedFile,
) -> Result<(), HttpRefusal> {
    let gone = || HttpRefusal::new(404, "file_not_found", format!("{} is no longer there", file.name));
    let folder = file.path.parent().ok_or_else(gone)?;
    confine_out_dir(
        &service.config.project_dir,
        &permissions.config.output_roots,
        folder,
    )
    .map_err(|_| gone())?;
    match std::fs::symlink_metadata(&file.path) {
        Ok(meta) if meta.is_file() => Ok(()),
        _ => Err(gone()),
    }
}

fn submit(service: &Service, permissions: &AgentPermissions, body: &[u8]) -> Result<Answer, Broken> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| HttpRefusal::new(400, "bad_json", format!("the body is not JSON: {e}")))?;
    let refused = |refusal: crate::scene_render::SceneRenderRefusal| {
        HttpRefusal::new(400, refusal.code, refusal.message)
    };
    let request = SceneRenderRequest::from_json(&value).map_err(refused)?;
    if request.scene.is_none() {
        return Err(HttpRefusal::new(
            400,
            "scene_render_invalid",
            "`scene` is needed: the service has no open scene",
        )
        .into());
    }
    let prepared = request
        .prepare(&service.config.project_dir, &permissions.config.output_roots)
        .map_err(refused)?;
    let id = service.board.submit(request, &prepared).map_err(|error| {
        let (status, reason) = match error {
            BoardError::QueueFull(_) => (503, "queue_full"),
            BoardError::OutputBusy(_) => (409, "output_busy"),
            BoardError::Closed => (503, "service_stopping"),
        };
        HttpRefusal::new(status, reason, error.to_string())
    })?;
    let status = service.board.status(id).unwrap_or_else(|| json!({ "id": id }));
    Ok(Answer::Json(202, with_urls(status)))
}

/// Adds the paths a client asks next.
fn with_urls(mut render: Value) -> Value {
    let url = format!("{RENDERS_PATH}/{}", render["id"]);
    if let Some(files) = render.get_mut("files").and_then(Value::as_array_mut) {
        for file in files {
            file["url"] = json!(format!(
                "{url}/files/{}",
                file["name"].as_str().unwrap_or_default()
            ));
        }
    }
    render["url"] = json!(url);
    render
}

/// What a path names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route<'a> {
    All,
    One(&'a str),
    /// A render and a file name, compared as sent: nothing is percent-decoded.
    File(&'a str, &'a str),
}

impl<'a> Route<'a> {
    fn of(path: &'a str) -> Option<Self> {
        let rest = path.strip_prefix(RENDERS_PATH)?;
        if rest.is_empty() {
            return Some(Self::All);
        }
        let rest = rest.strip_prefix('/')?;
        match rest.split_once('/') {
            None if !rest.is_empty() => Some(Self::One(rest)),
            Some((id, file)) => Some(Self::File(id, file.strip_prefix("files/")?)),
            None => None,
        }
    }

    /// The permission `method` needs here (`None`: not allowed) and the `Allow` header.
    fn rule(self, method: &str) -> (Option<Permission>, &'static str) {
        let (change, allow) = match self {
            Self::All => (Some("POST"), "GET, POST"),
            Self::One(_) => (Some("DELETE"), "GET, DELETE"),
            Self::File(..) => (None, "GET"),
        };
        let needs = match method {
            "GET" => Some(Permission::Read),
            method if Some(method) == change => Some(Permission::EditScene),
            _ => None,
        };
        (needs, allow)
    }
}

/// Appends one read of at most `most` bytes; the end of the stream is an error.
fn read_some(socket: &mut DeadlineStream, buffer: &mut Vec<u8>, most: usize) -> io::Result<()> {
    let start = buffer.len();
    buffer.resize(start + most, 0);
    let read = loop {
        match socket.read(&mut buffer[start..]) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            other => break other,
        }
    };
    buffer.truncate(start + read.as_ref().copied().unwrap_or(0));
    match read? {
        0 => Err(io::ErrorKind::UnexpectedEof.into()),
        _ => Ok(()),
    }
}

/// The body of an admitted `POST`; `body` starts with what arrived behind the head.
fn read_body(
    socket: &mut DeadlineStream,
    service: &Service,
    head: &RequestHead,
    mut body: Vec<u8>,
) -> Result<Vec<u8>, Broken> {
    let length = admit_body(head, service.config.max_body)?;
    let deadline = deadline_after(Instant::now(), service.config.limits.request_read);
    socket.set_deadline(deadline);
    if body.len() < length
        && head
            .header("expect")
            .is_some_and(|expect| expect.eq_ignore_ascii_case("100-continue"))
    {
        write_all_by(socket.socket_mut(), b"HTTP/1.1 100 Continue\r\n\r\n", deadline)?;
    }
    while body.len() < length {
        let most = (length - body.len()).min(64 * 1024);
        read_some(socket, &mut body, most)?;
    }
    body.truncate(length);
    Ok(body)
}

/// Writes all of `bytes` before `deadline`, however slowly the client takes them.
fn write_all_by(stream: &mut TcpStream, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(time_left(deadline, Instant::now())?))?;
        match stream.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Ends the reply and reads what the client still sends for a moment: closing a socket with unread
/// bytes resets it, which can take the reply with it.
fn farewell(stream: TcpStream) {
    if stream.shutdown(Shutdown::Write).is_err() {
        return;
    }
    let mut socket = DeadlineStream::uncapped(stream, deadline_after(Instant::now(), FAREWELL_TIMEOUT));
    let mut scratch = [0_u8; 4096];
    while matches!(socket.read(&mut scratch), Ok(read) if read > 0) {}
}

fn reply_head(status: u16, content_type: &str, length: u64, allow: Option<&str>) -> String {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        status_text(status)
    );
    if status == 401 {
        head.push_str("WWW-Authenticate: Bearer\r\n");
    }
    if let Some(allow) = allow {
        head.push_str(&format!("Allow: {allow}\r\n"));
    }
    head.push_str("\r\n");
    head
}

fn json_bytes(status: u16, body: &str, allow: Option<&str>) -> Vec<u8> {
    let mut bytes = reply_head(status, "application/json", body.len() as u64, allow).into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

fn refusal_bytes(refusal: &HttpRefusal, allow: Option<&str>) -> Vec<u8> {
    json_bytes(refusal.status, &refusal.body(), allow)
}

fn send_file(stream: &mut TcpStream, file: &RenderedFile, limit: Duration) -> io::Result<()> {
    let opened = std::fs::File::open(&file.path).and_then(|opened| {
        let length = opened.metadata()?.len();
        Ok((opened, length))
    });
    let (mut source, length) = match opened {
        Ok(opened) => opened,
        Err(err) => {
            let refusal = HttpRefusal::new(404, "file_not_found", format!("{}: {err}", file.name));
            let deadline = deadline_after(Instant::now(), limit);
            return write_all_by(stream, &refusal_bytes(&refusal, None), deadline);
        }
    };
    let head = reply_head(200, content_type(&file.name), length, None);
    write_all_by(stream, head.as_bytes(), deadline_after(Instant::now(), limit))?;
    let mut chunk = vec![0_u8; FILE_CHUNK];
    let mut left = length;
    while left > 0 {
        let most = usize::try_from(left).map_or(FILE_CHUNK, |left| left.min(FILE_CHUNK));
        let read = source.read(&mut chunk[..most])?;
        if read == 0 {
            // The file shrank. The short body tells the client, whose length no longer matches.
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        write_all_by(stream, &chunk[..read], deadline_after(Instant::now(), limit))?;
        left -= read as u64;
    }
    Ok(())
}

fn content_type(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "webm" => "video/webm",
        "json" => "application/json",
        "exr" => "image/x-exr",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_name_the_list_a_render_or_one_of_its_files() {
        assert_eq!(Route::of("/v1/renders"), Some(Route::All));
        assert_eq!(Route::of("/v1/renders/7"), Some(Route::One("7")));
        assert_eq!(
            Route::of("/v1/renders/7/files/a/b.png"),
            Some(Route::File("7", "a/b.png"))
        );
        for path in ["/", "/v1", "/v1/renders/", "/v1/rendersx", "/v1/renders/7/other"] {
            assert_eq!(Route::of(path), None, "{path}");
        }
    }

    #[test]
    fn reading_and_changing_need_different_permissions() {
        assert_eq!(Route::All.rule("GET").0, Some(Permission::Read));
        assert_eq!(Route::All.rule("POST").0, Some(Permission::EditScene));
        assert_eq!(Route::One("1").rule("DELETE").0, Some(Permission::EditScene));
        assert_eq!(Route::One("1").rule("POST"), (None, "GET, DELETE"));
        assert_eq!(Route::File("1", "a").rule(""), (None, "GET"));
    }
}
