// SPDX-License-Identifier: MPL-2.0
//! Game controllers read from the kernel's evdev devices (`/dev/input/event*`): the gamepad source
//! on FreeBSD, where the `gilrs` backend reports no devices (ADR-15360).
//!
//! FreeBSD's controller drivers (`hgame(4)` for HID pads, `xb360gp(4)`, `ps4dshock(4)`) present each
//! pad as an evdev device that uses the Linux event codes, so one reader serves HID and non-HID
//! pads alike and no HID report descriptor is parsed here.
//!
//! The work is split in two:
//!
//! * **This module** owns the devices. It finds the event nodes that are game controllers
//!   ([`is_game_controller`]), opens them without blocking, reads each one's identity and
//!   capabilities once, and turns the kernel's event stream into [`EvdevEvent`]s that still carry
//!   raw evdev codes and raw axis values.
//! * **`regia_input`** owns the meaning. It maps codes to [`crate::GamepadButton`] and
//!   [`crate::GamepadAxis`] (through the controller mapping database, keyed by [`EvdevDeviceId`],
//!   or the default evdev gamepad layout when the database has no entry), scales axes with
//!   [`EvdevAbsRange::signed`] and [`EvdevAbsRange::unit`], applies the gamepad conventions (stick
//!   Y up, triggers `0..1`) and writes the gamepad messages every other backend writes.
//!
//! The reader itself is platform-neutral and works on an `EventNodes` source; FreeBSD provides the
//! one that opens real nodes (`platform/freebsd.rs`). Everywhere else [`EvdevGamepads::open`]
//! returns [`ServiceError::Unsupported`].
//!
//! FreeBSD creates `/dev/input/event*` readable by root only. A user who should play with a
//! controller needs a `devfs.rules(5)` entry that opens the nodes to a group they are in; until then
//! the nodes are skipped and the log says why.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::ServiceError;
use crate::platform::EventSource;

/// `ABS_X`: the first axis of a stick.
pub const ABS_X: u16 = 0x00;
/// `ABS_Y`: the second axis of a stick.
pub const ABS_Y: u16 = 0x01;
/// `BTN_JOYSTICK` (also `BTN_TRIGGER`): the first button code of a joystick.
pub const BTN_JOYSTICK: u16 = 0x120;
/// `BTN_GAMEPAD` (also `BTN_SOUTH`): the first button code of a gamepad.
pub const BTN_GAMEPAD: u16 = 0x130;

/// Whether a device with these capabilities is read as a game controller: it has the two axes of
/// a stick and a joystick or gamepad button. Keyboards, mice, touchpads and the motion sensors a
/// pad exposes as separate devices fail one half or the other.
///
/// `keys` and `axes` are the `EV_KEY` and `EV_ABS` codes the device can send, in any order.
#[must_use]
pub fn is_game_controller(keys: &[u16], axes: &[u16]) -> bool {
    let has_stick = axes.contains(&ABS_X) && axes.contains(&ABS_Y);
    let has_button = keys.contains(&BTN_JOYSTICK) || keys.contains(&BTN_GAMEPAD);
    has_stick && has_button
}

/// The identity an evdev device reports (`EVIOCGID`): what a controller mapping is looked up by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EvdevDeviceId {
    /// Bus the device is attached through (USB, Bluetooth, ...), as the kernel numbers it.
    pub bus: u16,
    /// Vendor id.
    pub vendor: u16,
    /// Product id.
    pub product: u16,
    /// Version the device or its driver reports.
    pub version: u16,
}

/// The range one absolute axis reports (`EVIOCGABS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvdevAbsRange {
    /// Smallest value the axis reports.
    pub minimum: i32,
    /// Largest value the axis reports.
    pub maximum: i32,
    /// Width of the dead band around the center the device asks for (0 when it names none). The
    /// scaling helpers do not apply it; the dead zone is the input layer's decision.
    pub flat: i32,
    /// Noise the device asks to have filtered out (0 when it names none).
    pub fuzz: i32,
}

impl EvdevAbsRange {
    /// `value` scaled so the range's ends are `-1.0` and `1.0` and its middle is `0.0` (a stick
    /// axis or a hat), clamped to that interval. A range with no width gives `0.0`.
    #[must_use]
    pub fn signed(self, value: i32) -> f32 {
        let (minimum, maximum) = (f64::from(self.minimum), f64::from(self.maximum));
        let half = (maximum - minimum) / 2.0;
        if half <= 0.0 {
            return 0.0;
        }
        let center = minimum + half;
        ((f64::from(value) - center) / half).clamp(-1.0, 1.0) as f32
    }

    /// `value` scaled so the range's ends are `0.0` and `1.0` (a trigger), clamped to that
    /// interval. A range with no width gives `0.0`.
    #[must_use]
    pub fn unit(self, value: i32) -> f32 {
        let (minimum, maximum) = (f64::from(self.minimum), f64::from(self.maximum));
        let width = maximum - minimum;
        if width <= 0.0 {
            return 0.0;
        }
        ((f64::from(value) - minimum) / width).clamp(0.0, 1.0) as f32
    }
}

