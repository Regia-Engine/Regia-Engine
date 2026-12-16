// SPDX-License-Identifier: MPL-2.0
//! The macOS keymap reader (ADR-14602): the current keyboard layout input source
//! (`TISCopyCurrentKeyboardLayoutInputSource`) gives its `uchr` layout data, and
//! `UCKeyTranslate` turns each table key's virtual key code into the text it types with no
//! modifier. A dead key types nothing and leaves a dead-key state; a second call with
//! `kUCKeyTranslateNoDeadKeysMask` gives its accent. API: Apple's public Text Input Source
//! Services and Unicode Utilities references, and `Events.h` for the `kVK_*` codes.
//!
//! Text Input Source Services must run on the main thread; off it the reader returns `None`.

use std::ffi::c_void;

use crate::keymap::{KEY_ROWS, KeymapEntry, OsKeymap, dead_key, logical_from_text};

#[repr(C)]
struct CfRange {
    location: isize,
    length: isize,
}

// SAFETY: the prototypes and constants follow Apple's public Text Input Source Services
// (`TextInputSources.h`) and Unicode Utilities (`UnicodeUtilities.h`) headers; the two statics
// are `CFStringRef` constants exported by the framework and only read.
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn TISCopyCurrentKeyboardLayoutInputSource() -> *const c_void;
    fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
    static kTISPropertyLocalizedName: *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> i32;
}

// SAFETY: the prototypes follow Apple's public CoreFoundation headers (`CFBase.h`, `CFData.h`,
// `CFString.h`).
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFStringGetLength(string: *const c_void) -> isize;
    fn CFStringGetCharacters(string: *const c_void, range: CfRange, buffer: *mut u16);
}

/// `kUCKeyActionDown`.
const KEY_ACTION_DOWN: u16 = 0;
/// `kUCKeyTranslateNoDeadKeysMask`.
const NO_DEAD_KEYS: u32 = 1;

/// The current keyboard layout input source, released on drop.
struct InputSource(*const c_void);

impl InputSource {
    fn current() -> Option<Self> {
        // SAFETY: `pthread_main_np` takes no arguments and only reads thread state.
        if unsafe { libc::pthread_main_np() } == 0 {
            return None;
        }
        // SAFETY: called on the main thread (checked above); returns an owned reference or NULL.
        let source = unsafe { TISCopyCurrentKeyboardLayoutInputSource() };
        (!source.is_null()).then_some(Self(source))
    }

    /// The source's property `key` (Get rule: owned by the source).
    fn property(&self, key: *const c_void) -> Option<*const c_void> {
        // SAFETY: `self.0` is a live input source and `key` a framework property-name constant.
        let value = unsafe { TISGetInputSourceProperty(self.0, key) };
        (!value.is_null()).then_some(value)
    }

    fn name(&self) -> Option<String> {
        // SAFETY: reading an exported framework constant.
        let string = self.property(unsafe { kTISPropertyLocalizedName })?;
        // SAFETY: the localized name is a CFString owned by the live source.
        let len = unsafe { CFStringGetLength(string) };
        let mut buf = vec![0u16; usize::try_from(len).ok()?];
        // SAFETY: `buf` holds `len` UTF-16 units, the whole range requested.
        unsafe {
            CFStringGetCharacters(
                string,
                CfRange {
                    location: 0,
                    length: len,
                },
                buf.as_mut_ptr(),
            )
        };
        Some(String::from_utf16_lossy(&buf)).filter(|name| !name.is_empty())
    }
}

impl Drop for InputSource {
    fn drop(&mut self) {
        // SAFETY: the source came from a Copy-rule call and is released once, here.
        unsafe { CFRelease(self.0) }
    }
}

/// Translates one virtual key with no modifier: its text, or for a dead key its accent.
fn translate(layout: *const c_void, keyboard_type: u32, key: u16) -> Option<String> {
    let mut dead_state = 0u32;
    let mut buf = [0u16; 8];
    let mut len = 0usize;
    // SAFETY: `layout` is the live source's `uchr` data; every out-pointer is valid and `buf` is
    // writable for the length passed.
    let status = unsafe {
        UCKeyTranslate(
            layout,
            key,
            KEY_ACTION_DOWN,
            0,
            keyboard_type,
            0,
            &mut dead_state,
            buf.len(),
            &mut len,
            buf.as_mut_ptr(),
        )
    };
    if status != 0 {
        return None;
    }
    if len == 0 && dead_state != 0 {
        let mut ignored_state = 0u32;
        // SAFETY: as above; the dead-key state is a fresh local, so the result is the accent alone.
        let status = unsafe {
            UCKeyTranslate(
                layout,
                key,
                KEY_ACTION_DOWN,
                0,
                keyboard_type,
                NO_DEAD_KEYS,
                &mut ignored_state,
                buf.len(),
                &mut len,
                buf.as_mut_ptr(),
            )
        };
        if status != 0 || len == 0 {
            return None;
        }
        let accent = char::decode_utf16(buf[..len.min(buf.len())].iter().copied())
            .next()?
            .ok()?;
        return Some(dead_key(accent));
    }
    logical_from_text(&String::from_utf16_lossy(&buf[..len.min(buf.len())]))
}

/// The active layout's table, or `None` off the main thread or for a source without `uchr` data.
pub(crate) fn read_keymap() -> Option<OsKeymap> {
    let source = InputSource::current()?;
    // SAFETY: reading an exported framework constant.
    let data = source.property(unsafe { kTISPropertyUnicodeKeyLayoutData })?;
    // SAFETY: the layout data is a CFData owned by the live source.
    let layout = unsafe { CFDataGetBytePtr(data) }.cast::<c_void>();
    if layout.is_null() {
        return None;
    }
    // SAFETY: `LMGetKbdType` takes no arguments and reads the current keyboard type.
    let keyboard_type = u32::from(unsafe { LMGetKbdType() });
    let entries = KEY_ROWS
        .iter()
        .filter_map(|row| {
            let logical =
                translate(layout, keyboard_type, row.mac).or_else(|| row.named.map(str::to_owned))?;
            Some(KeymapEntry::new(row.code, logical))
        })
        .collect();
    Some(OsKeymap::new(source.name(), entries))
}

/// The active input source's localized name (`"French"`), or `None` off the main thread.
pub(crate) fn keymap_name() -> Option<String> {
    InputSource::current()?.name()
}
