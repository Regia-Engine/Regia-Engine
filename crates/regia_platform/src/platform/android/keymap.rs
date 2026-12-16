// SPDX-License-Identifier: MPL-2.0
//! The Android keymap reader (ADR-14602): the first connected physical alphabetic keyboard's
//! `KeyCharacterMap` (`InputDevice.getKeyCharacterMap()`), else the virtual keyboard's
//! (`KeyCharacterMap.load(VIRTUAL_KEYBOARD)`), gives each table key's unmodified character
//! (`get(keyCode, 0)`). A dead key carries the `COMBINING_ACCENT` bit; its combining mark is
//! shown as the matching spacing accent. API: the public `android.view.KeyCharacterMap` and
//! `android.view.InputDevice` references.

use jni::errors::Error as JniError;
use jni::objects::{JIntArray, JObject};
use jni::{Env, JValue, jni_sig, jni_str};

use super::{int_method, sdk_int, system_service, to_string, with_activity};
use crate::keymap::{KEY_ROWS, KeymapEntry, OsKeymap, dead_key, logical_from_text, spacing_accent};
use crate::services::ServiceError;

/// `InputDevice.KEYBOARD_TYPE_ALPHABETIC`.
const KEYBOARD_TYPE_ALPHABETIC: i32 = 2;
/// `KeyCharacterMap.VIRTUAL_KEYBOARD`.
const VIRTUAL_KEYBOARD: i32 = -1;
/// `KeyCharacterMap.COMBINING_ACCENT`.
const COMBINING_ACCENT: u32 = 0x8000_0000;
/// `KeyCharacterMap.COMBINING_ACCENT_MASK`.
const COMBINING_ACCENT_MASK: u32 = 0x7FFF_FFFF;
/// The API level of `InputDevice.getKeyboardLayoutType()`.
const LAYOUT_TYPE_SDK: i32 = 34;

/// The first physical alphabetic keyboard, or `None` when only the virtual keyboard exists.
fn physical_keyboard<'l>(env: &mut Env<'l>, activity: &JObject<'_>) -> Result<Option<JObject<'l>>, JniError> {
    let manager = system_service(env, activity, "input")?;
    if manager.is_null() {
        return Ok(None);
    }
    let ids = env
        .call_method(&manager, jni_str!("getInputDeviceIds"), jni_sig!("()[I"), &[])?
        .l()?;
    if ids.is_null() {
        return Ok(None);
    }
    let ids = env.cast_local::<JIntArray>(ids)?;
    let len = ids.len(env)?;
    let mut buf = vec![0i32; len];
    if !buf.is_empty() {
        ids.get_region(env, 0, &mut buf)?;
    }
    for id in buf {
        let device = env
            .call_method(
                &manager,
                jni_str!("getInputDevice"),
                jni_sig!("(I)Landroid/view/InputDevice;"),
                &[JValue::Int(id)],
            )?
            .l()?;
        if device.is_null() {
            continue;
        }
        let is_virtual = env
            .call_method(&device, jni_str!("isVirtual"), jni_sig!("()Z"), &[])?
            .z()?;
        if !is_virtual && int_method(env, &device, jni_str!("getKeyboardType"))? == KEYBOARD_TYPE_ALPHABETIC {
            return Ok(Some(device));
        }
    }
    Ok(None)
}

/// The key character map of `device`, or of the virtual keyboard without one.
fn character_map<'l>(env: &mut Env<'l>, device: Option<&JObject<'_>>) -> Result<JObject<'l>, JniError> {
    if let Some(device) = device {
        let map = env
            .call_method(
                device,
                jni_str!("getKeyCharacterMap"),
                jni_sig!("()Landroid/view/KeyCharacterMap;"),
                &[],
            )?
            .l()?;
        if !map.is_null() {
            return Ok(map);
        }
    }
    env.call_static_method(
        jni_str!("android/view/KeyCharacterMap"),
        jni_str!("load"),
        jni_sig!("(I)Landroid/view/KeyCharacterMap;"),
        &[JValue::Int(VIRTUAL_KEYBOARD)],
    )?
    .l()
}

/// The logical key for one `KeyCharacterMap.get(keyCode, 0)` result.
fn logical_from_code_point(value: i32) -> Option<String> {
    let value = value as u32;
    if value & COMBINING_ACCENT != 0 {
        return char::from_u32(value & COMBINING_ACCENT_MASK).map(|mark| dead_key(spacing_accent(mark)));
    }
    if value == 0 {
        return None;
    }
    logical_from_text(&char::from_u32(value)?.to_string())
}

/// The physical keyboard's layout type (`"azerty"`, API 34+), when Android knows it.
fn layout_type(env: &mut Env<'_>, device: Option<&JObject<'_>>) -> Result<Option<String>, JniError> {
    let Some(device) = device else {
        return Ok(None);
    };
    if sdk_int(env)? < LAYOUT_TYPE_SDK {
        return Ok(None);
    }
    let value = env
        .call_method(
            device,
            jni_str!("getKeyboardLayoutType"),
            jni_sig!("()Ljava/lang/String;"),
            &[],
        )?
        .l()?;
    let name = to_string(env, value)?;
    Ok(Some(name).filter(|name| !name.is_empty() && name != "undefined"))
}

fn read(env: &mut Env<'_>, activity: &JObject<'_>) -> Result<OsKeymap, JniError> {
    let device = physical_keyboard(env, activity)?;
    let map = character_map(env, device.as_ref())?;
    let mut entries = Vec::new();
    if !map.is_null() {
        for row in KEY_ROWS.iter().filter(|row| row.android >= 0) {
            let value = env
                .call_method(
                    &map,
                    jni_str!("get"),
                    jni_sig!("(II)I"),
                    &[JValue::Int(row.android), JValue::Int(0)],
                )?
                .i()?;
            if let Some(logical) = logical_from_code_point(value).or_else(|| row.named.map(str::to_owned)) {
                entries.push(KeymapEntry::new(row.code, logical));
            }
        }
    }
    let name = layout_type(env, device.as_ref())?;
    Ok(OsKeymap::new(name, entries))
}

fn log_failure(err: &ServiceError) {
    tracing::debug!(error = %err, "Android keymap query failed; keeping the preset");
}

/// Runs `query`, clearing a pending Java exception when it fails so the thread's next JNI call
/// is valid.
fn clearing<T>(
    env: &mut Env<'_>,
    activity: &JObject<'_>,
    query: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> Result<T, JniError>,
) -> Result<T, JniError> {
    let result = query(env, activity);
    if result.is_err() {
        env.exception_clear();
    }
    result
}

/// The active keyboard's table, or `None` when the JNI query fails.
pub(crate) fn read_keymap() -> Option<OsKeymap> {
    with_activity("read_keymap", |env, activity| clearing(env, activity, read))
        .inspect_err(log_failure)
        .ok()
}

/// The physical keyboard's layout type, or `None` without one (or before API 34).
pub(crate) fn keymap_name() -> Option<String> {
    with_activity("keymap_name", |env, activity| {
        clearing(env, activity, |env, activity| {
            let device = physical_keyboard(env, activity)?;
            layout_type(env, device.as_ref())
        })
    })
    .inspect_err(log_failure)
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_keys_show_spacing_accents() {
        assert_eq!(
            logical_from_code_point((COMBINING_ACCENT | 0x302) as i32).as_deref(),
            Some("Dead(Some('^'))")
        );
        assert_eq!(logical_from_code_point('a' as i32).as_deref(), Some("a"));
        assert_eq!(logical_from_code_point(0), None);
        assert_eq!(logical_from_code_point('\n' as i32).as_deref(), Some("Enter"));
    }
}
