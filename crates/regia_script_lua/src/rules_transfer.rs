// SPDX-License-Identifier: MPL-2.0
//! Host-to-client rules serialization and plain-data application for Lua-hosted games (ADR-17231).
//!
//! Lua-hosted games produce canonical plain-data rules bytes on the host through
//! `on_serialize_rules()` (or [`crate::LuaMods::set_rules`]) and apply verified bytes on clients
//! through `on_apply_rules(rules, apply_tick)`. Encoded bytes carry plain data only — no Lua
//! bytecode, functions, userdata, metatables, non-finite numbers, or process-local entity handles.
//! Both [`lua_rules_hash`] (FNV-1a 64) and [`lua_rules_digest`] (BLAKE3-256) match `regia_net`'s
//! rules-transfer hashes directly without adding a crate dependency on `regia_net` or ECS.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{LuaErrorCode, ModError};
use crate::value::ScriptValue;

/// Default maximum byte length of a serialized Lua rules payload (1 MiB).
pub const DEFAULT_LUA_RULES_MAX_BYTES: usize = 1024 * 1024;

/// Maximum nesting depth allowed in a serialized Lua rules value.
pub const MAX_LUA_RULES_DEPTH: usize = 32;

const MAGIC: [u8; 4] = *b"RGLR";
const FORMAT_VERSION: u8 = 1;

const TAG_NIL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_NUMBER: u8 = 2;
const TAG_STRING: u8 = 3;
const TAG_VEC3: u8 = 4;
const TAG_LIST: u8 = 5;
const TAG_MAP: u8 = 6;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a 64-bit hash over canonical rules bytes (matches `regia_rules::canon::fnv1a64` and
/// `regia_net::rules_bytes_hash`).
#[must_use]
pub fn lua_rules_hash(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// 256-bit BLAKE3 digest over canonical rules bytes (matches `regia_net::rules_payload_digest`).
#[must_use]
pub fn lua_rules_digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// Canonical plain-data rules payload produced by a Lua host for network transfer (ADR-17231).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LuaRulesPayload {
    /// Canonical plain-data bytes (deterministic across platforms).
    pub bytes: Vec<u8>,
    /// 64-bit FNV-1a rules hash over `bytes`.
    pub hash: u64,
    /// 256-bit BLAKE3 integrity digest over `bytes`.
    pub digest: [u8; 32],
}

impl LuaRulesPayload {
    /// Encodes `value` as canonical plain-data rules bytes within `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns `lua_bad_value` when `value` contains non-finite numbers, entity handles, or
    /// exceeds [`MAX_LUA_RULES_DEPTH`], or `lua_too_large` when the encoded payload exceeds
    /// `max_bytes`.
    pub fn from_value(value: &ScriptValue, max_bytes: usize) -> Result<Self, ModError> {
        let bytes = encode_lua_rules(value, max_bytes)?;
        let hash = lua_rules_hash(&bytes);
        let digest = lua_rules_digest(&bytes);
        Ok(Self { bytes, hash, digest })
    }

    /// Decodes `self.bytes` back to a plain-data [`ScriptValue`], verifying its size cap and hash.
    ///
    /// # Errors
    ///
    /// Returns `lua_too_large` or `lua_bad_value` if validation or decoding fails.
    pub fn decode_value(&self, max_bytes: usize) -> Result<ScriptValue, ModError> {
        decode_lua_rules_checked(&self.bytes, self.hash, max_bytes)
    }
}

/// Outcome of applying transferred rules bytes on a Lua client (ADR-17231).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LuaRulesApplyResult {
    /// All active mods accepted the rules and the client recomputed `local_hash`.
    Applied {
        /// Recomputed 64-bit local rules hash.
        local_hash: u64,
    },
    /// Verification failed or a mod refused the rules; the client keeps its previous rules.
    Refused {
        /// Unchanged local 64-bit rules hash.
        local_hash: u64,
        /// Stable lowercase reason code explaining the refusal or rejection.
        reason: String,
    },
}

