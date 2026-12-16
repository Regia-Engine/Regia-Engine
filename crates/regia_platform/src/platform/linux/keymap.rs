// SPDX-License-Identifier: MPL-2.0
//! The Linux/BSD keymap reader (ADR-14602): libxkbcommon compiles the layout the X server
//! reports (`_XKB_RULES_NAMES` on the root window, active group from `XkbGetState`) or, without
//! one, the layout named by `XKB_DEFAULT_LAYOUT` or the system XKB configuration
//! (`/etc/X11/xorg.conf.d/00-keyboard.conf`, written by `localectl`). Each key's level-1 keysym
//! in the active group is its unmodified logical key.
//!
//! Both libraries are opened with `dlopen` at first use and kept loaded, so a machine without
//! them still runs (the reader returns `None`). API: the public libxkbcommon reference
//! (<https://xkbcommon.org/doc/current/>) and the Xlib/XKB protocol documentation.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::sync::OnceLock;

use crate::keymap::{KEY_ROWS, KeymapError, OsKeymap, dead_key, logical_from_text};

type XkbContextNew = unsafe extern "C" fn(c_int) -> *mut c_void;
type XkbContextUnref = unsafe extern "C" fn(*mut c_void);
type XkbKeymapNewFromNames = unsafe extern "C" fn(*mut c_void, *const RuleNames, c_int) -> *mut c_void;
type XkbKeymapNewFromString = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, c_int) -> *mut c_void;
type XkbKeymapUnref = unsafe extern "C" fn(*mut c_void);
type XkbKeymapNumLayouts = unsafe extern "C" fn(*mut c_void) -> u32;
type XkbKeymapNumLayoutsForKey = unsafe extern "C" fn(*mut c_void, u32) -> u32;
type XkbKeymapLayoutGetName = unsafe extern "C" fn(*mut c_void, u32) -> *const c_char;
type XkbKeymapKeyGetSymsByLevel = unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut *const u32) -> c_int;
type XkbKeysymToUtf8 = unsafe extern "C" fn(u32, *mut c_char, usize) -> c_int;

/// `struct xkb_rule_names`: RMLVO strings, each NULL for the library default.
#[repr(C)]
struct RuleNames {
    rules: *const c_char,
    model: *const c_char,
    layout: *const c_char,
    variant: *const c_char,
    options: *const c_char,
}

/// `XKB_KEYMAP_FORMAT_TEXT_V1`.
const FORMAT_TEXT_V1: c_int = 1;

/// The libxkbcommon entry points the reader calls.
struct Xkb {
    context_new: XkbContextNew,
    context_unref: XkbContextUnref,
    keymap_new_from_names: XkbKeymapNewFromNames,
    keymap_new_from_string: XkbKeymapNewFromString,
    keymap_unref: XkbKeymapUnref,
    num_layouts: XkbKeymapNumLayouts,
    num_layouts_for_key: XkbKeymapNumLayoutsForKey,
    layout_get_name: XkbKeymapLayoutGetName,
    key_get_syms_by_level: XkbKeymapKeyGetSymsByLevel,
    keysym_to_utf8: XkbKeysymToUtf8,
}

/// Opens a shared library by soname and keeps it loaded for the process lifetime.
fn open_library(names: &[&CStr]) -> Option<*mut c_void> {
    names.iter().find_map(|name| {
        // SAFETY: `name` is a NUL-terminated soname; dlopen has no other preconditions. The
        // handle is never closed, so symbols taken from it stay valid.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        (!handle.is_null()).then_some(handle)
    })
}

/// Looks up `name` in `handle` as a function pointer of type `F`.
///
/// # Safety
///
/// `F` must be an `unsafe extern "C" fn` type matching the symbol's C signature, and `handle`
/// must stay open while the pointer is used.
unsafe fn symbol<F: Copy>(handle: *mut c_void, name: &CStr) -> Option<F> {
    // SAFETY: the caller passes a live dlopen handle; dlsym only reads the NUL-terminated name.
    let ptr = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if ptr.is_null() || size_of::<F>() != size_of::<*mut c_void>() {
        return None;
    }
    // SAFETY: `F` is a function pointer type of pointer size (checked above) whose signature the
    // caller guarantees matches the symbol.
    Some(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&ptr) })
}

