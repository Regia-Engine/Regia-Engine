// SPDX-License-Identifier: MPL-2.0
//! DNS-SD (Bonjour) advertisement and discovery through the system's service (spec 140 § 6.5).
//!
//! Apple platforms only: the calls go to `mDNSResponder` through libSystem, so the app opens no
//! multicast socket and needs no multicast entitlement. Other platforms refuse with
//! [`BONJOUR_UNSUPPORTED`].

use std::net::SocketAddr;
use std::time::Duration;

use regia_app::prelude::{Resource, bevy_ecs};

/// The service type of a dev build's agent listener (the `Info.plist` lists it under
/// `NSBonjourServices`).
pub const AGENT_SERVICE: &str = "_regia-agent._tcp";

/// Error code: this platform has no system DNS-SD service.
pub const BONJOUR_UNSUPPORTED: &str = "bonjour_unsupported";
/// Error code: the bundle id, name, port or a TXT entry cannot be advertised.
pub const BONJOUR_INVALID: &str = "bonjour_invalid";
/// Error code: the system service refused the registration or the browse.
pub const BONJOUR_REFUSED: &str = "bonjour_refused";

/// The most bytes of a service instance name: one DNS label (RFC 6763 § 4.1.1).
const MAX_NAME: usize = 63;

/// One service to advertise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAdvert {
    /// The service type, such as [`AGENT_SERVICE`].
    pub service: String,
    /// The instance name shown to browsers.
    pub name: String,
    /// The TCP port of the listener.
    pub port: u16,
    /// The TXT entries, in order.
    pub txt: Vec<(String, String)>,
}

impl ServiceAdvert {
    /// The advertisement of an agent listener: TXT `id=<bundle id>`, and the bundle id as the
    /// instance name, so neither the token nor the device's personal name goes out. The name is cut
    /// to the 63 bytes DNS-SD allows; browsers match on the TXT entry, which stays whole.
    ///
    /// # Errors
    ///
    /// [`BONJOUR_INVALID`] for an empty or overlong bundle id, or port 0.
    pub fn agent(bundle_id: &str, port: u16) -> Result<Self, &'static str> {
        if bundle_id.is_empty() || port == 0 {
            return Err(BONJOUR_INVALID);
        }
        let advert = Self {
            service: AGENT_SERVICE.to_owned(),
            name: bundle_id[..bundle_id.floor_char_boundary(MAX_NAME)].to_owned(),
            port,
            txt: vec![("id".to_owned(), bundle_id.to_owned())],
        };
        advert.txt_record()?;
        Ok(advert)
    }

    /// The TXT record's wire form (RFC 6763 § 6: each entry is a length byte and `key=value`).
    ///
    /// # Errors
    ///
    /// [`BONJOUR_INVALID`] for an empty key, a key with `=` or a non-printable byte, or an entry
    /// over 255 bytes.
    pub fn txt_record(&self) -> Result<Vec<u8>, &'static str> {
        let mut record = Vec::new();
        for (key, value) in &self.txt {
            let printable = |b: u8| (0x20..0x7f).contains(&b) && b != b'=';
            if key.is_empty() || !key.bytes().all(printable) {
                return Err(BONJOUR_INVALID);
            }
            let len = u8::try_from(key.len() + 1 + value.len()).map_err(|_| BONJOUR_INVALID)?;
            record.push(len);
            record.extend_from_slice(key.as_bytes());
            record.push(b'=');
            record.extend_from_slice(value.as_bytes());
        }
        Ok(record)
    }
}

/// The `key=value` entries of a TXT record's wire form. An entry without a value or not in UTF-8 is
/// skipped, and a record cut off inside an entry ends before it.
#[must_use]
pub fn parse_txt(record: &[u8]) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut rest = record;
    while let Some((&len, tail)) = rest.split_first() {
        let Some((entry, next)) = tail.split_at_checked(usize::from(len)) else {
            break;
        };
        rest = next;
        if let Ok(entry) = std::str::from_utf8(entry)
            && let Some((key, value)) = entry.split_once('=')
            && !key.is_empty()
        {
            entries.push((key.to_owned(), value.to_owned()));
        }
    }
    entries
}

