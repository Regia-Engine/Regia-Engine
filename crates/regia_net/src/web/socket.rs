// SPDX-License-Identifier: MPL-2.0
//! A bounded queue pair that an async browser transport feeds, behind [`DatagramSocket`].

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use super::{WebLinkCaps, WebNetError, WebPeerId, peer_token};
use crate::socket::DatagramSocket;

/// Bounds of a [`WebDatagramSocket`]'s queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebQueueLimits {
    /// Records waiting for the endpoint to read.
    pub inbound_records: usize,
    /// Bytes waiting for the endpoint to read.
    pub inbound_bytes: usize,
    /// Records waiting for the browser writer.
    pub outbound_records: usize,
    /// Bytes waiting for the browser writer.
    pub outbound_bytes: usize,
}

impl Default for WebQueueLimits {
    /// 256 records / 256 KiB each way: a few hundred milliseconds of a busy link.
    fn default() -> Self {
        Self {
            inbound_records: 256,
            inbound_bytes: 256 * 1024,
            outbound_records: 256,
            outbound_bytes: 256 * 1024,
        }
    }
}

/// Counters of a [`WebDatagramSocket`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebQueueStats {
    /// Records the endpoint read.
    pub received: u64,
    /// Records handed to the browser writer.
    pub sent: u64,
    /// Inbound records dropped because the queue was full.
    pub inbound_dropped: u64,
    /// Inbound records refused as larger than the record budget.
    pub inbound_oversize: u64,
    /// Sends refused (`WouldBlock`) because the outbound queue was full.
    pub outbound_full: u64,
    /// Sends refused before queueing as larger than the record budget.
    pub outbound_oversize: u64,
    /// Most outbound bytes queued at once.
    pub peak_outbound_bytes: usize,
    /// Bytes of the records handed to the browser writer.
    pub bytes_sent: u64,
    /// Bytes of the records the endpoint read.
    pub bytes_received: u64,
}

/// One browser link (a WebTransport session or a WebSocket) as a [`DatagramSocket`]: the
/// transport's reader pushes each received datagram/message with [`Self::push_inbound`], its
/// writer drains [`Self::pop_outbound`]. Both queues are bounded; nothing blocks. Cloning gives
/// another handle to the same link, so the async reader/writer and the endpoint share it.
///
/// The browser client dials [`super::WEB_SERVER_TOKEN`]; its own local address is a peer token.
/// Neither is loopback, so [`crate::CryptoMode::Auto`] always requires the sealed suite.
#[derive(Debug, Clone)]
pub struct WebDatagramSocket {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug)]
struct Inner {
    local: SocketAddr,
    remote: SocketAddr,
    caps: WebLinkCaps,
    limits: WebQueueLimits,
    inbound: VecDeque<Vec<u8>>,
    inbound_bytes: usize,
    outbound: VecDeque<Vec<u8>>,
    outbound_bytes: usize,
    stats: WebQueueStats,
    closed: bool,
}

impl WebDatagramSocket {
    /// A link from `local` to `remote`.
    pub fn new(local: SocketAddr, remote: SocketAddr, caps: WebLinkCaps, limits: WebQueueLimits) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                local,
                remote,
                caps,
                limits,
                inbound: VecDeque::new(),
                inbound_bytes: 0,
                outbound: VecDeque::new(),
                outbound_bytes: 0,
                stats: WebQueueStats::default(),
                closed: false,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A browser client's link to the server behind the gateway.
    pub fn browser_client(caps: WebLinkCaps, limits: WebQueueLimits) -> Self {
        Self::new(peer_token(WebPeerId(0)), super::WEB_SERVER_TOKEN, caps, limits)
    }

    /// The link's caps.
    pub fn caps(&self) -> WebLinkCaps {
        self.lock().caps
    }

    /// Replaces the caps, when the transport reports a new `maxDatagramSize`.
    pub fn set_caps(&self, caps: WebLinkCaps) {
        self.lock().caps = caps;
    }

