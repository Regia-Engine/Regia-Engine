// SPDX-License-Identifier: MPL-2.0
//! A minimal HTTP/1.1 client for loopback devtools endpoints (Chromium's `/json/list`, WebDriver).
//! Loopback only, one request per connection (`Connection: close`), `Content-Length` and chunked
//! bodies (RFC 9112 §§ 6–7). No TLS, redirects or proxies: none is ever needed on loopback.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::error::BridgeError;
use crate::policy::{ensure_loopback, ensure_loopback_url};

/// Largest response body read (a WebDriver screenshot or a long target list fits easily).
const MAX_BODY: usize = 64 * 1024 * 1024;

/// A response: status code and body text.
#[derive(Debug)]
pub struct HttpResponse {
    /// Status code.
    pub status: u16,
    /// Body.
    pub body: String,
}

/// A socket whose reads and writes all end by one instant, however many there are. A socket timeout
/// alone bounds each operation, so a peer that sends a byte now and then would never run into it.
struct TimedStream {
    stream: TcpStream,
    /// `None`: `timeout` reaches past what an [`Instant`] can hold, so nothing ends the request.
    end: Option<Instant>,
}

impl TimedStream {
    /// The time left before `end` (`None`: unlimited), or a timeout error when there is none.
    fn left(end: Option<Instant>) -> std::io::Result<Option<Duration>> {
        let Some(end) = end else {
            return Ok(None);
        };
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the request ran out of time",
            ));
        }
        Ok(Some(left))
    }

    fn connect(addr: &SocketAddr, end: Option<Instant>) -> std::io::Result<Self> {
        let stream = match Self::left(end)? {
            Some(left) => TcpStream::connect_timeout(addr, left)?,
            None => TcpStream::connect(addr)?,
        };
        Ok(Self { stream, end })
    }
}

impl Read for TimedStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(Self::left(self.end)?)?;
        self.stream.read(buf)
    }
}

impl Write for TimedStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.set_write_timeout(Self::left(self.end)?)?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// Sends one request to a loopback URL (`http://127.0.0.1:4444/session`). `timeout` bounds the whole
/// exchange: connecting, sending and reading the response to its end.
pub fn request(
    method: &str,
    url: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<HttpResponse, BridgeError> {
    let end = Instant::now().checked_add(timeout);
    ensure_loopback_url(url)?;
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| BridgeError::invalid_params(format!("`{url}` is not an http:// URL")))?;
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, "/"),
    };
    let authority_with_port = if authority
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
    {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let addr = authority_with_port
        .to_socket_addrs()
        .map_err(|e| BridgeError::devtools(format!("resolve {authority}: {e}")))?
        .next()
        .ok_or_else(|| BridgeError::devtools(format!("{authority} resolves to nothing")))?;
    ensure_loopback(&addr)?;
    let mut stream = TimedStream::connect(&addr, end)
        .map_err(|e| BridgeError::devtools(format!("connect {addr}: {e}")))?;
    let body = body.unwrap_or("");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nAccept: application/json\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body.as_bytes()))
        .map_err(|e| BridgeError::devtools(format!("send to {addr}: {e}")))?;
    // Read until the response is complete by its own framing: some servers (Chromium's devtools
    // endpoint) keep the connection open despite `Connection: close`.
    let mut raw = Vec::new();
    let mut end = ResponseEnd::default();
    let mut buf = [0u8; 16 * 1024];
    while !end.reached(&raw) {
        let n = stream
            .read(&mut buf)
            .map_err(|e| BridgeError::devtools(format!("read from {addr}: {e}")))?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > MAX_BODY + 64 * 1024 {
            return Err(BridgeError::devtools("HTTP response over the cap"));
        }
    }
    parse_response(&raw)
}

