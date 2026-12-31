// SPDX-License-Identifier: MPL-2.0
//! Linux, Android, FreeBSD and Apple platforms: `setsockopt` / `getsockopt` from the C library the
//! standard library already links. The option numbers are the platforms' published ABI values.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::net::UdpSocket;
use std::os::fd::AsRawFd;

use super::Buffer;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod abi {
    pub const SOL_SOCKET: i32 = 1;
    pub const SO_SNDBUF: i32 = 7;
    pub const SO_RCVBUF: i32 = 8;
    pub const IP_TOS: i32 = 1;
    pub const IPV6_TCLASS: i32 = 67;
    /// `ip(7)`: the path MTU discovery mode of IPv4 packets.
    pub const IP_MTU_DISCOVER: i32 = 10;
    /// `ipv6(7)`: the same for IPv6 packets.
    pub const IPV6_MTU_DISCOVER: i32 = 23;
    /// `IP_PMTUDISC_PROBE` / `IPV6_PMTUDISC_PROBE`: set don't-fragment and ignore the kernel's
    /// cached path MTU, so the endpoint's own probing decides the size (a datagram over the
    /// interface MTU fails with `EMSGSIZE`).
    pub const PMTUDISC_PROBE: i32 = 3;
    pub const EMSGSIZE: i32 = 90;
}