/// What an opened controller reported about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvdevDeviceInfo {
    /// Number the reader gave the device: unique among the devices one [`EvdevGamepads`] has seen
    /// and never given to a later device.
    pub device: u32,
    /// Device name (`EVIOCGNAME`); empty when the device reports none.
    pub name: String,
    /// Bus, vendor, product and version.
    pub id: EvdevDeviceId,
    /// Key and button codes the device can send (its `EV_KEY` capability bits), ascending.
    pub keys: Vec<u16>,
    /// Absolute axes the device can send (its `EV_ABS` capability bits) with their ranges,
    /// ascending by code.
    pub axes: Vec<(u16, EvdevAbsRange)>,
    /// Whether the device accepts rumble effects (`EV_FF` with `FF_RUMBLE`).
    pub rumble: bool,
}

/// One change read from the devices, in the order the kernel reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvdevEvent {
    /// A controller appeared. Also sent once for each controller present when the reader opens.
    Connected(EvdevDeviceInfo),
    /// A controller went away. Its number is not used again.
    Disconnected {
        /// The device's number.
        device: u32,
    },
    /// A key or button changed (`EV_KEY`). Auto-repeat events are not forwarded.
    Key {
        /// The device's number.
        device: u32,
        /// The evdev key code.
        code: u16,
        /// `true` when pressed, `false` when released.
        pressed: bool,
    },
    /// An absolute axis moved (`EV_ABS`).
    Abs {
        /// The device's number.
        device: u32,
        /// The evdev axis code.
        code: u16,
        /// The raw value, inside the axis' [`EvdevAbsRange`].
        value: i32,
    },
    /// The kernel dropped events for this device (`SYN_DROPPED`). The reader has read the device's
    /// state again, and the `Key` and `Abs` events that follow restate every control whose value
    /// differs from the last one reported.
    Resynced {
        /// The device's number.
        device: u32,
    },
}

/// `EV_SYN`: separates reports.
const EV_SYN: u16 = 0;
/// `EV_KEY`: a key or button.
const EV_KEY: u16 = 1;
/// `EV_ABS`: an absolute axis.
const EV_ABS: u16 = 3;
/// `SYN_REPORT`: the end of one report.
const SYN_REPORT: u16 = 0;
/// `SYN_DROPPED`: the client's queue overflowed and events were lost.
const SYN_DROPPED: u16 = 3;

/// Bytes of one `struct input_event` on a 64-bit target: a 16-byte `timeval`, two `u16` and an `i32`.
pub(crate) const EVENT_BYTES: usize = 24;
/// Bytes of the `timeval` an event starts with.
const EVENT_TIME_BYTES: usize = 16;
/// Events asked for by one read.
const EVENTS_PER_READ: usize = 64;
/// Reads of one device in one poll: a device that never runs dry cannot hold the frame.
const READS_PER_POLL: usize = 16;
/// How often the device directory is listed again.
const RESCAN_INTERVAL: Duration = Duration::from_secs(1);

/// Bytes of the `EV_KEY` bit set (`KEY_CNT` is 0x300).
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub(crate) const KEY_BIT_BYTES: usize = 0x300 / 8;
/// Bytes of the `EV_ABS` bit set (`ABS_CNT` is 0x40).
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub(crate) const ABS_BIT_BYTES: usize = 0x40 / 8;

/// The codes whose bits are set in an evdev bit set, ascending.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub(crate) fn set_codes(bits: &[u8]) -> Vec<u16> {
    (0_u16..)
        .zip(
            bits.iter()
                .flat_map(|byte| (0..8).map(move |bit| byte >> bit & 1 == 1)),
        )
        .filter_map(|(code, set)| set.then_some(code))
        .collect()
}

/// Tells one device node from a later one of the same name.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NodeStamp {
    /// The node's inode: another device gets another one.
    pub(crate) inode: u64,
    /// Seconds and nanoseconds of the last change to the node's owner or mode.
    pub(crate) changed: (i64, i64),
}

/// Where event nodes come from: the kernel on FreeBSD, recorded bytes in the tests.
pub(crate) trait EventNodes: std::fmt::Debug + Sized {
    /// One open event node.
    type Node: EventNode;

    /// The nodes of `dir`.
    fn new(dir: &Path) -> Result<Self, ServiceError>;

    /// The file names present and their stamps. A directory that does not exist (no input device
    /// has appeared yet) lists as empty.
    fn list(&mut self) -> io::Result<Vec<(String, NodeStamp)>>;

    /// Opens one listed node for non-blocking reads.
    fn open(&mut self, name: &str) -> io::Result<Self::Node>;
}

