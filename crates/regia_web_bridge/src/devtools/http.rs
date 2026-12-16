// SPDX-License-Identifier: MPL-2.0
//! A minimal HTTP/1.1 client for loopback devtools endpoints (Chromium's `/json/list`, WebDriver).
//! Loopback only, one request per connection (`Connection: close`), `Content-Length` and chunked
//! bodies (RFC 9112 §§ 6–7). No TLS, redirects or proxies: none is ever needed on loopback.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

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

/// Sends one request to a loopback URL (`http://127.0.0.1:4444/session`).
pub fn request(
    method: &str,
    url: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<HttpResponse, BridgeError> {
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
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| BridgeError::devtools(format!("connect {addr}: {e}")))?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|e| BridgeError::devtools(format!("socket timeouts: {e}")))?;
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
    let mut buf = [0u8; 16 * 1024];
    loop {
        if is_complete(&raw) {
            break;
        }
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

/// Whether `raw` holds a whole response by its framing (`Content-Length`, or a chunked body that
/// reached its last chunk). Without either, the body runs to the end of the connection.
fn is_complete(raw: &[u8]) -> bool {
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let Ok(head) = std::str::from_utf8(&raw[..split]) else {
        return false;
    };
    let body = &raw[split + 4..];
    for line in head.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            return value.parse::<usize>().is_ok_and(|length| body.len() >= length);
        }
        if name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
            return dechunk(body).is_ok();
        }
    }
    false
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
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| BridgeError::devtools("bad HTTP status line"))?;
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            length = value.parse::<usize>().ok();
        }
    }
    let body = if chunked {
        dechunk(body)?
    } else if let Some(length) = length {
        body.get(..length)
            .ok_or_else(|| BridgeError::devtools("HTTP body shorter than Content-Length"))?
            .to_vec()
    } else {
        body.to_vec()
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
        let size_text =
            std::str::from_utf8(&body[..line_end]).map_err(|_| BridgeError::devtools("bad chunk size"))?;
        let size_text = size_text.split(';').next().unwrap_or_default().trim();
        let size =
            usize::from_str_radix(size_text, 16).map_err(|_| BridgeError::devtools("bad chunk size"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 || out.len() + size > MAX_BODY {
            return Err(BridgeError::devtools("truncated or oversized chunk"));
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