/// libxkbcommon, loaded on first use; `None` when it is not installed.
fn xkb() -> Option<&'static Xkb> {
    static XKB: OnceLock<Option<Xkb>> = OnceLock::new();
    XKB.get_or_init(|| {
        let lib = open_library(&[c"libxkbcommon.so.0", c"libxkbcommon.so"])?;
        // SAFETY: each type alias above is the C prototype from xkbcommon.h for that symbol, and
        // the library handle is never closed.
        unsafe {
            Some(Xkb {
                context_new: symbol(lib, c"xkb_context_new")?,
                context_unref: symbol(lib, c"xkb_context_unref")?,
                keymap_new_from_names: symbol(lib, c"xkb_keymap_new_from_names")?,
                keymap_new_from_string: symbol(lib, c"xkb_keymap_new_from_string")?,
                keymap_unref: symbol(lib, c"xkb_keymap_unref")?,
                num_layouts: symbol(lib, c"xkb_keymap_num_layouts")?,
                num_layouts_for_key: symbol(lib, c"xkb_keymap_num_layouts_for_key")?,
                layout_get_name: symbol(lib, c"xkb_keymap_layout_get_name")?,
                key_get_syms_by_level: symbol(lib, c"xkb_keymap_key_get_syms_by_level")?,
                keysym_to_utf8: symbol(lib, c"xkb_keysym_to_utf8")?,
            })
        }
    })
    .as_ref()
}

/// An `xkb_context` released on drop.
struct Context<'a> {
    xkb: &'a Xkb,
    ptr: *mut c_void,
}

impl<'a> Context<'a> {
    fn new(xkb: &'a Xkb) -> Option<Self> {
        // SAFETY: `xkb_context_new(XKB_CONTEXT_NO_FLAGS)` has no preconditions.
        let ptr = unsafe { (xkb.context_new)(0) };
        (!ptr.is_null()).then_some(Self { xkb, ptr })
    }
}

impl Drop for Context<'_> {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from `xkb_context_new` and is released once, here; keymaps hold their
        // own reference to the context.
        unsafe { (self.xkb.context_unref)(self.ptr) }
    }
}

/// An `xkb_keymap` released on drop.
struct Keymap<'a> {
    xkb: &'a Xkb,
    ptr: *mut c_void,
}

impl Drop for Keymap<'_> {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from an `xkb_keymap_new_*` call and is released once, here.
        unsafe { (self.xkb.keymap_unref)(self.ptr) }
    }
}

/// The logical key for a level-1 keysym: named keys and dead keys by keysym value (keysym
/// values from xkbcommon's `xkbcommon-keysyms.h`), everything else by its UTF-8 text.
fn keysym_logical(xkb: &Xkb, keysym: u32) -> Option<String> {
    let named = match keysym {
        0xff08 => Some("Backspace"),
        0xff09 => Some("Tab"),
        0xff0d => Some("Enter"),
        0xff1b => Some("Escape"),
        0xffff => Some("Delete"),
        0x0020 => Some("Space"),
        0xffe5 => Some("CapsLock"),
        0xffe1 | 0xffe2 => Some("Shift"),
        0xffe3 | 0xffe4 => Some("Control"),
        0xffe9 | 0xffea => Some("Alt"),
        0xffe7 | 0xffe8 => Some("Meta"),
        0xffeb | 0xffec => Some("Super"),
        0xfe03 => Some("AltGraph"),
        0xff7e => Some("ModeChange"),
        0xff7f => Some("NumLock"),
        0xff14 => Some("ScrollLock"),
        _ => None,
    };
    if let Some(named) = named {
        return Some(named.to_owned());
    }
    let accent = match keysym {
        0xfe50 => Some('`'),
        0xfe51 => Some('´'),
        0xfe52 => Some('^'),
        0xfe53 => Some('~'),
        0xfe54 => Some('¯'),
        0xfe55 => Some('˘'),
        0xfe56 => Some('˙'),
        0xfe57 => Some('¨'),
        0xfe58 => Some('˚'),
        0xfe59 => Some('˝'),
        0xfe5a => Some('ˇ'),
        0xfe5b => Some('¸'),
        _ => None,
    };
    if let Some(accent) = accent {
        return Some(dead_key(accent));
    }
    let mut buf = [0 as c_char; 16];
    // SAFETY: `buf` is writable for its full length, which is passed as the size.
    let written = unsafe { (xkb.keysym_to_utf8)(keysym, buf.as_mut_ptr(), buf.len()) };
    if written <= 1 {
        return None;
    }
    // SAFETY: a positive return means libxkbcommon wrote a NUL-terminated string into `buf`.
    let text = unsafe { CStr::from_ptr(buf.as_ptr()) };
    logical_from_text(&text.to_string_lossy())
}