/// Encodes a plain-data [`ScriptValue`] into deterministic canonical bytes bounded by `max_bytes`.
///
/// # Errors
///
/// Returns `lua_bad_value` for non-finite numbers, entity handles, or depth over
/// [`MAX_LUA_RULES_DEPTH`], and `lua_too_large` when encoded bytes exceed `max_bytes`.
pub fn encode_lua_rules(value: &ScriptValue, max_bytes: usize) -> Result<Vec<u8>, ModError> {
    let mut out = Vec::new();
    push_bytes(&mut out, &MAGIC, max_bytes)?;
    push_bytes(&mut out, &[FORMAT_VERSION], max_bytes)?;
    encode_value(value, 0, max_bytes, &mut out)?;
    Ok(out)
}

/// Decodes canonical plain-data rules bytes bounded by `max_bytes`.
///
/// # Errors
///
/// Returns `lua_too_large` if `bytes.len() > max_bytes`, or `lua_bad_value` for corrupt,
/// truncated, trailing, non-UTF-8, non-finite, or over-depth inputs.
pub fn decode_lua_rules(bytes: &[u8], max_bytes: usize) -> Result<ScriptValue, ModError> {
    if bytes.len() > max_bytes {
        return Err(ModError::new(
            LuaErrorCode::TooLarge,
            format!(
                "rules payload of {} bytes exceeds {max_bytes}-byte cap",
                bytes.len()
            ),
        ));
    }
    let mut reader = Reader { bytes, pos: 0 };
    let magic = reader.take(4)?;
    if magic != MAGIC {
        return Err(ModError::new(
            LuaErrorCode::BadValue,
            "invalid Lua rules payload magic",
        ));
    }
    let version = reader.u8()?;
    if version != FORMAT_VERSION {
        return Err(ModError::new(
            LuaErrorCode::BadValue,
            format!("unsupported Lua rules payload version {version}"),
        ));
    }
    let value = decode_value(&mut reader, 0)?;
    if reader.remaining() != 0 {
        return Err(ModError::new(
            LuaErrorCode::BadValue,
            format!("{} trailing bytes in Lua rules payload", reader.remaining()),
        ));
    }
    Ok(value)
}

/// Verifies size cap and 64-bit hash before decoding canonical plain-data rules bytes.
///
/// # Errors
///
/// Returns `lua_too_large` past `max_bytes` or `lua_bad_value` on hash mismatch or corrupt bytes.
pub fn decode_lua_rules_checked(
    bytes: &[u8],
    expected_hash: u64,
    max_bytes: usize,
) -> Result<ScriptValue, ModError> {
    if bytes.len() > max_bytes {
        return Err(ModError::new(
            LuaErrorCode::TooLarge,
            format!(
                "rules payload of {} bytes exceeds {max_bytes}-byte cap",
                bytes.len()
            ),
        ));
    }
    let actual_hash = lua_rules_hash(bytes);
    if actual_hash != expected_hash {
        return Err(ModError::new(
            LuaErrorCode::BadValue,
            format!("Lua rules hash mismatch: expected {expected_hash:#018x}, got {actual_hash:#018x}"),
        ));
    }
    decode_lua_rules(bytes, max_bytes)
}

fn push_bytes(out: &mut Vec<u8>, slice: &[u8], max_bytes: usize) -> Result<(), ModError> {
    if out.len().saturating_add(slice.len()) > max_bytes {
        return Err(ModError::new(
            LuaErrorCode::TooLarge,
            format!("encoded Lua rules payload exceeds {max_bytes}-byte cap"),
        ));
    }
    out.extend_from_slice(slice);
    Ok(())
}

fn canonical_f64_bits(n: f64) -> Result<u64, ModError> {
    if !n.is_finite() {
        return Err(ModError::new(
            LuaErrorCode::BadValue,
            "Lua rules cannot contain NaN or infinity",
        ));
    }
    let normalized = if n == 0.0 { 0.0 } else { n };
    Ok(normalized.to_bits())
}

fn canonical_f32_bits(n: f32) -> Result<u32, ModError> {
    if !n.is_finite() {
        return Err(ModError::new(
            LuaErrorCode::BadValue,
            "Lua rules vec3 cannot contain NaN or infinity",
        ));
    }
    let normalized = if n == 0.0 { 0.0 } else { n };
    Ok(normalized.to_bits())
}

