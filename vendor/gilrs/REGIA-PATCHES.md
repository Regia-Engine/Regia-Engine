# Regia patches to gilrs 0.11.2 (ADR-11245, partner request R84)

Portions ported from gilrs (https://gitlab.com/gilrs-project/gilrs), version 0.11.2,
commit 07e286e24b046cf39e5c367daa2770b805a64692.
Copyright (c) 2016-2018 Mateusz Sieczko and other GilRs Developers.
MIT OR Apache-2.0; used under MIT. License texts: LICENSE-MIT and LICENSE-APACHE
(from the upstream repository root at that commit). All upstream source headers
remain intact. The bundled SDL controller mapping database retains its zlib
license in SDL_GameControllerDB/LICENSE.
Portions ported from SDL_GameControllerDB (https://github.com/mdqinc/SDL_GameControllerDB),
snapshot bundled in gilrs 0.11.2. Copyright (C) 1997-2025 Sam Lantinga; zlib.

Source: crates.io gilrs 0.11.2 archive, SHA-256
902fb00d3f6398e635be22e5c837b303c501835cca7ac11a47bba138f7aafdd8.
Retained: src/, build.rs, README.md, CHANGELOG.md, Cargo.toml, SDL controller
mappings and their licence. Omitted: upstream examples and their manifest entries,
development-only dependencies, Cargo.lock, Cargo.toml.orig, registry metadata,
and SDL database maintenance files. No runtime dependency or feature was changed.
rustfmt.toml preserves upstream formatting, following the other vendored crates.

Regia patch, marked in src/gamepad.rs: hold an input event from the next sequential
backend-backed pad id until a synthesized Connected event has created its metadata.
The Connected event keeps the input timestamp; the next raw-event read drains the original
input before polling, including in blocking mode. Invalid/nonsequential unknown
input ids are logged and dropped instead of indexing absent metadata, and `next_event_priv`
keeps polling the next raw event after a drop so a bad id never stalls the drain (ADR-11760). Existing
pads and explicit lifecycle events retain upstream behavior. The original adapter
and deterministic tests are in src/unannounced_pad.rs. No gilrs-core change.

The workspace dependency uses the vendored path directly, including in downstream
games whose roots ignore Regia's [patch] table. The root [patch.crates-io] also
applies this copy to registry consumers in this workspace. Reapply the patch on
an upgrade, or retire it after upstream fixes the missing-announcement path.
A physical two-pad Windows WGI check remains owed; unit tests inject the raw
button/axis event sequence without requiring controllers or a Windows event race.

Rust 1.99 hygiene (ADR-11245): src/ff/mod.rs no longer imports std::f32, so the
two gain clamps use the identical primitive f32::MAX constant without deprecation
warnings. src/gamepad.rs links its existing SDL database documentation URL for
strict rustdoc. No behavior or API change; no lint suppression.
The build script also lets panic formatting borrow its path implicitly, satisfying
standalone primary-package clippy without changing its error handling.
