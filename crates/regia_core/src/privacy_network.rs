// SPDX-License-Identifier: MPL-2.0
//! Original network-identifier redaction, derived from RFC address ranges (ADR-11296).

use std::net::{IpAddr, Ipv4Addr};

fn private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_private()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || (a == 100 && (64..=127).contains(&b))
}

fn private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => private_v4(ip),
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.segments()[0] & 0xffc0 == 0xfec0
                || (ip.is_multicast() && ip.octets()[1] & 0x0f != 0x0e)
                || ip.to_ipv4().is_some_and(private_v4)
        }
    }
}

fn token_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | ':' | '-' | '_' | '%') || (!c.is_ascii() && !c.is_whitespace())
}

/// Replaces private/LAN IP literals, `.local`, `.lan`, `.home`, `.internal`, `localhost`
/// and exact supplied hostnames with `[network]`. Keeps ports and surrounding punctuation.
///
/// Includes loopback, link-local, RFC 1918, shared IPv4 (100.64/10), local multicast,
/// broadcast, site-local/unique-local IPv6,
/// and IPv4-mapped private IPv6. A scoped IPv6 literal loses its zone identifier too.
/// Explicit `host`, `hostname`, `computername`, `machine_name`, `machine` and `local_host` fields
/// are redacted even for otherwise unknown names. Hostnames compare without ASCII case.
/// No DNS is queried. Public addresses and arbitrary
/// single-label words remain unchanged; provide known single-label hostnames explicitly.
#[must_use]
pub fn redact_network(text: &str, hostnames: &[&str]) -> String {
    let known = redact_unicode_hints(text, hostnames);
    let text = known.as_ref();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if !token_char(ch) {
            continue;
        }
        let mut at = start + ch.len_utf8();
        while let Some(&(offset, next)) = chars.peek() {
            if !token_char(next) {
                break;
            }
            at = offset + next.len_utf8();
            chars.next();
        }
        let raw = &text[start..at];
        let token = raw.trim_end_matches('.');
        // A complete IP wins over label syntax. Otherwise an identifier before a colon
        // can be an arbitrary log label (gateway:10.1.2.3), not just a fixed key list.
        // A numeric right side remains a hostname's port (private-pc:7777).
        let (prefix, value) = token
            .split_once(':')
            .filter(|(key, value)| {
                !key.is_empty()
                    && key.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
                    && !value.bytes().all(|b| b.is_ascii_digit())
                    && token
                        .split_once('%')
                        .map_or(token, |(ip, _)| ip)
                        .parse::<IpAddr>()
                        .is_err()
            })
            .map_or(("", token), |(key, value)| (&token[..key.len() + 1], value));
        // A single colon followed by decimal digits is an IPv4/hostname port.
        let (host, suffix) = match value.rsplit_once(':') {
            Some((host, port))
                if !host.contains(':') && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) =>
            {
                (host, &value[host.len()..])
            }
            _ => (value, ""),
        };
        let decoded = decode_ascii_escapes(host);
        let address = decoded.split_once('%').map_or(decoded.as_ref(), |(ip, _)| ip);
        let local_ip = address.parse::<IpAddr>().is_ok_and(private_ip)
            || decoded
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|addr| private_ip(addr.ip()));
        let lower = decoded.to_ascii_lowercase();
        let field = if prefix.is_empty() {
            hostname_field_before(&text[..start])
        } else {
            hostname_field(prefix.trim_end_matches(':'))
        };
        // A structured host field can also be a number, bool or null. Replacing those
        // unquoted scalars would corrupt nested JSON telemetry. Quoted numeric names
        // remain names, and known explicit hostname hints still match below.
        let quoted = start > 0 && matches!(bytes[start - 1], b'"' | b'\'');
        let scalar = matches!(decoded.as_ref(), "true" | "false" | "null") || decoded.parse::<f64>().is_ok();
        let named_host = field
            && (quoted || !scalar)
            && !host.is_empty()
            && address.parse::<IpAddr>().is_err()
            && decoded.parse::<std::net::SocketAddr>().is_err();
        let local_name = named_host
            || lower == "localhost"
            || [".local", ".lan", ".home", ".internal"]
                .iter()
                .any(|suffix| lower.ends_with(suffix))
            || hostnames
                .iter()
                .any(|name| !name.is_empty() && decoded.eq_ignore_ascii_case(name));
        if named_host
            && let Some(end) =
                hostname_value_end(text, start, quoted.then_some(bytes[start.saturating_sub(1)]))
            && end > at
        {
            out.push_str(&text[copied..start]);
            out.push_str(prefix);
            out.push_str("[network]");
            copied = end;
            while chars.peek().is_some_and(|(offset, _)| *offset < end) {
                chars.next();
            }
            continue;
        }
        if local_ip || local_name {
            out.push_str(&text[copied..start]);
            out.push_str(prefix);
            out.push_str("[network]");
            out.push_str(suffix);
            out.push_str(&raw[token.len()..]);
            copied = at;
        } else if let Some((offset, last)) = token.char_indices().rfind(|(_, c)| !c.is_ascii()) {
            // Preserve adjacent prose while still finding an ASCII IP after a Unicode word.
            // The suffix is entirely ASCII, so this fallback adds at most one call frame.
            let suffix_at = offset + last.len_utf8();
            if suffix_at < token.len() {
                let suffix = redact_network(&token[suffix_at..], hostnames);
                if suffix != token[suffix_at..] {
                    out.push_str(&text[copied..start]);
                    out.push_str(&token[..suffix_at]);
                    out.push_str(&suffix);
                    out.push_str(&raw[token.len()..]);
                    copied = at;
                }
            }
        }
    }
    out.push_str(&text[copied..]);
    out
}