fn encode_value(
    value: &ScriptValue,
    depth: usize,
    max_bytes: usize,
    out: &mut Vec<u8>,
) -> Result<(), ModError> {
    if depth > MAX_LUA_RULES_DEPTH {
        return Err(ModError::new(
            LuaErrorCode::BadValue,
            format!("Lua rules nesting exceeds {MAX_LUA_RULES_DEPTH} levels"),
        ));
    }
    match value {
        ScriptValue::Nil => push_bytes(out, &[TAG_NIL], max_bytes),
        ScriptValue::Bool(b) => push_bytes(out, &[TAG_BOOL, u8::from(*b)], max_bytes),
        ScriptValue::Number(n) => {
            let bits = canonical_f64_bits(*n)?;
            push_bytes(out, &[TAG_NUMBER], max_bytes)?;
            push_bytes(out, &bits.to_le_bytes(), max_bytes)
        }
        ScriptValue::String(s) => {
            let len = u32::try_from(s.len())
                .map_err(|_| ModError::new(LuaErrorCode::TooLarge, "Lua rules string length overflow"))?;
            push_bytes(out, &[TAG_STRING], max_bytes)?;
            push_bytes(out, &len.to_le_bytes(), max_bytes)?;
            push_bytes(out, s.as_bytes(), max_bytes)
        }
        ScriptValue::Vec3(v) => {
            let x = canonical_f32_bits(v[0])?;
            let y = canonical_f32_bits(v[1])?;
            let z = canonical_f32_bits(v[2])?;
            push_bytes(out, &[TAG_VEC3], max_bytes)?;
            push_bytes(out, &x.to_le_bytes(), max_bytes)?;
            push_bytes(out, &y.to_le_bytes(), max_bytes)?;
            push_bytes(out, &z.to_le_bytes(), max_bytes)
        }
        ScriptValue::List(items) => {
            let len = u32::try_from(items.len())
                .map_err(|_| ModError::new(LuaErrorCode::TooLarge, "Lua rules list length overflow"))?;
            push_bytes(out, &[TAG_LIST], max_bytes)?;
            push_bytes(out, &len.to_le_bytes(), max_bytes)?;
            for item in items {
                encode_value(item, depth + 1, max_bytes, out)?;
            }
            Ok(())
        }
        ScriptValue::Map(map) => {
            let len = u32::try_from(map.len())
                .map_err(|_| ModError::new(LuaErrorCode::TooLarge, "Lua rules map length overflow"))?;
            push_bytes(out, &[TAG_MAP], max_bytes)?;
            push_bytes(out, &len.to_le_bytes(), max_bytes)?;
            for (k, v) in map {
                let klen = u32::try_from(k.len()).map_err(|_| {
                    ModError::new(LuaErrorCode::TooLarge, "Lua rules map key length overflow")
                })?;
                push_bytes(out, &klen.to_le_bytes(), max_bytes)?;
                push_bytes(out, k.as_bytes(), max_bytes)?;
                encode_value(v, depth + 1, max_bytes, out)?;
            }
            Ok(())
        }
        ScriptValue::Entity(_) => Err(ModError::new(
            LuaErrorCode::BadValue,
            "Lua rules payload must contain plain data only (entity handles are not allowed)",
        )),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ModError> {
        if self.remaining() < n {
            return Err(ModError::new(
                LuaErrorCode::BadValue,
                "truncated Lua rules payload",
            ));
        }
        let slice = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, ModError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, ModError> {
        let mut buf = [0u8; 4];
        buf.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(buf))
    }

    fn u64(&mut self) -> Result<u64, ModError> {
        let mut buf = [0u8; 8];
        buf.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(buf))
    }

    fn string(&mut self) -> Result<String, ModError> {
        let len = self.u32()? as usize;
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| ModError::new(LuaErrorCode::BadValue, "invalid UTF-8 in Lua rules payload"))
    }
}

