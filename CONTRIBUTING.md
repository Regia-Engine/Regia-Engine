# Contributing to Regia Engine

Thank you for helping. This page says how a contribution gets in and what you agree to when you send one.

New to open source? The [Open Source Guides](https://opensource.guide/) explain how projects like this one work and
how to make your first contribution.

Everyone who takes part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Questions, ideas, bugs and features

| You have | Where it goes |
|---|---|
| A question about using Regia | [Discussions → Q&A](https://github.com/Regia-Engine/Regia-Engine/discussions/categories/q-a) |
| An early idea for a feature | [Discussions → Ideas](https://github.com/Regia-Engine/Regia-Engine/discussions/categories/ideas) |
| A confirmed bug | An issue, from the **Bug report** template |
| A feature the maintainers have agreed to | An issue, from the **Feature request** template |
| A security problem | A private report, never an issue: see [`SECURITY.md`](SECURITY.md) |

Issues are for confirmed bugs and agreed features. Anything else starts in
[Discussions](https://github.com/Regia-Engine/Regia-Engine/discussions), where it can turn into an issue once it is
clear.

### Reporting a bug

Open a [new issue](https://github.com/Regia-Engine/Regia-Engine/issues/new/choose) and pick **Bug report**. Search
the existing issues first. The form asks for:

- the Regia version (`regia --version`);
- the operating system, the GPU and its driver version;
- the steps to reproduce, what you expected and what happened;
- the output of `regia doctor --redact` and any log lines around the failure. `--redact` replaces your home
  directory, your user name and UUID-shaped IDs (such as GPU adapter UUIDs), but not everything private: device IDs
  in check names (an iOS device's UDID), SDK paths outside your home directory and a remote display host stay. Read
  the output and remove anything you do not want public before you post it.

A small project or file that shows the bug is the fastest way to a fix.

### Asking for a feature

Start in [Discussions → Ideas](https://github.com/Regia-Engine/Regia-Engine/discussions/categories/ideas): describe
the problem you want solved before the solution. When the maintainers agree on it, open an issue with the **Feature
request** template and link the discussion.

## Licences

| Part | Licence |
|---|---|
| Engine code (crates, editor, tools, `xtask`, shaders) | Mozilla Public License 2.0 ([`LICENSE`](LICENSE)) |
| Templates, samples and starter content | Code MIT-0, assets CC0-1.0 (the `LICENSE-*.txt` files beside them) |
| Documentation and the book | CC-BY-4.0 ([`book/LICENSE-CC-BY-4.0.txt`](book/LICENSE-CC-BY-4.0.txt)) |
| The name "Regia Engine" and the logo | [`TRADEMARKS.md`](TRADEMARKS.md) |

Your contribution is published under the licence of the part it changes.

## The contributor licence agreement (CLA)

Before we can merge your first pull request we need a signed contributor licence agreement:

- [`CLA.md`](CLA.md) holds the **individual** form (you contribute as yourself) and the **entity** form (you
  contribute for your employer or another organization; someone who can sign for it signs once and lists who may
  contribute).
- **You keep your copyright.** You grant Sphenisca Regia LLC (the licensor) a broad licence to your contribution, including the
  right to relicense it. That lets the project offer future versions under other terms (for example a supported or
  console edition) without tracking down every contributor again. The project still publishes your contribution
  under the open licence of the part it changes.
- **You sign once**, through the CLA bot on GitHub: open a pull request, and the bot comments with a link and the
  sentence to reply with. One signature covers all your later contributions.

> The CLA bot is not switched on yet: it starts once the licensor's registration is confirmed. Until then, pull
> requests from outside contributors wait; the maintainers will ask you to sign once the bot is live.

## Making a change

1. Read [`AGENTS.md`](AGENTS.md) (the working rules, including the cleanroom rule in
   [`docs/01-cleanroom.md`](docs/01-cleanroom.md)) and the spec your change touches under `docs/specs/`.
2. Never paste code from another engine's proprietary source. Code ported from a permissively licensed project keeps
   its licence header and gets a row in `docs/ported-sources.toml`.
3. Every new `.rs` or `.wgsl` file starts with its SPDX line (`// SPDX-License-Identifier: MPL-2.0`, or `MIT-0` in
   `samples/` and the templates). `cargo xtask spdx --write` adds it.
4. Format, lint and test: `cargo fmt --all`, then `cargo xtask preflight --changed`.
5. Open a pull request with what changed and why. Decisions that change a spec go in `docs/decisions.md`. The
   pull request template lists the checks; fill it in.

## Reporting a security problem

Do not open a public issue. Report it privately, by email to
[contact@regiaengine.com](mailto:contact@regiaengine.com) or through GitHub's **Report a vulnerability** button on the
Security tab, as [`SECURITY.md`](SECURITY.md) describes, with the steps to reproduce.