/// Reads every table key's level-1 keysym in group `layout` of a compiled keymap.
fn table(keymap: &Keymap<'_>, layout: u32) -> OsKeymap {
    let xkb = keymap.xkb;
    // SAFETY: `keymap.ptr` is a live keymap for the duration of this function.
    let groups = unsafe { (xkb.num_layouts)(keymap.ptr) };
    let layout = if layout < groups { layout } else { 0 };
    // SAFETY: as above; the returned name is owned by the keymap and copied before it is dropped.
    let name_ptr = unsafe { (xkb.layout_get_name)(keymap.ptr, layout) };
    let name = (!name_ptr.is_null())
        // SAFETY: a non-NULL layout name is a NUL-terminated string owned by the live keymap.
        .then(|| unsafe { CStr::from_ptr(name_ptr) }.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty());
    let mut entries = Vec::new();
    for row in KEY_ROWS {
        let keycode = u32::from(row.scancode) + 8;
        // SAFETY: the keymap is live; an out-of-range keycode returns 0.
        let key_groups = unsafe { (xkb.num_layouts_for_key)(keymap.ptr, keycode) };
        if key_groups == 0 {
            continue;
        }
        let group = if layout < key_groups { layout } else { 0 };
        let mut syms: *const u32 = std::ptr::null();
        // SAFETY: the keymap is live and `syms` is a valid out-pointer; the array it receives is
        // owned by the keymap and read before the keymap is dropped.
        let count = unsafe { (xkb.key_get_syms_by_level)(keymap.ptr, keycode, group, 0, &mut syms) };
        if count < 1 || syms.is_null() {
            continue;
        }
        // SAFETY: `count >= 1`, so `syms` points to at least one keysym.
        let keysym = unsafe { *syms };
        if let Some(logical) = keysym_logical(xkb, keysym) {
            entries.push(crate::keymap::KeymapEntry::new(row.code, logical));
        }
    }
    OsKeymap::new(name, entries)
}

/// Compiles an XKB text-v1 keymap and reads group `layout`.
pub(crate) fn keymap_from_xkb_text(text: &str, layout: u32) -> Result<OsKeymap, KeymapError> {
    let xkb = xkb().ok_or(KeymapError::LibraryMissing)?;
    let text = CString::new(text).map_err(|_| KeymapError::InteriorNul)?;
    let context = Context::new(xkb).ok_or(KeymapError::Compile)?;
    // SAFETY: the context is live and `text` is NUL-terminated; flags 0 = no compile flags.
    let ptr = unsafe { (xkb.keymap_new_from_string)(context.ptr, text.as_ptr(), FORMAT_TEXT_V1, 0) };
    if ptr.is_null() {
        return Err(KeymapError::Compile);
    }
    let keymap = Keymap { xkb, ptr };
    Ok(table(&keymap, layout))
}

/// The rules, model, layout, variant and options naming a layout, plus the active group.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Rmlvo {
    rules: String,
    model: String,
    layout: String,
    variant: String,
    options: String,
    group: u32,
}

/// Compiles the layout `names` describes and reads its active group.
fn keymap_from_names(names: &Rmlvo) -> Option<OsKeymap> {
    let xkb = xkb()?;
    let context = Context::new(xkb)?;
    let field = |value: &str| {
        CString::new(value)
            .ok()
            .filter(|value| !value.as_bytes().is_empty())
    };
    let (rules, model, layout, variant, options) = (
        field(&names.rules),
        field(&names.model),
        field(&names.layout),
        field(&names.variant),
        field(&names.options),
    );
    let ptr_of = |value: &Option<CString>| value.as_ref().map_or(std::ptr::null(), |value| value.as_ptr());
    let rule_names = RuleNames {
        rules: ptr_of(&rules),
        model: ptr_of(&model),
        layout: ptr_of(&layout),
        variant: ptr_of(&variant),
        options: ptr_of(&options),
    };
    // SAFETY: the context is live; every non-NULL name points into a CString that outlives the
    // call; flags 0 = no compile flags.
    let ptr = unsafe { (xkb.keymap_new_from_names)(context.ptr, &rule_names, 0) };
    if ptr.is_null() {
        return None;
    }
    let keymap = Keymap { xkb, ptr };
    Some(table(&keymap, names.group))
}

type XOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type XCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
type XInternAtom = unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong;
type XDefaultRootWindow = unsafe extern "C" fn(*mut c_void) -> c_ulong;
#[allow(clippy::type_complexity)]
type XGetWindowProperty = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_ulong,
    c_long,
    c_long,
    c_int,
    c_ulong,
    *mut c_ulong,
    *mut c_int,
    *mut c_ulong,
    *mut c_ulong,
    *mut *mut c_uchar,
) -> c_int;
type XFree = unsafe extern "C" fn(*mut c_void) -> c_int;
type XkbGetState = unsafe extern "C" fn(*mut c_void, c_uint, *mut XkbStateRec) -> c_int;

/// `XkbStateRec`; only `group` (the effective group, first byte) is read.
#[repr(C)]
#[derive(Default)]
struct XkbStateRec {
    group: c_uchar,
    locked_group: c_uchar,
    base_group: u16,
    latched_group: u16,
    mods: c_uchar,
    base_mods: c_uchar,
    latched_mods: c_uchar,
    locked_mods: c_uchar,
    compat_state: c_uchar,
    grab_mods: c_uchar,
    compat_grab_mods: c_uchar,
    lookup_mods: c_uchar,
    compat_lookup_mods: c_uchar,
    ptr_buttons: u16,
}

/// `XA_STRING`.
const XA_STRING: c_ulong = 31;
/// `XkbUseCoreKbd`.
const XKB_USE_CORE_KBD: c_uint = 0x0100;

/// The Xlib entry points the reader calls.
struct X11 {
    open_display: XOpenDisplay,
    close_display: XCloseDisplay,
    intern_atom: XInternAtom,
    default_root_window: XDefaultRootWindow,
    get_window_property: XGetWindowProperty,
    free: XFree,
    get_state: XkbGetState,
}

/// libX11, loaded on first use; `None` when it is not installed.
fn x11() -> Option<&'static X11> {
    static X11_LIB: OnceLock<Option<X11>> = OnceLock::new();
    X11_LIB
        .get_or_init(|| {
            let lib = open_library(&[c"libX11.so.6", c"libX11.so"])?;
            // SAFETY: each type alias above is the Xlib.h / XKBlib.h prototype for that symbol,
            // and the library handle is never closed.
            unsafe {
                Some(X11 {
                    open_display: symbol(lib, c"XOpenDisplay")?,
                    close_display: symbol(lib, c"XCloseDisplay")?,
                    intern_atom: symbol(lib, c"XInternAtom")?,
                    default_root_window: symbol(lib, c"XDefaultRootWindow")?,
                    get_window_property: symbol(lib, c"XGetWindowProperty")?,
                    free: symbol(lib, c"XFree")?,
                    get_state: symbol(lib, c"XkbGetState")?,
                })
            }
        })
        .as_ref()
}

/// The X server's layout names (`_XKB_RULES_NAMES`) and active group, or `None` without an X
/// display (Wayland without Xwayland, a headless session) or the property.
fn x11_rmlvo() -> Option<Rmlvo> {
    std::env::var_os("DISPLAY").filter(|display| !display.is_empty())?;
    let x = x11()?;
    // SAFETY: NULL opens the display named by `DISPLAY`; NULL on failure is handled.
    let display = unsafe { (x.open_display)(std::ptr::null()) };
    if display.is_null() {
        return None;
    }
    let result = read_rules_names(x, display);
    // SAFETY: `display` came from XOpenDisplay and is closed once, here.
    unsafe { (x.close_display)(display) };
    result
}

fn read_rules_names(x: &X11, display: *mut c_void) -> Option<Rmlvo> {
    // SAFETY: `display` is open; only_if_exists = True returns None (0) when the atom is unknown.
    let atom = unsafe { (x.intern_atom)(display, c"_XKB_RULES_NAMES".as_ptr(), 1) };
    if atom == 0 {
        return None;
    }
    // SAFETY: `display` is open.
    let root = unsafe { (x.default_root_window)(display) };
    let mut actual_type: c_ulong = 0;
    let mut actual_format: c_int = 0;
    let mut items: c_ulong = 0;
    let mut bytes_after: c_ulong = 0;
    let mut data: *mut c_uchar = std::ptr::null_mut();
    // SAFETY: `display` is open, every out-pointer is valid; reads at most 1024 32-bit units of
    // a STRING property without deleting it.
    let status = unsafe {
        (x.get_window_property)(
            display,
            root,
            atom,
            0,
            1024,
            0,
            XA_STRING,
            &mut actual_type,
            &mut actual_format,
            &mut items,
            &mut bytes_after,
            &mut data,
        )
    };
    if data.is_null() {
        return None;
    }
    let bytes = (status == 0 && actual_type == XA_STRING && actual_format == 8)
        .then(|| usize::try_from(items).ok())
        .flatten()
        // SAFETY: an 8-bit format property holds `items` bytes at `data`.
        .map(|len| unsafe { std::slice::from_raw_parts(data, len) }.to_vec());
    // SAFETY: `data` was allocated by Xlib for this property and is freed once, here.
    unsafe { (x.free)(data.cast()) };
    let mut names = parse_rules_names(&bytes?)?;
    let mut state = XkbStateRec::default();
    // SAFETY: `display` is open and `state` is a writable XkbStateRec.
    if unsafe { (x.get_state)(display, XKB_USE_CORE_KBD, &mut state) } == 0 {
        names.group = u32::from(state.group);
    }
    Some(names)
}

