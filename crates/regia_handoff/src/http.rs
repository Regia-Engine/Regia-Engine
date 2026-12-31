// SPDX-License-Identifier: MPL-2.0
//! One HTTP/1.1 request per connection. `GET` only, `Connection: close`.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use crate::crypto::{decode_key, proof_ok};
use crate::error::HandoffError;
use crate::limit::Limit;

const MAX_HEADERS: usize = 8192;

/// Response header that proves the manifest. A version 1 receiver ignores it.
const MANIFEST_PROOF_HEADER: &str = "Regia-Manifest-Proof";

/// Status and body of one response.
#[derive(Debug)]
pub(crate) struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Body of `Content-Length` bytes.
    pub body: Vec<u8>,
    /// Raw [`MANIFEST_PROOF_HEADER`] value.
    pub manifest_proof: Option<String>,
}

/// Parsed request line and the pairing header, if the client sent one.
#[derive(Debug)]
pub(crate) struct HttpRequest {
    /// Path from the request line, without a query.
    pub path: String,
    /// Raw `Authorization` value.
    pub authorization: Option<String>,
}

/// One response to write.
pub(crate) struct HttpReply<'a> {
    /// HTTP status code.
    pub status: u16,
    /// Reason phrase.
    pub reason: &'a str,
    /// `Content-Type` value.
    pub content_type: &'a str,
    /// Whole body.
    pub body: &'a [u8],
    /// [`MANIFEST_PROOF_HEADER`] value, for the manifest only.
    pub manifest_proof: Option<&'a str>,
}

/// `GET path` with the pairing proof. Fails before a response when the address does not connect.
pub(crate) fn get(
    addr: &str,
    port: u16,
    path: &str,
    token_hex: &str,
    max_body: usize,
    limit: &mut Limit<'_>,
) -> Result<HttpResponse, HandoffError> {
    let ip: Ipv4Addr = addr
        .parse()
        .map_err(|_| HandoffError::BadPayload("address".to_string()))?;
    let mut stream = TcpStream::connect_timeout(&SocketAddr::from((ip, port)), Duration::from_millis(1500))?;
    prepare(&stream)?;
    let head = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}:{port}\r\nAuthorization: Regia-HMAC {token_hex}\r\nConnection: close\r\n\r\n"
    );
    write_all(&mut stream, head.as_bytes(), limit)?;
    read_response(&mut stream, max_body, limit)
}

/// Read one request from an accepted socket.
pub(crate) fn read_request(
    stream: &mut TcpStream,
    limit: &mut Limit<'_>,
) -> Result<HttpRequest, HandoffError> {
    prepare(stream)?;
    let raw = read_headers(stream, limit)?;
    parse_request(&raw)
}

/// Write one response. The caller closes the connection.
pub(crate) fn write_response(
    stream: &mut TcpStream,
    reply: &HttpReply<'_>,
    limit: &mut Limit<'_>,
) -> Result<(), HandoffError> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: {}\r\n",
        reply.status,
        reply.reason,
        reply.body.len(),
        reply.content_type,
    );
    if let Some(proof) = reply.manifest_proof {
        head.push_str(&format!("{MANIFEST_PROOF_HEADER}: {proof}\r\n"));
    }
    head.push_str("\r\n");
    limit.allow_body(reply.body.len());
    write_all(stream, head.as_bytes(), limit)?;
    write_all(stream, reply.body, limit)
}

/// `true` when `authorization` is `Regia-HMAC` plus the proof for this game and path.
pub(crate) fn authorized(
    authorization: Option<&str>,
    secret: &[u8; 32],
    game_id: &str,
    manifest_path: &str,
) -> bool {
    let Some(value) = authorization else {
        return false;
    };
    let Some(hex) = value.trim().strip_prefix("Regia-HMAC ") else {
        return false;
    };
    let Ok(presented) = decode_key(hex) else {
        return false;
    };
    proof_ok(secret, game_id, manifest_path, &presented)
}

fn prepare(stream: &TcpStream) -> Result<(), HandoffError> {
    // An accepted socket is non-blocking on some systems and blocking on others. `Limit` needs
    // the first.
    stream.set_nonblocking(true)?;
    stream.set_nodelay(true)?;
    Ok(())
}