/// Finds where a response ends by its framing (`Content-Length`, or a chunked body that reached its
/// last chunk) while it arrives. Without either, the body runs to the end of the connection. Keeps its
/// place between calls, so the bytes of a response are looked at once however small the reads are.
#[derive(Debug)]
enum ResponseEnd {
    /// Looking for the blank line after the header; no blank line starts before byte `from`.
    Head { from: usize },
    /// The response ends at this byte.
    At(usize),
    /// A chunk's size line starts at byte `line` (maybe not received yet); its line end does not
    /// start before byte `from`.
    Chunk { line: usize, from: usize },
    /// Only the end of the connection ends the response.
    Close,
}

impl Default for ResponseEnd {
    fn default() -> Self {
        Self::Head { from: 0 }
    }
}

impl ResponseEnd {
    /// Whether `raw`, everything received so far, holds the whole response. Framing that
    /// [`parse_response`] refuses counts as an end: more bytes cannot repair it.
    fn reached(&mut self, raw: &[u8]) -> bool {
        loop {
            match *self {
                Self::Head { from } => {
                    let Some(at) = find(raw, from, b"\r\n\r\n") else {
                        *self = Self::Head {
                            from: from.max(raw.len().saturating_sub(3)),
                        };
                        return false;
                    };
                    let body = at + 4;
                    let Ok(head) = std::str::from_utf8(&raw[..at]) else {
                        *self = Self::At(body);
                        continue;
                    };
                    *self = match body_framing(head) {
                        BodyFraming::Chunked => Self::Chunk {
                            line: body,
                            from: body,
                        },
                        BodyFraming::Length(length) => Self::At(body.saturating_add(length)),
                        BodyFraming::Close => Self::Close,
                    };
                }
                Self::At(end) => return raw.len() >= end,
                Self::Chunk { line, from } => {
                    let Some(line_end) = find(raw, from, b"\r\n") else {
                        *self = Self::Chunk {
                            line,
                            from: from.max(raw.len().saturating_sub(1)),
                        };
                        return false;
                    };
                    let data = line_end + 2;
                    let next = match chunk_size(&raw[line..line_end]) {
                        Ok(size) if size > 0 && size <= MAX_BODY => data + size + 2,
                        _ => {
                            *self = Self::At(data);
                            continue;
                        }
                    };
                    *self = Self::Chunk {
                        line: next,
                        from: next,
                    };
                }
                Self::Close => return false,
            }
        }
    }
}

/// The first `needle` in `raw` that starts at byte `from` or later (`from` may be past the end).
fn find(raw: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    raw.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|at| from + at)
}

/// How a response's body is delimited (RFC 9112 § 6.3: chunked wins over a length).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyFraming {
    Chunked,
    Length(usize),
    Close,
}

fn body_framing(head: &str) -> BodyFraming {
    let mut framing = BodyFraming::Close;
    for line in head.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
            return BodyFraming::Chunked;
        }
        if name.eq_ignore_ascii_case("content-length") {
            framing = value
                .parse::<usize>()
                .map_or(BodyFraming::Close, BodyFraming::Length);
        }
    }
    framing
}

/// The size in a chunk's size line (hexadecimal, extensions after `;` ignored).
fn chunk_size(line: &[u8]) -> Result<usize, BridgeError> {
    let text = std::str::from_utf8(line).map_err(|_| BridgeError::devtools("bad chunk size"))?;
    let text = text.split(';').next().unwrap_or_default().trim();
    usize::from_str_radix(text, 16).map_err(|_| BridgeError::devtools("bad chunk size"))
}