/// The system's service: `DNSServiceRegister` on macOS and iOS. Every registration is refused with
/// [`BONJOUR_UNSUPPORTED`] elsewhere.
#[must_use]
pub fn system_registrar() -> Box<dyn Registrar> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use crate::platform::dns_sd::{ANY_INTERFACE, SystemRegistrar};
        Box::new(SystemRegistrar {
            interface: ANY_INTERFACE,
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        struct NoRegistrar;
        impl Registrar for NoRegistrar {
            fn register(&self, _advert: &ServiceAdvert) -> Result<Box<dyn Registration>, &'static str> {
                Err(BONJOUR_UNSUPPORTED)
            }
        }
        Box::new(NoRegistrar)
    }
}

/// The IPv4 addresses of a service of type `service` whose TXT record has `id=<id>`, such as an
/// [`AGENT_SERVICE`] listener. Blocks until one is found, or returns none after `timeout`.
///
/// Anyone on the network can advertise any id, so an answer is a hint and not proof of who listens
/// there.
///
/// # Errors
///
/// [`BONJOUR_UNSUPPORTED`] outside macOS and iOS, [`BONJOUR_REFUSED`] when the system service fails.
pub fn find_service(service: &str, id: &str, timeout: Duration) -> Result<Vec<SocketAddr>, &'static str> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use crate::platform::dns_sd::{ANY_INTERFACE, find};
        find(ANY_INTERFACE, service, id, timeout)
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = (service, id, timeout);
        Err(BONJOUR_UNSUPPORTED)
    }
}

/// The running app's bundle id. `None` for an executable outside a bundle, and outside macOS and iOS.
#[must_use]
pub fn bundle_id() -> Option<String> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        crate::platform::dns_sd::bundle_id()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        None
    }
}

/// A live registration; dropping it withdraws the service.
pub trait Registration: Send + Sync {
    /// Why the system withdrew the registration after accepting it, such as a denied Local Network
    /// permission.
    fn error(&self) -> Option<&'static str> {
        None
    }
}

/// Registers services with the system.
pub trait Registrar: Send + Sync {
    /// Starts advertising `advert` until the returned registration drops.
    ///
    /// # Errors
    ///
    /// A `bonjour_*` code.
    fn register(&self, advert: &ServiceAdvert) -> Result<Box<dyn Registration>, &'static str>;
}

/// Keeps one service advertised while the app runs. iOS reclaims the connection to the system
/// service from a suspended app, so the service is withdrawn on suspend and registered again on
/// resume.
#[derive(Resource)]
pub struct ServiceAdvertiser {
    registrar: Box<dyn Registrar>,
    advert: ServiceAdvert,
    live: Option<Box<dyn Registration>>,
    error: Option<&'static str>,
}

impl ServiceAdvertiser {
    /// Advertises `advert` through `registrar` from now on.
    #[must_use]
    pub fn new(advert: ServiceAdvert, registrar: Box<dyn Registrar>) -> Self {
        let mut this = Self {
            registrar,
            advert,
            live: None,
            error: None,
        };
        this.register();
        this
    }

    fn register(&mut self) {
        match self.registrar.register(&self.advert) {
            Ok(live) => {
                self.live = Some(live);
                self.error = None;
            }
            Err(code) => self.error = Some(code),
        }
    }

    /// The advertised service.
    #[must_use]
    pub fn advert(&self) -> &ServiceAdvert {
        &self.advert
    }

    /// The service is registered now.
    #[must_use]
    pub fn advertised(&self) -> bool {
        self.live.as_ref().is_some_and(|live| live.error().is_none())
    }

    /// Why the service is not advertised, when the system refused it.
    #[must_use]
    pub fn error(&self) -> Option<&'static str> {
        self.error.or_else(|| self.live.as_ref()?.error())
    }

    /// Withdraws the service on suspend and terminate, registers it on resume.
    pub fn on_lifecycle(&mut self, event: crate::LifecycleEvent) {
        match event {
            crate::LifecycleEvent::Suspended | crate::LifecycleEvent::WillTerminate => self.live = None,
            crate::LifecycleEvent::Resumed if !self.advertised() => {
                self.live = None;
                self.register();
            }
            _ => {}
        }
    }
}
