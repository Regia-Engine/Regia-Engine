// SPDX-License-Identifier: MPL-2.0
//! The system's DNS-SD service on macOS and iOS (`<dns_sd.h>` in libSystem), behind
//! [`crate::bonjour`]. `mDNSResponder` does the multicast, so the process opens no multicast socket.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::net::{Ipv4Addr, SocketAddr};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crate::bonjour::{BONJOUR_INVALID, BONJOUR_REFUSED, Registrar, Registration, ServiceAdvert, parse_txt};

/// Every network interface.
pub(crate) const ANY_INTERFACE: u32 = 0;
/// This machine only: nothing goes out on a network.
#[cfg(test)]
pub(crate) const LOCAL_ONLY: u32 = u32::MAX;

const NO_ERROR: i32 = 0;
const FLAG_MORE_COMING: u32 = 0x1;
const FLAG_ADD: u32 = 0x2;
const PROTOCOL_IPV4: u32 = 0x1;

type ServiceRef = *mut c_void;
type RegisterReply =
    extern "C" fn(ServiceRef, u32, i32, *const c_char, *const c_char, *const c_char, *mut c_void);
type BrowseReply =
    extern "C" fn(ServiceRef, u32, u32, i32, *const c_char, *const c_char, *const c_char, *mut c_void);
type ResolveReply =
    extern "C" fn(ServiceRef, u32, u32, i32, *const c_char, *const c_char, u16, u16, *const u8, *mut c_void);
type AddressReply =
    extern "C" fn(ServiceRef, u32, u32, i32, *const c_char, *const libc::sockaddr, u32, *mut c_void);

// SAFETY: the declarations match `<dns_sd.h>` and `<dispatch/queue.h>`; each call site states its own
// contract. Ports are in network byte order.
unsafe extern "C" {
    fn DNSServiceRegister(
        service: *mut ServiceRef,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_len: u16,
        txt: *const c_void,
        reply: RegisterReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceBrowse(
        service: *mut ServiceRef,
        flags: u32,
        interface: u32,
        kind: *const c_char,
        domain: *const c_char,
        reply: BrowseReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceResolve(
        service: *mut ServiceRef,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: *const c_char,
        domain: *const c_char,
        reply: ResolveReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceGetAddrInfo(
        service: *mut ServiceRef,
        flags: u32,
        interface: u32,
        protocol: u32,
        host: *const c_char,
        reply: AddressReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(service: ServiceRef) -> c_int;
    fn DNSServiceProcessResult(service: ServiceRef) -> i32;
    fn DNSServiceRefDeallocate(service: ServiceRef);
    fn DNSServiceSetDispatchQueue(service: ServiceRef, queue: *mut c_void) -> i32;
    fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> *mut c_void;
    fn dispatch_sync_f(queue: *mut c_void, context: *mut c_void, work: unsafe extern "C" fn(*mut c_void));
    fn dispatch_release(object: *mut c_void);
}

fn c_string(text: &str) -> Result<CString, &'static str> {
    CString::new(text).map_err(|_| BONJOUR_INVALID)
}

fn started(what: &str, error: i32) -> Result<(), &'static str> {
    if error == NO_ERROR {
        return Ok(());
    }
    tracing::warn!(target: "regia_platform", "bonjour: {what} failed with DNS-SD error {error}");
    Err(BONJOUR_REFUSED)
}

/// Registers with the system service.
pub(crate) struct SystemRegistrar {
    pub(crate) interface: u32,
}

impl Registrar for SystemRegistrar {
    fn register(&self, advert: &ServiceAdvert) -> Result<Box<dyn Registration>, &'static str> {
        let name = c_string(&advert.name)?;
        let kind = c_string(&advert.service)?;
        let txt = advert.txt_record()?;
        let txt_len = u16::try_from(txt.len()).map_err(|_| BONJOUR_INVALID)?;
        let outcome = Arc::new(AtomicI32::new(NO_ERROR));
        // SAFETY: the label is NUL-terminated; null attributes make a serial queue.
        let queue = unsafe { dispatch_queue_create(c"regia.bonjour".as_ptr(), null()) };
        if queue.is_null() {
            return Err(BONJOUR_REFUSED);
        }
        let mut service = null_mut();
        // SAFETY: every pointer is valid for the call, which copies the strings and the record. The
        // context lives in the registration, whose drop ends the callbacks before it is freed.
        let error = unsafe {
            DNSServiceRegister(
                &raw mut service,
                0,
                self.interface,
                name.as_ptr(),
                kind.as_ptr(),
                null(),
                null(),
                advert.port.to_be(),
                txt_len,
                txt.as_ptr().cast(),
                on_registered,
                Arc::as_ptr(&outcome).cast_mut().cast(),
            )
        };
        let registration = SystemRegistration {
            service,
            queue,
            outcome,
        };
        started("the registration", error)?;
        // SAFETY: both objects are live; the queue outlives the service (see `drop`).
        started("the registration's queue", unsafe {
            DNSServiceSetDispatchQueue(service, queue)
        })?;
        Ok(Box::new(registration))
    }
}

extern "C" fn on_registered(
    _service: ServiceRef,
    _flags: u32,
    error: i32,
    _name: *const c_char,
    _kind: *const c_char,
    _domain: *const c_char,
    context: *mut c_void,
) {
    // SAFETY: the context is the registration's `outcome`, alive until its drop returns.
    unsafe { &*context.cast::<AtomicI32>() }.store(error, Ordering::Release);
    let _ = started("the registration", error);
}

struct SystemRegistration {
    /// Null when the service refused at once.
    service: ServiceRef,
    queue: *mut c_void,
    outcome: Arc<AtomicI32>,
}

// SAFETY: the pointers are used only by `drop`, which has the only reference; the service's callback
// runs on the dispatch queue and touches only the atomic.
unsafe impl Send for SystemRegistration {}
// SAFETY: as above; `error` reads only the atomic.
unsafe impl Sync for SystemRegistration {}

impl Registration for SystemRegistration {
    fn error(&self) -> Option<&'static str> {
        (self.outcome.load(Ordering::Acquire) != NO_ERROR).then_some(BONJOUR_REFUSED)
    }
}