fn decode_value(reader: &mut Reader<'_>, depth: usize) -> Result<ScriptValue, ModError> {
    if depth > MAX_LUA_RULES_DEPTH {
        return Err(ModError::new(
            LuaErrorCode::BadValue,
            format!("Lua rules nesting exceeds {MAX_LUA_RULES_DEPTH} levels"),
        ));
    }
    match reader.u8()? {
        TAG_NIL => Ok(ScriptValue::Nil),
        TAG_BOOL => match reader.u8()? {
            0 => Ok(ScriptValue::Bool(false)),
            1 => Ok(ScriptValue::Bool(true)),
            _ => Err(ModError::new(
                LuaErrorCode::BadValue,
                "invalid bool byte in Lua rules payload",
            )),
        },
        TAG_NUMBER => {
            let n = f64::from_bits(reader.u64()?);
            if !n.is_finite() {
                return Err(ModError::new(
                    LuaErrorCode::BadValue,
                    "non-finite number in Lua rules payload",
                ));
            }
            Ok(ScriptValue::Number(if n == 0.0 { 0.0 } else { n }))
        }
        TAG_STRING => Ok(ScriptValue::String(reader.string()?)),
        TAG_VEC3 => {
            let x = f32::from_bits(reader.u32()?);
            let y = f32::from_bits(reader.u32()?);
            let z = f32::from_bits(reader.u32()?);
            if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                return Err(ModError::new(
                    LuaErrorCode::BadValue,
                    "non-finite vec3 in Lua rules payload",
                ));
            }
            Ok(ScriptValue::Vec3([
                if x == 0.0 { 0.0 } else { x },
                if y == 0.0 { 0.0 } else { y },
                if z == 0.0 { 0.0 } else { z },
            ]))
        }
        TAG_LIST => {
            let count = reader.u32()? as usize;
            if count > reader.remaining() {
                return Err(ModError::new(
                    LuaErrorCode::BadValue,
                    "Lua rules list count exceeds remaining bytes",
                ));
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                items.push(decode_value(reader, depth + 1)?);
            }
            Ok(ScriptValue::List(items))
        }
        TAG_MAP => {
            let count = reader.u32()? as usize;
            // Each map entry takes at least 5 bytes (4-byte key length + 1-byte value tag).
            if count > reader.remaining() / 5 {
                return Err(ModError::new(
                    LuaErrorCode::BadValue,
                    "Lua rules map count exceeds remaining bytes",
                ));
            }
            let mut map = BTreeMap::new();
            for _ in 0..count {
                let key = reader.string()?;
                let val = decode_value(reader, depth + 1)?;
                map.insert(key, val);
            }
            Ok(ScriptValue::Map(map))
        }
        other => Err(ModError::new(
            LuaErrorCode::BadValue,
            format!("unknown Lua rules value tag {other}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_round_trip_and_negative_zero_normalization() {
        let mut map = BTreeMap::new();
        map.insert("gravity".to_owned(), ScriptValue::Number(9.81));
        map.insert("zero".to_owned(), ScriptValue::Number(-0.0));
        map.insert("flag".to_owned(), ScriptValue::Bool(true));
        map.insert("mode".to_owned(), ScriptValue::String("ctf".to_owned()));
        map.insert("spawn".to_owned(), ScriptValue::Vec3([1.0, -0.0, 3.0]));
        map.insert(
            "scores".to_owned(),
            ScriptValue::List(vec![ScriptValue::Number(10.0), ScriptValue::Number(20.0)]),
        );
        let v = ScriptValue::Map(map);
        let p1 = LuaRulesPayload::from_value(&v, DEFAULT_LUA_RULES_MAX_BYTES).expect("encode");
        let decoded = p1.decode_value(DEFAULT_LUA_RULES_MAX_BYTES).expect("decode");
        let p2 = LuaRulesPayload::from_value(&decoded, DEFAULT_LUA_RULES_MAX_BYTES).expect("reencode");
        assert_eq!(p1.bytes, p2.bytes);
        assert_eq!(p1.hash, p2.hash);
        assert_eq!(p1.digest, p2.digest);
    }

    #[test]
    fn non_plain_and_oversize_values_are_rejected() {
        assert!(LuaRulesPayload::from_value(&ScriptValue::Entity(42), 1024).is_err());
        assert!(LuaRulesPayload::from_value(&ScriptValue::Number(f64::NAN), 1024).is_err());
        assert!(
            LuaRulesPayload::from_value(&ScriptValue::String("a".repeat(200)), 64)
                .is_err_and(|e| e.code == LuaErrorCode::TooLarge)
        );
    }
}
