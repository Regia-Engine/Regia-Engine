// SPDX-License-Identifier: MPL-2.0
//! One HTTP/1.1 request per connection. `GET` only, `Connection: close`.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use crate::crypto::{decode_key, proof_ok};
use crate::error::HandoffError;

const MAX_HEADERS: usize = 8192;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Status and body of one response.
#[derive(Debug)]
pub(crate) struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Body of `Content-Length` bytes.
    pub body: Vec<u8>,
}

/// Parsed request line and the pairing header, if the client sent one.
#[derive(Debug)]
pub(crate) struct HttpRequest {
    /// Path from the request line, without a query.
    pub path: String,
    /// Raw `Authorization` value.
    pub authorization: Option<String>,
}

/// `GET path` with the pairing proof. Fails before a response when the address does not connect.
pub(crate) fn get(
    addr: &str,
    port: u16,
    path: &str,
    token_hex: &str,
    max_body: usize,
) -> Result<HttpResponse, HandoffError> {
    let ip: Ipv4Addr = addr
        .parse()
        .map_err(|_| HandoffError::BadPayload("address".to_string()))?;
    let mut stream = TcpStream::connect_timeout(&SocketAddr::from((ip, port)), Duration::from_millis(1500))?;
    prepare(&stream)?;
    let head = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}:{port}\r\nAuthorization: Regia-HMAC {token_hex}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    read_response(&mut stream, max_body)
}

/// Read one request from an accepted socket.
pub(crate) fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, HandoffError> {
    prepare(stream)?;
    let raw = read_headers(stream)?;
    parse_request(&raw)
}

/// Write one response and close the write side of the exchange.
pub(crate) fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), HandoffError> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: {content_type}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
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
    // BSD/macOS/iOS `accept()` inherits `O_NONBLOCK` from a non-blocking listener.
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(())
}

fn read_response(stream: &mut TcpStream, max_body: usize) -> Result<HttpResponse, HandoffError> {
    let raw = read_headers(stream)?;
    let (status, len) = parse_status(&raw)?;
    if len > max_body {
        return Err(HandoffError::Protocol("body".to_string()));
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok(HttpResponse { status, body })
}

fn read_headers(stream: &mut TcpStream) -> Result<Vec<u8>, HandoffError> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if buf.len() >= MAX_HEADERS {
            return Err(HandoffError::Protocol("headers".to_string()));
        }
        match stream.read(&mut byte) {
            Ok(0) => return Err(HandoffError::Protocol("eof".to_string())),
            Ok(_) => buf.push(byte[0]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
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

fn parse_status(raw: &[u8]) -> Result<(u16, usize), HandoffError> {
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
        }
    }
    Ok((status, len))
}