/// Run `io` until it moves at least one byte or reports the end, within `limit`.
fn moved(
    limit: &mut Limit<'_>,
    mut io: impl FnMut() -> std::io::Result<usize>,
) -> Result<usize, HandoffError> {
    loop {
        limit.check()?;
        match io() {
            Ok(n) => {
                limit.progress();
                return Ok(n);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => limit.nap(),
            Err(err) => return Err(err.into()),
        }
    }
}

/// The most one write hands to the socket. Windows takes a write of any size into a socket whose buffer
/// is empty, so one large write would look finished while the reader has taken nothing.
const WRITE_PIECE: usize = 64 * 1024;

fn write_all(stream: &mut TcpStream, mut bytes: &[u8], limit: &mut Limit<'_>) -> Result<(), HandoffError> {
    while !bytes.is_empty() {
        let piece = bytes.get(..WRITE_PIECE).unwrap_or(bytes);
        let n = moved(limit, || stream.write(piece))?;
        if n == 0 {
            return Err(HandoffError::Io(std::io::ErrorKind::WriteZero.into()));
        }
        bytes = bytes.get(n..).unwrap_or(&[]);
    }
    Ok(())
}

fn read_response(
    stream: &mut TcpStream,
    max_body: usize,
    limit: &mut Limit<'_>,
) -> Result<HttpResponse, HandoffError> {
    let raw = read_headers(stream, limit)?;
    let (status, len, manifest_proof) = parse_status(&raw)?;
    if len > max_body {
        return Err(HandoffError::Protocol("body".to_string()));
    }
    limit.allow_body(len);
    let mut body = vec![0u8; len];
    let mut rest = body.as_mut_slice();
    while !rest.is_empty() {
        let n = moved(limit, || stream.read(rest))?;
        if n == 0 {
            return Err(HandoffError::Io(std::io::ErrorKind::UnexpectedEof.into()));
        }
        rest = rest.get_mut(n..).unwrap_or(&mut []);
    }
    Ok(HttpResponse {
        status,
        body,
        manifest_proof,
    })
}

fn read_headers(stream: &mut TcpStream, limit: &mut Limit<'_>) -> Result<Vec<u8>, HandoffError> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if buf.len() >= MAX_HEADERS {
            return Err(HandoffError::Protocol("headers".to_string()));
        }
        if moved(limit, || stream.read(&mut byte))? == 0 {
            return Err(HandoffError::Protocol("eof".to_string()));
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return Ok(buf);
        }
    }
}

fn parse_request(raw: &[u8]) -> Result<HttpRequest, HandoffError> {
    let text = std::str::from_utf8(raw).map_err(|_| HandoffError::Protocol("headers".to_string()))?;
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if method != "GET" || version != "HTTP/1.1" || path.is_empty() || path.contains('?') {
        return Err(HandoffError::Protocol("request".to_string()));
    }
    let mut authorization = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(HandoffError::Protocol("header".to_string()));
        };
        if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.trim().to_string());
        }
    }
    Ok(HttpRequest {
        path: path.to_string(),
        authorization,
    })
}

fn parse_status(raw: &[u8]) -> Result<(u16, usize, Option<String>), HandoffError> {
    let text = std::str::from_utf8(raw).map_err(|_| HandoffError::Protocol("headers".to_string()))?;
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let version = parts.next().unwrap_or("");
    let code = parts.next().unwrap_or("");
    if version != "HTTP/1.1" {
        return Err(HandoffError::Protocol("status".to_string()));
    }
    let status: u16 = code
        .parse()
        .map_err(|_| HandoffError::Protocol("status".to_string()))?;
    let mut len = 0usize;
    let mut proof = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(HandoffError::Protocol("header".to_string()));
        };
        if name.eq_ignore_ascii_case("content-length") {
            len = value
                .trim()
                .parse()
                .map_err(|_| HandoffError::Protocol("length".to_string()))?;
        } else if name.eq_ignore_ascii_case(MANIFEST_PROOF_HEADER) {
            proof = Some(value.trim().to_string());
        }
    }
    Ok((status, len, proof))
}