/// Splits `_XKB_RULES_NAMES` (NUL-separated rules, model, layout, variant, options).
fn parse_rules_names(bytes: &[u8]) -> Option<Rmlvo> {
    let mut parts = bytes
        .split(|&byte| byte == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned());
    let names = Rmlvo {
        rules: parts.next().unwrap_or_default(),
        model: parts.next().unwrap_or_default(),
        layout: parts.next().unwrap_or_default(),
        variant: parts.next().unwrap_or_default(),
        options: parts.next().unwrap_or_default(),
        group: 0,
    };
    (!names.layout.is_empty()).then_some(names)
}

/// `XkbLayout`/`XkbModel`/`XkbVariant`/`XkbOptions` from an xorg.conf `InputClass` section
/// (the file `localectl set-x11-keymap` writes).
fn parse_xorg_keyboard_conf(text: &str) -> Option<Rmlvo> {
    let mut names = Rmlvo::default();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("Option") else {
            continue;
        };
        let mut quoted = rest.split('"').skip(1).step_by(2);
        let (Some(key), Some(value)) = (quoted.next(), quoted.next()) else {
            continue;
        };
        let slot = match key {
            "XkbLayout" => &mut names.layout,
            "XkbModel" => &mut names.model,
            "XkbVariant" => &mut names.variant,
            "XkbOptions" => &mut names.options,
            _ => continue,
        };
        value.clone_into(slot);
    }
    (!names.layout.is_empty()).then_some(names)
}

/// The layout names from the session environment or the system XKB configuration.
fn configured_rmlvo() -> Option<Rmlvo> {
    let env = |key: &str| std::env::var(key).ok().filter(|value| !value.is_empty());
    if let Some(layout) = env("XKB_DEFAULT_LAYOUT") {
        return Some(Rmlvo {
            rules: env("XKB_DEFAULT_RULES").unwrap_or_default(),
            model: env("XKB_DEFAULT_MODEL").unwrap_or_default(),
            layout,
            variant: env("XKB_DEFAULT_VARIANT").unwrap_or_default(),
            options: env("XKB_DEFAULT_OPTIONS").unwrap_or_default(),
            group: 0,
        });
    }
    let text = std::fs::read_to_string("/etc/X11/xorg.conf.d/00-keyboard.conf").ok()?;
    parse_xorg_keyboard_conf(&text)
}

/// The active layout's table: the X server's layout first, else the configured one.
pub(crate) fn read_keymap() -> Option<OsKeymap> {
    let names = x11_rmlvo().or_else(configured_rmlvo)?;
    keymap_from_names(&names)
}

/// The active layout's name from libxkbcommon's registry (`"French"`).
pub(crate) fn keymap_name() -> Option<String> {
    read_keymap()?.name().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_names_split_on_nul() {
        let names = parse_rules_names(b"evdev\0pc105\0fr,us\0\0grp:alt_shift_toggle\0").expect("layout");
        assert_eq!(names.rules, "evdev");
        assert_eq!(names.model, "pc105");
        assert_eq!(names.layout, "fr,us");
        assert_eq!(names.variant, "");
        assert_eq!(names.options, "grp:alt_shift_toggle");
        assert_eq!(parse_rules_names(b"evdev\0pc105\0\0\0\0"), None);
    }

    #[test]
    fn xorg_conf_options_are_read() {
        let conf = "Section \"InputClass\"\n  Identifier \"system-keyboard\"\n  MatchIsKeyboard \"on\"\n  \
                    Option \"XkbLayout\" \"de\"\n  Option \"XkbVariant\" \"nodeadkeys\"\nEndSection\n";
        let names = parse_xorg_keyboard_conf(conf).expect("layout");
        assert_eq!(names.layout, "de");
        assert_eq!(names.variant, "nodeadkeys");
        assert_eq!(
            parse_xorg_keyboard_conf("Section \"InputClass\"\nEndSection\n"),
            None
        );
    }
}