#[cfg(target_os = "freebsd")]
mod abi {
    pub const SOL_SOCKET: i32 = 0xffff;
    pub const SO_SNDBUF: i32 = 0x1001;
    pub const SO_RCVBUF: i32 = 0x1002;
    pub const IP_TOS: i32 = 3;
    pub const IPV6_TCLASS: i32 = 61;
    /// `ip(4)`: set don't-fragment on IPv4 packets.
    pub const IP_DONTFRAG: i32 = 67;
    /// `ip6(4)` (RFC 3542 § 11.2): don't fragment IPv6 packets at the source.
    pub const IPV6_DONTFRAG: i32 = 62;
    pub const EMSGSIZE: i32 = 40;
    pub const ENOBUFS: i32 = 55;
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod abi {
    pub const SOL_SOCKET: i32 = 0xffff;
    pub const SO_SNDBUF: i32 = 0x1001;
    pub const SO_RCVBUF: i32 = 0x1002;
    pub const IP_TOS: i32 = 3;
    pub const IPV6_TCLASS: i32 = 36;
    /// `ip(4)`: set don't-fragment on IPv4 packets.
    pub const IP_DONTFRAG: i32 = 28;
    /// `ip6(4)` (RFC 3542 § 11.2): don't fragment IPv6 packets at the source.
    pub const IPV6_DONTFRAG: i32 = 62;
    pub const EMSGSIZE: i32 = 40;
}

const IPPROTO_IP: i32 = 0;
const IPPROTO_IPV6: i32 = 41;

// SAFETY: the C library's `setsockopt` and `getsockopt` with their POSIX signatures (`int`
// descriptor, level and name, a value pointer and a `socklen_t` length, which is 32 bits on every
// target this module builds for). Each call below passes a descriptor the caller's socket owns and
// a pointer and length that describe one live `i32`.
unsafe extern "C" {
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const c_void, len: u32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
}

fn set_int(socket: &UdpSocket, level: i32, name: i32, value: i32) -> io::Result<()> {
    let len = size_of::<i32>() as u32;
    // SAFETY: the descriptor is the open socket `socket` borrows for the whole call; the pointer
    // and length describe `value`, a live `i32` the call only reads.
    let r = unsafe { setsockopt(socket.as_raw_fd(), level, name, (&raw const value).cast(), len) };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn get_int(socket: &UdpSocket, level: i32, name: i32) -> io::Result<i32> {
    let mut value: i32 = 0;
    let mut len = size_of::<i32>() as u32;
    // SAFETY: the descriptor is the open socket `socket` borrows; the pointer and length describe
    // `value`, a live `i32` the call writes at most `len` bytes of, and `len` is a live `u32`.
    let r = unsafe {
        getsockopt(
            socket.as_raw_fd(),
            level,
            name,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    if r == 0 {
        Ok(value)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn option(which: Buffer) -> i32 {
    match which {
        Buffer::Receive => abi::SO_RCVBUF,
        Buffer::Send => abi::SO_SNDBUF,
    }
}

/// Asks for a buffer of `bytes` (the kernel may cap it; Linux also doubles what it stores).
pub(in crate::socket) fn set_buffer(socket: &UdpSocket, which: Buffer, bytes: usize) -> io::Result<()> {
    let value = i32::try_from(bytes).unwrap_or(i32::MAX);
    let set = set_int(socket, abi::SOL_SOCKET, option(which), value);
    #[cfg(target_os = "freebsd")]
    let set = set.or_else(|error| set_largest_buffer(socket, which, value, error));
    set
}

/// FreeBSD refuses a buffer above the `kern.ipc.maxsockbuf` sysctl with `ENOBUFS` and keeps the
/// old size, where Linux caps the request: halves the request until the kernel takes it, and stops
/// at the size the socket already has.
#[cfg(target_os = "freebsd")]
fn set_largest_buffer(
    socket: &UdpSocket,
    which: Buffer,
    asked: i32,
    mut refusal: io::Error,
) -> io::Result<()> {
    let held = get_int(socket, abi::SOL_SOCKET, option(which))?;
    let mut value = asked / 2;
    while refusal.raw_os_error() == Some(abi::ENOBUFS) && value > held {
        match set_int(socket, abi::SOL_SOCKET, option(which), value) {
            Ok(()) => return Ok(()),
            Err(error) => refusal = error,
        }
        value /= 2;
    }
    Err(refusal)
}

/// The buffer size the kernel reports now, bytes.
pub(in crate::socket) fn read_buffer(socket: &UdpSocket, which: Buffer) -> io::Result<usize> {
    get_int(socket, abi::SOL_SOCKET, option(which)).map(|v| usize::try_from(v).unwrap_or(0))
}

/// Sets the traffic-class byte (DSCP in the upper six bits) of the socket's packets.
pub(in crate::socket) fn set_dscp(socket: &UdpSocket, ipv6: bool, dscp: u8) -> io::Result<()> {
    let tos = i32::from(dscp) << 2;
    if ipv6 {
        set_int(socket, IPPROTO_IPV6, abi::IPV6_TCLASS, tos)
    } else {
        set_int(socket, IPPROTO_IP, abi::IP_TOS, tos)
    }
}

/// Sets don't-fragment on the socket's packets (RFC 9000 § 14, RFC 8899 § 3): Linux and Android
/// `IP_MTU_DISCOVER` = `IP_PMTUDISC_PROBE` (and `IPV6_MTU_DISCOVER` on IPv6 sockets), FreeBSD and Apple
/// `IP_DONTFRAG` / `IPV6_DONTFRAG`. An IPv6 socket also sets the IPv4 option for its v4-mapped
/// traffic where the stack takes it; that one is best effort.
pub(in crate::socket) fn set_dont_fragment(socket: &UdpSocket, ipv6: bool) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (v4, v6, on) = (
        (IPPROTO_IP, abi::IP_MTU_DISCOVER),
        (IPPROTO_IPV6, abi::IPV6_MTU_DISCOVER),
        abi::PMTUDISC_PROBE,
    );
    #[cfg(any(target_os = "freebsd", target_os = "macos", target_os = "ios"))]
    let (v4, v6, on) = (
        (IPPROTO_IP, abi::IP_DONTFRAG),
        (IPPROTO_IPV6, abi::IPV6_DONTFRAG),
        1,
    );
    if ipv6 {
        set_int(socket, v6.0, v6.1, on)?;
        let _ = set_int(socket, v4.0, v4.1, on);
        Ok(())
    } else {
        set_int(socket, v4.0, v4.1, on)
    }
}

/// Whether the socket's packets carry don't-fragment now (the family's option read back).
pub(in crate::socket) fn read_dont_fragment(socket: &UdpSocket, ipv6: bool) -> io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (option, on) = if ipv6 {
        ((IPPROTO_IPV6, abi::IPV6_MTU_DISCOVER), abi::PMTUDISC_PROBE)
    } else {
        ((IPPROTO_IP, abi::IP_MTU_DISCOVER), abi::PMTUDISC_PROBE)
    };
    #[cfg(any(target_os = "freebsd", target_os = "macos", target_os = "ios"))]
    let (option, on) = if ipv6 {
        ((IPPROTO_IPV6, abi::IPV6_DONTFRAG), 1)
    } else {
        ((IPPROTO_IP, abi::IP_DONTFRAG), 1)
    };
    get_int(socket, option.0, option.1).map(|v| v == on)
}

/// The send failed because the datagram is larger than the path allows with don't-fragment set
/// (`EMSGSIZE`).
pub(in crate::socket) fn is_size_refusal(error: &io::Error) -> bool {
    error.raw_os_error() == Some(abi::EMSGSIZE)
}

#[cfg(all(test, target_os = "freebsd"))]
mod freebsd_tests {
    use super::*;

    #[test]
    fn the_option_numbers_match_the_c_library() {
        assert_eq!(abi::SOL_SOCKET, libc::SOL_SOCKET);
        assert_eq!(abi::SO_SNDBUF, libc::SO_SNDBUF);
        assert_eq!(abi::SO_RCVBUF, libc::SO_RCVBUF);
        assert_eq!(abi::IP_TOS, libc::IP_TOS);
        assert_eq!(abi::IPV6_TCLASS, libc::IPV6_TCLASS);
        assert_eq!(abi::IP_DONTFRAG, libc::IP_DONTFRAG);
        assert_eq!(abi::IPV6_DONTFRAG, libc::IPV6_DONTFRAG);
        assert_eq!(abi::EMSGSIZE, libc::EMSGSIZE);
        assert_eq!(abi::ENOBUFS, libc::ENOBUFS);
    }

    /// A request no `kern.ipc.maxsockbuf` allows still grows the buffer past its default.
    #[test]
    fn a_refused_buffer_size_falls_back_to_the_largest_accepted_one() {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let before = read_buffer(&socket, Buffer::Receive).expect("read");
        set_buffer(&socket, Buffer::Receive, i32::MAX as usize).expect("a smaller size is taken");
        let after = read_buffer(&socket, Buffer::Receive).expect("read");
        assert!(after > before, "{before} grew to {after}");
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests {
    use super::abi;

    #[test]
    fn the_option_numbers_match_the_c_library() {
        assert_eq!(abi::IP_MTU_DISCOVER, libc::IP_MTU_DISCOVER);
        assert_eq!(abi::IPV6_MTU_DISCOVER, libc::IPV6_MTU_DISCOVER);
        assert_eq!(abi::PMTUDISC_PROBE, libc::IP_PMTUDISC_PROBE);
        assert_eq!(abi::PMTUDISC_PROBE, libc::IPV6_PMTUDISC_PROBE);
        assert_eq!(abi::EMSGSIZE, libc::EMSGSIZE);
    }
}

/// `recvmmsg(2)` (Linux 2.6.33+, Android API 21+): up to `out.len()` datagrams from the
/// non-blocking `socket` in one system call, datagram `i` into `buf[i * stride..][..stride]`
/// (KI-NT-020, ADR-10562). `WouldBlock` when nothing is waiting.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(in crate::socket) fn recv_batch(
    socket: &UdpSocket,
    buf: &mut [u8],
    stride: usize,
    out: &mut [(usize, std::net::SocketAddr)],
) -> io::Result<usize> {
    /// Datagrams one call asks for at most (the caller's batch is smaller).
    const MAX_BATCH: usize = 128;
    let stride = stride.max(1);
    let count = out.len().min(buf.len() / stride).min(MAX_BATCH);
    if count == 0 {
        return Ok(0);
    }
    // Only the first `count` slots are written and passed to the kernel, so a small batch does
    // not pay for initializing all `MAX_BATCH` (about 26 KB of C structs).
    let mut names = [const { std::mem::MaybeUninit::<libc::sockaddr_storage>::uninit() }; MAX_BATCH];
    let mut iovecs = [const { std::mem::MaybeUninit::<libc::iovec>::uninit() }; MAX_BATCH];
    let mut headers = [const { std::mem::MaybeUninit::<libc::mmsghdr>::uninit() }; MAX_BATCH];
    let slots = names.iter_mut().zip(iovecs.iter_mut()).zip(headers.iter_mut());
    for ((chunk, ((name, iovec), header)), _) in buf.chunks_mut(stride).zip(slots).zip(0..count) {
        // SAFETY: all-zero bytes are a valid value of this plain C struct (integers and arrays).
        let name = name.write(unsafe { std::mem::zeroed() });
        let iovec = iovec.write(libc::iovec {
            iov_base: chunk.as_mut_ptr().cast(),
            iov_len: chunk.len(),
        });
        // SAFETY: all-zero bytes are a valid value of this plain C struct (integers and null
        // pointers); the fields the kernel reads are set below.
        let header = &mut header.write(unsafe { std::mem::zeroed() }).msg_hdr;
        header.msg_name = (&raw mut *name).cast();
        header.msg_namelen = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        header.msg_iov = &raw mut *iovec;
        header.msg_iovlen = 1;
    }
    // SAFETY: the descriptor is the open socket `socket` borrows for the whole call; the first
    // `count` entries of `headers` are initialized, and their name, iovec and data pointers name
    // live storage (`names`, `iovecs`, disjoint `stride`-byte ranges of `buf`) that outlives the
    // call; the kernel reads at most `count` headers; a null timeout is allowed; `MSG_DONTWAIT`
    // makes the call return at once.
    let got = unsafe {
        libc::recvmmsg(
            socket.as_raw_fd(),
            headers.as_mut_ptr().cast::<libc::mmsghdr>(),
            count as _,
            libc::MSG_DONTWAIT as _,
            std::ptr::null_mut::<libc::timespec>(),
        )
    };
    if got < 0 {
        return Err(io::Error::last_os_error());
    }
    // The kernel fills at most `count` entries.
    let got = (got as usize).min(count);
    for ((slot, header), name) in out.iter_mut().zip(&headers).zip(&names).take(got) {
        // SAFETY: entries below `count` were written before the call.
        let (header, name) = unsafe { (header.assume_init_ref(), name.assume_init_ref()) };
        let len = (header.msg_len as usize).min(stride);
        let from = sockaddr_to_std(name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "recvmmsg returned an unknown address family",
            )
        })?;
        *slot = (len, from);
    }
    Ok(got)
}

/// `sendmmsg(2)` (Linux 3.0+, Android API 21+): sends `datagrams` in order from the non-blocking
/// `socket`, up to 128 per system call. Returns how many left from the front; the kernel stops at
/// the first datagram that fails, and the error is returned when that is the first one.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(in crate::socket) fn send_batch(
    socket: &UdpSocket,
    datagrams: &[(&[u8], std::net::SocketAddr)],
) -> io::Result<usize> {
    /// Datagrams one call sends at most.
    const MAX_BATCH: usize = 128;
    let count = datagrams.len().min(MAX_BATCH);
    if count == 0 {
        return Ok(0);
    }
    // Only the first `count` slots are written and passed to the kernel (see `recv_batch`).
    let mut names = [const { std::mem::MaybeUninit::<libc::sockaddr_storage>::uninit() }; MAX_BATCH];
    let mut iovecs = [const { std::mem::MaybeUninit::<libc::iovec>::uninit() }; MAX_BATCH];
    let mut headers = [const { std::mem::MaybeUninit::<libc::mmsghdr>::uninit() }; MAX_BATCH];
    let slots = names.iter_mut().zip(iovecs.iter_mut()).zip(headers.iter_mut());
    for (&(bytes, dest), ((name, iovec), header)) in datagrams[..count].iter().zip(slots) {
        // SAFETY: all-zero bytes are a valid value of this plain C struct (integers and arrays);
        // `sockaddr_from_std` needs it zeroed.
        let name = name.write(unsafe { std::mem::zeroed() });
        let name_len = sockaddr_from_std(dest, name);
        let iovec = iovec.write(libc::iovec {
            // The kernel only reads a send buffer; the C type has no const pointer.
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        });
        // SAFETY: all-zero bytes are a valid value of this plain C struct (integers and null
        // pointers); the fields the kernel reads are set below.
        let header = &mut header.write(unsafe { std::mem::zeroed() }).msg_hdr;
        header.msg_name = (&raw mut *name).cast();
        header.msg_namelen = name_len;
        header.msg_iov = &raw mut *iovec;
        header.msg_iovlen = 1;
    }
    // SAFETY: the descriptor is the open socket `socket` borrows for the whole call; the first
    // `count` entries of `headers` are initialized, and their name, iovec and data pointers name
    // live storage (`names`, `iovecs`, the borrowed `datagrams` slices) that outlives the call
    // and that the kernel only reads; the kernel reads at most `count` headers; `MSG_DONTWAIT`
    // makes the call return at once.
    let sent = unsafe {
        libc::sendmmsg(
            socket.as_raw_fd(),
            headers.as_mut_ptr().cast::<libc::mmsghdr>(),
            count as _,
            libc::MSG_DONTWAIT as _,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((sent as usize).min(count))
}

/// Writes `addr` into the zeroed `storage` as a `sockaddr_in` or `sockaddr_in6`; returns its
/// length.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn sockaddr_from_std(addr: std::net::SocketAddr, storage: &mut libc::sockaddr_storage) -> libc::socklen_t {
    match addr {
        std::net::SocketAddr::V4(a) => {
            // SAFETY: `sockaddr_in` is no larger than `sockaddr_storage` and has no stricter
            // alignment; the storage is zeroed, so `sin_zero` stays zero.
            let v4 = unsafe { &mut *(&raw mut *storage).cast::<libc::sockaddr_in>() };
            v4.sin_family = libc::AF_INET as libc::sa_family_t;
            v4.sin_port = a.port().to_be();
            v4.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(a.ip().octets()),
            };
            size_of::<libc::sockaddr_in>() as libc::socklen_t
        }
        std::net::SocketAddr::V6(a) => {
            // SAFETY: as above, for `sockaddr_in6`.
            let v6 = unsafe { &mut *(&raw mut *storage).cast::<libc::sockaddr_in6>() };
            v6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            v6.sin6_port = a.port().to_be();
            v6.sin6_flowinfo = a.flowinfo();
            v6.sin6_addr = libc::in6_addr {
                s6_addr: a.ip().octets(),
            };
            v6.sin6_scope_id = a.scope_id();
            size_of::<libc::sockaddr_in6>() as libc::socklen_t
        }
    }
}

/// Readiness of many sockets in one system call: `epoll(7)` (Linux 2.6.27+, Android), level
/// triggered, so a socket still holding datagrams is reported again by the next wait. Each socket
/// is registered with a caller-chosen token, and a wait returns the tokens of readable sockets
/// (spec 120 § 10.6, ADR-16175).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) struct ReadySet {
    epoll: std::os::fd::OwnedFd,
    events: Box<[libc::epoll_event]>,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl std::fmt::Debug for ReadySet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadySet")
            .field("epoll", &self.epoll)
            .field("events", &self.events.len())
            .finish()
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl ReadySet {
    /// Readable sockets one wait reports at most; the rest come in the next wait.
    const EVENTS: usize = 1024;

    /// An empty set.
    pub(crate) fn new() -> io::Result<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: `epoll_create1` takes a flag word and returns a new descriptor or -1.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh descriptor nothing else owns; the `OwnedFd` closes it once.
        let epoll = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        Ok(Self {
            epoll,
            events: vec![libc::epoll_event { events: 0, u64: 0 }; Self::EVENTS].into_boxed_slice(),
        })
    }

    /// Watches `socket` for readable datagrams under `token`. The socket must outlive its
    /// registration or be dropped with the set; the kernel forgets a closed descriptor.
    pub(crate) fn add(&self, socket: &UdpSocket, token: u64) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: token,
        };
        // SAFETY: both descriptors are open for the call (the set owns `epoll`, `socket` is
        // borrowed); `event` is a live, initialized `epoll_event` the call only reads.
        let r = unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                socket.as_raw_fd(),
                &raw mut event,
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Replaces `out` with the tokens of readable sockets, waiting up to `timeout_ms` for the
    /// first (0 returns at once). An interrupted wait reports none.
    pub(crate) fn wait(&mut self, timeout_ms: i32, out: &mut Vec<u64>) -> io::Result<()> {
        out.clear();
        // SAFETY: the set owns the open descriptor `epoll`; `events` is a live buffer of
        // `events.len()` entries (at most `EVENTS`, which fits an `int`) the kernel writes.
        let n = unsafe {
            libc::epoll_wait(
                self.epoll.as_raw_fd(),
                self.events.as_mut_ptr(),
                self.events.len() as i32,
                timeout_ms,
            )
        };
        if n < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(())
            } else {
                Err(error)
            };
        }
        out.extend(self.events[..n as usize].iter().map(|e| e.u64));
        Ok(())
    }
}