/// One open event node.
pub(crate) trait EventNode: std::fmt::Debug {
    /// The device's name.
    fn name(&self) -> io::Result<String>;
    /// The device's identity.
    fn id(&self) -> io::Result<EvdevDeviceId>;
    /// The `EV_KEY` codes the device can send, ascending.
    fn keys(&self) -> io::Result<Vec<u16>>;
    /// The `EV_ABS` codes the device can send, ascending.
    fn axes(&self) -> io::Result<Vec<u16>>;
    /// The `EV_KEY` codes held down now, ascending.
    fn keys_down(&self) -> io::Result<Vec<u16>>;
    /// The present value of an axis and its range.
    fn axis(&self, code: u16) -> io::Result<(i32, EvdevAbsRange)>;
    /// Reads whole events into `buf` and returns the byte count; `WouldBlock` when none wait.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

/// The event node source of a platform without one.
#[cfg_attr(target_os = "freebsd", allow(dead_code))]
#[derive(Debug)]
pub(crate) enum NoEventNodes {}

impl EventNodes for NoEventNodes {
    type Node = Self;

    fn new(_dir: &Path) -> Result<Self, ServiceError> {
        Err(ServiceError::Unsupported("evdev gamepad reader"))
    }

    fn list(&mut self) -> io::Result<Vec<(String, NodeStamp)>> {
        match *self {}
    }

    fn open(&mut self, _name: &str) -> io::Result<Self> {
        match *self {}
    }
}

impl EventNode for NoEventNodes {
    fn name(&self) -> io::Result<String> {
        match *self {}
    }

    fn id(&self) -> io::Result<EvdevDeviceId> {
        match *self {}
    }

    fn keys(&self) -> io::Result<Vec<u16>> {
        match *self {}
    }

    fn axes(&self) -> io::Result<Vec<u16>> {
        match *self {}
    }

    fn keys_down(&self) -> io::Result<Vec<u16>> {
        match *self {}
    }

    fn axis(&self, _code: u16) -> io::Result<(i32, EvdevAbsRange)> {
        match *self {}
    }

    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        match *self {}
    }
}

/// The parts of an `input_event` the reader uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawEvent {
    kind: u16,
    code: u16,
    value: i32,
}

impl RawEvent {
    /// Parses one event's bytes (native byte order); `None` when they are too few.
    fn parse(bytes: &[u8]) -> Option<Self> {
        let fields = bytes.get(EVENT_TIME_BYTES..EVENT_BYTES)?;
        let (kind, rest) = fields.split_first_chunk::<2>()?;
        let (code, rest) = rest.split_first_chunk::<2>()?;
        let value = rest.first_chunk::<4>()?;
        Some(Self {
            kind: u16::from_ne_bytes(*kind),
            code: u16::from_ne_bytes(*code),
            value: i32::from_ne_bytes(*value),
        })
    }
}

/// One open controller and the state last reported for it.
#[derive(Debug)]
struct OpenDevice<N> {
    number: u32,
    node: N,
    /// Every key the device has, with whether it was last reported pressed.
    keys: BTreeMap<u16, bool>,
    /// Every axis the device has, with the value last reported (`None` before the first).
    axes: BTreeMap<u16, Option<i32>>,
    /// `SYN_DROPPED` was read and the state has not been read again.
    dropped: bool,
}

impl<N: EventNode> OpenDevice<N> {
    /// Reads what is waiting into `out`. An error means the device is gone.
    fn read_events(&mut self, buf: &mut [u8], out: &mut Vec<EvdevEvent>) -> io::Result<()> {
        for _ in 0..READS_PER_POLL {
            let read = match self.node.read(buf) {
                Ok(read) => read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            };
            let filled = buf.get(..read).unwrap_or_default();
            let (events, _) = filled.as_chunks::<EVENT_BYTES>();
            for event in events.iter().filter_map(|bytes| RawEvent::parse(bytes)) {
                self.handle(event, out)?;
            }
            if read < buf.len() {
                break;
            }
        }
        // The queue ran dry inside the report that lost events: the state is as current as it gets,
        // and waiting for a `SYN_REPORT` would leave a released button held until the next input.
        if self.dropped {
            self.resync(out)?;
        }
        Ok(())
    }

    fn handle(&mut self, event: RawEvent, out: &mut Vec<EvdevEvent>) -> io::Result<()> {
        match (event.kind, event.code) {
            (EV_SYN, SYN_DROPPED) => self.dropped = true,
            (EV_SYN, SYN_REPORT) if self.dropped => self.resync(out)?,
            _ if self.dropped => {}
            (EV_KEY, code) => match event.value {
                0 => self.report_key(code, false, out),
                1 => self.report_key(code, true, out),
                _ => {}
            },
            (EV_ABS, code) => self.report_axis(code, event.value, out),
            _ => {}
        }
        Ok(())
    }