// End of a quoted hostname's contents, or an unquoted value including quoted debug
// wrappers such as Some("My PC"). Control-line breaks end malformed quoted input.
fn hostname_value_end(text: &str, start: usize, outer: Option<u8>) -> Option<usize> {
    let mut quote = outer.map(char::from);
    let mut escaped = false;
    for (offset, ch) in text[start..].char_indices() {
        if matches!(ch, '\n' | '\r') {
            return None;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(open) = quote {
            if ch == open {
                if outer.is_some() {
                    return Some(start + offset);
                }
                quote = None;
            }
        } else if matches!(ch, '"' | '\'') {
            quote = Some(ch);
        } else if ch.is_whitespace() || matches!(ch, ',' | ';' | '&' | '}') {
            return Some(start + offset);
        }
    }
    quote.is_none().then_some(text.len())
}

fn hostname_field(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | '.'))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    [
        "host",
        "hostname",
        "computername",
        "machinename",
        "machine",
        "localhost",
        "localhostname",
        "remotehost",
        "remotehostname",
        "suggestedhost",
    ]
    .contains(&normalized.as_str())
        || normalized.ends_with("hostname")
}

// Hints can contain combining marks or display-name whitespace/punctuation outside the
// ordinary token alphabet. Match complete hints, longest first, before scanning tokens.
fn redact_unicode_hints<'a>(text: &'a str, hostnames: &[&str]) -> std::borrow::Cow<'a, str> {
    let mut current = std::borrow::Cow::Borrowed(text);
    let mut names: Vec<&str> = hostnames
        .iter()
        .copied()
        .filter(|name| !name.is_empty() && (!name.is_ascii() || !name.chars().all(token_char)))
        .collect();
    names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    for name in names {
        let lower = current.to_ascii_lowercase();
        let needle = name.to_ascii_lowercase();
        let mut copied = 0;
        let mut out = String::new();
        for (at, _) in lower.match_indices(needle.as_str()) {
            let end = at + name.len();
            let boundary = |c: char| !c.is_alphanumeric() && !matches!(c, '.' | '_' | '-');
            if current[..at].chars().next_back().is_none_or(boundary)
                && current[end..].chars().next().is_none_or(boundary)
            {
                out.push_str(&current[copied..at]);
                out.push_str("[network]");
                copied = end;
            }
        }
        if copied > 0 {
            out.push_str(&current[copied..]);
            current = std::borrow::Cow::Owned(out);
        }
    }
    current
}

fn hostname_field_before(before: &str) -> bool {
    let before = before.trim_end_matches([' ', '\t', '"', '\'']);
    let Some(before) = before.strip_suffix('=').or_else(|| before.strip_suffix(':')) else {
        return false;
    };
    let before = before.trim_end_matches([' ', '\t', '"', '\'']);
    let key = before
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.'))
        .next()
        .unwrap_or("");
    hostname_field(key)
}

