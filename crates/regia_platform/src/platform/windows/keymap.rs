// SPDX-License-Identifier: MPL-2.0
//! The Windows keymap reader (ADR-14602): each table key's scan code goes through the calling
//! thread's keyboard layout (`GetKeyboardLayout(0)`) to a virtual key (`MapVirtualKeyExW`,
//! `MAPVK_VSC_TO_VK_EX`), then to the text it types with an empty key state (`ToUnicodeEx`), so
//! no modifier is applied. Named virtual keys (Backspace, Caps Lock, the modifiers) map by
//! code. API: the public Win32 documentation of these functions on learn.microsoft.com.

use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, GetKeyboardLayoutNameW, MAPVK_VSC_TO_VK_EX, MapVirtualKeyExW, ToUnicodeEx,
};

use crate::keymap::{KEY_ROWS, KeymapEntry, OsKeymap, dead_key, logical_from_text};

/// `ToUnicodeEx` flag: do not change the keyboard state (Windows 10 1607 and later), so a dead
/// key read here does not combine with the user's next key press.
const TO_UNICODE_KEEP_STATE: u32 = 0x4;

/// The named key a virtual key code stands for, for keys that type no text (the `VK_*`
/// constants of `WinUser.h`).
fn vk_named(vk: u32) -> Option<&'static str> {
    Some(match vk {
        0x08 => "Backspace",
        0x09 => "Tab",
        0x0D => "Enter",
        0x1B => "Escape",
        0x20 => "Space",
        0x14 => "CapsLock",
        0x10 | 0xA0 | 0xA1 => "Shift",
        0x11 | 0xA2 | 0xA3 => "Control",
        0x12 | 0xA4 | 0xA5 => "Alt",
        0x5B | 0x5C => "Super",
        0x2E => "Delete",
        0x90 => "NumLock",
        0x91 => "ScrollLock",
        _ => return None,
    })
}

/// The active layout's table for the calling thread (the window thread).
pub(crate) fn read_keymap() -> Option<OsKeymap> {
    // SAFETY: GetKeyboardLayout(0) reads the calling thread's active input locale.
    let hkl = unsafe { GetKeyboardLayout(0) };
    if hkl.is_null() {
        return None;
    }
    let key_state = [0u8; 256];
    let mut entries = Vec::new();
    for row in KEY_ROWS {
        let scancode = u32::from(row.scancode);
        // SAFETY: plain value translation through a layout handle the OS just returned.
        let vk = unsafe { MapVirtualKeyExW(scancode, MAPVK_VSC_TO_VK_EX, hkl) };
        if vk == 0 {
            continue;
        }
        if let Some(name) = vk_named(vk) {
            entries.push(KeymapEntry::new(row.code, name));
            continue;
        }
        let mut buf = [0u16; 8];
        // SAFETY: `key_state` is the 256-byte array the API reads and `buf` is writable for the
        // length passed; the flag keeps the thread's dead-key state unchanged.
        let written = unsafe {
            ToUnicodeEx(
                vk,
                scancode,
                key_state.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as i32,
                TO_UNICODE_KEEP_STATE,
                hkl,
            )
        };
        let logical = if written < 0 {
            char::decode_utf16([buf[0]])
                .next()
                .and_then(Result::ok)
                .map(dead_key)
        } else {
            let len = usize::try_from(written).unwrap_or(0).min(buf.len());
            logical_from_text(&String::from_utf16_lossy(&buf[..len]))
        };
        if let Some(logical) = logical {
            entries.push(KeymapEntry::new(row.code, logical));
        }
    }
    Some(OsKeymap::new(keymap_name(), entries))
}

/// The active layout's display name: the `Layout Text` registry value of its keyboard layout
/// identifier (`GetKeyboardLayoutNameW`).
pub(crate) fn keymap_name() -> Option<String> {
    // KL_NAMELENGTH: eight hex digits and the terminator.
    let mut klid = [0u16; 9];
    // SAFETY: `klid` holds KL_NAMELENGTH UTF-16 units, the size the API writes.
    if unsafe { GetKeyboardLayoutNameW(klid.as_mut_ptr()) } == 0 {
        return None;
    }
    let klid_len = klid.iter().position(|&unit| unit == 0).unwrap_or(klid.len());
    let klid = String::from_utf16_lossy(&klid[..klid_len]);
    let subkey = wide(&format!(
        "SYSTEM\\CurrentControlSet\\Control\\Keyboard Layouts\\{klid}"
    ));
    let value = wide("Layout Text");
    let mut buf = [0u16; 128];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: both names are NUL-terminated; `buf` is writable for `bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return Some(klid);
    }
    let len = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len])).filter(|name| !name.is_empty())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