    /// Reads the whole state again and reports what differs from the last one reported.
    fn resync(&mut self, out: &mut Vec<EvdevEvent>) -> io::Result<()> {
        self.dropped = false;
        out.push(EvdevEvent::Resynced { device: self.number });
        self.report_state(out)
    }

    /// Reports every control whose present value differs from the last one reported.
    fn report_state(&mut self, out: &mut Vec<EvdevEvent>) -> io::Result<()> {
        let down = self.node.keys_down()?;
        let keys: Vec<u16> = self.keys.keys().copied().collect();
        for code in keys {
            self.report_key(code, down.binary_search(&code).is_ok(), out);
        }
        let axes: Vec<u16> = self.axes.keys().copied().collect();
        for code in axes {
            let (value, _) = self.node.axis(code)?;
            self.report_axis(code, value, out);
        }
        Ok(())
    }

    fn report_key(&mut self, code: u16, pressed: bool, out: &mut Vec<EvdevEvent>) {
        if let Some(last) = self.keys.get_mut(&code)
            && *last != pressed
        {
            *last = pressed;
            out.push(EvdevEvent::Key {
                device: self.number,
                code,
                pressed,
            });
        }
    }

    fn report_axis(&mut self, code: u16, value: i32, out: &mut Vec<EvdevEvent>) {
        if let Some(last) = self.axes.get_mut(&code)
            && *last != Some(value)
        {
            *last = Some(value);
            out.push(EvdevEvent::Abs {
                device: self.number,
                code,
                value,
            });
        }
    }
}

/// What is known about one listed node.
#[derive(Debug)]
enum NodeState<N> {
    /// A controller being read.
    Open(OpenDevice<N>),
    /// Not a controller, or not readable by this process: left alone until the node changes.
    Skipped,
    /// Opening it failed in a way that may pass: tried again at every scan.
    Failed,
}

/// The open controllers of one node source and the scan for new ones.
#[derive(Debug)]
struct Reader<S: EventNodes> {
    source: S,
    nodes: BTreeMap<String, (NodeStamp, NodeState<S::Node>)>,
    next_number: u32,
    last_scan: Instant,
    /// Changes found by the scan that opened the reader, handed to the first poll.
    pending: Vec<EvdevEvent>,
    buf: Vec<u8>,
    permission_logged: bool,
    list_failure_logged: bool,
}

impl<S: EventNodes> Reader<S> {
    fn new(source: S, now: Instant) -> Result<Self, ServiceError> {
        let mut reader = Self {
            source,
            nodes: BTreeMap::new(),
            next_number: 1,
            last_scan: now,
            pending: Vec::new(),
            buf: vec![0; EVENTS_PER_READ * EVENT_BYTES],
            permission_logged: false,
            list_failure_logged: false,
        };
        let mut found = Vec::new();
        reader.scan(&mut found).map_err(|err| ServiceError::Os {
            operation: "list the evdev device directory",
            message: err.to_string(),
        })?;
        reader.pending = found;
        Ok(reader)
    }

    fn poll(&mut self, now: Instant, out: &mut Vec<EvdevEvent>) {
        out.append(&mut self.pending);
        if now.saturating_duration_since(self.last_scan) >= RESCAN_INTERVAL {
            self.last_scan = now;
            match self.scan(out) {
                Ok(()) => self.list_failure_logged = false,
                Err(err) if !self.list_failure_logged => {
                    self.list_failure_logged = true;
                    tracing::warn!(target: "regia_platform", "evdev: cannot list the device directory: {err}");
                }
                Err(_) => {}
            }
        }
        let Self { nodes, buf, .. } = self;
        for (name, (_, state)) in nodes {
            if let NodeState::Open(device) = state
                && let Err(err) = device.read_events(buf, out)
            {
                tracing::debug!(target: "regia_platform", "evdev: {name} stopped reading: {err}");
                out.push(EvdevEvent::Disconnected {
                    device: device.number,
                });
                // The node can outlive the device for a moment: a later device has another stamp.
                *state = NodeState::Skipped;
            }
        }
    }

