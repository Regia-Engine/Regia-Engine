// SPDX-License-Identifier: MPL-2.0
//! Seeded mutation of the two untrusted inputs: the manifest envelope (frozen format `update-manifest` v1) and
//! archive entry names. Fixed seeds, so a failure repeats; no wall clock.

use regia_update::archive::check_name;
use regia_update::{DEFAULT_CONTEXT, Trust, verify};

/// xorshift64*: small, deterministic, good enough to pick mutations.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn key() -> ring::signature::Ed25519KeyPair {
    ring::signature::Ed25519KeyPair::from_seed_unchecked(&[0x5a; 32])
        .unwrap_or_else(|_| panic!("seed refused"))
}

fn public_key() -> [u8; 32] {
    use ring::signature::KeyPair;
    let mut out = [0u8; 32];
    out.copy_from_slice(key().public_key().as_ref());
    out
}

fn sign(text: &str) -> Vec<u8> {
    let mut message = DEFAULT_CONTEXT.to_vec();
    message.extend_from_slice(text.as_bytes());
    let signature = key().sign(&message);
    let hex: String = signature.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    serde_json::json!({ "signed": text, "signature": hex })
        .to_string()
        .into_bytes()
}

const MANIFEST: &str = r#"{"format":1,"version":"1.4.0","protocol":3,"min_launcher":"1.0.0","halt":false,"message":"","platforms":{"linux-x86_64":{"url":"https://example.invalid/partner-game-1.4.0-linux.tar.gz","size":1048576,"sha256":"0303030303030303030303030303030303030303030303030303030303030303"},"windows-x86_64":{"url":"https://example.invalid/partner-game-1.4.0-windows.zip","size":2048,"sha256":"0404040404040404040404040404040404040404040404040404040404040404"}}}"#;

fn mutate(bytes: &mut Vec<u8>, rng: &mut Rng) {
    const INTERESTING: &[&[u8]] = &[
        b"\"",
        b"\\",
        b"{",
        b"}",
        b"[",
        b"]",
        b":",
        b",",
        b"-1",
        b"1e999",
        b"null",
        b"\"\\u0000\"",
        b"18446744073709551616",
    ];
    for _ in 0..=rng.below(4) {
        match rng.below(5) {
            0 if !bytes.is_empty() => {
                let at = rng.below(bytes.len());
                bytes[at] ^= 1 << rng.below(8);
            }
            1 if !bytes.is_empty() => {
                let at = rng.below(bytes.len());
                bytes.truncate(at);
            }
            2 => {
                let at = rng.below(bytes.len() + 1);
                let piece = INTERESTING[rng.below(INTERESTING.len())];
                bytes.splice(at..at, piece.iter().copied());
            }
            3 if !bytes.is_empty() => {
                let at = rng.below(bytes.len());
                let len = rng.below(bytes.len() - at + 1);
                bytes.drain(at..at + len);
            }
            _ => {
                let at = rng.below(bytes.len() + 1);
                bytes.insert(at, rng.next() as u8);
            }
        }
    }
}

#[test]
fn update_manifest_verify_never_panics() {
    let trust = Trust::new(vec![public_key()], DEFAULT_CONTEXT).unwrap_or_else(|err| panic!("{err}"));
    let envelope = sign(MANIFEST);
    let manifest = verify(&envelope, &trust).unwrap_or_else(|err| panic!("the fixture verifies: {err:?}"));
    assert_eq!(manifest.platforms.len(), 2);

    let mut rng = Rng(0x5245_4749_4155_5044);
    for _ in 0..4000 {
        // A mutated envelope: the signature check must hold, so only the original text may pass.
        let mut bytes = envelope.clone();
        mutate(&mut bytes, &mut rng);
        if let Ok(accepted) = verify(&bytes, &trust) {
            assert_eq!(
                accepted, manifest,
                "a mutated envelope verified as a different manifest"
            );
        }
        // A mutated manifest signed with the trusted key reaches the field validation behind the signature.
        let mut text = MANIFEST.as_bytes().to_vec();
        mutate(&mut text, &mut rng);
        let text = String::from_utf8_lossy(&text);
        let _ = verify(&sign(&text), &trust);
    }
}

#[test]
fn archive_names_never_panics() {
    const PIECES: &[&str] = &[
        "a",
        "bin",
        "partner-game",
        ".",
        "..",
        "/",
        "//",
        "\\",
        ":",
        "CON",
        "con",
        "Nul",
        "COM1",
        "LPT¹",
        "com³",
        "CONIN$",
        "conout$",
        ".txt",
        " ",
        "\u{0}",
        "\u{1f}",
        "\u{7f}",
        "<",
        ">",
        "\"",
        "|",
        "?",
        "*",
        "é",
        "\u{202e}",
        "~",
        "$",
    ];
    let mut rng = Rng(0x4152_4348_4956_4531);
    for _ in 0..20_000 {
        let mut name = String::new();
        for _ in 0..=rng.below(8) {
            name.push_str(PIECES[rng.below(PIECES.len())]);
        }
        let Ok(parts) = check_name(&name) else {
            continue;
        };
        for part in &parts {
            assert!(
                !part.is_empty() && part != "." && part != "..",
                "{name:?} -> {part:?}"
            );
            assert!(!part.contains(['/', '\\', ':', '\0']), "{name:?} -> {part:?}");
            assert!(
                !part.ends_with('.') && !part.ends_with(' '),
                "{name:?} -> {part:?}"
            );
            assert_eq!(
                check_name(part).as_deref(),
                Ok(std::slice::from_ref(part)),
                "{name:?} -> {part:?}"
            );
        }
        assert!(!name.starts_with('/'), "{name:?} is absolute");
    }
}