// Decode ASCII escapes while preserving other UTF-8. Keeping non-ASCII escapes literal
// avoids manufacturing invalid UTF-8; dots/colons/brackets in URL literals are decoded.
fn decode_ascii_escapes(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('%') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let Some(pair) = text.get(at + 1..at + 3)
            && let Ok(value) = u8::from_str_radix(pair, 16)
            && value.is_ascii()
        {
            out.push(char::from(value));
            at += 3;
        } else {
            let Some(ch) = text[at..].chars().next() else {
                break;
            };
            out.push(ch);
            at += ch.len_utf8();
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Redacts structured JSON strings while preserving ordinary schema keys and scalar types.
///
/// Known hostname fields redact unknown names too. Arrays inherit their field's hostname
/// meaning. Other strings use `redact_network`. Returns whether a string changed. An explicit
/// work list avoids recursion on caller-constructed deeply nested values (ADR-11296).
/// Private-address/local-domain map keys are anonymized with unique suffixes on collision;
/// hostname hints apply to values, so a machine named `host` cannot rename a schema field.
pub fn redact_network_value(value: &mut serde_json::Value, hostnames: &[&str]) -> bool {
    use serde_json::Value;
    let mut pending = vec![(value, false)];
    let mut changed = false;
    while let Some((value, named)) = pending.pop() {
        match value {
            Value::String(text) => {
                let replacement = redact_field_text(text, hostnames, named);
                if replacement != *text {
                    *text = replacement;
                    changed = true;
                }
            }
            Value::Array(items) => pending.extend(items.iter_mut().map(|item| (item, named))),
            Value::Object(object) => {
                if object.keys().any(|key| redact_network(key, &[]) != *key) {
                    let original_keys: std::collections::HashSet<String> = object.keys().cloned().collect();
                    for (key, item) in std::mem::take(object) {
                        let mut replacement = redact_network(&key, &[]);
                        if replacement != key {
                            let base = replacement.clone();
                            let mut suffix = 1;
                            while original_keys.contains(&replacement) || object.contains_key(&replacement) {
                                replacement = format!("{base}_{suffix}");
                                suffix += 1;
                            }
                            changed = true;
                        }
                        object.insert(replacement, item);
                    }
                }
                for (key, item) in object {
                    pending.push((item, hostname_field(key)));
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    changed
}

fn redact_field_text(text: &str, hostnames: &[&str], named: bool) -> String {
    let mut replacement = redact_network(text, hostnames);
    if named && !text.is_empty() && replacement == text {
        let decoded = decode_ascii_escapes(text);
        let public_literal = decoded.parse::<IpAddr>().is_ok_and(|ip| !private_ip(ip))
            || decoded
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|addr| !private_ip(addr.ip()));
        if !public_literal {
            replacement = match text.rsplit_once(':') {
                Some((host, port))
                    if !host.contains(':')
                        && !port.is_empty()
                        && port.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    format!("[network]:{port}")
                }
                _ => "[network]".into(),
            };
        }
    }
    replacement
}

/// Redacts one string field with process hostname hints and hostname-field context.
/// Known host/computer/machine fields, separator aliases and names ending in `hostname`
/// redact unknown names too; public IP literals remain visible. Numeric/bool JSON fields
/// should retain their native types and use `redact_local_network_value` instead.
#[must_use]
pub fn redact_local_network_field(name: &str, text: &str) -> String {
    let names: Vec<&str> = local_names().iter().map(String::as_str).collect();
    redact_field_text(text, &names, hostname_field(name))
}

/// `redact_network_value` with the same process hostname hints as `redact_local_network`.
pub fn redact_local_network_value(value: &mut serde_json::Value) -> bool {
    let names: Vec<&str> = local_names().iter().map(String::as_str).collect();
    redact_network_value(value, &names)
}

fn local_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        ["HOSTNAME", "COMPUTERNAME"]
            .iter()
            .filter_map(|name| crate::brand::env_var(name).ok())
            .filter(|name| !name.is_empty())
            .collect()
    })
}

/// Redacts local network identifiers using the process's hostname environment hints.
/// Hostname hints are captured once; callers with additional names use `redact_network`.
#[must_use]
pub fn redact_local_network(text: &str) -> String {
    let names: Vec<&str> = local_names().iter().map(String::as_str).collect();
    redact_network(text, &names)
}