    /// Lists the directory, closes the nodes that went away and opens the ones that appeared.
    fn scan(&mut self, out: &mut Vec<EvdevEvent>) -> io::Result<()> {
        let mut listed = self.source.list()?;
        listed.retain(|(name, _)| name.starts_with("event"));
        self.nodes.retain(|name, (stamp, state)| {
            let keep = listed
                .iter()
                .any(|(other, now)| other == name && now.inode == stamp.inode);
            if !keep && let NodeState::Open(device) = state {
                out.push(EvdevEvent::Disconnected {
                    device: device.number,
                });
            }
            keep
        });
        for (name, stamp) in listed {
            let first_try = match self.nodes.get(&name) {
                None => true,
                Some((_, NodeState::Open(_))) => continue,
                Some((seen, NodeState::Skipped)) if *seen == stamp => continue,
                Some((_, NodeState::Skipped)) => true,
                Some((_, NodeState::Failed)) => false,
            };
            let state = match self.source.open(&name).and_then(|node| self.adopt(node, out)) {
                Ok(Some(device)) => NodeState::Open(device),
                Ok(None) => NodeState::Skipped,
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    self.log_permission(&name);
                    NodeState::Skipped
                }
                Err(err) => {
                    if first_try {
                        tracing::debug!(target: "regia_platform", "evdev: cannot open {name}: {err}");
                    }
                    NodeState::Failed
                }
            };
            self.nodes.insert(name, (stamp, state));
        }
        Ok(())
    }

    /// Reads a node's capabilities and, for a game controller, reports it and its present state.
    fn adopt(&mut self, node: S::Node, out: &mut Vec<EvdevEvent>) -> io::Result<Option<OpenDevice<S::Node>>> {
        let keys = node.keys()?;
        let codes = node.axes()?;
        if !is_game_controller(&keys, &codes) {
            return Ok(None);
        }
        let mut axes = Vec::with_capacity(codes.len());
        for code in codes {
            axes.push((code, node.axis(code)?.1));
        }
        let info = EvdevDeviceInfo {
            device: self.next_number,
            name: node.name()?,
            id: node.id()?,
            keys,
            axes,
            // No FreeBSD driver takes force feedback: the kernel answers the effect calls with
            // success and plays nothing, and no device sets an `EV_FF` capability bit.
            rumble: false,
        };
        let mut device = OpenDevice {
            number: info.device,
            node,
            keys: info.keys.iter().map(|&code| (code, false)).collect(),
            axes: info.axes.iter().map(|&(code, _)| (code, None)).collect(),
            dropped: false,
        };
        let mut state = Vec::new();
        device.report_state(&mut state)?;
        self.next_number += 1;
        out.push(EvdevEvent::Connected(info));
        out.append(&mut state);
        Ok(Some(device))
    }

    /// Says once why controllers may be missing.
    fn log_permission(&mut self, name: &str) {
        if self.permission_logged {
            tracing::debug!(target: "regia_platform", "evdev: no permission to read {name}");
            return;
        }
        self.permission_logged = true;
        tracing::info!(
            target: "regia_platform",
            "evdev: no permission to read {}/{name}; game controllers need a devfs.rules(5) entry \
             that lets this user read the event nodes",
            EvdevGamepads::DEVICE_DIR
        );
    }
}

/// The open game controllers and the scan for new ones.
#[derive(Debug)]
pub struct EvdevGamepads {
    reader: Reader<EventSource>,
}

impl EvdevGamepads {
    /// The directory event nodes are looked for in.
    pub const DEVICE_DIR: &'static str = "/dev/input";

    /// Opens every game controller present under [`Self::DEVICE_DIR`]. A node the process may not
    /// read is skipped (the log says so once), and a directory that does not exist yet holds no
    /// controllers; neither fails the call.
    ///
    /// # Errors
    /// [`ServiceError::Unsupported`] where evdev controllers are not read, which is every target
    /// but FreeBSD; [`ServiceError::Os`] when the directory cannot be listed.
    pub fn open() -> Result<Self, ServiceError> {
        let source = EventSource::new(Path::new(Self::DEVICE_DIR))?;
        Ok(Self {
            reader: Reader::new(source, Instant::now())?,
        })
    }

    /// Appends what changed since the last call to `out`, oldest first, and never blocks. Devices
    /// are rescanned for at a bounded rate, so a controller plugged in later is reported by a
    /// later call.
    ///
    /// After a [`EvdevEvent::Connected`], `Key` events name the buttons already held and `Abs`
    /// events give every axis' present value.
    pub fn poll(&mut self, out: &mut Vec<EvdevEvent>) {
        self.reader.poll(Instant::now(), out);
    }