/// Parses a complete HTTP/1.1 response.
pub fn parse_response(raw: &[u8]) -> Result<HttpResponse, BridgeError> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| BridgeError::devtools("HTTP response without a header end"))?;
    let head =
        std::str::from_utf8(&raw[..split]).map_err(|_| BridgeError::devtools("HTTP header is not UTF-8"))?;
    let body = &raw[split + 4..];
    let status = head
        .split("\r\n")
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| BridgeError::devtools("bad HTTP status line"))?;
    let body = match body_framing(head) {
        BodyFraming::Chunked => dechunk(body)?,
        BodyFraming::Length(length) => body
            .get(..length)
            .ok_or_else(|| BridgeError::devtools("HTTP body shorter than Content-Length"))?
            .to_vec(),
        BodyFraming::Close => body.to_vec(),
    };
    if body.len() > MAX_BODY {
        return Err(BridgeError::devtools("HTTP body over the cap"));
    }
    let body = String::from_utf8(body).map_err(|_| BridgeError::devtools("HTTP body is not UTF-8"))?;
    Ok(HttpResponse { status, body })
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>, BridgeError> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| BridgeError::devtools("truncated chunk size"))?;
        let size = chunk_size(&body[..line_end])?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        // The size is the peer's word: bounded first, so that the sums below cannot overflow.
        if size > MAX_BODY.saturating_sub(out.len()) || body.len() < size + 2 {
            return Err(BridgeError::devtools("truncated or oversized chunk"));
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `raw` is a whole response, received at once and received byte by byte.
    fn is_complete(raw: &[u8]) -> bool {
        let whole = ResponseEnd::default().reached(raw);
        let mut end = ResponseEnd::default();
        let first = (0..=raw.len()).find(|&n| end.reached(&raw[..n]));
        assert_eq!(first.is_some(), whole, "{}", String::from_utf8_lossy(raw));
        whole
    }

    #[test]
    fn parses_length_and_chunked_bodies() {
        let r = parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}trailing").expect("length");
        assert_eq!((r.status, r.body.as_str()), (200, "{}"));
        let r = parse_response(b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n")
            .expect("chunked");
        assert_eq!((r.status, r.body.as_str()), (404, "abcde"));
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nff\r\nab").is_err());
        assert!(parse_response(b"garbage").is_err());
        assert!(is_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"));
        assert!(!is_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n{}"));
        assert!(is_complete(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n\r\n"
        ));
        assert!(!is_complete(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n"
        ));
        assert!(!is_complete(b"HTTP/1.1 200 OK\r\n\r\nbody until close"));
    }

    #[test]
    fn refuses_remote_hosts_before_connecting() {
        let err = request(
            "GET",
            "http://192.0.2.75:9222/json/list",
            None,
            Duration::from_millis(1),
        )
        .expect_err("remote");
        assert_eq!(err.reason(), Some("not_loopback"));
    }

    /// A chunk size near the integer limit is an oversized chunk, not an overflow.
    #[test]
    fn a_chunk_size_near_the_integer_limit_is_refused() {
        for size in [usize::MAX, usize::MAX - 1, usize::MAX - 2] {
            let raw =
                format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n{size:x}\r\nab\r\n");
            assert!(parse_response(raw.as_bytes()).is_err(), "{size:x}");
        }
    }

    /// Accepts one connection, reads the request's header, then runs `answer` on it.
    fn serve_once(answer: impl FnOnce(TcpStream) + Send + 'static) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/json", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut seen = Vec::new();
            let mut byte = [0u8; 1];
            while !seen.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                seen.push(byte[0]);
            }
            answer(stream);
        });
        (url, server)
    }

    /// The timeout bounds the whole exchange: a peer that keeps sending a byte before each read
    /// would time out does not hold the caller.
    #[test]
    fn a_trickled_response_ends_at_the_timeout() {
        let (url, server) = serve_once(|mut stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n");
            for _ in 0..150 {
                if stream.write_all(b" ").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let started = std::time::Instant::now();
        let result = request("GET", &url, None, Duration::from_millis(200));
        let took = started.elapsed();
        assert!(result.is_err(), "{result:?}");
        assert!(took < Duration::from_millis(1500), "took {took:?}");
        server.join().expect("server");
    }

    /// A body in very many small chunks arrives whole.
    #[test]
    fn a_body_in_many_small_chunks_is_read() {
        const CHUNKS: usize = 1 << 20;
        let (url, server) = serve_once(|mut stream| {
            let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for _ in 0..CHUNKS {
                raw.extend_from_slice(b"1\r\na\r\n");
            }
            raw.extend_from_slice(b"0\r\n\r\n");
            let _ = stream.write_all(&raw);
        });
        let response = request("GET", &url, None, Duration::from_secs(120)).expect("response");
        assert_eq!(response.body.len(), CHUNKS);
        server.join().expect("server");
    }
}