    /// One datagram or binary message from the transport's reader. An oversize record or a full
    /// queue drops it and counts the drop; the endpoint treats it as loss.
    pub fn push_inbound(&self, bytes: &[u8]) -> Result<(), WebNetError> {
        let mut s = self.lock();
        if s.closed {
            return Err(WebNetError::Closed);
        }
        if let Err(e) = s.caps.check_record(bytes.len()) {
            s.stats.inbound_oversize += 1;
            return Err(e);
        }
        if s.inbound.len() >= s.limits.inbound_records
            || s.inbound_bytes + bytes.len() > s.limits.inbound_bytes
        {
            s.stats.inbound_dropped += 1;
            return Err(WebNetError::InboundFull);
        }
        s.inbound_bytes += bytes.len();
        s.inbound.push_back(bytes.to_vec());
        Ok(())
    }

    /// The next record for the transport's writer.
    pub fn pop_outbound(&self) -> Option<Vec<u8>> {
        let mut s = self.lock();
        let record = s.outbound.pop_front()?;
        s.outbound_bytes -= record.len();
        s.stats.sent += 1;
        s.stats.bytes_sent += record.len() as u64;
        Some(record)
    }

    /// Records waiting for the writer, and their bytes.
    pub fn outbound_backlog(&self) -> (usize, usize) {
        let s = self.lock();
        (s.outbound.len(), s.outbound_bytes)
    }

    /// Counters.
    pub fn stats(&self) -> WebQueueStats {
        self.lock().stats
    }

    /// Closes the link and drops queued records. A later send fails with `NotConnected`. A later
    /// receive returns `Ok(None)`.
    pub fn close(&self) {
        let mut s = self.lock();
        s.closed = true;
        s.inbound.clear();
        s.outbound.clear();
        s.inbound_bytes = 0;
        s.outbound_bytes = 0;
    }

    /// True after [`Self::close`].
    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }
}

impl DatagramSocket for WebDatagramSocket {
    fn send_to(&mut self, bytes: &[u8], dest: SocketAddr) -> io::Result<()> {
        let mut guard = self.lock();
        let s = &mut *guard;
        if s.closed {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "web link closed"));
        }
        if dest != s.remote {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "a web link reaches only its own remote",
            ));
        }
        if let Err(e) = s.caps.check_record(bytes.len()) {
            s.stats.outbound_oversize += 1;
            return Err(io::Error::new(io::ErrorKind::InvalidInput, e.code()));
        }
        if s.outbound.len() >= s.limits.outbound_records
            || s.outbound_bytes + bytes.len() > s.limits.outbound_bytes
        {
            s.stats.outbound_full += 1;
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "web outbound queue full",
            ));
        }
        s.outbound_bytes += bytes.len();
        s.stats.peak_outbound_bytes = s.stats.peak_outbound_bytes.max(s.outbound_bytes);
        s.outbound.push_back(bytes.to_vec());
        Ok(())
    }

    fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<Option<(usize, SocketAddr)>> {
        let mut s = self.lock();
        let Some(record) = s.inbound.pop_front() else {
            return Ok(None);
        };
        s.inbound_bytes -= record.len();
        s.stats.received += 1;
        s.stats.bytes_received += record.len() as u64;
        let n = record.len().min(buf.len());
        buf[..n].copy_from_slice(&record[..n]);
        Ok(Some((n, s.remote)))
    }

    fn max_datagram_size(&self, _dest: SocketAddr) -> usize {
        self.lock().caps.record_budget()
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.lock().local)
    }
}

/// What a browser datagram writer's `desiredSize` allows (W3C Streams § 5: a number while the
/// stream is writable, zero or less while its queue is full, `null` once it has errored or closed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(
        feature = "browser-webtransport",
        target_arch = "wasm32",
        target_os = "unknown"
    )),
    allow(dead_code)
)]
pub(crate) enum WriterGate {
    /// Room in the writer's queue: write one more record.
    Write,
    /// The queue is full (or the size is not a number): keep records queued in the link.
    Hold,
    /// `desiredSize` is absent: the writable has errored or closed, so the session is gone.
    Gone,
}