    /// Starts a rumble effect on `device`, replacing the one playing: `strong` and `weak` are the
    /// two motors' magnitudes in `0.0..=1.0`, and a zero `duration` stops the effect.
    ///
    /// # Errors
    /// [`ServiceError::Unsupported`] when the device or its driver takes no rumble effects, which
    /// today is always: FreeBSD's evdev accepts the force-feedback calls without acting on them.
    pub fn rumble(
        &mut self,
        device: u32,
        strong: f32,
        weak: f32,
        duration: Duration,
    ) -> Result<(), ServiceError> {
        let _ = (device, strong, weak, duration);
        Err(ServiceError::Unsupported("evdev rumble"))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn a_stick_and_a_pad_or_joystick_button_make_a_game_controller() {
        assert!(is_game_controller(&[BTN_GAMEPAD, 0x131], &[ABS_X, ABS_Y, 0x02]));
        assert!(is_game_controller(&[BTN_JOYSTICK], &[ABS_Y, ABS_X]));
        // A keyboard (KEY_A is 30), a mouse (BTN_LEFT is 0x110, relative axes only) and a pad's
        // motion sensor (axes, no buttons) are not controllers.
        assert!(!is_game_controller(&[30], &[]));
        assert!(!is_game_controller(&[0x110], &[]));
        assert!(!is_game_controller(&[], &[ABS_X, ABS_Y, 0x02]));
        assert!(!is_game_controller(&[BTN_GAMEPAD], &[ABS_X]));
    }

    #[test]
    fn axis_values_scale_across_the_reported_range_and_clamp() {
        let stick = EvdevAbsRange {
            minimum: -32768,
            maximum: 32767,
            flat: 128,
            fuzz: 16,
        };
        assert_eq!(stick.signed(-32768), -1.0);
        assert_eq!(stick.signed(32767), 1.0);
        assert!(stick.signed(0).abs() < 1.0e-4);
        assert_eq!(stick.signed(i32::MAX), 1.0);
        assert_eq!(stick.signed(i32::MIN), -1.0);

        let byte_stick = EvdevAbsRange {
            minimum: 0,
            maximum: 255,
            flat: 0,
            fuzz: 0,
        };
        assert_eq!(byte_stick.signed(0), -1.0);
        assert_eq!(byte_stick.signed(255), 1.0);
        assert!(byte_stick.signed(128).abs() < 0.01);

        let trigger = EvdevAbsRange {
            minimum: 0,
            maximum: 1023,
            flat: 0,
            fuzz: 0,
        };
        assert_eq!(trigger.unit(0), 0.0);
        assert_eq!(trigger.unit(1023), 1.0);
        assert!((trigger.unit(512) - 0.5).abs() < 0.01);
        assert_eq!(trigger.unit(-5), 0.0);
        assert_eq!(trigger.unit(5000), 1.0);
    }

    #[test]
    fn a_range_with_no_width_reads_as_rest() {
        let flat = EvdevAbsRange {
            minimum: 7,
            maximum: 7,
            flat: 0,
            fuzz: 0,
        };
        assert_eq!(flat.signed(7), 0.0);
        assert_eq!(flat.unit(7), 0.0);
        let inverted = EvdevAbsRange {
            minimum: 10,
            maximum: -10,
            flat: 0,
            fuzz: 0,
        };
        assert_eq!(inverted.signed(3), 0.0);
        assert_eq!(inverted.unit(3), 0.0);
    }

    /// A node that replays recorded bytes.
    #[derive(Debug, Default)]
    struct FakeNode(Rc<RefCell<FakeDevice>>);

    #[derive(Debug, Default)]
    struct FakeDevice {
        inode: u64,
        changed: i64,
        denied: bool,
        gone: bool,
        keys: Vec<u16>,
        axes: Vec<(u16, i32)>,
        down: Vec<u16>,
        queue: VecDeque<u8>,
        opens: u32,
    }

    impl FakeDevice {
        fn push(&mut self, kind: u16, code: u16, value: i32) {
            self.queue.extend([0xAA; EVENT_TIME_BYTES]);
            self.queue.extend(kind.to_ne_bytes());
            self.queue.extend(code.to_ne_bytes());
            self.queue.extend(value.to_ne_bytes());
        }
    }

    const RANGE: EvdevAbsRange = EvdevAbsRange {
        minimum: 0,
        maximum: 255,
        flat: 0,
        fuzz: 0,
    };

    impl EventNode for FakeNode {
        fn name(&self) -> io::Result<String> {
            Ok("Fake Pad".to_owned())
        }

        fn id(&self) -> io::Result<EvdevDeviceId> {
            Ok(EvdevDeviceId {
                bus: 3,
                vendor: 1,
                product: 2,
                version: 4,
            })
        }

        fn keys(&self) -> io::Result<Vec<u16>> {
            Ok(self.0.borrow().keys.clone())
        }

        fn axes(&self) -> io::Result<Vec<u16>> {
            Ok(self.0.borrow().axes.iter().map(|(code, _)| *code).collect())
        }

        fn keys_down(&self) -> io::Result<Vec<u16>> {
            Ok(self.0.borrow().down.clone())
        }

        fn axis(&self, code: u16) -> io::Result<(i32, EvdevAbsRange)> {
            let device = self.0.borrow();
            let value = device.axes.iter().find(|(axis, _)| *axis == code);
            value
                .map(|(_, value)| (*value, RANGE))
                .ok_or_else(|| io::ErrorKind::InvalidInput.into())
        }

        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut device = self.0.borrow_mut();
            if device.gone {
                return Err(io::Error::other("the device went away"));
            }
            if device.queue.is_empty() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let count = device.queue.len().min(buf.len());
            for (slot, byte) in buf.iter_mut().zip(device.queue.drain(..count)) {
                *slot = byte;
            }
            Ok(count)
        }
    }

    #[derive(Debug, Default, Clone)]
    struct FakeNodes(Rc<RefCell<BTreeMap<String, Rc<RefCell<FakeDevice>>>>>);