impl Drop for SystemRegistration {
    fn drop(&mut self) {
        // SAFETY: the serial queue runs the callbacks, so releasing the service on it means that none
        // is running and none follows. This never runs on that queue itself.
        unsafe {
            if !self.service.is_null() {
                dispatch_sync_f(self.queue, self.service, DNSServiceRefDeallocate);
            }
            dispatch_release(self.queue);
        }
    }
}

/// One running query, read on the calling thread.
struct Query(ServiceRef);

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: the reference came from a successful DNS-SD call and is released once.
        unsafe { DNSServiceRefDeallocate(self.0) };
    }
}

impl Query {
    /// Runs the query's callbacks as replies come in, until `done` or the deadline.
    fn run_until(&self, deadline: Instant, done: impl Fn() -> bool) -> Result<(), &'static str> {
        while !done() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            let mut poll = libc::pollfd {
                // SAFETY: the reference is live.
                fd: unsafe { DNSServiceRefSockFD(self.0) },
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = c_int::try_from(left.as_millis().max(1)).unwrap_or(c_int::MAX);
            // SAFETY: one valid `pollfd`.
            match unsafe { libc::poll(&raw mut poll, 1, wait) } {
                // SAFETY: the reference is live; its callbacks run inside this call, on this thread.
                1.. => started("a query", unsafe { DNSServiceProcessResult(self.0) })?,
                0 => return Ok(()),
                _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
                _ => return Err(BONJOUR_REFUSED),
            }
        }
        Ok(())
    }
}

/// An instance a browse reported. The strings are the service's own, passed back to it unchanged.
#[derive(Clone, PartialEq)]
struct Instance {
    interface: u32,
    name: CString,
    kind: CString,
    domain: CString,
}

struct Resolved {
    host: CString,
    port: u16,
    txt: Vec<u8>,
}

