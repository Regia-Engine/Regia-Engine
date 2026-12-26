// SPDX-License-Identifier: MPL-2.0
//! The edit channel over nonblocking TCP (spec 127 § 4.1): one connection per participant to the
//! host's edit-channel port, polled from the session pump without blocking and without a thread.
//! The sockets only move bytes; framing, admission and the pipeline are the sans-IO cores'.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use super::client::EditClient;
use super::host::{ChannelId, EditHost};
use super::noise::{self, Records};
use super::{Admissions, EditWorld, HOST_LEFT, NO_EDIT_CHANNEL, SLOW_CONSUMER};
use regia_net::ServerIdentity;

/// Bytes read from one connection per pump step: the § 4.3 budget of eight 512 KiB asset chunks
/// plus one frame of envelope.
pub const READ_PER_STEP: usize = super::SEND_BUFFER / 2;
/// Connections a host accepts per pump step.
pub const ACCEPTS_PER_STEP: usize = 8;
/// Closure code for a participant whose connection ended.
pub const GONE: &str = "collab_gone";
/// How long a joiner waits for the host's edit channel to accept the connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// One nonblocking connection with the bytes it still has to write.
struct Conn {
    stream: TcpStream,
    records: Records,
    pending: Vec<u8>,
    written: usize,
}

enum ReadState {
    Open,
    Eof,
}