    impl FakeNodes {
        fn add(&self, name: &str, device: FakeDevice) -> Rc<RefCell<FakeDevice>> {
            let device = Rc::new(RefCell::new(device));
            self.0.borrow_mut().insert(name.to_owned(), Rc::clone(&device));
            device
        }
    }

    impl EventNodes for FakeNodes {
        type Node = FakeNode;

        fn new(_dir: &Path) -> Result<Self, ServiceError> {
            Ok(Self::default())
        }

        fn list(&mut self) -> io::Result<Vec<(String, NodeStamp)>> {
            let nodes = self.0.borrow();
            Ok(nodes
                .iter()
                .map(|(name, device)| {
                    let device = device.borrow();
                    let stamp = NodeStamp {
                        inode: device.inode,
                        changed: (device.changed, 0),
                    };
                    (name.clone(), stamp)
                })
                .collect())
        }

        fn open(&mut self, name: &str) -> io::Result<FakeNode> {
            let nodes = self.0.borrow();
            let device = nodes.get(name).ok_or(io::ErrorKind::NotFound)?;
            device.borrow_mut().opens += 1;
            if device.borrow().denied {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(FakeNode(Rc::clone(device)))
        }
    }

    fn pad(inode: u64) -> FakeDevice {
        FakeDevice {
            inode,
            keys: vec![BTN_GAMEPAD, 0x131],
            axes: vec![(ABS_X, 128), (ABS_Y, 128)],
            ..FakeDevice::default()
        }
    }

    fn reader(nodes: &FakeNodes) -> (Reader<FakeNodes>, Instant) {
        let start = Instant::now();
        let reader = Reader::new(nodes.clone(), start).expect("the fake directory lists");
        (reader, start)
    }

    fn poll(reader: &mut Reader<FakeNodes>, now: Instant) -> Vec<EvdevEvent> {
        let mut out = Vec::new();
        reader.poll(now, &mut out);
        out
    }

    fn key(device: u32, code: u16, pressed: bool) -> EvdevEvent {
        EvdevEvent::Key {
            device,
            code,
            pressed,
        }
    }

    fn abs(device: u32, code: u16, value: i32) -> EvdevEvent {
        EvdevEvent::Abs { device, code, value }
    }

    #[test]
    fn a_connected_pad_restates_held_buttons_and_every_axis() {
        let nodes = FakeNodes::default();
        let mut device = pad(1);
        device.down = vec![0x131];
        nodes.add("event0", device);
        // A keyboard and a node of another driver are not opened as pads.
        nodes.add(
            "event1",
            FakeDevice {
                inode: 2,
                keys: vec![30],
                ..FakeDevice::default()
            },
        );
        nodes.add("mice", pad(3));
        let (mut reader, now) = reader(&nodes);
        let events = poll(&mut reader, now);
        let [EvdevEvent::Connected(info), rest @ ..] = events.as_slice() else {
            panic!("the pad connects first: {events:?}");
        };
        assert_eq!((info.device, info.name.as_str()), (1, "Fake Pad"));
        assert_eq!(info.axes, [(ABS_X, RANGE), (ABS_Y, RANGE)]);
        assert!(!info.rumble);
        assert_eq!(
            rest,
            [key(1, 0x131, true), abs(1, ABS_X, 128), abs(1, ABS_Y, 128)]
        );
        assert!(poll(&mut reader, now).is_empty());
    }

    #[test]
    fn events_are_forwarded_in_order_without_auto_repeat() {
        let nodes = FakeNodes::default();
        let device = nodes.add("event0", pad(1));
        let (mut reader, now) = reader(&nodes);
        poll(&mut reader, now);
        {
            let mut device = device.borrow_mut();
            device.push(EV_KEY, BTN_GAMEPAD, 1);
            device.push(EV_ABS, ABS_X, 255);
            device.push(EV_SYN, SYN_REPORT, 0);
            device.push(EV_KEY, BTN_GAMEPAD, 2);
            device.push(EV_KEY, 0x2FF, 1);
            device.push(EV_KEY, BTN_GAMEPAD, 0);
            device.push(EV_SYN, SYN_REPORT, 0);
        }
        assert_eq!(
            poll(&mut reader, now),
            [
                key(1, BTN_GAMEPAD, true),
                abs(1, ABS_X, 255),
                key(1, BTN_GAMEPAD, false),
            ]
        );
    }

    #[test]
    fn more_events_than_one_read_holds_all_arrive() {
        let nodes = FakeNodes::default();
        let device = nodes.add("event0", pad(1));
        let (mut reader, now) = reader(&nodes);
        poll(&mut reader, now);
        for value in 0..200 {
            device.borrow_mut().push(EV_ABS, ABS_X, value);
        }
        assert_eq!(poll(&mut reader, now).len(), 200);
    }