/// The gate for one write, from the writer's `desiredSize` (`None` when null or absent).
#[cfg_attr(
    not(all(
        feature = "browser-webtransport",
        target_arch = "wasm32",
        target_os = "unknown"
    )),
    allow(dead_code)
)]
pub(crate) fn writer_gate(desired_size: Option<f64>) -> WriterGate {
    match desired_size {
        None => WriterGate::Gone,
        Some(size) if size > 0.0 => WriterGate::Write,
        Some(_) => WriterGate::Hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{WEB_SERVER_TOKEN, WebTransportKind};

    fn socket(limit: usize, limits: WebQueueLimits) -> WebDatagramSocket {
        WebDatagramSocket::browser_client(
            WebLinkCaps::new(WebTransportKind::WebTransport, limit).expect("caps"),
            limits,
        )
    }

    #[test]
    fn oversize_is_refused_before_queueing_and_the_budget_stays_below_it() {
        let mut s = socket(300, WebQueueLimits::default());
        let err = s.send_to(&[0; 301], WEB_SERVER_TOKEN).expect_err("oversize");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(s.max_datagram_size(WEB_SERVER_TOKEN) < 301);
        assert_eq!(s.outbound_backlog(), (0, 0));
        assert_eq!(s.stats().outbound_oversize, 1);
        assert!(s.send_to(&[0; 300], WEB_SERVER_TOKEN).is_ok());
        assert!(s.push_inbound(&[0; 301]).is_err());
        assert_eq!(s.stats().inbound_oversize, 1);
    }

    #[test]
    fn full_queues_refuse_or_drop_with_counters_and_stay_bounded() {
        let limits = WebQueueLimits {
            inbound_records: 2,
            inbound_bytes: 1 << 20,
            outbound_records: 1 << 10,
            outbound_bytes: 700,
        };
        let mut s = socket(300, limits);
        for _ in 0..2 {
            s.send_to(&[1; 300], WEB_SERVER_TOKEN).expect("fits");
        }
        let err = s.send_to(&[1; 300], WEB_SERVER_TOKEN).expect_err("full");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(s.outbound_backlog(), (2, 600));
        assert_eq!(s.stats().outbound_full, 1);
        assert!(s.pop_outbound().is_some());
        s.send_to(&[1; 300], WEB_SERVER_TOKEN).expect("room again");
        for _ in 0..2 {
            s.push_inbound(&[2; 10]).expect("fits");
        }
        assert_eq!(s.push_inbound(&[2; 10]), Err(WebNetError::InboundFull));
        assert_eq!(s.stats().inbound_dropped, 1);
        let mut buf = [0u8; 4];
        assert_eq!(s.recv_from(&mut buf).expect("io"), Some((4, WEB_SERVER_TOKEN)));
        assert!(s.send_to(&[0; 10], peer_token(WebPeerId(9))).is_err());
        s.close();
        assert!(s.send_to(&[0; 10], WEB_SERVER_TOKEN).is_err());
        assert_eq!(s.push_inbound(&[0; 10]), Err(WebNetError::Closed));
    }

    /// An errored writable reports `desiredSize` null; the pump stops and closes the link instead
    /// of draining the queue into a dead writer (where records would be lost with no close seen).
    #[test]
    fn writer_gate_stops_on_an_errored_writable_and_holds_on_a_full_one() {
        assert_eq!(writer_gate(None), WriterGate::Gone);
        assert_eq!(writer_gate(Some(0.0)), WriterGate::Hold);
        assert_eq!(writer_gate(Some(-3.0)), WriterGate::Hold);
        assert_eq!(writer_gate(Some(f64::NAN)), WriterGate::Hold);
        assert_eq!(writer_gate(Some(1.0)), WriterGate::Write);
        assert_eq!(writer_gate(Some(f64::INFINITY)), WriterGate::Write);
    }
}