/// The IPv4 addresses of the services of type `kind` whose TXT record has `id=<id>`. Returns at the
/// first match, or empty after `timeout`.
pub(crate) fn find(
    interface: u32,
    kind: &str,
    id: &str,
    timeout: Duration,
) -> Result<Vec<SocketAddr>, &'static str> {
    let deadline = Instant::now() + timeout;
    let kind = c_string(kind)?;
    let seen: RefCell<Vec<Instance>> = RefCell::default();
    let mut service = null_mut();
    // SAFETY: the strings and `seen` outlive the query, which is dropped first; its callbacks run only
    // inside `run_until`.
    started("the browse", unsafe {
        DNSServiceBrowse(
            &raw mut service,
            0,
            interface,
            kind.as_ptr(),
            null(),
            on_browsed,
            (&raw const seen).cast_mut().cast(),
        )
    })?;
    let browse = Query(service);
    let mut asked = 0;
    loop {
        browse.run_until(deadline, || seen.borrow().len() > asked)?;
        let Some(instance) = seen.borrow().get(asked).cloned() else {
            return Ok(Vec::new());
        };
        asked += 1;
        // One dead record left in the cache must not use up the whole wait.
        let step = deadline.min(Instant::now() + timeout / 4);
        let Some(resolved) = resolve(&instance, step)? else {
            continue;
        };
        if !parse_txt(&resolved.txt).iter().any(|(k, v)| k == "id" && v == id) {
            continue;
        }
        let found = addresses(&resolved, step)?;
        if !found.is_empty() {
            return Ok(found);
        }
    }
}

extern "C" fn on_browsed(
    _service: ServiceRef,
    flags: u32,
    interface: u32,
    error: i32,
    name: *const c_char,
    kind: *const c_char,
    domain: *const c_char,
    context: *mut c_void,
) {
    if error != NO_ERROR || flags & FLAG_ADD == 0 {
        return;
    }
    // SAFETY: on success the strings are NUL-terminated and valid for the call; the context is `find`'s
    // `seen`, which nothing borrows while replies are processed.
    let (seen, instance) = unsafe {
        let own = |text: *const c_char| CStr::from_ptr(text).to_owned();
        (
            &*context.cast::<RefCell<Vec<Instance>>>(),
            Instance {
                interface,
                name: own(name),
                kind: own(kind),
                domain: own(domain),
            },
        )
    };
    let mut seen = seen.borrow_mut();
    if !seen.contains(&instance) {
        seen.push(instance);
    }
}

fn resolve(instance: &Instance, deadline: Instant) -> Result<Option<Resolved>, &'static str> {
    let resolved: RefCell<Option<Resolved>> = RefCell::default();
    let mut service = null_mut();
    // SAFETY: as for the browse in `find`.
    started("the resolve", unsafe {
        DNSServiceResolve(
            &raw mut service,
            0,
            instance.interface,
            instance.name.as_ptr(),
            instance.kind.as_ptr(),
            instance.domain.as_ptr(),
            on_resolved,
            (&raw const resolved).cast_mut().cast(),
        )
    })?;
    let query = Query(service);
    query.run_until(deadline, || resolved.borrow().is_some())?;
    drop(query);
    Ok(resolved.into_inner())
}

extern "C" fn on_resolved(
    _service: ServiceRef,
    _flags: u32,
    _interface: u32,
    error: i32,
    _full_name: *const c_char,
    host: *const c_char,
    port: u16,
    txt_len: u16,
    txt: *const u8,
    context: *mut c_void,
) {
    if error != NO_ERROR {
        return;
    }
    // SAFETY: on success the host is NUL-terminated and `txt` has `txt_len` bytes, both valid for the
    // call; the context is `resolve`'s cell.
    unsafe {
        let txt = if txt_len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(txt, usize::from(txt_len)).to_vec()
        };
        *(*context.cast::<RefCell<Option<Resolved>>>()).borrow_mut() = Some(Resolved {
            host: CStr::from_ptr(host).to_owned(),
            port: u16::from_be(port),
            txt,
        });
    }
}

#[derive(Default)]
struct Addresses {
    found: RefCell<Vec<Ipv4Addr>>,
    /// The service has no further address at hand.
    complete: Cell<bool>,
}