impl Conn {
    fn new(stream: TcpStream, records: Records, pending: Vec<u8>) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            records,
            pending,
            written: 0,
        })
    }

    /// Reads what is available, at most [`READ_PER_STEP`] bytes, into `sink`.
    fn read(
        &mut self,
        identity: Option<&ServerIdentity>,
        mut sink: impl FnMut(&[u8]),
    ) -> Result<ReadState, super::Refusal> {
        let mut buffer = vec![0u8; 64 * 1024];
        let mut total = 0;
        while total < READ_PER_STEP {
            match self.stream.read(&mut buffer) {
                Ok(0) => return Ok(ReadState::Eof),
                Ok(n) => {
                    total += n;
                    self.records
                        .receive(&buffer[..n], identity, &mut self.pending, &mut sink)?;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(super::Refusal::new(GONE, error.to_string())),
            }
        }
        Ok(ReadState::Open)
    }

    fn idle(&self) -> bool {
        self.written >= self.pending.len()
    }

    /// Writes queued bytes until the socket would block.
    fn flush(&mut self) -> io::Result<()> {
        while self.written < self.pending.len() {
            match self.stream.write(&self.pending[self.written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => self.written += n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        self.pending.clear();
        self.written = 0;
        Ok(())
    }

    /// Takes the core's next bytes only once the last batch is written, so a peer that stops
    /// reading backs up into the core's bounded send buffer (§ 4.3) rather than here.
    fn feed(&mut self, take: impl FnOnce() -> Vec<u8>) -> Result<(), super::Refusal> {
        if self.idle() && self.records.ready() {
            self.pending.clear();
            self.records.seal(&take(), &mut self.pending)?;
            self.written = 0;
        }
        Ok(())
    }
}

/// The host's listening edit channel and its connections.
pub struct HostLink {
    listener: TcpListener,
    identity: ServerIdentity,
    conns: BTreeMap<ChannelId, Conn>,
}

impl HostLink {
    /// Binds the edit channel's listener. Presence is UDP, so the edit channel can take the same
    /// address and port number over TCP; `address` with port `0` picks a free port.
    ///
    /// # Errors
    /// When the address cannot be bound.
    pub fn bind(address: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(address)?;
        Self::from_listener(listener)
    }

    /// Adopts a listener already bound to the presence port (port 0 hosts reserve both together).
    ///
    /// # Errors
    ///
    /// The listener cannot be set nonblocking.
    pub fn from_listener(listener: TcpListener) -> io::Result<Self> {
        Self::with_identity(listener, noise::identity(None)?)
    }

    pub(super) fn with_identity(listener: TcpListener, identity: ServerIdentity) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            identity,
            conns: BTreeMap::new(),
        })
    }

    pub(super) fn fingerprint(&self) -> String {
        noise::fingerprint(self.identity.public())
    }

    /// The listening address (reported as `edit_channel`).
    ///
    /// # Errors
    /// When the socket has no local address.
    pub fn address(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Open connections.
    #[must_use]
    pub fn connections(&self) -> usize {
        self.conns.len()
    }

    /// One pump step: accepts new connections (LAN peers only), reads, runs the host core, writes,
    /// and drops connections the core closed once their last bytes (a refusal) are out.
    pub fn pump(
        &mut self,
        host: &mut EditHost,
        step: u64,
        admissions: &dyn Admissions,
        world: &mut dyn EditWorld,
    ) {
        for _ in 0..ACCEPTS_PER_STEP {
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    if !crate::collab::transport::lan_ip(peer.ip()) {
                        continue;
                    }
                    if let Ok(conn) = Conn::new(stream, Records::responder(), Vec::new()) {
                        let id = host.open_channel(peer);
                        self.conns.insert(id, conn);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let mut ended = vec![];
        for (id, conn) in &mut self.conns {
            if !host.wants_read(*id) {
                continue;
            }
            match conn.read(Some(&self.identity), |bytes| host.receive(*id, bytes)) {
                Ok(ReadState::Open) => {}
                Ok(ReadState::Eof) | Err(_) => ended.push(*id),
            }
        }
        // Frames that arrived before the end are still read, then the channel closes.
        host.pump(step, admissions, world);
        for id in ended {
            host.close_channel(id, GONE);
        }
        let mut dead = vec![];
        for (id, conn) in &mut self.conns {
            let sealed = conn.feed(|| host.take_output(*id));
            let flushed = conn.flush();
            if sealed.is_err() || flushed.is_err() || (host.closed(*id).is_some() && conn.idle()) {
                dead.push(*id);
            }
        }
        for id in dead {
            if let Some(conn) = self.conns.remove(&id) {
                let _ = conn.stream.shutdown(std::net::Shutdown::Both);
            }
            if host.closed(id).is_none() {
                host.close_channel(id, SLOW_CONSUMER);
            }
            host.drop_channel(id);
        }
    }

    /// Ends the session: every channel closes `collab_host_left` and the sockets shut.
    pub fn end(&mut self, host: &mut EditHost) {
        host.end();
        for (id, conn) in std::mem::take(&mut self.conns) {
            let _ = conn.stream.shutdown(std::net::Shutdown::Both);
            host.drop_channel(id);
        }
    }
}

/// A participant's connection to the host's edit channel.
pub struct ClientLink {
    conn: Conn,
    host: SocketAddr,
}

impl ClientLink {
    /// Connects to the host's edit channel, waiting at most [`CONNECT_TIMEOUT`] on any address.
    ///
    /// # Errors
    /// `collab_no_edit_channel` when the channel cannot be reached: the joiner refuses a session
    /// without one (§ 3).
    pub fn connect(host: SocketAddr) -> Result<Self, &'static str> {
        Self::connect_project(host, None)
    }

    pub(super) fn connect_project(
        host: SocketAddr,
        project: Option<std::path::PathBuf>,
    ) -> Result<Self, &'static str> {
        let (records, init) = Records::initiator(host, project).map_err(|e| e.code)?;
        let stream = TcpStream::connect_timeout(&host, CONNECT_TIMEOUT).map_err(|_| NO_EDIT_CHANNEL)?;
        let conn = Conn::new(stream, records, init).map_err(|_| NO_EDIT_CHANNEL)?;
        Ok(Self { conn, host })
    }

    pub(super) fn fingerprint(&self) -> Option<String> {
        self.conn.records.key.map(noise::fingerprint)
    }

    pub(super) fn pinned(&self) -> bool {
        self.conn.records.pinned
    }

    /// The host's edit-channel address.
    #[must_use]
    pub fn host(&self) -> SocketAddr {
        self.host
    }

    /// One pump step: reads, runs the participant core, writes.
    pub fn pump(&mut self, client: &mut EditClient, step: u64, world: &mut dyn EditWorld) {
        if client.closed().is_some() {
            return;
        }
        let ended = match self.conn.read(None, |bytes| client.receive(bytes)) {
            Ok(ReadState::Open) => false,
            Ok(ReadState::Eof) => true,
            Err(error) => {
                client.transport_closed(error.code);
                return;
            }
        };
        // Frames that arrived before the end (a refusal) are read first.
        client.pump(step, world);
        if ended {
            client.transport_closed(HOST_LEFT);
            return;
        }
        if self.conn.feed(|| client.take_output()).is_err() || self.conn.flush().is_err() {
            client.transport_closed(HOST_LEFT);
        }
    }

    /// Test transports: waits until bytes are ready to read or `limit` passes (loopback TCP can
    /// hand a segment to another thread before it is readable, as UDP does on macOS, ADR-10111).
    #[cfg(test)]
    pub(super) fn wait_readable(&self, limit: Duration) -> bool {
        wait_readable(&self.conn.stream, limit)
    }
}

#[cfg(test)]
impl HostLink {
    /// Test transports: waits until the first connection has a byte to read or `limit` passes;
    /// `true` at once while there is no connection yet (the next pump accepts it).
    pub(super) fn wait_readable(&self, limit: Duration) -> bool {
        self.conns
            .values()
            .next()
            .is_none_or(|c| wait_readable(&c.stream, limit))
    }
}

#[cfg(test)]
fn wait_readable(stream: &TcpStream, limit: Duration) -> bool {
    let mut probe = [0u8; 1];
    if limit.is_zero() {
        return matches!(stream.peek(&mut probe), Ok(n) if n > 0);
    }
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(limit));
    let ready = stream.peek(&mut probe).is_ok();
    let _ = stream.set_nonblocking(true);
    ready
}