    #[test]
    fn dropped_events_resync_to_the_present_state() {
        let nodes = FakeNodes::default();
        let device = nodes.add("event0", pad(1));
        let (mut reader, now) = reader(&nodes);
        poll(&mut reader, now);
        {
            let mut device = device.borrow_mut();
            device.push(EV_KEY, BTN_GAMEPAD, 1);
            device.push(EV_SYN, SYN_DROPPED, 0);
            // The tail of a report whose start was lost is not trusted.
            device.push(EV_ABS, ABS_Y, 7);
            device.push(EV_SYN, SYN_REPORT, 0);
            device.push(EV_KEY, 0x131, 0);
            device.down = vec![0x131];
            device.axes = vec![(ABS_X, 128), (ABS_Y, 90)];
        }
        assert_eq!(
            poll(&mut reader, now),
            [
                key(1, BTN_GAMEPAD, true),
                EvdevEvent::Resynced { device: 1 },
                key(1, BTN_GAMEPAD, false),
                key(1, 0x131, true),
                abs(1, ABS_Y, 90),
                key(1, 0x131, false),
            ]
        );
    }

    #[test]
    fn a_drop_at_the_end_of_the_queue_resyncs_without_waiting_for_more_input() {
        let nodes = FakeNodes::default();
        let mut held = pad(1);
        held.down = vec![BTN_GAMEPAD];
        let device = nodes.add("event0", held);
        let (mut reader, now) = reader(&nodes);
        poll(&mut reader, now);
        device.borrow_mut().down.clear();
        device.borrow_mut().push(EV_SYN, SYN_DROPPED, 0);
        assert_eq!(
            poll(&mut reader, now),
            [EvdevEvent::Resynced { device: 1 }, key(1, BTN_GAMEPAD, false)]
        );
    }

    #[test]
    fn an_unplugged_pad_disconnects_once_and_its_successor_gets_a_new_number() {
        let nodes = FakeNodes::default();
        let device = nodes.add("event0", pad(1));
        let (mut reader, now) = reader(&nodes);
        poll(&mut reader, now);
        device.borrow_mut().gone = true;
        assert_eq!(poll(&mut reader, now), [EvdevEvent::Disconnected { device: 1 }]);
        let later = now + RESCAN_INTERVAL;
        assert!(
            poll(&mut reader, later).is_empty(),
            "the dead node is not opened again"
        );
        nodes.add("event0", pad(9));
        assert!(
            poll(&mut reader, later).is_empty(),
            "not scanned again before the interval"
        );
        let events = poll(&mut reader, later + RESCAN_INTERVAL);
        assert!(
            matches!(events.first(), Some(EvdevEvent::Connected(info)) if info.device == 2),
            "{events:?}"
        );
    }

    #[test]
    fn a_node_that_leaves_the_directory_disconnects() {
        let nodes = FakeNodes::default();
        nodes.add("event0", pad(1));
        let (mut reader, now) = reader(&nodes);
        poll(&mut reader, now);
        nodes.0.borrow_mut().clear();
        assert_eq!(
            poll(&mut reader, now + RESCAN_INTERVAL),
            [EvdevEvent::Disconnected { device: 1 }]
        );
    }

    #[test]
    fn a_denied_node_is_left_alone_until_its_mode_changes() {
        let nodes = FakeNodes::default();
        let mut denied = pad(1);
        denied.denied = true;
        let device = nodes.add("event0", denied);
        let (mut reader, now) = reader(&nodes);
        assert!(poll(&mut reader, now + RESCAN_INTERVAL).is_empty());
        assert_eq!(device.borrow().opens, 1);
        device.borrow_mut().denied = false;
        device.borrow_mut().changed = 5;
        let events = poll(&mut reader, now + RESCAN_INTERVAL * 2);
        assert!(
            matches!(events.first(), Some(EvdevEvent::Connected(_))),
            "{events:?}"
        );
        // A later change of the node's mode does not drop the open pad.
        device.borrow_mut().changed = 6;
        assert!(poll(&mut reader, now + RESCAN_INTERVAL * 3).is_empty());
    }

    #[test]
    fn bit_sets_list_their_codes_in_order() {
        assert_eq!(set_codes(&[0b1000_0001, 0, 0b10]), [0, 7, 17]);
        assert!(set_codes(&[0; KEY_BIT_BYTES]).is_empty());
    }

    #[test]
    fn opening_the_real_devices_never_panics() {
        match EvdevGamepads::open() {
            Ok(mut pads) => {
                let mut events = Vec::new();
                pads.poll(&mut events);
                assert!(matches!(
                    pads.rumble(1, 1.0, 1.0, Duration::from_millis(1)),
                    Err(ServiceError::Unsupported(_))
                ));
            }
            Err(err) => assert!(
                cfg!(not(target_os = "freebsd")) && matches!(err, ServiceError::Unsupported(_)),
                "{err}"
            ),
        }
    }
}