fn addresses(resolved: &Resolved, deadline: Instant) -> Result<Vec<SocketAddr>, &'static str> {
    let answer = Addresses::default();
    let mut service = null_mut();
    // SAFETY: as for the browse in `find`.
    started("the address query", unsafe {
        DNSServiceGetAddrInfo(
            &raw mut service,
            0,
            ANY_INTERFACE,
            PROTOCOL_IPV4,
            resolved.host.as_ptr(),
            on_address,
            (&raw const answer).cast_mut().cast(),
        )
    })?;
    let query = Query(service);
    query.run_until(deadline, || answer.complete.get())?;
    drop(query);
    Ok(answer
        .found
        .into_inner()
        .into_iter()
        .map(|ip| SocketAddr::from((ip, resolved.port)))
        .collect())
}

extern "C" fn on_address(
    _service: ServiceRef,
    flags: u32,
    _interface: u32,
    error: i32,
    _host: *const c_char,
    address: *const libc::sockaddr,
    _ttl: u32,
    context: *mut c_void,
) {
    // SAFETY: the context is `addresses`' cell. On success the address is valid for the call, and it is
    // read as IPv4 only when its family says so.
    unsafe {
        let answer = &*context.cast::<Addresses>();
        if error == NO_ERROR && flags & FLAG_ADD != 0 && c_int::from((*address).sa_family) == libc::AF_INET {
            let ip = (*address.cast::<libc::sockaddr_in>()).sin_addr.s_addr;
            let ip = Ipv4Addr::from(u32::from_be(ip));
            let mut found = answer.found.borrow_mut();
            if !found.contains(&ip) {
                found.push(ip);
            }
        }
        if flags & FLAG_MORE_COMING == 0 {
            answer.complete.set(true);
        }
    }
}

// CoreFoundation: the main bundle's identifier.
// SAFETY: the declarations match `<CoreFoundation/CFBundle.h>` and `<CoreFoundation/CFString.h>`.
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFBundleGetMainBundle() -> *const c_void;
    fn CFBundleGetIdentifier(bundle: *const c_void) -> *const c_void;
    fn CFStringGetCString(string: *const c_void, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
}

/// `CFBundleIdentifier` of the running app; `None` for a bare executable.
pub(crate) fn bundle_id() -> Option<String> {
    const UTF8: u32 = 0x0800_0100;
    let mut buffer = [0u8; 1024];
    // SAFETY: both getters return borrowed objects that live as long as the process; the copy writes at
    // most the buffer's length, NUL included.
    let copied = unsafe {
        let bundle = CFBundleGetMainBundle();
        if bundle.is_null() {
            return None;
        }
        let id = CFBundleGetIdentifier(bundle);
        !id.is_null() && CFStringGetCString(id, buffer.as_mut_ptr().cast(), buffer.len() as isize, UTF8) != 0
    };
    if !copied {
        return None;
    }
    CStr::from_bytes_until_nul(&buffer)
        .ok()?
        .to_str()
        .ok()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The registration really reaches the system service, and a browse reads it back: type, TXT id
    /// and port. It stays on this machine ([`LOCAL_ONLY`]).
    #[test]
    fn kib_ios_lifecycle_platform_bonjour_round_trip_through_the_system() {
        const WAIT: Duration = Duration::from_secs(20);
        let id = format!("com.example.regia-test-{}", std::process::id());
        let advert = ServiceAdvert::agent(&id, 47812).expect("a valid advertisement");
        let registrar = SystemRegistrar {
            interface: LOCAL_ONLY,
        };
        let registration = registrar.register(&advert).expect("registers");
        let found = find(LOCAL_ONLY, &advert.service, &id, WAIT).expect("browses");
        assert!(!found.is_empty(), "the service was not found");
        assert!(found.iter().all(|addr| addr.port() == 47812), "{found:?}");
        assert_eq!(registration.error(), None);
        // Another id is not taken for it.
        let other = find(
            LOCAL_ONLY,
            &advert.service,
            "com.example.other",
            Duration::from_secs(1),
        );
        assert_eq!(other, Ok(Vec::new()));
        drop(registration);
        let gone = find(LOCAL_ONLY, &advert.service, &id, Duration::from_secs(1));
        assert_eq!(gone, Ok(Vec::new()), "withdrawn on drop");
    }
}
