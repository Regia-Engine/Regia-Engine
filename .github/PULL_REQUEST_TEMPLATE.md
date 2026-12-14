## What and why

<!-- What this pull request changes, and why. Link the issue it fixes ("Fixes #123") or the agreed feature request. -->

## Spec or ADR touched

<!-- The spec under docs/specs/ and any ADR in docs/decisions.md this change follows, updates or adds. Write "none" if there is none. -->

## Checks run

<!-- Tick what you ran and paste anything that failed. -->

- [ ] `cargo fmt --all`
- [ ] `cargo xtask preflight --changed`
- [ ] New `.rs` and `.wgsl` files start with their SPDX line (`cargo xtask spdx --write`)
- [ ] Tests added or updated for the change
- [ ] Docs or book pages updated if user-visible behavior changed

Platforms tested (Linux, Windows, macOS, Android, Steam Deck, iOS, web):

## Contributor license agreement

- [ ] I have signed the [CLA](https://github.com/Regia-Engine/Regia-Engine/blob/main/CLA.md), or I will sign it
      when the CLA bot asks on this pull request. One signature covers all later contributions; see
      [CONTRIBUTING.md](https://github.com/Regia-Engine/Regia-Engine/blob/main/CONTRIBUTING.md).

## Cleanroom

- [ ] This change contains no code, shader code, headers or data taken or derived from any proprietary engine's
      source, as the [cleanroom rules](https://github.com/Regia-Engine/Regia-Engine/blob/main/docs/01-cleanroom.md)
      require. Code ported from a permissively licensed project keeps its license header and has a row in
      `docs/ported-sources.toml`.