/// The `SocketAddr` of a `sockaddr_storage` the kernel filled for an IPv4 or IPv6 socket.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn sockaddr_to_std(storage: &libc::sockaddr_storage) -> Option<std::net::SocketAddr> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
    match i32::from(storage.ss_family) {
        libc::AF_INET => {
            // SAFETY: the family says the kernel wrote a `sockaddr_in`, which is no larger than
            // `sockaddr_storage` and has no stricter alignment.
            let v4 = unsafe { &*(&raw const *storage).cast::<libc::sockaddr_in>() };
            let ip = Ipv4Addr::from(v4.sin_addr.s_addr.to_ne_bytes());
            Some(SocketAddrV4::new(ip, u16::from_be(v4.sin_port)).into())
        }
        libc::AF_INET6 => {
            // SAFETY: as above, for `sockaddr_in6`.
            let v6 = unsafe { &*(&raw const *storage).cast::<libc::sockaddr_in6>() };
            let ip = Ipv6Addr::from(v6.sin6_addr.s6_addr);
            Some(SocketAddrV6::new(ip, u16::from_be(v6.sin6_port), v6.sin6_flowinfo, v6.sin6_scope_id).into())
        }
        _ => None,
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod batch_tests {
    use super::*;

    /// KI-NT-020 (ADR-10562): one `recvmmsg` call returns queued datagrams with their lengths and
    /// sources in order, truncates at the stride like `recv_from`, and reports an empty queue as
    /// `WouldBlock`.
    #[test]
    fn recvmmsg_reads_queued_datagrams_in_order() {
        let rx = UdpSocket::bind("127.0.0.1:0").expect("bind");
        rx.set_nonblocking(true).expect("nonblocking");
        let tx = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let to = rx.local_addr().expect("addr");
        for i in 0..5u8 {
            tx.send_to(&vec![i; 10 + usize::from(i) * 30], to).expect("send");
        }
        let stride = 64;
        let mut buf = vec![0u8; stride * 8];
        let mut out = [(0usize, to); 8];
        // Loopback delivery is synchronous on Linux; read until all five arrived (a bounded
        // number of calls, no sleeping).
        let mut got = Vec::new();
        for _ in 0..1000 {
            let start = got.len();
            match recv_batch(&rx, &mut buf[start * stride..], stride, &mut out[start..]) {
                Ok(n) => {
                    for (j, slot) in out[start..start + n].iter().enumerate() {
                        got.push((*slot, buf[(start + j) * stride]));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("recvmmsg: {e}"),
            }
            if got.len() == 5 {
                break;
            }
        }
        assert_eq!(got.len(), 5);
        let from = tx.local_addr().expect("addr");
        for (i, ((len, src), first)) in got.iter().enumerate() {
            assert_eq!(*src, from);
            assert_eq!(
                *len,
                (10 + i * 30).min(stride),
                "datagram {i} truncated at the stride"
            );
            assert_eq!(usize::from(*first), i);
        }
        let empty = recv_batch(&rx, &mut buf, stride, &mut out);
        assert!(
            matches!(empty, Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "{empty:?}"
        );
    }
    /// One `sendmmsg` call sends datagrams to several destinations, in order, with their lengths
    /// and the sender's source address, and the addresses survive the round trip through
    /// `sockaddr_from_std` and `sockaddr_to_std`.
    #[test]
    fn sendmmsg_sends_a_batch_in_order() {
        let tx = UdpSocket::bind("127.0.0.1:0").expect("bind");
        tx.set_nonblocking(true).expect("nonblocking");
        let rx = [
            UdpSocket::bind("127.0.0.1:0").expect("bind"),
            UdpSocket::bind("127.0.0.1:0").expect("bind"),
        ];
        let to = [
            rx[0].local_addr().expect("addr"),
            rx[1].local_addr().expect("addr"),
        ];
        let payloads: Vec<Vec<u8>> = (0..6u8).map(|i| vec![i; 20 + usize::from(i) * 40]).collect();
        let batch: Vec<(&[u8], std::net::SocketAddr)> = payloads
            .iter()
            .enumerate()
            .map(|(i, p)| (p.as_slice(), to[i % 2]))
            .collect();
        assert_eq!(send_batch(&tx, &batch).expect("sendmmsg"), 6);
        assert_eq!(send_batch(&tx, &[]).expect("empty"), 0);
        let from = tx.local_addr().expect("addr");
        for (i, p) in payloads.iter().enumerate() {
            let mut buf = [0u8; 512];
            // Loopback delivery is synchronous on Linux; the socket is blocking here.
            let (len, src) = rx[i % 2].recv_from(&mut buf).expect("recv");
            assert_eq!(src, from);
            assert_eq!(&buf[..len], p.as_slice(), "datagram {i}");
        }
        let v6 = std::net::SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1], 9000));
        // SAFETY: all-zero bytes are a valid `sockaddr_storage`.
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        sockaddr_from_std(v6, &mut storage);
        assert_eq!(sockaddr_to_std(&storage), Some(v6));
    }

    /// Batches of one, a few and more than one call carries go out and come back over IPv6
    /// loopback with their sources and bytes. Only the slots in use are initialized, so a short
    /// batch after a long one must not read a stale slot.
    #[test]
    fn batches_round_trip_over_ipv6() {
        let Ok(tx) = UdpSocket::bind("[::1]:0") else {
            eprintln!("skipped: no IPv6 loopback");
            return;
        };
        let rx = UdpSocket::bind("[::1]:0").expect("bind");
        tx.set_nonblocking(true).expect("nonblocking");
        rx.set_nonblocking(true).expect("nonblocking");
        let to = rx.local_addr().expect("addr");
        let from = tx.local_addr().expect("addr");
        let payloads: Vec<Vec<u8>> = (0..130u8).map(|i| vec![i; 1 + usize::from(i)]).collect();
        let mut buf = vec![0u8; 200 * 256];
        let mut out = vec![(0usize, std::net::SocketAddr::from(([0u8; 4], 0))); 200];
        for len in [130usize, 1, 3] {
            let batch: Vec<(&[u8], std::net::SocketAddr)> =
                payloads[..len].iter().map(|p| (p.as_slice(), to)).collect();
            let first = send_batch(&tx, &batch).expect("sendmmsg");
            assert_eq!(first, len.min(128), "one call sends at most 128");
            let mut sent = first;
            while sent < len {
                sent += send_batch(&tx, &batch[sent..]).expect("sendmmsg");
            }
            let mut got = 0;
            while got < len {
                // Loopback delivery is synchronous on Linux, so every datagram is queued already.
                let n = recv_batch(&rx, &mut buf, 256, &mut out).expect("recvmmsg");
                assert!(n > 0 && n <= 128, "batch {len}: read {n}");
                for (i, &(bytes, src)) in out[..n].iter().enumerate() {
                    assert_eq!(src, from);
                    assert_eq!(
                        &buf[i * 256..][..bytes],
                        payloads[got + i].as_slice(),
                        "batch {len}, datagram {}",
                        got + i
                    );
                }
                got += n;
            }
            assert_eq!(got, len);
        }
    }

    /// The set reports exactly the sockets holding datagrams, by token, reports one again while
    /// it still holds data (level triggered), and stops once it is drained.
    #[test]
    fn ready_set_reports_readable_sockets_by_token() {
        let a = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let b = UdpSocket::bind("127.0.0.1:0").expect("bind");
        a.set_nonblocking(true).expect("nonblocking");
        b.set_nonblocking(true).expect("nonblocking");
        let mut set = ReadySet::new().expect("epoll");
        set.add(&a, 7).expect("add");
        set.add(&b, 70_000).expect("add");
        let mut ready = Vec::new();
        set.wait(0, &mut ready).expect("wait");
        assert!(ready.is_empty(), "{ready:?}");
        let tx = UdpSocket::bind("127.0.0.1:0").expect("bind");
        tx.send_to(b"one", b.local_addr().expect("addr")).expect("send");
        tx.send_to(b"two", b.local_addr().expect("addr")).expect("send");
        // Loopback delivery is synchronous on Linux.
        set.wait(0, &mut ready).expect("wait");
        assert_eq!(ready, [70_000]);
        let mut buf = [0u8; 16];
        b.recv_from(&mut buf).expect("first");
        set.wait(0, &mut ready).expect("wait");
        assert_eq!(ready, [70_000], "still holds a datagram");
        b.recv_from(&mut buf).expect("second");
        set.wait(0, &mut ready).expect("wait");
        assert!(ready.is_empty(), "{ready:?}");
    }
}
