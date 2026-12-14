// SPDX-License-Identifier: MPL-2.0
//! The admission hello: the first message of a browser session, before any sealed record.

use std::net::IpAddr;

use super::{AdmissionRequest, AdmissionTicket, HubAdmission, WebNetError};
use crate::wire::{WireReader, WireWriter};

/// First bytes of a [`WebHello`]: "RGW" and the hello format generation.
pub const WEB_HELLO_MAGIC: [u8; 4] = *b"RGW1";
/// Version byte after the magic.
pub const WEB_HELLO_VERSION: u8 = 1;
/// Longest encoded hello; longer input is refused before parsing.
pub const MAX_WEB_HELLO_BYTES: usize = 1024;
/// Longest join grant a hello carries.
pub const MAX_HELLO_GRANT_BYTES: usize = 512;

/// What a browser sends first on a new session: the first binary WebSocket message, or the first
/// bytes of the WebTransport session's first bidirectional stream. It carries the join grant and
/// the package's content hash in the body, never in the URL or a header, so access logs and proxies
/// do not record grants. The page `Origin` and the route (URL path) come from the HTTP request.
#[derive(Clone, PartialEq, Eq)]
pub struct WebHello {
    /// Content hash the browser package runs.
    pub content_hash: [u8; 32],
    /// Sealed join grant from the hub.
    pub grant: Vec<u8>,
}

impl std::fmt::Debug for WebHello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebHello")
            .field("grant_bytes", &self.grant.len())
            .finish_non_exhaustive()
    }
}

impl WebHello {
    /// The encoded hello; `None` when the grant is longer than [`MAX_HELLO_GRANT_BYTES`].
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut w = WireWriter::new();
        w.raw(&WEB_HELLO_MAGIC);
        w.u8(WEB_HELLO_VERSION);
        w.raw(&self.content_hash);
        w.bytes_u16(&self.grant, MAX_HELLO_GRANT_BYTES).ok()?;
        w.finish_checked().ok()
    }

    /// Decodes a hello; anything else is [`WebNetError::GrantInvalid`] (a session that does not
    /// start with a hello is not admitted).
    pub fn decode(bytes: &[u8]) -> Result<Self, WebNetError> {
        if bytes.len() > MAX_WEB_HELLO_BYTES {
            return Err(WebNetError::GrantInvalid);
        }
        let parse = || -> Option<Self> {
            let mut r = WireReader::new(bytes);
            if r.array::<4>().ok()? != WEB_HELLO_MAGIC || r.u8().ok()? != WEB_HELLO_VERSION {
                return None;
            }
            let content_hash = r.array::<32>().ok()?;
            let grant = r.bytes_u16(MAX_HELLO_GRANT_BYTES).ok()?.to_vec();
            r.is_empty().then_some(Self { content_hash, grant })
        };
        parse().ok_or(WebNetError::GrantInvalid)
    }

    /// Runs `admission` for a session from client address `peer` whose HTTP request had `origin`
    /// and `route` and whose first message was `hello` bytes.
    pub fn admit(
        admission: &mut HubAdmission,
        peer: IpAddr,
        origin: &str,
        route: &str,
        hello: &[u8],
        now_s: u64,
    ) -> Result<AdmissionTicket, WebNetError> {
        let hello = Self::decode(hello)?;
        admission.admit(
            &AdmissionRequest {
                peer,
                origin,
                route,
                grant: &hello.grant,
                content_hash: hello.content_hash,
            },
            now_s,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_round_trips_and_refuses_garbage_without_showing_the_grant() {
        let hello = WebHello {
            content_hash: [3; 32],
            grant: vec![9; 100],
        };
        let bytes = hello.encode().expect("fits");
        assert_eq!(WebHello::decode(&bytes), Ok(hello.clone()));
        for n in 0..bytes.len() {
            assert!(WebHello::decode(&bytes[..n]).is_err());
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(WebHello::decode(&longer).is_err());
        assert!(WebHello::decode(&vec![0; MAX_WEB_HELLO_BYTES + 1]).is_err());
        assert!(
            WebHello {
                content_hash: [0; 32],
                grant: vec![0; MAX_HELLO_GRANT_BYTES + 1],
            }
            .encode()
            .is_none()
        );
        assert!(!format!("{hello:?}").contains("9, 9"));
    }
}
